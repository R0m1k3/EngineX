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

/// Appel dans la boucle d'attente d'une carte `skill:` : retiré du compteur à
/// sa sortie, normale ou non (le futur de la requête HTTP est jeté quand Codex
/// abandonne l'appel). Le dernier à partir traite une réponse restée sans
/// preneur, comme `answer` sans appel en attente.
struct Waiter<'a> {
    hub: &'a Hub,
    state: AppState,
    key: String,
    done: bool,
}

impl Waiter<'_> {
    /// Sortie, sous le verrou (une seule fois) : rend le contenu d'un accord
    /// resté sans preneur, à enregistrer.
    fn leave(&mut self, st: &mut HubState) -> Option<Prepared> {
        if std::mem::replace(&mut self.done, true) {
            return None;
        }
        let c = st.skill.as_mut().filter(|c| c.key == self.key)?;
        c.waiting = c.waiting.saturating_sub(1);
        if c.waiting > 0 {
            return None;
        }
        let ok = st.consents.remove(&self.key)?;
        let card = st.skill.take();
        if ok { card.and_then(|c| c.prepared) } else { None }
    }
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let hub = self.hub;
        let p = self.leave(&mut hub.st.lock().expect("verrou"));
        if let Some(p) = p {
            spawn_save(&self.state, &hub.id, p);
        }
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
        // Aucun point d'attente entre l'incrément et le garde.
        let mut w = Waiter {
            hub: self,
            state: state.clone(),
            key: key.to_string(),
            done: false,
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
            let (out, orphan) = {
                let mut st = self.st.lock().expect("verrou");
                let out = if let Some(c) = taken(&mut st) {
                    c
                } else if !st.requests.iter().any(|r| r.local.as_deref() == Some(key)) {
                    // Carte partie entre-temps (tour interrompu…). Une carte
                    // `skill:` remplacée par un contenu plus récent n'est pas un refus.
                    let replaced = key.starts_with(SKILL_KEY) && st.requests.iter().any(is_skill);
                    Err(if replaced { Consent::Pending } else { Consent::No })
                } else if Instant::now() >= until {
                    Err(Consent::Pending)
                } else {
                    continue;
                };
                (out, w.leave(&mut st))
            };
            if let Some(p) = orphan {
                spawn_save(state, &self.id, p);
            }
            return out;
        }
    }

    /// `rid` est une carte `skill:` (elle peut rester après son tour).
    pub fn is_skill_request(&self, rid: &str) -> bool {
        let st = self.st.lock().expect("verrou");
        st.requests.iter().any(|r| r.rid == rid && is_skill(r))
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
                    spawn_save(state, &self.id, p);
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

/// Lance l'enregistrement d'une carte acceptée sans appel pour le faire.
fn spawn_save(state: &AppState, sid: &str, p: Prepared) {
    let (state, sid) = (state.clone(), sid.to_string());
    match tokio::runtime::Handle::try_current() {
        Ok(rt) => {
            rt.spawn(async move { save_accepted(&state, &sid, p).await });
        }
        Err(_) => tracing::error!("session {sid} : compétence acceptée non enregistrée (arrêt d'EngineX)"),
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
