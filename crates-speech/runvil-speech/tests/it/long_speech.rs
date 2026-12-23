//! Native long-speech regression: streams long read-speech clips through a
//! production Realtime session at the pace of a live client and fails when
//! the completed transcript drops a run of five or more consecutive words.
//!
//! `RUNVIL_LONG_SPEECH_CLIPS` names a directory holding `clips.json`,
//! an array of `{ "id", "file", "text" }` entries, and the 16 kHz mono 16-bit
//! WAV files it lists. All six references and recordings are required.
//! The local service loads the real detector from `RUNVIL_SILERO_MODEL`,
//! `RUNVIL_WHISPER_LIBRARY`, `RUNVIL_WHISPER_MODEL` for captions,
//! and `RUNVIL_WHISPER_FINAL_MODEL` for finals. The test needs the
//! recommended pair, `base.en` for captions and `small.en` for finals.
//!
//! Each clip streams as 100 ms appends, each followed by a 100 ms sleep on
//! the wall clock, so the final decodes of forced windows overlap the stream
//! as they do for a live client. Reference and transcript are lowercased,
//! stripped of punctuation and split into words, then aligned by word edit
//! distance. A reference word that the alignment leaves without a counterpart
//! is missing; a word the transcriber heard differently is not. The test
//! gates on the yes/no property that no five consecutive reference words are
//! missing, and never on an error rate.

#![expect(
    clippy::expect_used,
    reason = "a native fixture that fails to stream fails the test with the clip named"
)]

mod controlled;

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::Duration;

use runvil_speech::{Ready, SpeechService};
use serde::Deserialize;

use crate::common;
use crate::local_session::{commit, native_service, next_event, wire_samples};

const CLIPS_VARIABLE: &str = "RUNVIL_LONG_SPEECH_CLIPS";
/// The wall-clock gap after each 100 ms append.
const PACE: Duration = Duration::from_millis(100);
/// A run of this many consecutive missing reference words fails a clip.
const MISSING_RUN: usize = 5;

#[derive(Deserialize)]
struct Clip {
    id: String,
    file: String,
    text: String,
}

fn clips_directory(value: Option<std::ffi::OsString>) -> PathBuf {
    let Some(dir) = value.filter(|dir| !dir.is_empty()) else {
        panic!(
            "Set {CLIPS_VARIABLE} to the extracted stt-long-speech-1 directory (see PIPELINE.md)"
        );
    };
    PathBuf::from(dir)
}

fn read_clips(dir: &Path) -> Vec<Clip> {
    const IDS: [&str; 6] = [
        "260-123288-0015",
        "8224-274381-0005",
        "4077-13751-0018",
        "5105-28233-0007",
        "2300-131720-0028",
        "3575-170457-0046",
    ];
    let path = dir.join("clips.json");
    let bytes =
        std::fs::read(&path).unwrap_or_else(|error| panic!("{} reads: {error}", path.display()));
    let clips: Vec<Clip> = serde_json::from_slice(&bytes)
        .unwrap_or_else(|error| panic!("{} parses as clip entries: {error}", path.display()));
    assert_eq!(
        clips.len(),
        IDS.len(),
        "{} must list all six clips",
        path.display()
    );
    for id in IDS {
        let clip = clips
            .iter()
            .find(|clip| clip.id == id)
            .unwrap_or_else(|| panic!("{} is missing {id}", path.display()));
        assert_eq!(clip.file, format!("{id}.wav"));
        assert!(
            dir.join(&clip.file).is_file(),
            "missing {id}.wav in {}",
            dir.display()
        );
        assert!(
            words(&clip.text).len() >= MISSING_RUN,
            "{id}: incomplete reference"
        );
    }
    clips
}

/// Exercise the public Realtime session, including Silero and both workers.
/// Drain events while pacing input so a slow decode cannot block the stream.
async fn transcribe(service: &SpeechService<Ready>, id: &str, pcm: &[i16]) -> String {
    let mut session = service.open_session().expect("open native session");
    for chunk in wire_samples(pcm).chunks(2_400) {
        session
            .append_pcm16(chunk)
            .await
            .unwrap_or_else(|error| panic!("{id}: {error}"));
        let delay = tokio::time::sleep(PACE);
        tokio::pin!(delay);
        loop {
            tokio::select! {
                () = &mut delay => break,
                _ = next_event(&mut session) => {}
            }
        }
    }
    commit(&mut session, Duration::from_secs(120)).await
}

#[test]
#[should_panic(expected = "Set RUNVIL_LONG_SPEECH_CLIPS")]
fn missing_accuracy_fixtures_fail_the_run() {
    clips_directory(None);
}

#[test]
#[should_panic(expected = "must list all six clips")]
fn an_empty_accuracy_manifest_fails_the_run() {
    let dir = tempfile::tempdir().expect("scratch directory");
    std::fs::write(dir.path().join("clips.json"), "[]").expect("write empty manifest");
    read_clips(dir.path());
}

/// Lowercases `text`, drops apostrophes so contractions stay one word, turns
/// every other punctuation mark into a space and splits on whitespace.
fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .chars()
        .filter(|character| !matches!(character, '\'' | '\u{2019}'))
        .map(|character| {
            if character.is_alphanumeric() {
                character
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

/// Returns each run of at least `min_run` consecutive `reference` words that
/// the word edit distance alignment against `transcript` deletes.
fn missing_runs(reference: &[String], transcript: &[String], min_run: usize) -> Vec<Range<usize>> {
    let mut distance = vec![vec![0_usize; transcript.len() + 1]; reference.len() + 1];
    for (row, costs) in distance.iter_mut().enumerate() {
        costs[0] = row;
    }
    for (column, cost) in distance[0].iter_mut().enumerate() {
        *cost = column;
    }
    for row in 1..=reference.len() {
        for column in 1..=transcript.len() {
            let substitution = usize::from(reference[row - 1] != transcript[column - 1]);
            distance[row][column] = (distance[row - 1][column - 1] + substitution)
                .min(distance[row - 1][column] + 1)
                .min(distance[row][column - 1] + 1);
        }
    }

    let mut deleted = vec![false; reference.len()];
    let (mut row, mut column) = (reference.len(), transcript.len());
    while row > 0 || column > 0 {
        if row > 0 && column > 0 {
            let substitution = usize::from(reference[row - 1] != transcript[column - 1]);
            if distance[row][column] == distance[row - 1][column - 1] + substitution {
                row -= 1;
                column -= 1;
                continue;
            }
        }
        if row > 0 && distance[row][column] == distance[row - 1][column] + 1 {
            deleted[row - 1] = true;
            row -= 1;
        } else {
            column -= 1;
        }
    }

    let mut runs = Vec::new();
    let mut start = None;
    for (index, &missing) in deleted.iter().chain(&[false]).enumerate() {
        match (missing, start) {
            (true, None) => start = Some(index),
            (false, Some(first)) => {
                if index - first >= min_run {
                    runs.push(first..index);
                }
                start = None;
            }
            _ => {}
        }
    }
    runs
}

fn model(name: &str) -> PathBuf {
    let path = PathBuf::from(
        std::env::var_os(name)
            .unwrap_or_else(|| panic!("Set {name} for the long-speech model pair")),
    );
    assert!(
        path.is_file(),
        "{name} must name a model file: {}",
        path.display()
    );
    path
}

#[tokio::test]
#[ignore = "requires packaged whisper, base.en and small.en models, and the long-speech clips"]
async fn realtime_long_speech() {
    let dir = clips_directory(std::env::var_os(CLIPS_VARIABLE));
    let clips = read_clips(&dir);
    let interim = model("RUNVIL_WHISPER_MODEL");
    let final_model = model("RUNVIL_WHISPER_FINAL_MODEL");
    assert_ne!(
        interim, final_model,
        "use base.en and small.en for accuracy"
    );
    let service = native_service(interim, final_model).await;

    let mut failures = Vec::new();
    for clip in &clips {
        eprintln!("Streaming {}", clip.id);
        let pcm = common::wav_pcm16(&dir.join(&clip.file));
        let transcript = transcribe(&service, &clip.id, &pcm).await;
        let reference = words(&clip.text);
        let runs = missing_runs(&reference, &words(&transcript), MISSING_RUN);
        eprintln!(
            "{}: {} reference words, {} runs of {MISSING_RUN} or more missing",
            clip.id,
            reference.len(),
            runs.len()
        );
        failures.extend(runs.into_iter().map(|run| {
            let lost = reference[run.clone()].join(" ");
            format!(
                "{} lost reference words {}..{}: \"{lost}\" (transcript: {transcript:?})",
                clip.id, run.start, run.end
            )
        }));
    }
    tokio::task::spawn_blocking(move || service.shutdown())
        .await
        .expect("shutdown completes");
    assert!(
        failures.is_empty(),
        "the transcript dropped {MISSING_RUN} or more consecutive words:\n{}",
        failures.join("\n")
    );
}

#[test]
fn words_lowercase_drop_apostrophes_and_split_on_other_punctuation() {
    assert_eq!(
        words("Don't STOP - it\u{2019}s well-known, isn't it?"),
        ["dont", "stop", "its", "well", "known", "isnt", "it"]
    );
}

fn bounds(runs: &[Range<usize>]) -> Vec<(usize, usize)> {
    runs.iter().map(|run| (run.start, run.end)).collect()
}

#[test]
fn a_dropped_span_of_five_words_is_reported_with_its_position() {
    let reference = words("we hold these truths to be self evident that all men are created equal");
    let transcript = words("we hold these truths all men are created equal");

    assert_eq!(
        bounds(&missing_runs(&reference, &transcript, 5)),
        [(4, 9)],
        "the five words from `to` through `that` are missing"
    );
}

#[test]
fn a_dropped_span_of_four_words_is_not_reported() {
    let reference = words("we hold these truths to be self evident that all men");
    let transcript = words("we hold these truths that all men");

    assert!(missing_runs(&reference, &transcript, 5).is_empty());
}

#[test]
fn words_the_transcriber_heard_differently_are_not_missing() {
    let reference = words("she sells sea shells by the sea shore every single day");
    let transcript = words("she cells see shales buy the see shore every single day");

    assert!(missing_runs(&reference, &transcript, 5).is_empty());
}

#[test]
fn a_dropped_span_at_either_end_is_reported() {
    let reference = words("one two three four five six seven eight nine ten");

    let missing = |transcript: &str| bounds(&missing_runs(&reference, &words(transcript), 5));

    assert_eq!(missing("six seven eight nine ten"), [(0, 5)]);
    assert_eq!(missing("one two three four five"), [(5, 10)]);
    assert_eq!(missing(""), [(0, 10)]);
}
