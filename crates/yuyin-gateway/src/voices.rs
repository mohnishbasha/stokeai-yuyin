//! `GET /v1/voices` and `GET /v1/voices/{id}` (PRD FR-003, ARCHITECTURE 11.2 and 11.3).
//!
//! Serves the public catalogue from the voice registry. A voice with `public = false` (the
//! `fake-` dev voices, and any voice without a clean licence verdict) is never listed, and
//! its id answers 422 `unknown_voice`, identical to a nonexistent id. Private per-organization
//! voices are merged in with the `voices` table (Sprint 12). Never billed: the handlers hold no
//! billing state.

use axum::{
    extract::{rejection::QueryRejection, Path, Query, State},
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use yuyin_engine::registry::{Voice, VOICE_LANGUAGES};

use crate::errors::{ApiError, ErrorCode};
use crate::rest::AppState;

/// Visibility value of catalogue voices (ARCHITECTURE section 10, `voices.visibility`).
const VISIBILITY_PUBLIC: &str = "public";

/// A voice as returned by the API (`Voice` in `api/openapi.yaml`).
#[derive(Debug, Serialize)]
pub struct VoiceDto {
    id: String,
    display_name: String,
    languages: Vec<String>,
    gender: &'static str,
    style: String,
    sample_url: String,
    visibility: &'static str,
}

impl VoiceDto {
    fn new(voice: &Voice, sample_base_url: &str) -> Self {
        Self {
            id: voice.id.clone(),
            display_name: voice.display_name.clone(),
            languages: voice.languages.clone(),
            gender: voice.gender.as_str(),
            style: voice.style.clone(),
            sample_url: format!("{sample_base_url}/samples/{}.opus", voice.id),
            visibility: VISIBILITY_PUBLIC,
        }
    }
}

/// Query parameters of `GET /v1/voices`. Filters combine with AND.
#[derive(Debug, Deserialize)]
pub struct VoiceFilter {
    language: Option<String>,
    gender: Option<String>,
    style: Option<String>,
}

/// Routes for the voice catalogue. Mounted behind authentication by `rest::router`.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/voices", get(list_voices))
        .route("/v1/voices/{id}", get(get_voice))
}

async fn list_voices(
    State(state): State<AppState>,
    query: Result<Query<VoiceFilter>, QueryRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Query(filter) = query
        .map_err(|_| ApiError::new(ErrorCode::InvalidRequest, "The query string is malformed."))?;
    if let Some(language) = filter.language.as_deref() {
        if !VOICE_LANGUAGES.contains(&language) {
            return Err(ApiError::new(
                ErrorCode::UnsupportedLanguage,
                "Unsupported language filter. Use hi, hinglish, en-IN or en-US.",
            ));
        }
    }
    let voices: Vec<VoiceDto> = state
        .voices
        .public_voices()
        .into_iter()
        .filter(|v| filter.language.as_deref().is_none_or(|l| v.supports(l)))
        .filter(|v| {
            filter
                .gender
                .as_deref()
                .is_none_or(|g| v.gender.as_str().eq_ignore_ascii_case(g))
        })
        .filter(|v| {
            filter
                .style
                .as_deref()
                .is_none_or(|s| v.style.eq_ignore_ascii_case(s))
        })
        .map(|v| VoiceDto::new(v, &state.sample_base_url))
        .collect();
    Ok(Json(serde_json::json!({ "voices": voices })))
}

async fn get_voice(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<VoiceDto>, ApiError> {
    state
        .voices
        .get(&id)
        .filter(|v| v.public)
        .map(|v| Json(VoiceDto::new(v, &state.sample_base_url)))
        .ok_or_else(|| {
            ApiError::new(
                ErrorCode::UnknownVoice,
                "Voice not found or not available to this key.",
            )
        })
}
