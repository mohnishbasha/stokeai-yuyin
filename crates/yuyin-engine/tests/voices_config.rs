//! CI gate for `config/voices.toml` (S3-T02, NFR-017): the shipped catalogue must parse, hold
//! valid unique slugs, and every `licence_ref` must resolve to a file in `docs/licences/`.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]

use std::path::PathBuf;

use yuyin_engine::registry::VoiceRegistry;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
fn it_voices_registry_shipped_catalogue_loads_and_licence_refs_resolve() {
    let root = repo_root();
    let registry = VoiceRegistry::load(
        &root.join("config/voices.toml"),
        &root.join("docs/licences"),
    )
    .expect("config/voices.toml must load and every licence_ref must resolve");
    for voice in registry.voices() {
        assert!(
            !(voice.id.starts_with("fake-") && voice.public),
            "fake-* voices must not be public: {}",
            voice.id
        );
    }
}

#[test]
fn it_voices_registry_dev_voices_match_fakeengine() {
    use yuyin_engine::fake::{FakeConfig, FakeEngine};
    use yuyin_engine::traits::SynthesisEngine;

    let root = repo_root();
    let registry = VoiceRegistry::load(
        &root.join("config/voices.toml"),
        &root.join("docs/licences"),
    )
    .unwrap();
    let engine = FakeEngine::new(FakeConfig::default());
    for info in engine.voices() {
        let v = registry
            .get(info.id.as_str())
            .unwrap_or_else(|| panic!("{} missing from voices.toml", info.id.as_str()));
        assert!(!v.public);
        assert_eq!(
            v.languages.first().map(String::as_str),
            Some(info.language.as_str())
        );
    }
}
