//! `voisu file`: a Markdown transcript of an audio or video file you already
//! have.
//!
//! ffmpeg decodes the file, this module cuts the audio at pauses, and the
//! daemon transcribes one piece at a time beside dictation. Finished pieces are
//! kept until the whole file is done, so a rerun only pays for what is missing.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};
use voisu_core::{AsrMode, FILE_PIECES_V1, FilePieceOutcome, MAX_FILE_PIECE_BYTES};

use crate::asr_mode::engine_name;
use crate::daemon_client::{DaemonClientError, send_command, send_file_piece};

const BYTES_PER_SECOND: usize = 16_000 * 2;
/// Pauses are found by loudness over this long a window.
const PAUSE_WINDOW_BYTES: usize = BYTES_PER_SECOND / 1000 * 300;
/// A longer piece in which no words were heard is tried again as two halves:
/// a long quiet stretch can hide the speech beside it.
const RETRY_HALVES_BYTES: usize = 40 * BYTES_PER_SECOND;
/// This many failures in a row mean the next piece would fail too.
const MAX_FAILURES_IN_A_ROW: usize = 3;
const BUSY_RETRY: Duration = Duration::from_millis(500);
/// How long the finished pieces of an unfinished file are kept.
const SAVED_PIECES_KEPT: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// A run that could not continue, as the CLI reports it.
#[derive(Debug, Eq, PartialEq)]
pub struct FileError {
    pub exit_code: u8,
    pub message: String,
}

fn failed(message: impl Into<String>) -> FileError {
    FileError {
        exit_code: 4,
        message: message.into(),
    }
}

/// Transcribes `input` and writes Markdown to `output`, or to stdout. Progress
/// goes to stderr. Returns the exit code: 4 when a part is missing.
pub fn run(input: &Path, output: Option<&Path>) -> Result<u8, FileError> {
    if !fs::metadata(input)
        .map_err(|error| failed(format!("Can't open {}: {error}", input.display())))?
        .is_file()
    {
        return Err(failed(format!("{} isn't a file", input.display())));
    }
    if let Some(output) = output {
        check_output(output)?;
    }
    let engine = selected_engine()?;
    let mut decoder = Decoder::start(input)?;
    let saved = SavedPieces::open(engine);
    let total = duration_seconds(input).map(|seconds| format!(" of {}", clock(seconds)));
    let mut announced = false;
    let transcript = transcribe(
        &mut decoder.audio,
        PieceLengths::for_engine(engine),
        |pcm| match saved.as_ref().and_then(|saved| saved.load(pcm)) {
            Some(outcome) => Ok(outcome),
            None => {
                // Said only once there is audio to send, and always before it is.
                if !std::mem::replace(&mut announced, true) {
                    announce(engine);
                }
                let outcome = transcribe_piece(engine, pcm)?;
                if let Some(saved) = &saved {
                    saved.store(pcm, &outcome);
                }
                Ok(outcome)
            }
        },
        |section| {
            let result = match &section.result {
                Ok(text) if text.is_empty() => "no words heard".to_owned(),
                Ok(_) => "done".to_owned(),
                Err(message) => format!("failed: {message}"),
            };
            eprintln!(
                "{}{}: {result}",
                section.range(),
                total.as_deref().unwrap_or_default()
            );
        },
    )?;
    let (decode_error, damage) = match decoder.finish() {
        Decoded::Whole => (None, None),
        Decoded::Damaged(message) => (None, Some(message)),
        Decoded::Stopped(message) => (Some(message), None),
    };
    if transcript.sections.is_empty() {
        return Err(failed(decode_error.or(damage).unwrap_or_else(|| {
            format!("There's no audio in {}", input.display())
        })));
    }
    if let Some(damage) = damage {
        eprintln!("Some audio may be missing: {damage}");
    }

    let failures: Vec<_> = transcript
        .sections
        .iter()
        .filter(|section| section.result.is_err())
        .collect();
    let complete = failures.is_empty() && !transcript.stopped_early && decode_error.is_none();
    let has_text = transcript
        .sections
        .iter()
        .any(|section| section.result.as_ref().is_ok_and(|text| !text.is_empty()));
    if !has_text {
        return Err(failed(if complete {
            format!("Didn't hear any words in {}", input.display())
        } else {
            "Nothing was transcribed".to_owned()
        }));
    }

    let mut markdown = transcript.to_markdown(input);
    if decode_error.is_some() {
        markdown.push_str("\n*The file could not be read past this point.*\n");
    }
    write_transcript(output, &markdown)?;
    if let Some(output) = output {
        eprintln!("Saved {}", output.display());
    }
    if complete {
        if let Some(saved) = &saved {
            saved.forget_used();
        }
        return Ok(0);
    }
    eprintln!("This transcript is incomplete:");
    for section in &failures {
        eprintln!("  {} failed", section.range());
    }
    if transcript.stopped_early {
        eprintln!("  stopped there, because several parts in a row failed");
    }
    if let Some(error) = decode_error {
        eprintln!("  {error}");
    }
    if transcript.stopped_early || !failures.is_empty() {
        eprintln!(
            "Run it again{} to retry only what is missing.",
            if output.is_some() {
                " with a new output file"
            } else {
                ""
            }
        );
    }
    Ok(4)
}

fn announce(engine: AsrMode) {
    match engine {
        AsrMode::Cloud => eprintln!(
            "Cloud: sending this file's audio to {}. To keep it on this computer, use: voisu engine local",
            if crate::config::deepgram_enabled() {
                "Groq and Deepgram"
            } else {
                "Groq"
            }
        ),
        AsrMode::Local => eprintln!("Local: the audio stays on this computer"),
    }
}

/// Fails before any work when the transcript could not be saved.
fn check_output(output: &Path) -> Result<(), FileError> {
    if fs::symlink_metadata(output).is_ok() {
        return Err(failed(format!(
            "{} already exists; choose another name",
            output.display()
        )));
    }
    let folder = match output.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    if !folder.is_dir() {
        return Err(failed(format!("There's no folder {}", folder.display())));
    }
    Ok(())
}

fn write_transcript(output: Option<&Path>, markdown: &str) -> Result<(), FileError> {
    let result = match output {
        // `create_new` also refuses a file that appeared during the run.
        Some(output) => OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(output)
            .and_then(|mut file| file.write_all(markdown.as_bytes())),
        None => io::stdout().write_all(markdown.as_bytes()),
    };
    result.map_err(|error| {
        failed(format!(
            "Can't save the transcript: {error}. Run it again with another output file; \
             finished parts are kept"
        ))
    })
}

fn selected_engine() -> Result<AsrMode, FileError> {
    let status = send_command(voisu_core::Command::Status).map_err(daemon_error)?;
    if !status
        .capabilities
        .iter()
        .any(|name| name == FILE_PIECES_V1)
    {
        return Err(FileError {
            exit_code: 3,
            message: "this Voisu service is too old to transcribe files; restart it: \
                      voisu service restart"
                .to_owned(),
        });
    }
    let status = status
        .asr_mode
        .ok_or_else(|| failed("Voisu didn't say which engine it uses"))?;
    status.pending.ok_or_else(|| {
        failed(
            status
                .admission_error
                .unwrap_or_else(|| "No engine is selected; run: voisu setup".to_owned()),
        )
    })
}

fn daemon_error(error: DaemonClientError) -> FileError {
    let (exit_code, message) = match error {
        DaemonClientError::Socket(message) => (2, message),
        DaemonClientError::Unavailable => (
            3,
            "Voisu isn't running; start it with: voisu service start".to_owned(),
        ),
        DaemonClientError::Failed { code, message } => (code, message),
    };
    FileError { exit_code, message }
}

/// Sends one piece, waiting for as long as dictation has Voisu.
fn transcribe_piece(engine: AsrMode, pcm: &[u8]) -> Result<FilePieceOutcome, PieceError> {
    let mut waiting = false;
    loop {
        let response = match send_file_piece(engine, pcm) {
            Ok(response) => response,
            Err(DaemonClientError::Failed { message, .. }) => {
                return Err(PieceError::Piece(message));
            }
            Err(error) => return Err(PieceError::Run(daemon_error(error))),
        };
        match response.file_piece {
            Some(FilePieceOutcome::Busy) => {
                if !waiting {
                    eprintln!("Waiting for dictation or another file to finish");
                    waiting = true;
                }
                std::thread::sleep(BUSY_RETRY);
            }
            Some(outcome) => return Ok(outcome),
            None => return Err(PieceError::Piece(response.message)),
        }
    }
}

enum PieceError {
    /// This piece failed; the next one may work.
    Piece(String),
    /// Nothing more can be transcribed.
    Run(FileError),
}

/// How long a piece may be, in bytes of audio.
#[derive(Clone, Copy)]
struct PieceLengths {
    min: usize,
    target: usize,
    max: usize,
}

impl PieceLengths {
    fn for_engine(engine: AsrMode) -> Self {
        let (min, target, max) = match engine {
            AsrMode::Cloud => (50, 75, 110),
            // One Local model serves dictation too, and a Recording that stops
            // during a piece waits for it, so Local pieces are short.
            AsrMode::Local => (15, 25, 30),
        };
        Self {
            min: min * BYTES_PER_SECOND,
            target: target * BYTES_PER_SECOND,
            max: max * BYTES_PER_SECOND,
        }
    }
}

const _: () = assert!(110 * BYTES_PER_SECOND <= MAX_FILE_PIECE_BYTES);

/// One stretch of the file and its words, empty when none were heard.
struct Section {
    /// Byte offsets into the decoded audio.
    at: Range<usize>,
    result: Result<String, String>,
}

impl Section {
    fn range(&self) -> String {
        // Rounded alike, so one range starts where the last one ended.
        let time = |at: usize| clock((at + BYTES_PER_SECOND / 2) / BYTES_PER_SECOND);
        format!("{}–{}", time(self.at.start), time(self.at.end))
    }
}

#[derive(Default)]
struct FileTranscript {
    sections: Vec<Section>,
    stopped_early: bool,
}

impl FileTranscript {
    fn to_markdown(&self, input: &Path) -> String {
        let name = input.file_name().unwrap_or(input.as_os_str());
        let name = name.to_string_lossy().replace(char::is_control, " ");
        let mut markdown = format!("# {name}\n");
        for section in &self.sections {
            let text = match &section.result {
                Ok(text) if text.is_empty() => continue,
                Ok(text) => text.trim().to_owned(),
                Err(_) => "*This part could not be transcribed.*".to_owned(),
            };
            markdown.push_str(&format!("\n## {}\n\n{text}\n", section.range()));
        }
        if self.stopped_early {
            markdown.push_str("\n*The rest was not transcribed.*\n");
        }
        markdown
    }
}

/// Cuts `audio` into pieces and sends each one, reporting every section.
fn transcribe(
    audio: &mut impl Read,
    lengths: PieceLengths,
    mut send: impl FnMut(&[u8]) -> Result<FilePieceOutcome, PieceError>,
    mut report: impl FnMut(&Section),
) -> Result<FileTranscript, FileError> {
    let mut transcript = FileTranscript::default();
    let mut buffer = Vec::new();
    let mut offset = 0;
    let mut failures_in_a_row = 0;
    while let Some(cut) = next_piece(audio, &mut buffer, lengths)
        .map_err(|error| failed(format!("Can't read the audio from ffmpeg: {error}")))?
    {
        let piece = &buffer[..cut];
        let mut parts = vec![(0..cut, send(piece))];
        if matches!(parts[0].1, Ok(FilePieceOutcome::NoSpeech)) && cut > RETRY_HALVES_BYTES {
            let middle = quietest_cut(piece, cut / 4, cut / 2, cut / 4 * 3);
            let halves = [0..middle, middle..cut].map(|half| {
                let result = send(&piece[half.clone()]);
                (half, result)
            });
            // Silence throughout stays one section.
            if !halves
                .iter()
                .all(|(_, result)| matches!(result, Ok(FilePieceOutcome::NoSpeech)))
            {
                parts = halves.into();
            }
        }
        for (part, result) in parts {
            let result = match result {
                Ok(FilePieceOutcome::Text(text)) => Ok(text),
                Ok(FilePieceOutcome::NoSpeech) => Ok(String::new()),
                Ok(FilePieceOutcome::Busy) => Err("Voisu was busy".to_owned()),
                Err(PieceError::Piece(message)) => Err(message),
                Err(PieceError::Run(error)) => return Err(error),
            };
            failures_in_a_row = if result.is_err() {
                failures_in_a_row + 1
            } else {
                0
            };
            let section = Section {
                at: offset + part.start..offset + part.end,
                result,
            };
            report(&section);
            transcript.sections.push(section);
        }
        offset += cut;
        buffer.drain(..cut);
        if failures_in_a_row >= MAX_FAILURES_IN_A_ROW {
            transcript.stopped_early = true;
            break;
        }
    }
    Ok(transcript)
}

/// Fills `buffer` and returns how much of it is the next piece, or `None` at
/// the end. Only the end of the file may be shorter than `lengths.min`.
fn next_piece(
    audio: &mut impl Read,
    buffer: &mut Vec<u8>,
    lengths: PieceLengths,
) -> io::Result<Option<usize>> {
    // Enough to see whether a cut at `max` would leave a scrap behind.
    let wanted = lengths.max + lengths.min;
    audio
        .by_ref()
        .take((wanted - buffer.len()) as u64)
        .read_to_end(buffer)?;
    // A decoder that died mid-sample leaves half of one.
    buffer.truncate(buffer.len() / 2 * 2);
    Ok(match buffer.len() {
        0 => None,
        rest if rest <= lengths.max => Some(rest),
        have => Some(quietest_cut(
            buffer,
            lengths.min,
            lengths.target,
            lengths.max.min(have - lengths.min),
        )),
    })
}

/// The middle of the quietest short window between `min` and `max`, the one
/// nearest `target` when several are equally quiet. Always on a whole sample.
fn quietest_cut(pcm: &[u8], min: usize, target: usize, max: usize) -> usize {
    const STEP: usize = PAUSE_WINDOW_BYTES / 6;
    let half = PAUSE_WINDOW_BYTES / 2;
    (min / STEP * STEP + STEP..=max)
        .step_by(STEP)
        .filter(|cut| *cut >= half && cut + half <= pcm.len())
        .min_by_key(|cut| {
            let loudness: u64 = pcm[cut - half..cut + half]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|sample| u64::from(i16::from_le_bytes(*sample).unsigned_abs()))
                .sum();
            (loudness, cut.abs_diff(target))
        })
        .unwrap_or(target / 2 * 2)
}

fn clock(seconds: usize) -> String {
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// How well ffmpeg could read the file. The messages are for the user.
enum Decoded {
    Whole,
    /// Read to the end, but skipped something on the way. ffmpeg also logs
    /// harmless faults, so this is a warning.
    Damaged(String),
    /// Gave up before the end.
    Stopped(String),
}

/// A running ffmpeg that writes the file's first audio track as s16le, mono,
/// 16 kHz. Dropping it stops ffmpeg.
struct Decoder {
    child: Child,
    audio: ChildStdout,
    /// A file, not a pipe: a damaged video can log more than a pipe holds.
    errors: File,
}

impl Decoder {
    fn start(input: &Path) -> Result<Self, FileError> {
        let errors = tempfile::tempfile()
            .map_err(|error| failed(format!("Can't create a temporary file: {error}")))?;
        let log = errors
            .try_clone()
            .map_err(|error| failed(format!("Can't create a temporary file: {error}")))?;
        let mut child = Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error"])
            .args(local_input(input))
            .args(["-map", "0:a:0", "-ac", "1", "-ar", "16000"])
            .args(["-f", "s16le", "pipe:1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(log)
            .spawn()
            .map_err(|error| {
                failed(if error.kind() == io::ErrorKind::NotFound {
                    "voisu file needs ffmpeg; install it with your package manager".to_owned()
                } else {
                    format!("Can't start ffmpeg: {error}")
                })
            })?;
        let audio = child.stdout.take().expect("stdout is piped");
        Ok(Self {
            child,
            audio,
            errors,
        })
    }

    /// Call once the audio has ended; a run that stopped early stops ffmpeg
    /// instead, and then there is nothing to say about the file.
    fn finish(mut self) -> Decoded {
        use std::io::{Seek, SeekFrom};

        let mut rest = [0];
        if !matches!(self.audio.read(&mut rest), Ok(0)) {
            return Decoded::Whole;
        }
        let read_to_end = self.child.wait().is_ok_and(|status| status.success());
        let mut log = Vec::new();
        let _ = self.errors.seek(SeekFrom::Start(0));
        let _ = (&self.errors).take(64 * 1024).read_to_end(&mut log);
        let log = String::from_utf8_lossy(&log);
        let reason = log.lines().rfind(|line| !line.trim().is_empty());
        let message = if log.contains("matches no streams") {
            "This file has no audio".to_owned()
        } else {
            format!(
                "ffmpeg had a problem with this file: {}",
                reason.unwrap_or("no reason given")
            )
        };
        match (read_to_end, reason) {
            (true, None) => Decoded::Whole,
            (true, Some(_)) => Decoded::Damaged(message),
            (false, _) => Decoded::Stopped(message),
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Input arguments that only ever open local files: a name is never read as an
/// option or a URL, and a playlist cannot make ffmpeg fetch anything.
fn local_input(input: &Path) -> [OsString; 4] {
    let mut name = OsString::from("file:");
    name.push(input);
    [
        "-protocol_whitelist".into(),
        "file,pipe".into(),
        "-i".into(),
        name,
    ]
}

/// The file's length, for progress only. ffprobe ships with ffmpeg.
fn duration_seconds(input: &Path) -> Option<usize> {
    let output = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "format=duration"])
        .args(["-of", "default=noprint_wrappers=1:nokey=1"])
        .args(local_input(input))
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let seconds: f64 = String::from_utf8(output.stdout).ok()?.trim().parse().ok()?;
    (seconds.is_finite() && seconds >= 0.0).then_some(seconds.ceil() as usize)
}

/// Finished pieces of files that are not done yet, in Voisu's private state
/// folder. Each is named by a hash of its audio and what shaped its text. All
/// of it is best effort: without it a rerun starts over.
struct SavedPieces {
    dir: PathBuf,
    key: Sha256,
    used: std::cell::RefCell<Vec<PathBuf>>,
}

impl SavedPieces {
    fn open(engine: AsrMode) -> Option<Self> {
        let dir = crate::asr_mode::ensure_private_state_dir()
            .ok()?
            .join("file-pieces");
        fs::create_dir_all(&dir).ok()?;
        let mut key = Sha256::new();
        key.update(engine_name(engine));
        key.update(crate::config::transcription_language());
        for term in crate::dictionary::dictionary_snapshot().user_terms {
            key.update([0]);
            key.update(term);
        }
        key.update([0, 0]);
        let saved = Self {
            dir,
            key,
            used: Default::default(),
        };
        saved.remove_old(SystemTime::now());
        Some(saved)
    }

    fn path(&self, pcm: &[u8]) -> PathBuf {
        let hash = self.key.clone().chain_update(pcm).finalize();
        self.dir.join(format!("{hash:x}.json"))
    }

    fn load(&self, pcm: &[u8]) -> Option<FilePieceOutcome> {
        let path = self.path(pcm);
        let outcome = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
        self.used.borrow_mut().push(path);
        Some(outcome)
    }

    fn store(&self, pcm: &[u8], outcome: &FilePieceOutcome) {
        let path = self.path(pcm);
        let write = || -> io::Result<()> {
            // Private (0600) and complete before it gets its name.
            let mut file = tempfile::NamedTempFile::new_in(&self.dir)?;
            serde_json::to_writer(&mut file, outcome)?;
            file.persist(&path)?;
            Ok(())
        };
        if write().is_ok() {
            self.used.borrow_mut().push(path);
        }
    }

    /// The transcript is saved, so its pieces are no longer needed.
    fn forget_used(&self) {
        for path in self.used.borrow().iter() {
            let _ = fs::remove_file(path);
        }
    }

    fn remove_old(&self, now: SystemTime) {
        for entry in fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let old = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|modified| {
                    now.duration_since(modified)
                        .is_ok_and(|age| age > SAVED_PIECES_KEPT)
                });
            if old {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LENGTHS: PieceLengths = PieceLengths {
        min: 50 * BYTES_PER_SECOND,
        target: 75 * BYTES_PER_SECOND,
        max: 110 * BYTES_PER_SECOND,
    };

    /// Loud audio with half a second of silence at each of `pauses`.
    fn speech(seconds: usize, pauses: &[usize]) -> Vec<u8> {
        let mut pcm = [0x00, 0x20].repeat(seconds * BYTES_PER_SECOND / 2);
        for pause in pauses {
            let at = pause * BYTES_PER_SECOND;
            pcm[at..at + BYTES_PER_SECOND / 2].fill(0);
        }
        pcm
    }

    fn text(words: &str) -> Result<FilePieceOutcome, PieceError> {
        Ok(FilePieceOutcome::Text(words.to_owned()))
    }

    #[test]
    fn audio_is_cut_at_pauses_and_nothing_is_lost() {
        let pcm = speech(300, &[30, 60, 130, 190]);
        let mut sent = Vec::new();
        let transcript = transcribe(
            &mut pcm.as_slice(),
            LENGTHS,
            |piece| {
                sent.extend_from_slice(piece);
                text("words")
            },
            |_| {},
        )
        .unwrap();
        assert!(sent == pcm, "the pieces add up to the file");
        let cuts: Vec<_> = transcript
            .sections
            .iter()
            .map(|section| section.at.start / BYTES_PER_SECOND)
            .collect();
        assert_eq!(cuts, [0, 60, 130, 190]);
    }

    #[test]
    fn the_last_cut_leaves_no_scrap() {
        // 115 s: a cut at 110 would leave 5 s behind.
        let pcm = speech(115, &[100]);
        let mut pieces = Vec::new();
        transcribe(
            &mut pcm.as_slice(),
            LENGTHS,
            |piece| {
                pieces.push(piece.len());
                text("words")
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(pieces.len(), 2);
        assert!(pieces.iter().all(|len| *len >= LENGTHS.min), "{pieces:?}");
    }

    #[test]
    fn a_piece_without_words_is_tried_again_in_halves() {
        let pcm = speech(80, &[40]);
        let mut calls = 0;
        let transcript = transcribe(
            &mut pcm.as_slice(),
            LENGTHS,
            |_| {
                calls += 1;
                match calls {
                    3 => text("found"),
                    _ => Ok(FilePieceOutcome::NoSpeech),
                }
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(calls, 3);
        assert_eq!(
            transcript.to_markdown(Path::new("/tmp/talk.mp4")),
            "# talk.mp4\n\n## 0:40–1:20\n\nfound\n"
        );
    }

    #[test]
    fn a_failed_piece_is_marked_and_the_rest_continues() {
        let pcm = speech(150, &[75]);
        let mut calls = 0;
        let transcript = transcribe(
            &mut pcm.as_slice(),
            LENGTHS,
            |_| {
                calls += 1;
                match calls {
                    1 => Err(PieceError::Piece("no network".to_owned())),
                    _ => text("words"),
                }
            },
            |_| {},
        )
        .unwrap();
        assert!(!transcript.stopped_early);
        let markdown = transcript.to_markdown(Path::new("talk.wav"));
        assert!(markdown.contains("could not be transcribed"), "{markdown}");
        assert!(markdown.ends_with("words\n"), "{markdown}");
    }

    #[test]
    fn repeated_failures_stop_the_run() {
        let pcm = speech(600, &[]);
        let mut calls = 0;
        let transcript = transcribe(
            &mut pcm.as_slice(),
            LENGTHS,
            |_| {
                calls += 1;
                Err(PieceError::Piece("bad key".to_owned()))
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(calls, MAX_FAILURES_IN_A_ROW);
        assert!(transcript.stopped_early);
    }

    #[test]
    fn saved_pieces_are_private_and_expire() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let saved = SavedPieces {
            dir: dir.path().to_owned(),
            key: Sha256::new(),
            used: Default::default(),
        };
        let outcome = FilePieceOutcome::Text("words".to_owned());
        saved.store(b"audio", &outcome);
        assert_eq!(saved.load(b"audio"), Some(outcome));
        assert_eq!(saved.load(b"other"), None);
        let mode = fs::metadata(saved.path(b"audio"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);

        saved.remove_old(SystemTime::now());
        assert!(saved.load(b"audio").is_some());
        saved.remove_old(SystemTime::now() + SAVED_PIECES_KEPT + Duration::from_secs(60));
        assert_eq!(saved.load(b"audio"), None);
    }

    #[test]
    fn clock_shows_hours_only_when_needed() {
        assert_eq!(clock(74), "1:14");
        assert_eq!(clock(4923), "1:22:03");
    }
}
