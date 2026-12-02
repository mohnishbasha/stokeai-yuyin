//! Voice registry: loads and validates `config/voices.toml` (PRD FR-003, NFR-017).
//!
//! The catalogue is data, not code. Each `[[voice]]` entry carries a stable slug id, a display
//! name with an approval status, the engine voice reference, supported languages, gender, style,
//! a `licence_ref` naming a file in `docs/licences/`, and sample text. Loading fails closed:
//! a malformed id, a duplicate id, an unknown language, or a `licence_ref` that does not resolve
//! to an existing file is an error, so CI rejects a voice without recorded licence evidence.
//!
//! Dev voices served by `FakeEngine` (`fake-` ids) are listed with `public = false`.
//! Private voices from the `voices` table (ARCHITECTURE section 6) are merged by the gateway in
//! a later sprint; this module covers the public file catalogue only.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::traits::{VoiceId, VoiceInfo};

/// Schema version this module understands (`schema_version` in the file).
pub const SUPPORTED_SCHEMA_VERSION: u32 = 1;

/// Longest allowed voice id, in bytes.
pub const MAX_VOICE_ID_LEN: usize = 64;

/// Language tags a voice may declare (PRD FR-004, minus `auto`, which is a request value).
pub const VOICE_LANGUAGES: [&str; 4] = ["hi", "hinglish", "en-IN", "en-US"];

/// Id prefix reserved for `FakeEngine` dev voices. Such voices are never public.
pub const FAKE_VOICE_PREFIX: &str = "fake-";

/// Errors from loading or validating the voice catalogue.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RegistryError {
    /// The file could not be read.
    #[error("cannot read {path}: {reason}")]
    Io {
        /// File that failed.
        path: String,
        /// Operating system reason.
        reason: String,
    },
    /// The file is not valid TOML for the schema.
    #[error("invalid voices file: {0}")]
    Parse(String),
    /// `schema_version` is missing or not supported.
    #[error("unsupported schema_version {0}, expected {SUPPORTED_SCHEMA_VERSION}")]
    SchemaVersion(u32),
    /// A voice id is not a stable slug.
    #[error("voice id {0:?} is not a stable slug (lowercase letters, digits, single hyphens)")]
    BadId(String),
    /// A public voice uses the `fake-` prefix, or a `fake-` voice is marked public.
    #[error(
        "voice id {0:?}: the {FAKE_VOICE_PREFIX:?} prefix and public = true are mutually exclusive"
    )]
    ReservedId(String),
    /// A public voice cites licence evidence that does not record a CLEAN verdict.
    #[error("public voice {id:?} licence file {licence_ref:?} has no `Verdict: CLEAN` line")]
    LicenceNotClean {
        /// Voice id.
        id: String,
        /// Licence file name.
        licence_ref: String,
    },
    /// Two voices share an id.
    #[error("duplicate voice id {0:?}")]
    DuplicateId(String),
    /// A voice declares no language or one outside [`VOICE_LANGUAGES`].
    #[error("voice {id:?} has an invalid language list ({detail})")]
    BadLanguage {
        /// Voice id.
        id: String,
        /// What is wrong.
        detail: String,
    },
    /// A required text field is empty.
    #[error("voice {id:?} has an empty {field}")]
    EmptyField {
        /// Voice id.
        id: String,
        /// Field name.
        field: &'static str,
    },
    /// `licence_ref` is not a plain `*.md` file name.
    #[error("voice {id:?} licence_ref {licence_ref:?} must be a file name ending in .md")]
    BadLicenceRef {
        /// Voice id.
        id: String,
        /// Offending value.
        licence_ref: String,
    },
    /// `licence_ref` does not resolve to a file in the licences directory.
    #[error(
        "voice {id:?} licence_ref {licence_ref:?} does not resolve to a file in docs/licences"
    )]
    MissingLicenceFile {
        /// Voice id.
        id: String,
        /// Offending value.
        licence_ref: String,
    },
}

/// Voice gender as shown in the catalogue filter (`gender=` on `GET /v1/voices`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Gender {
    /// Female voice.
    Female,
    /// Male voice.
    Male,
    /// Neutral voice.
    Neutral,
}

impl Gender {
    /// The catalogue and API spelling (`female`, `male`, `neutral`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Female => "female",
            Self::Male => "male",
            Self::Neutral => "neutral",
        }
    }
}

/// Approval status of a voice display name. Names are proposed by the agent and approved by
/// the owner; until then they are provisional.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NameStatus {
    /// Proposed, not yet approved by the owner.
    PendingOwnerApproval,
    /// Approved by the owner.
    Approved,
    /// Dev or fake voice whose name is not a product name.
    NotApplicable,
}

/// One catalogue entry, as written in `config/voices.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Voice {
    /// Stable slug id, for example `hi-f-asha`. Never reused or renamed once shipped.
    pub id: String,
    /// Human display name.
    pub display_name: String,
    /// Approval status of `display_name`.
    pub name_status: NameStatus,
    /// Whether the voice is listed on the public catalogue. Dev voices (`fake-` ids, served by
    /// `FakeEngine`) are `false`. A public voice needs licence evidence with `Verdict: CLEAN`.
    pub public: bool,
    /// Reference the engine uses to select the voice (model speaker or file stem).
    pub engine_voice: String,
    /// Supported language tags, from [`VOICE_LANGUAGES`]. The first is the primary language.
    pub languages: Vec<String>,
    /// Voice gender.
    pub gender: Gender,
    /// Style label, for example `neutral` or `conversational`.
    pub style: String,
    /// File name in `docs/licences/` holding the licence evidence for this voice.
    pub licence_ref: String,
    /// Short original sample text used for the catalogue sample clip.
    pub sample_text: String,
}

impl Voice {
    /// The engine-facing description of this voice (primary language only).
    #[must_use]
    pub fn to_info(&self) -> VoiceInfo {
        VoiceInfo {
            id: VoiceId::new(self.id.clone()),
            name: self.display_name.clone(),
            language: self.languages.first().cloned().unwrap_or_default(),
        }
    }

    /// Whether the voice supports a language tag.
    #[must_use]
    pub fn supports(&self, language: &str) -> bool {
        self.languages.iter().any(|l| l == language)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VoicesFile {
    schema_version: u32,
    #[serde(default)]
    voice: Vec<Voice>,
}

/// The validated public voice catalogue.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VoiceRegistry {
    voices: Vec<Voice>,
}

/// True when `id` is a stable slug: 1 to [`MAX_VOICE_ID_LEN`] bytes of `a-z`, `0-9`, and single
/// interior hyphens.
#[must_use]
pub fn is_stable_slug(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_VOICE_ID_LEN
        && !id.starts_with('-')
        && !id.ends_with('-')
        && !id.contains("--")
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

impl VoiceRegistry {
    /// Parse and validate a catalogue from TOML text. Does not touch the filesystem, so it
    /// does not check that licence files exist; use [`VoiceRegistry::load`] for that.
    ///
    /// # Errors
    /// Returns a [`RegistryError`] for malformed TOML or any failed validation rule.
    pub fn parse(text: &str) -> Result<Self, RegistryError> {
        let file: VoicesFile =
            toml::from_str(text).map_err(|e| RegistryError::Parse(e.to_string()))?;
        if file.schema_version != SUPPORTED_SCHEMA_VERSION {
            return Err(RegistryError::SchemaVersion(file.schema_version));
        }
        let mut seen = HashSet::new();
        for v in &file.voice {
            validate_voice(v)?;
            if !seen.insert(v.id.as_str()) {
                return Err(RegistryError::DuplicateId(v.id.clone()));
            }
        }
        Ok(Self { voices: file.voice })
    }

    /// Check that every voice's `licence_ref` resolves to an existing file in `licences_dir`,
    /// and that every public voice's file records a `Verdict: CLEAN` line.
    ///
    /// # Errors
    /// Returns [`RegistryError::MissingLicenceFile`] or [`RegistryError::LicenceNotClean`] for
    /// the first voice that fails.
    pub fn check_licence_refs(&self, licences_dir: &Path) -> Result<(), RegistryError> {
        for v in &self.voices {
            let path = licences_dir.join(&v.licence_ref);
            let missing = || RegistryError::MissingLicenceFile {
                id: v.id.clone(),
                licence_ref: v.licence_ref.clone(),
            };
            if !path.is_file() {
                return Err(missing());
            }
            if v.public {
                let text = std::fs::read_to_string(&path).map_err(|_| missing())?;
                if !text
                    .lines()
                    .any(|l| l.trim_start().starts_with("Verdict: CLEAN"))
                {
                    return Err(RegistryError::LicenceNotClean {
                        id: v.id.clone(),
                        licence_ref: v.licence_ref.clone(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Voices listed on the public catalogue, in file order.
    #[must_use]
    pub fn public_voices(&self) -> Vec<&Voice> {
        self.voices.iter().filter(|v| v.public).collect()
    }

    /// Read, parse, and fully validate a catalogue, including licence file resolution.
    ///
    /// # Errors
    /// Returns a [`RegistryError`] if the file cannot be read or any rule fails.
    pub fn load(path: &Path, licences_dir: &Path) -> Result<Self, RegistryError> {
        let text = std::fs::read_to_string(path).map_err(|e| RegistryError::Io {
            path: PathBuf::from(path).display().to_string(),
            reason: e.to_string(),
        })?;
        let registry = Self::parse(&text)?;
        registry.check_licence_refs(licences_dir)?;
        Ok(registry)
    }

    /// All voices in file order.
    #[must_use]
    pub fn voices(&self) -> &[Voice] {
        &self.voices
    }

    /// Look up a voice by id.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&Voice> {
        self.voices.iter().find(|v| v.id == id)
    }

    /// Voices supporting a language tag, in file order.
    #[must_use]
    pub fn for_language(&self, language: &str) -> Vec<&Voice> {
        self.voices
            .iter()
            .filter(|v| v.supports(language))
            .collect()
    }

    /// Engine-facing descriptions of every voice.
    #[must_use]
    pub fn infos(&self) -> Vec<VoiceInfo> {
        self.voices.iter().map(Voice::to_info).collect()
    }
}

fn validate_voice(v: &Voice) -> Result<(), RegistryError> {
    if !is_stable_slug(&v.id) {
        return Err(RegistryError::BadId(v.id.clone()));
    }
    if v.id.starts_with(FAKE_VOICE_PREFIX) && v.public {
        return Err(RegistryError::ReservedId(v.id.clone()));
    }
    let required = [
        ("display_name", &v.display_name),
        ("engine_voice", &v.engine_voice),
        ("style", &v.style),
        ("sample_text", &v.sample_text),
    ];
    for (field, value) in required {
        if value.trim().is_empty() {
            return Err(RegistryError::EmptyField {
                id: v.id.clone(),
                field,
            });
        }
    }
    if v.languages.is_empty() {
        return Err(RegistryError::BadLanguage {
            id: v.id.clone(),
            detail: "empty".to_owned(),
        });
    }
    if let Some(bad) = v
        .languages
        .iter()
        .find(|l| !VOICE_LANGUAGES.contains(&l.as_str()))
    {
        return Err(RegistryError::BadLanguage {
            id: v.id.clone(),
            detail: format!("unknown tag {bad:?}"),
        });
    }
    let r = &v.licence_ref;
    if r.is_empty()
        || Path::new(r).extension().is_none_or(|e| e != "md")
        || r.contains('/')
        || r.contains('\\')
        || r.contains("..")
    {
        return Err(RegistryError::BadLicenceRef {
            id: v.id.clone(),
            licence_ref: r.clone(),
        });
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use super::*;

    fn entry(id: &str, licence_ref: &str) -> String {
        format!(
            r#"
[[voice]]
id = "{id}"
display_name = "Test Name"
name_status = "pending-owner-approval"
public = true
engine_voice = "model-a/spk0"
languages = ["hi", "hinglish"]
gender = "female"
style = "neutral"
licence_ref = "{licence_ref}"
sample_text = "A short original sample."
"#
        )
    }

    fn file(body: &str) -> String {
        format!("schema_version = 1\n{body}")
    }

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("yuyin-registry-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn unit_engine_voiceregistry_load_allvoicesparsed() {
        let text = file(&format!(
            "{}{}",
            entry("hi-f-one", "a.md"),
            entry("en-m-two", "b.md")
        ));
        let reg = VoiceRegistry::parse(&text).unwrap();
        assert_eq!(reg.voices().len(), 2);
        let v = reg.get("hi-f-one").unwrap();
        assert_eq!(v.display_name, "Test Name");
        assert_eq!(v.name_status, NameStatus::PendingOwnerApproval);
        assert_eq!(v.engine_voice, "model-a/spk0");
        assert_eq!(v.languages, ["hi", "hinglish"]);
        assert_eq!(v.gender, Gender::Female);
        assert_eq!(v.style, "neutral");
        assert_eq!(v.licence_ref, "a.md");
        assert_eq!(v.sample_text, "A short original sample.");
        assert_eq!(reg.for_language("hinglish").len(), 2);
        assert_eq!(reg.for_language("en-US").len(), 0);
        assert_eq!(reg.infos()[0].language, "hi");
    }

    #[test]
    fn unit_engine_voiceregistry_empty_catalogue_is_valid() {
        let reg = VoiceRegistry::parse("schema_version = 1\n").unwrap();
        assert_eq!(reg.voices().len(), 0);
        assert!(reg.get("x").is_none());
    }

    #[test]
    fn unit_engine_voiceregistry_ids_stableslugs() {
        for ok in ["hi-f-asha", "a", "en-us-2", "x9"] {
            assert!(is_stable_slug(ok), "{ok}");
        }
        for bad in [
            "",
            "Hi-F",
            "-a",
            "a-",
            "a--b",
            "a_b",
            "a b",
            "आशा",
            &"a".repeat(65),
        ] {
            assert!(!is_stable_slug(bad), "{bad}");
        }
        let err = VoiceRegistry::parse(&file(&entry("Bad_Id", "a.md"))).unwrap_err();
        assert_eq!(err, RegistryError::BadId("Bad_Id".to_owned()));
    }

    #[test]
    fn unit_engine_voiceregistry_duplicate_id_rejected() {
        let text = file(&format!("{}{}", entry("dup", "a.md"), entry("dup", "a.md")));
        assert_eq!(
            VoiceRegistry::parse(&text).unwrap_err(),
            RegistryError::DuplicateId("dup".to_owned())
        );
    }

    #[test]
    fn unit_engine_voiceregistry_fake_prefix_never_public() {
        let err = VoiceRegistry::parse(&file(&entry("fake-hi", "a.md"))).unwrap_err();
        assert_eq!(err, RegistryError::ReservedId("fake-hi".to_owned()));
        let dev = entry("fake-hi", "a.md").replace("public = true", "public = false");
        let reg = VoiceRegistry::parse(&file(&dev)).unwrap();
        assert_eq!(reg.public_voices().len(), 0);
        assert_eq!(reg.voices().len(), 1);
    }

    #[test]
    fn unit_engine_voiceregistry_public_voice_needs_clean_verdict() {
        let dir = tmp_dir("clean");
        let voices = dir.join("voices.toml");
        std::fs::write(&voices, file(&entry("pub-voice", "e.md"))).unwrap();
        std::fs::write(dir.join("e.md"), "Verdict: UNCLEAR (x)\n").unwrap();
        assert_eq!(
            VoiceRegistry::load(&voices, &dir).unwrap_err(),
            RegistryError::LicenceNotClean {
                id: "pub-voice".to_owned(),
                licence_ref: "e.md".to_owned()
            }
        );
        std::fs::write(dir.join("e.md"), "x\nVerdict: CLEAN (y)\n").unwrap();
        assert!(VoiceRegistry::load(&voices, &dir).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unit_engine_voiceregistry_schema_and_fields_validated() {
        assert_eq!(
            VoiceRegistry::parse("schema_version = 2\n").unwrap_err(),
            RegistryError::SchemaVersion(2)
        );
        assert!(matches!(
            VoiceRegistry::parse("").unwrap_err(),
            RegistryError::Parse(_)
        ));
        let unknown = file(&entry("a", "a.md").replace("neutral", "x\"\nextra = \"1"));
        assert!(matches!(
            VoiceRegistry::parse(&unknown).unwrap_err(),
            RegistryError::Parse(_)
        ));
        let bad_lang = file(&entry("a", "a.md").replace("\"hinglish\"", "\"fr\""));
        assert!(matches!(
            VoiceRegistry::parse(&bad_lang).unwrap_err(),
            RegistryError::BadLanguage { .. }
        ));
        let no_lang = file(&entry("a", "a.md").replace("[\"hi\", \"hinglish\"]", "[]"));
        assert!(matches!(
            VoiceRegistry::parse(&no_lang).unwrap_err(),
            RegistryError::BadLanguage { .. }
        ));
        let blank = file(&entry("a", "a.md").replace("A short original sample.", "  "));
        assert_eq!(
            VoiceRegistry::parse(&blank).unwrap_err(),
            RegistryError::EmptyField {
                id: "a".to_owned(),
                field: "sample_text"
            }
        );
        for bad in ["a.txt", "../a.md", "x/a.md", ""] {
            let text = file(&entry("a", bad));
            assert!(
                matches!(
                    VoiceRegistry::parse(&text).unwrap_err(),
                    RegistryError::BadLicenceRef { .. }
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn unit_engine_voiceregistry_missinglicenceref_cifails() {
        let dir = tmp_dir("missing");
        std::fs::write(
            dir.join("present.md"),
            "Retrieved: 2026-01-01\nVerdict: CLEAN (test)\n",
        )
        .unwrap();
        let voices = dir.join("voices.toml");

        std::fs::write(&voices, file(&entry("ok-voice", "present.md"))).unwrap();
        assert!(VoiceRegistry::load(&voices, &dir).is_ok());

        std::fs::write(&voices, file(&entry("bad-voice", "absent.md"))).unwrap();
        assert_eq!(
            VoiceRegistry::load(&voices, &dir).unwrap_err(),
            RegistryError::MissingLicenceFile {
                id: "bad-voice".to_owned(),
                licence_ref: "absent.md".to_owned()
            }
        );

        let missing = VoiceRegistry::load(&dir.join("nope.toml"), &dir).unwrap_err();
        assert!(matches!(missing, RegistryError::Io { .. }));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unit_engine_voiceregistry_error_messages_name_the_voice() {
        let msg = RegistryError::MissingLicenceFile {
            id: "v".to_owned(),
            licence_ref: "x.md".to_owned(),
        }
        .to_string();
        assert!(msg.contains("\"v\"") && msg.contains("x.md"));
    }
}
