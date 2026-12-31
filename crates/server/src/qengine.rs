//! Banc hors production. Aucun accès Docker depuis EngineX.
use crate::{error::ApiError, presets, state::AppState};
use axum::{
    extract::{Path, State},
    http::header,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Partages inégaux publiés : lignes d'un expert, sur 4 096, gardées par la
/// première carte. Chacun a sa bibliothèque (`packaging/qengine-nemo`).
pub const SHARES: [u16; 2] = [2560, 2688];
/// Réglages fins de NemoChonk : variables de QEngine acceptées et leurs bornes.
/// Uniquement des nombres, jamais un chemin ni un texte.
const TUNES: [(&str, f64, f64); 11] = [
    ("M5_COLD_AHEAD", 0., 400.),
    ("M5_COLD_KEEP_GB", 0.5, 4.),
    ("M5_LOOP_LOG", 0., 1.),
    ("M5_PROMOTE_EVERY", 1., 1024.),
    ("M5_PROMOTE_LOG", 0., 1.),
    ("M5_PROMOTE_MARGIN", 0., 1000.),
    ("M5_PROMOTE_MAX", 1., 4096.),
    ("M5_PROMOTE_MS", 0.5, 100.),
    ("M5_PROMOTE_PRIOR", 0., 1000.),
    ("M5_PROMOTE_WINDOW", 16., 100_000.),
    ("M5_W1_MORE", 0., 400.),
];

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Options {
    pub(crate) primary: u8,
    pub(crate) secondary: Option<u8>,
    pub(crate) ctx: u32,
    pub(crate) original: bool,
    pub(crate) kv4: bool,
    /// Brouillons de la tête MTP. Omis quand il est faux : la version
    /// précédente refuserait ce champ après un retour arrière.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) mtp: bool,
    /// Mio laissés libres sur chaque carte ; la marge de QEngine sinon.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) margin_mib: Option<u32>,
    /// Part de la première carte dans chaque expert de NemoChonk (`SHARES`) ;
    /// la moitié sinon.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) share: Option<u16>,
    /// Réglages fins de NemoChonk (`TUNES`).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) tune: BTreeMap<String, f64>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            primary: 0,
            secondary: Some(1),
            ctx: 32768,
            original: false,
            kv4: false,
            mtp: false,
            margin_mib: None,
            share: None,
            tune: BTreeMap::new(),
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
        if self.margin_mib.is_some_and(|m| !(256..=4096).contains(&m)) {
            return Err(ApiError::Invalid(
                "La marge par carte de QEngine va de 256 à 4096 Mio.".into(),
            ));
        }
        if self
            .share
            .is_some_and(|rows| self.secondary.is_none() || !SHARES.contains(&rows))
        {
            return Err(ApiError::Invalid(
                "Le partage inégal des experts demande deux cartes et un partage proposé par EngineX.".into(),
            ));
        }
        for (name, value) in &self.tune {
            let known = TUNES.iter().find(|(n, ..)| n == name);
            if !known.is_some_and(|(_, min, max)| (*min..=*max).contains(value)) {
                return Err(ApiError::Invalid(format!(
                    "Réglage fin de QEngine inconnu ou hors limites : {name}."
                )));
            }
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

#[cfg(test)]
mod tests {
    use super::Options;

    /// Les versions précédentes refusent un champ inconnu : sans MTP ni marge,
    /// le réglage enregistré doit rester lisible après un retour arrière.
    #[test]
    fn newer_fields_are_stored_only_when_set() {
        let mut o = Options::default();
        let saved = serde_json::to_value(&o).unwrap();
        assert!(
            saved.get("mtp").is_none() && saved.get("margin_mib").is_none(),
            "{saved}"
        );
        o.mtp = true;
        o.margin_mib = Some(512);
        let saved = serde_json::to_string(&o).unwrap();
        let back: Options = serde_json::from_str(&saved).unwrap();
        assert!(back.mtp);
        assert_eq!(back.margin_mib, Some(512));
    }

    /// Partage inégal et réglages fins : valeurs connues seulement, rien d'autre
    /// qu'un nombre n'arrive au moteur.
    #[test]
    fn share_and_tune_are_closed_lists() {
        let read = |v: serde_json::Value| serde_json::from_value::<Options>(v).map(|o| o.validate().is_ok());
        let ok = |v| read(v).unwrap_or(false);
        assert!(ok(serde_json::json!({"share": 2560})));
        assert!(!ok(serde_json::json!({"share": 2048})), "partage égal : champ absent");
        assert!(!ok(serde_json::json!({"share": 2560, "secondary": null})));
        assert!(ok(
            serde_json::json!({"tune": {"M5_PROMOTE_EVERY": 8, "M5_PROMOTE_LOG": 1}})
        ));
        assert!(!ok(serde_json::json!({"tune": {"M5_PROMOTE_EVERY": 0}})));
        assert!(!ok(serde_json::json!({"tune": {"M5_PROMOTE_EVERY": "8; id"}})));
        assert!(!ok(serde_json::json!({"tune": {"QE_STEER": 1}})));
        let saved = serde_json::to_value(Options::default()).unwrap();
        assert!(saved.get("share").is_none() && saved.get("tune").is_none(), "{saved}");
    }

    /// Une marge trop faible ferait échouer le chargement, un quart d'heure plus tard.
    #[test]
    fn margin_has_bounds() {
        for (mib, ok) in [(0, false), (255, false), (256, true), (4096, true), (4097, false)] {
            let o = Options {
                margin_mib: Some(mib),
                ..Options::default()
            };
            assert_eq!(o.validate().is_ok(), ok, "{mib}");
        }
    }
}
