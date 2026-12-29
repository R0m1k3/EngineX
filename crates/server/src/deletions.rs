//! Variante asynchrone de la suppression. Le DELETE historique reste synchrone.
use crate::{
    error::ApiError,
    sessions,
    state::{AppState, now},
};
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::Serialize;

#[derive(Clone, Serialize)]
pub(crate) struct Deletion {
    status: &'static str,
    updated_at: i64,
    error: Option<String>,
    detail: Option<String>,
}

impl Deletion {
    fn active(&self) -> bool {
        !matches!(self.status, "done" | "failed")
    }
}

pub(crate) fn busy(s: &AppState) -> bool {
    s.0.deletions
        .lock()
        .expect("suppressions")
        .values()
        .any(Deletion::active)
}

pub(crate) fn phase(s: &AppState, id: &str, step: &'static str) {
    if let Some(job) = s.0.deletions.lock().expect("suppressions").get_mut(id)
        && job.active()
    {
        job.status = step;
        job.updated_at = now();
    }
}

pub(crate) async fn get(State(s): State<AppState>, Path(id): Path<String>) -> Result<Json<Deletion>, ApiError> {
    s.0.deletions
        .lock()
        .expect("suppressions")
        .get(&id)
        .cloned()
        .map(Json)
        .ok_or(ApiError::NotFound)
}

pub(crate) async fn start(
    State(s): State<AppState>,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<Deletion>), ApiError> {
    sessions::row(&s, &id).await?;
    if crate::bridge::hub(&s, &id).busy() {
        return Err(ApiError::TurnInProgress);
    }
    let start = Deletion {
        status: "waiting",
        updated_at: now(),
        error: None,
        detail: None,
    };
    {
        let mut jobs = s.0.deletions.lock().expect("suppressions");
        jobs.retain(|_, j| j.active() || now() - j.updated_at < 3600);
        if let Some(job) = jobs.get(&id)
            && job.active()
        {
            return Ok((StatusCode::ACCEPTED, Json(job.clone())));
        }
        jobs.insert(id.clone(), start.clone());
    }
    tokio::spawn(async move {
        let (st, key) = (s.clone(), id.clone());
        let res = tokio::spawn(async move { sessions::remove(&st, &key).await })
            .await
            .map_err(anyhow::Error::from)
            .map_err(ApiError::from)
            .and_then(|v| v);
        let mut jobs = s.0.deletions.lock().expect("suppressions");
        if let Some(job) = jobs.get_mut(&id) {
            job.updated_at = now();
            match res {
                Ok(()) => job.status = "done",
                Err(e) => {
                    job.status = "failed";
                    job.error = Some(e.to_string());
                    if let ApiError::Invalid(reason) = e {
                        job.detail = Some(reason)
                    } else {
                        tracing::warn!("suppression de session {id} : {e:?}")
                    }
                }
            }
        }
    });
    Ok((StatusCode::ACCEPTED, Json(start)))
}
