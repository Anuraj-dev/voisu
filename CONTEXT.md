# Voisu Dictation

Voisu turns a bounded period of speech into validated text delivered to the
application the user is currently working in.

## Language

**Recording**:
The bounded audio capture that a Trigger Key gesture starts and ends, or that a
safety limit ends.
_Avoid_: Session, clip, voice packet

**Transcript**:
The final validated text produced from a Recording.
_Avoid_: Output, message, transcription result

**Transcript Fidelity**:
The degree to which a Transcript preserves the meaning and complete content of the Recording. It outranks presentation polish and latency; uncertain text may remain unformatted but must not be silently deleted, invented, or reinterpreted.
_Avoid_: Output quality, prettiness, model quality

**Pilot Candidate**:
A runtime and model pair exercised on a limited host to learn whether a broader
evaluation is worthwhile. Pilot success is evidence, but does not authorize
product selection or a supported-platform claim.
_Avoid_: Winner, selected model, supported runtime

**Hinglish Transcript**:
A Transcript of Hindi and English speech that writes Hindi words in Latin letters while preserving the spoken language and meaning. It is not an English translation of Hindi speech.
_Avoid_: Hindi translation, English translation

**Model Recommendation**:
A measured suggestion for a user's speech requirements and computer, based on Transcript Fidelity, latency, and resource use. Availability for development testing alone does not establish a recommendation.
_Avoid_: Universal best model, benchmark winner

**Bakeoff Winner**:
A Pilot Candidate that passes the frozen quality, privacy, performance,
reliability, packaging, and host acceptance gates. If no candidate passes every
required gate, there is no Bakeoff Winner.
_Avoid_: Pilot winner, provisional winner, hardcoded winner

**Consented Install**:
A Local model the user chose to install after setup suggested it for their
hardware and showed its download size and limits. Setup may display it as
"Recommended for this computer"; that display text does not make it a Bakeoff
Winner or a Model Recommendation. It may run without a Bakeoff Winner, but it
is never selected by default.
_Avoid_: default model, winner

**Source Transcript**:
Text returned independently by Nari Labs, Groq or Deepgram before reconciliation and
quality validation.
_Avoid_: Raw transcript, provider output

**Merge Result**:
The candidate text produced by reconciling two Source Transcripts.
_Avoid_: Blend, fusion

**Intent Reconstruction**:
An experimental candidate that resolves conflicting Source Transcripts by inferring the wording and meaning the user most likely intended, including wording not present in either source, but never a name neither source resembles.
_Avoid_: Unrestricted merge, smart correction, AI cleanup

**Structure Cue**:
An explicit spoken marker that authorizes Voisu to organize following words as a named section. Section organization applies only when a Recording begins with one, and later cues must occur at clear speech boundaries; ordinary cue words inside prose are not Structure Cues.
_Avoid_: Heading keyword, magic word, section-like word

**Trigger Key**:
The user-approved global shortcut that starts and stops a Recording: press, then
press again on Linux; hold, or double-tap for hands-free, on Windows and macOS.
_Avoid_: Hold key, push-to-talk key

**Dictionary**:
The user's own list of words, names and terms that Voisu should spell the user's way. Every Transcript gets exact-match correction: a heard span with the entry's words in order, ignoring case, joined by whitespace or the entry's own separators ("claude code" for "claude-code"), takes the entry's spelling while keeping the heard casing shape; Cloud skips spans Deepgram heard with high confidence. Local Transcripts also get correction by sound: a word or short run of words that sounds like an entry of two or more syllables ("voice you" for "Voisu") is replaced by the entry as written. A run may cross same-line spaces or a bare hyphen, never other punctuation, a spaced dash or a line break. A single ordinary English word, a run of everyday words ("way land", "will end"), an acronym, a function word and a capitalized word after the first ("new Vim") are never swapped. A run of ordinary English words, or a single word heard for a short entry ("sofa" for "Sofia") and not capitalized mid-sentence, must sound exactly like the entry, not just close to it. Accepted trade-off: a compound entry spoken as its own two words ("tail wind" for "Tailwind", "jack son" for "Jackson") is swapped, as "deep gram" is for "Deepgram". Cloud Transcripts get exact-match correction only.
_Avoid_: Vocabulary list, glossary, custom words

**Delivery**:
Placing the final Transcript into the focused application, with clipboard
preservation as the fallback.
_Avoid_: Paste, output

**Overlay**:
The on-screen status surface that reflects Recording state: a separate process
following the daemon on Linux, a window of the app on Windows and macOS. A Setup
Profile may require an Overlay when visible Recording feedback is part of that
desktop's supported experience.
_Avoid_: Popup, HUD

**Recording Deadline**:
The safety limit that automatically stops a forgotten Recording.
_Avoid_: Timeout

**Quality Failure**:
A candidate Transcript that violates a content or consistency guardrail.
_Avoid_: Provider error, bad transcription

**Provider Deadline**:
The bounded post-Recording wait during which Voisu accepts Source Transcripts
from both cloud providers before using the valid result already available.
_Avoid_: API timeout, race timeout
