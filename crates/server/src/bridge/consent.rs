//! Demandes d'accord d'EngineX (outils MCP) : carte d'approbation, attente de
//! la réponse de Michael, carte `skill:` qui survit à la fin du tour.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{CONSENT_METHOD, Consent, Hub, HubState, PendingReq, SKILL_KEY};
use crate::{error::ApiError, skills::save::Prepared, state::AppState};

/// Carte `skill:` affichée (une seule à la fois) : ce que l'accord enregistre.
pub(super) struct SkillCard {
    key: String,
    /// Contenu lu par l'appel qui a montré (ou remontré) la carte. Seul celui
    /// qui le retire d'ici sous le verrou l'enregistre.
    prepared: Option<Prepared>,
    /// Appels d'outil dans la boucle d'attente de cette clé.
    waiting: u32,
}

pub(super) fn is_skill(r: &PendingReq) -> bool {
    r.local.as_deref().is_some_and(|k| k.starts_with(SKILL_KEY))
}

/// Demandes retirées à la fin d'un tour : toutes sauf les cartes `skill:`,
/// qui restent affichées jusqu'à la réponse de Michael.
pub(super) fn end_of_turn(st: &mut HubState) -> Vec<PendingReq> {
    let (keep, gone) = std::mem::take(&mut st.requests).into_iter().partition(is_skill);
    st.requests = keep;
    gone
}

/// Une demande bloque l'inactivité : tout sauf une carte `skill:`.
pub(super) fn blocks_idle(st: &HubState) -> bool {
    st.requests.iter().any(|r| !is_skill(r))
}

/// Un appel d'outil ou Codex attend Michael (une carte `skill:` restée après
/// son tour n'est attendue par personne).
pub(super) fn waits_on_user(st: &HubState) -> bool {
    blocks_idle(st) || st.skill.as_ref().is_some_and(|c| c.waiting > 0)
}

fn unwait(st: &mut HubState, key: &str) {
    if let Some(c) = st.skill.as_mut()
        && c.key == key
    {
        c.waiting = c.waiting.saturating_sub(1);
    }
}

impl Hub {
    /// Accord de Michael pour une action qui sort du projet de la session
    /// (outils MCP). Affiche la carte d'approbation (`params` : `reason`,
    /// `command`, et d'autres champs selon la carte) et attend un moment ;
    /// sans réponse, rend `Pending` et laisse la carte : la réponse servira
    /// au prochain appel du même outil.
    pub async fn consent_with(&self, state: &AppState, key: &str, params: Value) -> Consent {
        match self.ask(state, key, params, None).await {
            Ok(_) => Consent::Yes,
            Err(c) => c,
        }
    }

    /// Accord pour enregistrer des compétences (`skill_save`). La carte et son
    /// contenu restent dans le hub après le tour : un accord donné quand plus
    /// aucun appel n'attend est enregistré par [`Hub::answer`]. `Ok` : le
    /// contenu accepté, à enregistrer par l'appelant.
    ///
    /// Une nouvelle carte `skill:` retire les autres et les accords `skill:`
    /// pas encore consommés (contenu périmé), sous le même verrou que l'ajout.
    pub async fn consent_skill(&self, state: &AppState, p: Prepared) -> Result<Prepared, Consent> {
        let (key, params) = (p.key.clone(), p.params.clone());
        match self.ask(state, &key, params, Some(p)).await {
            Ok(Some(p)) => Ok(p),
            Ok(None) => {
                tracing::error!("session {} : accord {key} sans contenu", self.id);
                Err(Consent::Pending)
            }
            Err(c) => Err(c),
        }
    }

    async fn ask(
        &self,
        state: &AppState,
        key: &str,
        params: Value,
        prepared: Option<Prepared>,
    ) -> Result<Option<Prepared>, Consent> {
        let skill = prepared.is_some();
        // Réponse disponible : consommée, et la carte `skill:` retirée avec.
        let taken = |st: &mut HubState| -> Option<Result<Option<Prepared>, Consent>> {
            if st.grants.contains(key) {
                return Some(Ok(None));
            }
            let ok = st.consents.remove(key)?;
            let card = st.skill.take_if(|c| c.key == key);
            Some(if ok {
                Ok(card.and_then(|c| c.prepared))
            } else {
                Err(Consent::No)
            })
        };
        let ask = {
            let mut st = self.st.lock().expect("verrou");
            if skill {
                st.skill = match st.skill.take() {
                    Some(mut c) if c.key == key => {
                        c.prepared = prepared;
                        Some(c)
                    }
                    _ => Some(SkillCard {
                        key: key.to_string(),
                        prepared,
                        waiting: 0,
                    }),
                };
            }
            if let Some(c) = taken(&mut st) {
                return c;
            }
            if st.turn.as_ref().is_some_and(|t| t.origin == "memory") {
                st.skill.take_if(|c| c.key == key);
                return Err(Consent::Absent);
            }
            let ask = if st.requests.iter().any(|r| r.local.as_deref() == Some(key)) {
                None
            } else {
                let mut stale = Vec::new();
                if key.starts_with(SKILL_KEY) {
                    st.requests.retain(|r| {
                        if is_skill(r) {
                            stale.push(r.rid.clone());
                        }
                        !is_skill(r)
                    });
                    st.consents.retain(|k, _| !k.starts_with(SKILL_KEY));
                }
                let rid = format!("ex-{}", uuid::Uuid::new_v4().simple());
                st.requests.push(PendingReq {
                    rid: rid.clone(),
                    id: Value::Null,
                    method: CONSENT_METHOD.into(),
                    params: params.clone(),
                    local: Some(key.to_string()),
                });
                st.last_activity = Instant::now();
                Some((rid, stale))
            };
            // Posé dans la même section critique que la carte : une réponse
            // arrivée ensuite sait qu'un appel l'attend.
            if let Some(c) = st.skill.as_mut()
                && c.key == key
            {
                c.waiting += 1;
            }
            ask
        };
        if let Some((rid, stale)) = ask {
            for old in stale {
                self.emit("request_resolved", json!({ "rid": old }));
            }
            crate::feed::waiting_answer(state, &self.id, CONSENT_METHOD);
            self.emit(
                "request",
                json!({"rid": rid, "method": CONSENT_METHOD, "params": params}),
            );
        }
        let until = Instant::now() + state.config().timings.sandbox.consent_wait;
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            // Dernier contrôle et retrait du drapeau d'attente dans la même
            // section critique : une réponse est soit vue ici, soit traitée
            // par `answer` comme sans appel en attente.
            let mut st = self.st.lock().expect("verrou");
            if let Some(c) = taken(&mut st) {
                unwait(&mut st, key);
                return c;
            }
            // Carte partie entre-temps (tour interrompu…). Une carte `skill:`
            // remplacée par un contenu plus récent n'est pas un refus.
            if !st.requests.iter().any(|r| r.local.as_deref() == Some(key)) {
                unwait(&mut st, key);
                let replaced = key.starts_with(SKILL_KEY) && st.requests.iter().any(is_skill);
                return Err(if replaced { Consent::Pending } else { Consent::No });
            }
            if Instant::now() >= until {
                unwait(&mut st, key);
                return Err(Consent::Pending);
            }
        }
    }

    /// Réponse de l'UI à une requête de Codex (ou à une demande d'accord
    /// d'EngineX). Carte `skill:` acceptée sans appel en attente : son
    /// contenu est enregistré ici, par une tâche lancée.
    pub fn answer(&self, state: &AppState, rid: &str, result: Value) -> Result<(), ApiError> {
        let (client, id) = {
            let mut st = self.st.lock().expect("verrou");
            let pos = st
                .requests
                .iter()
                .position(|r| r.rid == rid)
                .ok_or(ApiError::NotFound)?;
            if st.requests[pos].local.is_some() {
                let r = st.requests.remove(pos);
                let key = r.local.unwrap_or_default();
                let accept = matches!(result["decision"].as_str(), Some("accept" | "acceptForSession"));
                let mut save = None;
                if key.starts_with(SKILL_KEY) {
                    // Une compétence : l'accord ne vaut que pour ce contenu-là.
                    let waited = st.skill.as_ref().is_some_and(|c| c.key == key && c.waiting > 0);
                    if waited {
                        st.consents.insert(key, accept);
                    } else {
                        let card = st.skill.take_if(|c| c.key == key);
                        if accept {
                            save = card.and_then(|c| c.prepared);
                        }
                    }
                } else if result["decision"] == "acceptForSession" {
                    st.grants.insert(key);
                } else {
                    st.consents.insert(key, accept);
                }
                st.last_activity = Instant::now();
                drop(st);
                self.emit("request_resolved", json!({ "rid": rid }));
                if let Some(p) = save {
                    let (state, sid) = (state.clone(), self.id.clone());
                    tokio::spawn(async move { save_accepted(&state, &sid, p).await });
                }
                return Ok(());
            }
            let client = st.conn.as_ref().map(|c| c.client.clone()).ok_or(ApiError::NotFound)?;
            let r = st.requests.remove(pos);
            st.last_activity = Instant::now();
            (client, r.id)
        };
        client
            .respond(&id, result)
            .map_err(|e| ApiError::Internal(anyhow::anyhow!("réponse à Codex : {e}")))?;
        self.emit("request_resolved", json!({ "rid": rid }));
        Ok(())
    }
}

/// Enregistrement d'une carte acceptée après le tour (même chemin que l'outil :
/// versions, « toujours actives », note dans le fil).
async fn save_accepted(state: &AppState, sid: &str, p: Prepared) {
    if let Err(e) = crate::skills::save::commit(state, sid, p).await {
        tracing::error!("session {sid} : compétence acceptée non enregistrée : {e}");
        crate::feed::emit(
            state,
            crate::feed::Note::new("skills", "error", "Compétence acceptée non enregistrée")
                .body(e)
                .link("#settings/skills"),
        );
    }
}
