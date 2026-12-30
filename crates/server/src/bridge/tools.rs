//! Attente des serveurs MCP avant le premier appel au modèle. Leurs outils
//! ouvrent le texte envoyé : s'ils arrivent au deuxième appel, le moteur relit
//! toute la conversation (une minute pour 60 000 jetons sur un gros modèle).

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use serde_json::Value;

use super::Hub;
use crate::{mcp_servers, state::AppState};

/// Codex annonce ses serveurs juste après l'ouverture du fil.
const FIRST_NEWS: Duration = Duration::from_millis(500);

/// Serveurs MCP d'une connexion, d'après les annonces de Codex.
#[derive(Default)]
pub(super) struct Opening {
    /// Au moins une annonce reçue.
    seen: bool,
    starting: HashMap<String, Instant>,
}

impl Hub {
    pub(super) fn on_mcp_startup(&self, state: &AppState, mut params: Value) {
        state.masker().mask_json(&mut params);
        let (Some(name), Some(status)) = (params["name"].as_str(), params["status"].as_str()) else {
            return;
        };
        let begun = {
            let mut st = self.st.lock().expect("verrou");
            st.tools.seen = true;
            if status == "starting" {
                st.tools.starting.insert(name.into(), Instant::now());
                return;
            }
            st.tools.starting.remove(name)
        };
        let took = begun.map(|b| b.elapsed()).unwrap_or_default();
        let error = params["error"].as_str();
        if let Some(e) = error {
            tracing::warn!("session {} : serveur MCP {name} : {e}", self.id);
        }
        mcp_servers::note_start(state, name, status, took, error);
        self.tools_changed.notify_waiters();
    }

    /// Rend la main quand chaque serveur a répondu, au plus tard après
    /// `tools_wait`. Un serveur qui a échoué ou traîné n'est plus attendu.
    pub(super) async fn wait_tools(&self, state: &AppState) {
        let limit = state.config().timings.sandbox.tools_wait;
        let begun = Instant::now();
        loop {
            let changed = self.tools_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let (seen, late) = {
                let st = self.st.lock().expect("verrou");
                let mut late: Vec<(String, Duration)> = st
                    .tools
                    .starting
                    .iter()
                    .map(|(n, t)| (n.clone(), t.elapsed()))
                    .collect();
                late.retain(|(n, _)| mcp_servers::worth_waiting(state, n, limit));
                (st.tools.seen, late)
            };
            if seen && late.is_empty() {
                return;
            }
            let end = if seen { limit } else { limit.min(FIRST_NEWS) };
            let left = end.saturating_sub(begun.elapsed());
            if left.is_zero() {
                for (name, took) in late {
                    tracing::warn!("session {} : serveur MCP {name} pas prêt à temps", self.id);
                    mcp_servers::note_start(state, &name, "starting", took, None);
                }
                return;
            }
            let _ = tokio::time::timeout(left, changed).await;
        }
    }

    /// Le tour doit partir tout de suite (« Arrêter » ne vise qu'un tour parti).
    pub(super) fn skip_tools(&self) {
        let mut st = self.st.lock().expect("verrou");
        st.tools.seen = true;
        st.tools.starting.clear();
        self.tools_changed.notify_waiters();
    }
}
