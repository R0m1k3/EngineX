//! Routes `/api/app/*` : version, vérification, mise à jour, retour arrière, réglage auto.

use std::sync::atomic::Ordering;

use axum::{Json, extract::State, http::StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{app_dir, auto_enabled, blocked, cached_latest, last_check, pending, update_job};
use crate::{
    build_info,
    error::{ApiError, ApiJson},
    launcher,
    state::AppState,
    system::set_setting,
};

async fn view(state: &AppState) -> Value {
    let c = state.config();
    let dir = app_dir(state);
    // `last_check` avant `latest` : un contrôle qui finit entre les deux lectures
    // ne doit pas montrer son résultat sans la version trouvée.
    let last_check = last_check(state).await;
    let auto = auto_enabled(state).await;
    let latest = cached_latest(state).map(|r| {
        let mut v = serde_json::to_value(&r).expect("json");
        v["blocked"] = json!(blocked(state, r.min_image_build));
        v
    });
    let previous = dir
        .join("previous")
        .exists()
        .then(|| launcher::read_build(&dir.join("previous.build")))
        .flatten();
    json!({
        "build": c.build,
        "revision": build_info::REVISION,
        "image_build": c.image_build,
        "from_update": build_info::running_from_update(),
        "auto": auto,
        "latest": latest,
        "pending": pending(state),
        "previous": previous,
        "skipped": launcher::read_skipped(&dir),
        "last_check": last_check,
        "updating": state.0.app.job.load(Ordering::SeqCst),
    })
}

/// `GET /api/app/version`.
pub async fn version(State(state): State<AppState>) -> Json<Value> {
    Json(view(&state).await)
}

/// `POST /api/app/check` : vérification tout de suite (résultat dans `last_check`).
pub async fn check(State(state): State<AppState>) -> Json<Value> {
    let msg = match super::latest(&state).await {
        Ok(None) if state.config().build == 0 => Ok("Build local : pas de mise à jour".into()),
        Ok(Some(r)) if blocked(&state, r.min_image_build) => {
            Err(super::blocked_message(&state, r.build, r.min_image_build))
        }
        Ok(Some(r)) => Ok(format!("Build {} disponible", r.build)),
        Ok(None) => Ok("Aucune version plus récente".into()),
        Err(e) => Err(e),
    };
    match msg {
        Ok(m) => super::record(&state, true, &m).await,
        Err(e) => super::record(&state, false, &e).await,
    }
    Json(view(&state).await)
}

/// `POST /api/app/update` : 202, téléchargement si besoin puis application au calme.
pub async fn update(State(state): State<AppState>) -> (StatusCode, Json<Value>) {
    if !state.0.app.job.swap(true, Ordering::SeqCst) {
        let s = state.clone();
        tokio::spawn(async move {
            update_job(&s).await;
            s.0.app.job.store(false, Ordering::SeqCst);
        });
    }
    (StatusCode::ACCEPTED, Json(json!({"started": true})))
}

/// `POST /api/app/rollback` : 409 `nothing_to_roll_back` sans `current` ni `previous`,
/// 409 `turn_in_progress` tant qu'un tour tourne (même condition que l'application).
pub async fn rollback_route(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    if !super::calm(&state) {
        return Err(ApiError::TurnInProgress);
    }
    let dir = app_dir(&state);
    if !dir.join("current").exists() && !dir.join("previous").exists() {
        return Err(ApiError::NothingToRollBack);
    }
    super::rollback(&state).map_err(|_| ApiError::NothingToRollBack)?;
    Ok(Json(json!({"restarting": true})))
}

#[derive(Deserialize)]
pub struct AutoBody {
    enabled: bool,
}

/// `PUT /api/app/auto {enabled}`.
pub async fn auto(State(state): State<AppState>, ApiJson(b): ApiJson<AutoBody>) -> Result<Json<Value>, ApiError> {
    set_setting(&state, "app.auto", Some(if b.enabled { "on" } else { "off" })).await?;
    if b.enabled {
        // Vérification au prochain tick.
        *state.0.app.next_check.lock().expect("app") = None;
    }
    Ok(Json(json!({"enabled": b.enabled})))
}
