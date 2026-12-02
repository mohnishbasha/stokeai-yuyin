//! Listening sheet generator (S3-T15, `docs/TEST_PLAN.md` section 11). Run it through
//! `scripts/listening-sheet.sh`.
//!
//! Renders the 40 utterances of `scripts/listening/utterances.tsv` (10 each for hi, hinglish,
//! en-IN, en-US) for every public voice of the registry to `{out}/{voice}/{utterance}.wav` and
//! writes `{out}/{voice}/score-sheet.csv`, one row per utterance, score columns empty.
//!
//! Text goes through the normal front end and the worker pool, exactly as a request does.
//!
//! There is no real engine yet (owner decision #184, ADR-015). So:
//! - without `--dev`, no public voice is an error, and a public voice is an error too, because
//!   nothing can speak it. Nothing is written in either case.
//! - `--dev` renders the `fake-` dev voices on `FakeEngine` (sine sweeps) so the generator and
//!   its tests can run. The sheet's `engine` column says `fake-dev`; such a sheet is never a
//!   listening result.
//!
//! Audio and sheets go under `out/`, which is gitignored. Never commit them.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context};
use clap::Parser;
use yuyin_audio::wav::{WavEncoder, HEADER_LEN};
use yuyin_engine::fake::FakeEngine;
use yuyin_engine::pool::{PoolConfig, WorkerPool};
use yuyin_engine::registry::{Voice, VoiceRegistry, FAKE_VOICE_PREFIX, VOICE_LANGUAGES};
use yuyin_engine::traits::VoiceId;
use yuyin_gateway::pipeline::{EncodedEvent, Pipeline, PipelineConfig};
use yuyin_text::{LanguageHint, NormaliseOptions};

/// Utterances per language group (`TEST_PLAN` section 11).
const PER_LANGUAGE: usize = 10;
/// Neutral pace for every utterance.
const PACE: f32 = 1.0;
/// Value of the `engine` column for sheets rendered on `FakeEngine`.
const DEV_ENGINE: &str = "fake-dev";
/// Score sheet file name inside each voice directory.
const SHEET_NAME: &str = "score-sheet.csv";
/// CSV header. The last five columns are filled in by the human listener (1 to 5 scores,
/// defect free text, listener name, notes).
const CSV_HEADER: &str = "voice,engine,utterance_id,language,category,text,audio_file,intelligibility,naturalness,defect,listener,notes";
/// Tracking issue of the owner decision that blocks real voices.
const OWNER_ISSUE: &str = "#184";
/// Offsets of the two size fields of a 44-byte WAV header.
const RIFF_SIZE_AT: usize = 4;
const DATA_SIZE_AT: usize = 40;

#[derive(Debug, Parser)]
#[command(about = "Render the listening-evaluation utterances and write the score sheet")]
struct Args {
    /// Voice catalogue.
    #[arg(long, default_value = "config/voices.toml")]
    voices_file: PathBuf,
    /// Directory holding the licence evidence files of the catalogue.
    #[arg(long, default_value = "docs/licences")]
    licences_dir: PathBuf,
    /// The utterance set (tab separated: id, language, category, text).
    #[arg(long, default_value = "scripts/listening/utterances.tsv")]
    utterances: PathBuf,
    /// Output directory; one subdirectory per voice.
    #[arg(long, default_value = "out/listening")]
    out: PathBuf,
    /// Dev mode: render the `fake-` dev voices on `FakeEngine` instead of public voices.
    #[arg(long)]
    dev: bool,
}

/// One utterance of the evaluation set.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Utterance {
    id: String,
    language: String,
    category: String,
    text: String,
}

/// Parses the utterance set and checks its shape: ten per language, unique ids, no empty field.
fn parse_utterances(text: &str) -> anyhow::Result<Vec<Utterance>> {
    let mut lines = text.lines();
    anyhow::ensure!(
        lines.next() == Some("id\tlanguage\tcategory\ttext"),
        "utterance set: unexpected header"
    );
    let mut out: Vec<Utterance> = Vec::new();
    for (n, line) in lines.enumerate() {
        let f: Vec<&str> = line.split('\t').collect();
        let [id, language, category, body] = f[..] else {
            bail!("utterance set: row {} does not have four fields", n + 1);
        };
        anyhow::ensure!(
            [id, language, category, body]
                .iter()
                .all(|s| !s.trim().is_empty()),
            "utterance set: row {} has an empty field",
            n + 1
        );
        anyhow::ensure!(
            VOICE_LANGUAGES.contains(&language),
            "utterance set: row {} has unknown language {language}",
            n + 1
        );
        anyhow::ensure!(
            !out.iter().any(|u| u.id == id),
            "utterance set: duplicate id {id}"
        );
        out.push(Utterance {
            id: id.to_owned(),
            language: language.to_owned(),
            category: category.to_owned(),
            text: body.to_owned(),
        });
    }
    for lang in VOICE_LANGUAGES {
        let n = out.iter().filter(|u| u.language == lang).count();
        anyhow::ensure!(
            n == PER_LANGUAGE,
            "utterance set: {n} utterances for {lang}, want {PER_LANGUAGE}"
        );
    }
    Ok(out)
}

/// The voices to render: every public voice, or with `dev` every `fake-` dev voice.
fn select_voices(registry: &VoiceRegistry, dev: bool) -> anyhow::Result<Vec<&Voice>> {
    let picked: Vec<&Voice> = if dev {
        registry
            .voices()
            .iter()
            .filter(|v| v.id.starts_with(FAKE_VOICE_PREFIX))
            .collect()
    } else {
        registry.public_voices()
    };
    if picked.is_empty() {
        if dev {
            bail!("no dev voice (id prefix `{FAKE_VOICE_PREFIX}`) in the catalogue");
        }
        bail!(
            "no public voice in the catalogue: nothing to render. Real voices wait for owner \
             decision {OWNER_ISSUE} (no engine chosen, ADR-015). `--dev` renders the FakeEngine \
             dev voices for testing the generator only"
        );
    }
    Ok(picked)
}

/// Quotes a CSV field when it holds a comma, quote or line break.
fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_owned()
    }
}

/// The score sheet of one voice: header plus one row per utterance, score columns empty.
fn sheet_csv(voice: &str, engine: &str, utterances: &[Utterance]) -> String {
    let mut csv = String::from(CSV_HEADER);
    csv.push('\n');
    for u in utterances {
        let _ = writeln!(
            csv,
            "{},{},{},{},{},{},{}.wav,,,,,",
            csv_field(voice),
            csv_field(engine),
            csv_field(&u.id),
            csv_field(&u.language),
            csv_field(&u.category),
            csv_field(&u.text),
            csv_field(&u.id),
        );
    }
    csv
}

fn hint_for(language: &str) -> anyhow::Result<LanguageHint> {
    LanguageHint::parse(language).with_context(|| format!("language {language}"))
}

/// Rewrites the two size fields of a streamed WAV so the file is a complete, valid WAV.
fn finalise_wav(bytes: &mut [u8]) -> anyhow::Result<()> {
    anyhow::ensure!(bytes.len() > HEADER_LEN, "no audio was produced");
    let riff = u32::try_from(bytes.len() - 8).context("audio too long for WAV")?;
    let data = u32::try_from(bytes.len() - HEADER_LEN).context("audio too long for WAV")?;
    bytes[RIFF_SIZE_AT..RIFF_SIZE_AT + 4].copy_from_slice(&riff.to_le_bytes());
    bytes[DATA_SIZE_AT..DATA_SIZE_AT + 4].copy_from_slice(&data.to_le_bytes());
    Ok(())
}

/// Speaks one utterance through the front end and worker pool; returns a complete WAV.
async fn render(pipeline: &Pipeline, engine_voice: &str, u: &Utterance) -> anyhow::Result<Vec<u8>> {
    let opts = NormaliseOptions::new(hint_for(&u.language)?);
    let stream = pipeline
        .speak(&u.text, &opts, VoiceId::new(engine_voice), PACE)
        .map_err(|e| anyhow::anyhow!("utterance {}: {e}", u.id))?;
    let mut stream = stream.encoded(Box::new(WavEncoder::new()));
    let mut wav = Vec::new();
    while let Some(event) = stream.next().await {
        match event {
            EncodedEvent::Bytes(b) | EncodedEvent::End(b) => wav.extend_from_slice(&b),
            EncodedEvent::SegmentDone { .. } => {}
            EncodedEvent::Error(e) => bail!("utterance {}: {e}", u.id),
        }
    }
    finalise_wav(&mut wav).with_context(|| format!("utterance {}", u.id))?;
    Ok(wav)
}

/// Renders every utterance for one voice and writes the sheet. Replaces the voice directory.
async fn write_voice(
    pipeline: &Pipeline,
    out: &Path,
    voice: &Voice,
    utterances: &[Utterance],
) -> anyhow::Result<()> {
    let dir = out.join(&voice.id);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).with_context(|| format!("clearing {}", dir.display()))?;
    }
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    for u in utterances {
        let wav = render(pipeline, &voice.engine_voice, u).await?;
        std::fs::write(dir.join(format!("{}.wav", u.id)), wav)?;
    }
    std::fs::write(
        dir.join(SHEET_NAME),
        sheet_csv(&voice.id, DEV_ENGINE, utterances),
    )?;
    Ok(())
}

fn note(msg: &str) {
    let _ = writeln!(std::io::stderr(), "listening-sheet: {msg}");
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let utterances = parse_utterances(
        &std::fs::read_to_string(&args.utterances)
            .with_context(|| format!("reading {}", args.utterances.display()))?,
    )?;
    let registry = VoiceRegistry::load(&args.voices_file, &args.licences_dir)?;
    let voices = select_voices(&registry, args.dev)?;
    if !args.dev {
        // The ONNX engine does not exist yet (S3-T01, ADR-015). Rendering a public voice with
        // anything else would be a pretence, so stop before writing anything.
        let ids: Vec<&str> = voices.iter().map(|v| v.id.as_str()).collect();
        bail!(
            "no real engine available to render public voice(s) {}: the ONNX engine is not \
             built (owner decision {OWNER_ISSUE})",
            ids.join(", ")
        );
    }
    note("DEV MODE: FakeEngine sine sweeps, not speech. These sheets are not listening results.");
    let pool = WorkerPool::start(Arc::new(FakeEngine::default()), PoolConfig::new(1))?;
    let pipeline = Pipeline::new(pool.handle().clone(), PipelineConfig::default());
    let mut result = Ok(());
    for voice in &voices {
        result = write_voice(&pipeline, &args.out, voice, &utterances).await;
        if result.is_err() {
            break;
        }
        note(&format!("{}: {} utterances", voice.id, utterances.len()));
    }
    // Joins the worker threads, so it must not run on the async runtime.
    tokio::task::spawn_blocking(move || pool.shutdown()).await?;
    result
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const SET: &str = include_str!("../../../scripts/listening/utterances.tsv");

    fn registry(public: bool, id: &str) -> VoiceRegistry {
        let mut toml = String::from("schema_version = 1\n");
        let _ = write!(
            toml,
            "[[voice]]\nid = \"{id}\"\ndisplay_name = \"X\"\nname_status = \"{}\"\npublic = {public}\n\
             engine_voice = \"x\"\nlanguages = [\"hi\"]\ngender = \"neutral\"\nstyle = \"s\"\n\
             licence_ref = \"x.md\"\nsample_text = \"s\"\n",
            if public { "pending-owner-approval" } else { "not-applicable" },
        );
        VoiceRegistry::parse(&toml).unwrap()
    }

    #[test]
    fn unit_listeningsheet_set_shipped_set_is_complete() {
        let set = parse_utterances(SET).unwrap();
        assert_eq!(set.len(), 40);
        let mut per: BTreeMap<(&str, &str), usize> = BTreeMap::new();
        for u in &set {
            *per.entry((&u.language, &u.category)).or_default() += 1;
        }
        for lang in VOICE_LANGUAGES {
            for cat in ["money", "datetime", "otp", "name"] {
                assert_eq!(per.get(&(lang, cat)), Some(&2), "{lang} {cat}");
            }
        }
    }

    #[test]
    fn unit_listeningsheet_set_bad_shapes_rejected() {
        assert!(parse_utterances("id\tlanguage\tcategory\ttext\nhi-01\thi\tmoney\n").is_err());
        assert!(parse_utterances("wrong\n").is_err());
        let short = SET.lines().take(30).collect::<Vec<_>>().join("\n");
        assert!(parse_utterances(&short).is_err());
        let dup = SET.replacen("hi-02\t", "hi-01\t", 1);
        assert!(parse_utterances(&dup).is_err());
    }

    #[test]
    fn unit_listeningsheet_select_every_public_voice_chosen() {
        let r = registry(true, "hi-f-test");
        let picked = select_voices(&r, false).unwrap();
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].id, "hi-f-test");
        // Dev mode never picks a public voice.
        assert!(select_voices(&r, true).is_err());
    }

    #[test]
    fn unit_listeningsheet_select_no_public_voice_names_owner_decision() {
        let r = registry(false, "fake-x");
        let err = select_voices(&r, false).unwrap_err().to_string();
        assert!(err.contains("no public voice"), "{err}");
        assert!(err.contains(OWNER_ISSUE), "{err}");
        assert_eq!(select_voices(&r, true).unwrap().len(), 1);
    }

    #[test]
    fn unit_listeningsheet_csv_one_row_per_utterance_quoted() {
        let set = parse_utterances(SET).unwrap();
        let csv = sheet_csv("v", DEV_ENGINE, &set);
        assert_eq!(csv.lines().count(), 41);
        assert_eq!(csv_field("a,b"), "\"a,b\"");
        assert_eq!(csv_field("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_field("plain"), "plain");
        assert!(csv.lines().skip(1).all(|l| l.ends_with(",,,,,")));
    }

    #[test]
    fn unit_listeningsheet_wav_sizes_patched() {
        let mut wav = yuyin_audio::wav::streaming_header().to_vec();
        wav.extend_from_slice(&[1, 0, 2, 0]);
        finalise_wav(&mut wav).unwrap();
        assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()), 40);
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 4);
        assert!(finalise_wav(&mut yuyin_audio::wav::streaming_header().to_vec()).is_err());
    }
}
