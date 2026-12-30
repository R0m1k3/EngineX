//! Banc hors production. Aucun accès Docker depuis EngineX.
use crate::{error::ApiError, presets, state::AppState};
use axum::{
    extract::{Path, State},
    http::header,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Options {
    pub(crate) primary: u8,
    pub(crate) secondary: Option<u8>,
    pub(crate) ctx: u32,
    pub(crate) original: bool,
    pub(crate) kv4: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            primary: 0,
            secondary: Some(1),
            ctx: 32768,
            original: false,
            kv4: false,
        }
    }
}

impl Options {
    pub fn validate(&self) -> Result<(), ApiError> {
        if self.secondary == Some(self.primary) || !matches!(self.ctx, 32768 | 65536 | 131072) {
            return Err(ApiError::Invalid(
                "Vérifiez les cartes et le contexte du banc QEngine.".into(),
            ));
        }
        Ok(())
    }
}

pub fn supported(arch: &str) -> bool {
    matches!(arch, "nemochonk" | "qwen4exp")
}

pub fn reason(arch: &str) -> &'static str {
    match arch {
        "nemochonk" => {
            "Le banc QEngine utilise les poids d’origine de Mistral 5 Nano (NemoChonk, 59 Go). Votre GGUF reste en place. Les sessions restent désactivées en attendant la validation GPU."
        }
        "qwen4exp" => {
            "Le banc QEngine utilise Qwen4-35B-A3B au format KF4 DenseINT8 (46 Go). Votre GGUF reste en place. Les sessions restent désactivées en attendant la validation GPU."
        }
        "qwen35" => "Le profil local QEngine exige le modèle Qwen3.8-27B et les poids INT4 installés dans Paramètres.",
        _ => "Le banc QEngine accepte uniquement les profils NemoChonk et Qwen4-35B-A3B.",
    }
}

pub async fn download(
    State(state): State<AppState>,
    Path((id, revision)): Path<(i64, i64)>,
) -> Result<Response, ApiError> {
    let p = presets::preset(&state, id).await?;
    if p.revision != revision {
        return Err(ApiError::ChangedSince);
    }
    if p.engine != "qengine" || !supported(&p.arch) {
        return Err(ApiError::BadRequest);
    }
    let opts = serde_json::from_str::<crate::drivers::Options>(&p.driver_options)?.qengine;
    opts.validate()?;
    // Seuls une architecture autorisée et des nombres ou booléens entrent dans le script.
    let profile = serde_json::json!({"arch":p.arch,"options":opts,"id":id,"revision":revision});
    let script = include_str!("qengine.py").replace("__ENGINEX_PROFILE__", &profile.to_string());
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            (header::CONTENT_DISPOSITION, "attachment; filename=enginex-qengine.py"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        script,
    )
        .into_response())
}
