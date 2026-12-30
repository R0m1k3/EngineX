//! Options conservées même pour un pilote en attente de qualification.
//! Aucun chemin, argument libre ou accès réseau dans les profils candidats.
use crate::{engine_api::MAXWELL_ARCH, error::ApiError, presets::PresetRow};
use serde::{Deserialize, Serialize};
#[derive(Clone, Debug, Deserialize, Serialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Options {
    pub qengine: crate::qengine::Options,
    pub strata: Strata,
    #[serde(rename = "ik_llama.cpp")]
    pub ik: Ik,
}

#[derive(Clone, Debug, Deserialize, Serialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Strata {
    pub(crate) primary: u8,
    pub(crate) peer: Option<u8>,
    pub(crate) peer_pool: bool,
    pub(crate) primary_mib: Option<u32>,
    pub(crate) peer_mib: Option<u32>,
    pub(crate) ram_mib: Option<u32>,
    pub(crate) cache: Cache,
    pub(crate) auto_fit: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Ik {
    pub(crate) primary: u8,
    pub(crate) secondary: Option<u8>,
    pub(crate) split_percent: Option<u8>,
    pub(crate) margin_mib: Option<u32>,
    pub(crate) batch: Option<u32>,
    pub(crate) ubatch: Option<u32>,
    pub(crate) cache: Cache,
}

#[derive(Clone, Debug, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Cache {
    #[default]
    Auto,
    F16,
    Q8_0,
    Q4_0,
}

impl Options {
    pub fn validate(&self) -> Result<(), ApiError> {
        self.qengine.validate()?;
        let s = &self.strata;
        let i = &self.ik;
        if s.peer == Some(s.primary)
            || (s.peer_pool && s.peer.is_none())
            || i.secondary == Some(i.primary)
            || i.split_percent
                .is_some_and(|p| !(1..100).contains(&p) || i.secondary.is_none())
            || i.batch.zip(i.ubatch).is_some_and(|(b, u)| u > b)
            || [i.batch, i.ubatch]
                .into_iter()
                .flatten()
                .any(|b| !(1..=65536).contains(&b))
        {
            return Err(ApiError::Invalid(
                "Vérifiez les cartes, la répartition et la taille des lots.".into(),
            ));
        }
        Ok(())
    }
}

pub const ENGINES: [&str; 5] = ["llama.cpp", "maxwell", "strata", "ik_llama.cpp", "qengine"];

pub fn reason(engine: &str, arch: &str) -> Option<&'static str> {
    match engine {
        "maxwell" if arch != MAXWELL_ARCH => Some("Maxwell exige un modèle maxwell-moe."),
        "llama.cpp" if arch == MAXWELL_ARCH => Some("Ce modèle exige la variante Maxwell."),
        "maxwell" | "llama.cpp" => None,
        name if crate::native::compatible(name, arch) => {
            Some("Installez le moteur dans Paramètres puis lancez un essai de ce preset.")
        }
        "qengine" => Some(crate::qengine::reason(arch)),
        "strata" => Some("Strata reste à valider sur le banc isolé avant son utilisation en session."),
        "ik_llama.cpp" => Some("ik_llama.cpp reste à valider sur le banc isolé avant son utilisation en session."),
        _ => Some("Moteur inconnu."),
    }
}

impl PresetRow {
    pub fn engine_reason(&self, engine: &str) -> Option<&'static str> {
        if crate::native::standalone(&self.repo) {
            return Some(if engine == "qengine" {
                "Essayez ce preset QEngine pour vérifier le texte et les outils."
            } else {
                "Ces poids ne servent qu’à QEngine."
            });
        }
        reason(engine, &self.arch)
    }
    pub fn usable(&self) -> Result<(), ApiError> {
        if let Some(reason) = self.engine_reason(&self.engine) {
            return Err(ApiError::Invalid(reason.into()));
        }
        Ok(())
    }
    /// Options du moteur, sans dépendre de l'ordre ni des champs absents du texte.
    fn options(&self) -> Result<serde_json::Value, ApiError> {
        Ok(serde_json::to_value(serde_json::from_str::<Options>(
            &self.driver_options,
        )?)?)
    }
    pub fn reload(&self, other: &Self) -> Result<bool, ApiError> {
        Ok(self.id != other.id
            || self.model_id != other.model_id
            || self.engine != other.engine
            || (crate::native::version(&self.engine).is_some() && self.options()? != other.options()?)
            || enginex_engine::args::needs_reload(
                &serde_json::from_str(&self.settings)?,
                &serde_json::from_str(&other.settings)?,
            ))
    }
}
