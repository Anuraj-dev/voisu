//! `voisu file` against a real daemon with controlled Providers. A stand-in
//! ffmpeg writes the PCM, so the suite does not need ffmpeg installed.
#![allow(clippy::zombie_processes)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use voisu_core::PROTOCOL_VERSION;

const BYTES_PER_SECOND: usize = 32_000;
const DEEPGRAM_HEARD: &str = "Book the room Tuesday afternoon.";
const GROQ_HEARD: &str = "Schedule the review Wednesday morning.";
/// "meeting" is a word neither provider heard.
const REWORDED: &str = "Book the meeting Wednesday morning.";

struct Harness {
    root: TempDir,
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .args(["-TERM", &self.0.id().to_string()])
            .status();
        let _ = self.0.wait();
    }
}

impl Harness {
    /// The "media file" is already PCM: the stand-in ffmpeg prints its input.
    fn new(seconds: usize) -> Self {
        let root = TempDir::new().unwrap();
        for dir in ["run", "config", "state", "bin"] {
            fs::create_dir(root.path().join(dir)).unwrap();
        }
        fs::set_permissions(root.path().join("run"), fs::Permissions::from_mode(0o700)).unwrap();
        let harness = Self { root };
        harness
            .write_ffmpeg("while [ \"$1\" != -i ]; do shift; done\nexec /bin/cat \"${2#file:}\"\n");
        // Equally loud throughout, so cuts land on the target length, but never
        // repeating, so no two pieces are the same audio.
        let mut noise = 1_u32;
        let pcm: Vec<u8> = (0..seconds * BYTES_PER_SECOND / 2)
            .flat_map(|_| {
                noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let sample: i16 = if noise >> 31 == 0 { 8_192 } else { -8_192 };
                sample.to_le_bytes()
            })
            .collect();
        fs::write(harness.path("meeting.mp4"), pcm).unwrap();
        harness
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn write_ffmpeg(&self, script: &str) {
        let path = self.path("bin/ffmpeg");
        fs::write(&path, format!("#!/bin/sh\n{script}")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn command(&self, bin: &str) -> Command {
        let mut command = Command::new(bin);
        command
            .env("XDG_RUNTIME_DIR", self.path("run"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_STATE_HOME", self.path("state"))
            .env("HOME", self.path("config"))
            .env("VOISU_DISABLE_SHORTCUTS", "1")
            .env("VOISU_DISABLE_DIRECT_DELIVERY", "1")
            .env("VOISU_ENABLE_INTENT_RECONSTRUCTION", "0")
            .env_remove("VOISU_DISABLE_DEEPGRAM")
            .current_dir(self.root.path());
        command
    }

    fn cli(&self, args: &[&str]) -> Command {
        let mut command = self.command(env!("CARGO_BIN_EXE_voisu"));
        command.args(args).env("PATH", self.path("bin"));
        command
    }

    fn voisu(&self, args: &[&str]) -> Output {
        self.cli(args).output().expect("voisu should run")
    }

    fn socket(&self) -> PathBuf {
        self.path(&format!("run/voisu/v{PROTOCOL_VERSION}/daemon.sock"))
    }

    fn start_daemon(&self, environment: &[(&str, &str)]) -> Daemon {
        let daemon = Daemon(
            self.command(env!("CARGO_BIN_EXE_voisu-daemon"))
                .env("VOISU_TEST_MODE", "controlled")
                .env("VOISU_TEST_PW_RECORD_RAW", "1")
                .env("VOISU_TEST_DEEPGRAM_TRANSCRIPT", "Hello from the file.")
                .env("VOISU_TEST_GROQ_TRANSCRIPT", "Hello from the file.")
                .envs(environment.iter().copied())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("daemon should start"),
        );
        wait_until("the daemon to answer", || {
            self.socket().exists() && self.voisu(&["status"]).status.success()
        });
        daemon
    }

    fn saved_pieces(&self) -> usize {
        fs::read_dir(self.path("state/voisu/file-pieces")).map_or(0, Iterator::count)
    }
}

fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

#[test]
fn a_file_becomes_a_markdown_transcript_with_time_ranges() {
    let harness = Harness::new(150);
    let _daemon = harness.start_daemon(&[]);
    let output = harness.voisu(&["file", "meeting.mp4", "-o", "meeting.md"]);
    let progress = stderr(&output);
    assert!(output.status.success(), "{progress}");
    assert_eq!(
        read(&harness.path("meeting.md")),
        "# meeting.mp4\n\n## 0:00–1:15\n\nHello from the file.\n\n## 1:15–2:30\n\nHello from the file.\n"
    );
    assert!(
        progress.starts_with("Cloud: sending this file's audio to Groq and Deepgram"),
        "{progress}"
    );
    assert!(progress.contains("1:15–2:30: done"), "{progress}");
    assert_eq!(harness.saved_pieces(), 0, "a finished file leaves no text");

    // It is not a Recording: nothing is delivered or kept in history.
    let history = harness.voisu(&["history", "--json"]);
    assert_eq!(String::from_utf8_lossy(&history.stdout).trim(), "[]");

    let again = harness.voisu(&["file", "meeting.mp4", "-o", "meeting.md"]);
    assert_eq!(again.status.code(), Some(4));
    assert!(stderr(&again).contains("already exists"), "{again:?}");

    let to_stdout = harness.voisu(&["file", "meeting.mp4"]);
    assert!(to_stdout.status.success());
    assert_eq!(
        String::from_utf8_lossy(&to_stdout.stdout),
        read(&harness.path("meeting.md"))
    );
}

#[test]
fn dictation_works_while_a_file_is_transcribed() {
    // Four pieces, so some are left to wait even if Start is slow to land.
    let harness = Harness::new(300);
    let _daemon = harness.start_daemon(&[("VOISU_TEST_PROVIDER_DELAY_MS", "1500")]);
    let mut file = harness
        .cli(&["file", "meeting.mp4"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut progress = BufReader::new(file.stderr.take().unwrap());
    let mut line = String::new();
    progress.read_line(&mut line).unwrap();
    assert!(line.starts_with("Cloud:"), "{line}");
    // Busy only while a piece is being transcribed. Naming the other
    // Engine means this probe itself is never transcribed.
    wait_until("a piece to run", || {
        send_piece(&harness.socket(), "local")["file_piece"] == "busy"
    });

    // Not the CLI: its 2 s limit would test how busy this machine is.
    let started = request(&harness.socket(), r#"{"version":1,"command":"start"}"#, &[]);
    assert_eq!(started["ok"], true, "{started}");
    assert_eq!(started["state"], "recording", "{started}");
    // The next piece waits for the Recording instead of competing with it.
    let mut lines = progress.lines().map(Result::unwrap);
    assert!(lines.any(|line| line.starts_with("Waiting for dictation")));
    let stopped = harness.voisu(&["stop"]);
    assert!(stopped.status.success(), "{}", stderr(&stopped));

    let rest: Vec<_> = lines.collect();
    let mut transcript = String::new();
    file.stdout
        .take()
        .unwrap()
        .read_to_string(&mut transcript)
        .unwrap();
    assert!(file.wait().unwrap().success(), "{rest:?}");
    assert_eq!(transcript.matches("Hello from the file.").count(), 4);
}

#[test]
fn a_rerun_sends_only_what_is_missing() {
    let harness = Harness::new(150);
    {
        let _daemon = harness.start_daemon(&[]);
        // The file ends early, as a damaged one does.
        harness.write_ffmpeg(&format!(
            "while [ \"$1\" != -i ]; do shift; done\n\
             /usr/bin/head -c {} \"${{2#file:}}\"\necho 'moov atom not found' >&2\nexit 1\n",
            75 * BYTES_PER_SECOND
        ));
        let damaged = harness.voisu(&["file", "meeting.mp4", "-o", "part.md"]);
        assert_eq!(damaged.status.code(), Some(4));
        let message = stderr(&damaged);
        assert!(message.contains("moov atom not found"), "{message}");
        let part = read(&harness.path("part.md"));
        assert!(part.contains("0:00–1:15"), "{part}");
        assert!(part.contains("could not be read past this point"), "{part}");
        assert_eq!(harness.saved_pieces(), 1);
    }
    // Every Provider call now fails, so the first part can only be a saved one.
    let _daemon = harness.start_daemon(&[("VOISU_TEST_PROVIDER_COMPLETE_FAILURE", "both")]);
    harness.write_ffmpeg("while [ \"$1\" != -i ]; do shift; done\nexec /bin/cat \"${2#file:}\"\n");
    let rerun = harness.voisu(&["file", "meeting.mp4"]);
    assert_eq!(rerun.status.code(), Some(4));
    let message = stderr(&rerun);
    assert!(message.contains("0:00–1:15: done"), "{message}");
    assert!(message.contains("1:15–2:30: failed"), "{message}");
    assert_eq!(
        String::from_utf8_lossy(&rerun.stdout),
        "# meeting.mp4\n\n## 0:00–1:15\n\nHello from the file.\n\n## 1:15–2:30\n\n*This part could not be transcribed.*\n"
    );
}

#[test]
fn skipped_audio_is_reported() {
    let harness = Harness::new(5);
    let _daemon = harness.start_daemon(&[]);
    // What ffmpeg does with damage in the middle: log it, go on, exit 0.
    harness.write_ffmpeg(
        "while [ \"$1\" != -i ]; do shift; done\necho 'Error decoding packet' >&2\n\
         exec /bin/cat \"${2#file:}\"\n",
    );
    let output = harness.voisu(&["file", "meeting.mp4"]);
    assert!(output.status.success(), "{output:?}");
    let message = stderr(&output);
    assert!(message.contains("Some audio may be missing"), "{message}");
    assert!(message.contains("Error decoding packet"), "{message}");
}

/// The daemon reads `voisu deepgram` at start, but the announcement is made
/// from the setting as it is now.
#[test]
fn deepgram_turned_off_without_a_restart_gets_no_audio() {
    let harness = Harness::new(5);
    // Only Deepgram can answer, so any text would have come from it.
    let _daemon = harness.start_daemon(&[("VOISU_TEST_PROVIDER_COMPLETE_FAILURE", "groq")]);
    assert!(harness.voisu(&["file", "meeting.mp4"]).status.success());
    assert!(harness.voisu(&["deepgram", "off"]).status.success());
    let output = harness.voisu(&["file", "meeting.mp4"]);
    let message = stderr(&output);
    assert!(message.contains("audio to Groq. "), "{message}");
    assert_eq!(output.status.code(), Some(4), "{message}");
}

#[test]
fn a_file_is_never_reworded_by_intent_reconstruction() {
    let harness = Harness::new(5);
    let _daemon = harness.start_daemon(&[
        ("VOISU_ENABLE_INTENT_RECONSTRUCTION", "1"),
        ("VOISU_TEST_DEEPGRAM_TRANSCRIPT", DEEPGRAM_HEARD),
        ("VOISU_TEST_GROQ_TRANSCRIPT", GROQ_HEARD),
        ("VOISU_TEST_RECONCILIATION_RESULT", REWORDED),
    ]);
    let output = harness.voisu(&["file", "meeting.mp4"]);
    assert!(output.status.success(), "{output:?}");
    let transcript = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(!transcript.contains(REWORDED), "{transcript}");
}

#[test]
fn problems_are_reported_before_any_audio_is_sent() {
    let harness = Harness::new(1);
    let not_running = harness.voisu(&["file", "meeting.mp4"]);
    assert_eq!(not_running.status.code(), Some(3), "{not_running:?}");

    let _daemon = harness.start_daemon(&[]);
    let missing = harness.voisu(&["file", "nothing.mp4"]);
    assert_eq!(missing.status.code(), Some(4));
    assert!(stderr(&missing).contains("Can't open"), "{missing:?}");

    let usage = harness.voisu(&["file", "meeting.mp4", "-o"]);
    assert_eq!(usage.status.code(), Some(2));
    assert!(stderr(&usage).contains("usage: voisu file"), "{usage:?}");

    fs::remove_file(harness.path("bin/ffmpeg")).unwrap();
    let no_ffmpeg = harness.voisu(&["file", "meeting.mp4"]);
    assert_eq!(no_ffmpeg.status.code(), Some(4));
    let message = stderr(&no_ffmpeg);
    assert!(message.contains("needs ffmpeg"), "{message}");
    assert!(!message.contains("Cloud:"), "{message}");
}

/// Someone told "Local" must never have audio sent to Cloud because the Engine
/// changed meanwhile.
#[test]
fn a_piece_is_refused_when_the_engine_is_not_the_announced_one() {
    let harness = Harness::new(1);
    let _daemon = harness.start_daemon(&[]);
    let refused = send_piece(&harness.socket(), "local");
    assert_eq!(refused["ok"], false, "{refused}");
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .contains("engine is now Cloud"),
        "{refused}"
    );
    assert!(refused["file_piece"].is_null(), "{refused}");
}

fn send_piece(socket: &Path, engine: &str) -> serde_json::Value {
    let command = format!(
        r#"{{"version":1,"command":{{"transcribe_piece":{{"engine":"{engine}","pcm_bytes":4}}}}}}"#
    );
    request(socket, &command, &[1, 0, 2, 0])
}

fn request(socket: &Path, command: &str, payload: &[u8]) -> serde_json::Value {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    writeln!(stream, "{command}").unwrap();
    stream.write_all(payload).unwrap();
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}
