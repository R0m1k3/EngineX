//! Codex se met à jour seul : la CI essaie chaque nouvelle version avec
//! EngineX puis publie la devbox, que `sandboxes::pull_loop` retire. Ici, la
//! version sortie sur npm (Paramètres → Sessions dit si la devbox a la
//! dernière) et l'annonce au fil quand elle change.

use std::time::Duration;

use serde_json::Value;

use crate::{feed, state::AppState, system::set_setting};

/// Réglage : dernière version publiée connue.
pub const LATEST: &str = "codex.latest";

/// Lit la dernière version publiée. Registre muet : l'ancienne valeur reste.
pub async fn look(state: &AppState) {
    match published(state).await {
        Ok(v) => {
            let _ = set_setting(state, LATEST, Some(&v)).await;
        }
        Err(e) => tracing::warn!("dernière version de Codex inconnue : {e}"),
    }
}

async fn published(state: &AppState) -> Result<String, String> {
    let base = state.config().web.npm_registry.trim_end_matches('/');
    let res = state
        .0
        .http
        .get(format!("{base}/@openai/codex/latest"))
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("npm injoignable : {e}"))?;
    let v: Value = res
        .json()
        .await
        .map_err(|e| format!("réponse de npm illisible : {e}"))?;
    v["version"]
        .as_str()
        .filter(|v| v.len() <= 40 && v.starts_with(|c: char| c.is_ascii_digit()))
        .map(str::to_string)
        .ok_or_else(|| "réponse de npm sans version".into())
}

/// Note du fil quand la devbox retirée porte un autre Codex que la précédente.
pub fn note(before: Option<&str>, after: Option<&str>) -> Option<feed::Note> {
    let (before, after) = (before?, after?);
    (before != after).then(|| {
        feed::Note::new("app", "info", format!("Codex mis à jour : {after}"))
            .body(format!(
                "Version précédente : {before}. Une session en cours la reçoit au prochain démarrage de sa sandbox."
            ))
            .link("#settings/sessions")
    })
}
