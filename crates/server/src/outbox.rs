//! Messages écrits pendant que le modèle travaille. Ils partent un par un quand
//! le travail en cours finit bien (tour, vérification, corrections), ou sont
//! glissés tout de suite dans le tour (`turn/steer`). Codex oublie un message
//! glissé si le tour s'arrête avant que le modèle l'ait lu : il ne quitte donc
//! la file qu'à la lecture (`read`). Après un arrêt, un échec ou un
//! redémarrage, ils restent là (`held`) jusqu'à un geste de Michael : la suite
//! prévue ne convient peut-être plus.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path as UrlPath, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

use crate::{
    attachments,
    bridge::{self, Hub},
    error::{ApiError, ApiJson},
    sessions::{self, TurnBody},
    state::{AppState, now},
};

#[derive(sqlx::FromRow)]
struct Waiting {
    id: i64,
    client_id: String,
    text: String,
    attachments: String,
    held: Option<String>,
}

const COLS: &str = "id, client_id, text, attachments, held";

impl Waiting {
    fn files(&self) -> Vec<String> {
        serde_json::from_str(&self.attachments).unwrap_or_default()
    }
}

/// Messages en attente d'une session, dans l'ordre d'écriture. `sending` : déjà
/// confié à Codex, pas encore lu par le modèle.
pub(crate) async fn list(state: &AppState, hub: &Hub) -> Vec<Value> {
    let rows: Vec<Waiting> = sqlx::query_as(&format!("SELECT {COLS} FROM outbox WHERE session_id = ? ORDER BY id"))
        .bind(&hub.id)
        .fetch_all(state.db())
        .await
        .unwrap_or_default();
    let steers = hub.steers();
    rows.iter()
        .map(|m| {
            json!({
                "id": m.id, "text": m.text, "images": attachments::images(&hub.id, &m.files()),
                "held": m.held, "sending": steers.contains(&m.id),
            })
        })
        .collect()
}

/// Envoie la liste aux écrans. Une à la fois : la dernière émise est la plus
/// récente.
async fn emit(state: &AppState, hub: &Hub) {
    let _one = hub.outbox.lock().await;
    let items = list(state, hub).await;
    hub.emit_event("outbox", json!({ "items": items }));
}

/// Session menée par un agent, un cron ou un test : il attend la fin du travail
/// pour en rendre compte, un message envoyé avant s'y mélangerait.
async fn led(state: &AppState, id: &str) -> bool {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM agent_runs WHERE session_id = ?1 AND status = 'running')
             OR EXISTS (SELECT 1 FROM cron_runs WHERE session_id = ?1 AND status = 'running')
             OR EXISTS (SELECT 1 FROM bench_cases WHERE session_id = ?1 AND status = 'running')",
    )
    .bind(id)
    .fetch_one(state.db())
    .await
    .unwrap_or(true)
}

/// Un message partira-t-il tout seul ?
pub(crate) async fn pending(state: &AppState, id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM outbox WHERE session_id = ? AND held IS NULL)")
        .bind(id)
        .fetch_one(state.db())
        .await
}

/// Le message devient un tour ; `admit` le retire de la file. `false` : Michael
/// l'en a retiré avant, rien n'est parti.
async fn deliver(state: &AppState, hub: &Hub, m: &Waiting) -> Result<bool, ApiError> {
    let body = TurnBody::waited(&m.client_id, &m.text, m.files());
    match sessions::admit(state, &hub.id, body, "user").await {
        Ok(_) => Ok(true),
        Err(_) if matches!(one(state, &hub.id, m.id).await, Err(ApiError::NotFound)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Travail fini : le premier message en attente part.
pub(crate) async fn next(state: &AppState, hub: &Arc<Hub>) {
    loop {
        let first: Option<Waiting> = sqlx::query_as(&format!(
            "SELECT {COLS} FROM outbox WHERE session_id = ? AND held IS NULL ORDER BY id LIMIT 1"
        ))
        .bind(&hub.id)
        .fetch_optional(state.db())
        .await
        .unwrap_or_default();
        let Some(m) = first else { return };
        if hub.working() || led(state, &hub.id).await {
            break;
        }
        match deliver(state, hub, &m).await {
            Ok(false) => continue,
            // Un autre message est passé devant : la fin de son tour rappelle ici.
            Ok(true) | Err(ApiError::TurnInProgress) => (),
            Err(e) => {
                tracing::warn!("session {} : message en attente refusé : {e}", hub.id);
                set_held(state, &m, Some(&e.to_string())).await;
                // Les suivants s'appuient souvent sur lui.
                hold(state, hub, "blocked").await;
            }
        }
        break;
    }
    emit(state, hub).await;
}

/// `next`, sauf si la fin d'un tour est encore à régler : elle s'en charge.
pub(crate) async fn wake(state: &AppState, hub: &Arc<Hub>) {
    if !hub.settling() {
        next(state, hub).await;
    }
}

async fn set_held(state: &AppState, m: &Waiting, why: Option<&str>) {
    let _ = sqlx::query("UPDATE outbox SET held = ? WHERE id = ?")
        .bind(why)
        .bind(m.id)
        .execute(state.db())
        .await;
}

/// Tour arrêté ou en échec, message refusé : plus rien ne part tout seul.
pub(crate) async fn hold(state: &AppState, hub: &Hub, why: &str) {
    let held = sqlx::query("UPDATE outbox SET held = ? WHERE session_id = ? AND held IS NULL")
        .bind(why)
        .bind(&hub.id)
        .execute(state.db())
        .await;
    if held.is_ok_and(|r| r.rows_affected() > 0) {
        emit(state, hub).await;
    }
}

/// Codex vient de donner au modèle un message glissé dans le tour : il entre
/// dans la conversation à cet endroit.
pub(crate) async fn read(state: &AppState, hub: &Hub, client_id: &str, turn: Option<&str>) {
    let row: Option<Waiting> = sqlx::query_as(&format!(
        "SELECT {COLS} FROM outbox WHERE session_id = ? AND client_id = ?"
    ))
    .bind(&hub.id)
    .bind(client_id)
    .fetch_optional(state.db())
    .await
    .unwrap_or_default();
    let Some(m) = row else { return };
    let mut item = sessions::user_message(&hub.id, &m.text, &m.files());
    item["steered"] = json!(true);
    let id = item["id"].as_str().unwrap_or("");
    if let Err(e) = sessions::store_item(state, &hub.id, turn, id, "userMessage", &item).await {
        tracing::warn!("session {} : message lu non stocké : {e}", hub.id);
        return;
    }
    let _ = sqlx::query("DELETE FROM outbox WHERE id = ?")
        .bind(m.id)
        .execute(state.db())
        .await;
    hub.steered(item);
    emit(state, hub).await;
}

// ---- Routes ----

async fn one(state: &AppState, sid: &str, id: i64) -> Result<Waiting, ApiError> {
    sqlx::query_as(&format!("SELECT {COLS} FROM outbox WHERE session_id = ? AND id = ?"))
        .bind(sid)
        .bind(id)
        .fetch_optional(state.db())
        .await?
        .ok_or(ApiError::NotFound)
}

fn accepted() -> Response {
    (StatusCode::ACCEPTED, Json(json!({ "accepted": true }))).into_response()
}

pub async fn add(
    State(state): State<AppState>,
    UrlPath(sid): UrlPath<String>,
    ApiJson(b): ApiJson<TurnBody>,
) -> Result<Response, ApiError> {
    let r = sessions::row(&state, &sid).await?;
    let (client, text) = b.check(&r)?;
    let files = b.files(&state, &r).await?;
    // Déjà envoyé : c'est la réponse au premier envoi qui s'est perdue.
    sqlx::query(
        "INSERT INTO outbox(session_id, client_id, text, attachments, created_at) \
         SELECT ?1, ?2, ?3, ?4, ?5 WHERE NOT EXISTS \
         (SELECT 1 FROM turn_requests WHERE session_id = ?1 AND client_id = ?2) \
         ON CONFLICT(session_id, client_id) DO NOTHING",
    )
    .bind(&sid)
    .bind(client)
    .bind(state.masker().mask(&text).as_ref())
    .bind(serde_json::to_string(files)?)
    .bind(now())
    .execute(state.db())
    .await?;
    let hub = bridge::hub(&state, &sid);
    emit(&state, &hub).await;
    // Le tour a pu finir entre-temps. À part : une coupure de la réponse HTTP
    // ne doit pas abandonner un envoi en cours.
    tokio::spawn(async move { wake(&state, &hub).await });
    Ok(accepted())
}

/// « Envoyer maintenant » : dans le tour en cours, sinon comme un message.
pub async fn send(
    State(state): State<AppState>,
    UrlPath((sid, id)): UrlPath<(String, i64)>,
) -> Result<Response, ApiError> {
    let m = one(&state, &sid, id).await?;
    let hub = bridge::hub(&state, &sid);
    tokio::spawn(async move {
        let sent = if hub.working() && !hub.verifying() {
            let files = m.files();
            // Le modèle de ce tour n'est pas forcément celui choisi pour la suite.
            if let (Some(p), false) = (hub.turn_preset(), files.is_empty()) {
                sessions::sees(&state, p).await?;
            }
            let told = hub.steer(m.id, &m.client_id, &m.text, &files).await;
            // Refusé, ou pas lu avant la fin du tour : il partira juste après.
            set_held(&state, &m, None).await;
            told
        } else {
            deliver(&state, &hub, &m).await.map(drop)
        };
        // Tour fini entre-temps, ou message retiré : au suivant.
        wake(&state, &hub).await;
        emit(&state, &hub).await;
        sent
    })
    .await
    .map_err(anyhow::Error::from)??;
    Ok(accepted())
}

pub async fn remove(
    State(state): State<AppState>,
    UrlPath((sid, id)): UrlPath<(String, i64)>,
) -> Result<Json<Value>, ApiError> {
    let m = one(&state, &sid, id).await?;
    let hub = bridge::hub(&state, &sid);
    if hub.steers().contains(&m.id) {
        return Err(ApiError::Invalid("Le modèle a déjà reçu ce message.".into()));
    }
    let gone = sqlx::query("DELETE FROM outbox WHERE id = ?")
        .bind(m.id)
        .execute(state.db())
        .await?;
    // Parti pendant ce temps.
    if gone.rows_affected() == 0 {
        return Err(ApiError::NotFound);
    }
    emit(&state, &hub).await;
    Ok(Json(json!({ "ok": true })))
}
