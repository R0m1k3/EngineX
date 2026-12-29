//! Banc GPU isolé, sans socket Docker ni commande arbitraire. Le banc
//! déclare les révisions permises et prend une seule tâche à la fois.
//! Une prise de tâche perdue ne peut jamais provoquer un second lancement.
use crate::{
    error::{ApiError, ApiJson},
    presets,
    state::{AppState, now},
};
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const TTL: i64 = 45;
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub engine: String,
    preset_id: i64,
    revision: i64,
    installed: bool,
    can_install: bool,
}
#[derive(Default)]
pub struct Lab {
    worker: String,
    seen: i64,
    profiles: Vec<Profile>,
}
impl Lab {
    fn online(&self) -> bool {
        now() - self.seen < TTL
    }
}
pub async fn available(s: &AppState) -> Result<Vec<Profile>, ApiError> {
    let lab = s.0.lab.lock().await;
    Ok(if lab.online() { lab.profiles.clone() } else { vec![] })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    preset_id: i64,
    revision: i64,
    action: String,
}

async fn validate(s: &AppState, id: i64, rev: i64) -> Result<presets::PresetRow, ApiError> {
    let p = presets::preset(s, id).await?;
    if p.revision != rev {
        return Err(ApiError::ChangedSince);
    }
    if !matches!(p.engine.as_str(), "qengine" | "strata" | "ik_llama.cpp") {
        return Err(ApiError::BadRequest);
    }
    if p.engine == "qengine" && !crate::qengine::supported(&p.arch) {
        return Err(ApiError::Invalid(crate::qengine::reason(&p.arch).into()));
    }
    let opts: crate::drivers::Options = serde_json::from_str(&p.driver_options)?;
    opts.validate()?;
    Ok(p)
}

pub async fn submit(
    State(s): State<AppState>,
    ApiJson(req): ApiJson<Request>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    if !matches!(req.action.as_str(), "install" | "check" | "test") {
        return Err(ApiError::BadRequest);
    }
    let p = validate(&s, req.preset_id, req.revision).await?;
    let lab = s.0.lab.lock().await;
    let profile = lab
        .profiles
        .iter()
        .find(|x| lab.online() && x.preset_id == p.id && x.revision == p.revision && x.engine == p.engine)
        .ok_or_else(|| {
            ApiError::Invalid(
                "Aucun banc isolé connecté pour cette révision. Le moteur en service reste inchangé.".into(),
            )
        })?;
    if (req.action == "install" && !profile.can_install) || (req.action == "test" && !profile.installed) {
        return Err(ApiError::Invalid(
            "Cette opération n’est pas disponible sur le banc pour ce profil.".into(),
        ));
    }
    sqlx::query("UPDATE engine_lab_jobs SET status='cancelled',updated_at=? WHERE status='queued' AND created_at<?")
        .bind(now())
        .bind(now() - TTL)
        .execute(s.db())
        .await?;
    let id:Option<i64>=sqlx::query_scalar("INSERT INTO engine_lab_jobs(worker,preset_id,revision,engine,action,status,created_at,updated_at) VALUES(?,?,?,?,?,'queued',?6,?6) ON CONFLICT DO NOTHING RETURNING id")
        .bind(&lab.worker).bind(p.id).bind(p.revision).bind(&p.engine).bind(&req.action).bind(now()).fetch_optional(s.db()).await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"id":id.ok_or(ApiError::JobRunning)?})),
    ))
}

#[derive(serde::Deserialize, serde::Serialize, sqlx::FromRow)]
struct Job {
    id: i64,
    preset_id: i64,
    revision: i64,
    engine: String,
    action: String,
    status: String,
    created_at: i64,
    updated_at: i64,
}
const SELECT: &str = "SELECT id,preset_id,revision,engine,action,status,created_at,updated_at FROM engine_lab_jobs";

pub async fn list(State(s): State<AppState>) -> Result<Json<Value>, ApiError> {
    recent(&s, 100).await.map(Json)
}

pub async fn recent(s: &AppState, limit: i64) -> Result<Value, ApiError> {
    let rows:Vec<(String,)>=sqlx::query_as("SELECT json_object('id',id,'preset_id',preset_id,'revision',revision,'engine',engine,'action',action,'status',status,'created_at',created_at,'updated_at',updated_at,'result',json(result)) FROM engine_lab_jobs ORDER BY id DESC LIMIT ?").bind(limit).fetch_all(s.db()).await?;
    let mut jobs = Vec::new();
    for (row,) in rows {
        let mut v: Value = serde_json::from_str(&row)?;
        if matches!(v["status"].as_str(), Some("running" | "cancelling"))
            && now() - v["updated_at"].as_i64().unwrap_or(0) > TTL
        {
            v["contact_lost"] = json!(true);
        }
        jobs.push(v)
    }
    Ok(json!(jobs))
}
pub async fn cancel(State(s): State<AppState>, Path(id): Path<i64>) -> Result<Json<Value>, ApiError> {
    let status:Option<String>=sqlx::query_scalar("UPDATE engine_lab_jobs SET status=CASE status WHEN 'queued' THEN 'cancelled' WHEN 'running' THEN 'cancelling' ELSE status END WHERE id=? RETURNING status").bind(id).fetch_optional(s.db()).await?;
    Ok(Json(json!({"status":status.ok_or(ApiError::NotFound)?})))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ResultBody {
    id: i64,
    ok: bool,
    stopped: bool,
    elapsed_ms: u64,
    code: i32,
    #[serde(default)]
    text_ok: Option<bool>,
    #[serde(default)]
    tools_ok: Option<bool>,
    #[serde(default)]
    n_ctx: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Poll {
    worker: String,
    profiles: Vec<Profile>,
    running: Option<i64>,
    result: Option<ResultBody>,
}

pub async fn poll(State(s): State<AppState>, ApiJson(req): ApiJson<Poll>) -> Result<Json<Value>, ApiError> {
    if uuid::Uuid::parse_str(&req.worker).is_err()
        || req.profiles.len() > 100
        || req
            .profiles
            .iter()
            .enumerate()
            .any(|(i, p)| req.profiles[..i].iter().any(|q| q.preset_id == p.preset_id))
        || req.profiles.iter().any(|x| {
            !matches!(x.engine.as_str(), "qengine" | "strata" | "ik_llama.cpp") || x.preset_id <= 0 || x.revision <= 0
        })
        || (req.result.is_some() && req.running.is_some())
    {
        return Err(ApiError::BadRequest);
    }
    let mut lab = s.0.lab.lock().await;
    if lab.online() && lab.worker != req.worker {
        return Err(ApiError::Busy);
    }
    let t = now();
    if !lab.online() && lab.worker != req.worker {
        let other: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM engine_lab_jobs WHERE worker<>? AND status IN ('running','cancelling','unknown'))")
            .bind(&req.worker).fetch_one(s.db()).await?;
        if other {
            return Err(ApiError::Busy);
        }
    }
    if let Some(result) = &req.result {
        let encoded = serde_json::to_string(result)?;
        let n=sqlx::query("UPDATE engine_lab_jobs SET status=CASE WHEN NOT ? THEN 'unknown' WHEN status='cancelling' THEN 'cancelled' WHEN ? THEN 'done' ELSE 'failed' END,result=?,updated_at=? WHERE id=? AND worker=? AND status IN ('running','cancelling','unknown')")
            .bind(result.stopped).bind(result.ok&&result.code==0).bind(&encoded).bind(t).bind(result.id).bind(&req.worker).execute(s.db()).await?;
        if n.rows_affected() == 0 {
            let accepted: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM engine_lab_jobs WHERE id=? AND worker=? AND result=?)")
                    .bind(result.id)
                    .bind(&req.worker)
                    .bind(&encoded)
                    .fetch_one(s.db())
                    .await?;
            if !accepted {
                return Err(ApiError::ChangedSince);
            }
        }
    }
    lab.worker = req.worker.clone();
    lab.seen = t;
    lab.profiles = req.profiles;
    if let Some(id) = req.running {
        let status:Option<String>=sqlx::query_scalar("UPDATE engine_lab_jobs SET updated_at=? WHERE id=? AND worker=? AND status IN ('running','cancelling') RETURNING status").bind(t).bind(id).bind(&req.worker).fetch_optional(s.db()).await?;
        return Ok(Json(json!({"cancel":status.as_deref()!=Some("running")})));
    }
    if req.result.is_some() {
        return Ok(Json(json!({"received":true})));
    }
    let current: Option<Job> = sqlx::query_as(&format!(
        "{SELECT} WHERE worker=? AND status IN ('queued','running','cancelling','unknown')"
    ))
    .bind(&req.worker)
    .fetch_optional(s.db())
    .await?;
    let Some(job) = current else {
        return Ok(Json(json!({"job":null})));
    };
    if job.status != "queued" {
        return Ok(Json(json!({"unconfirmed":job.id})));
    }
    let matches = lab.profiles.iter().any(|x| {
        x.engine == job.engine
            && x.preset_id == job.preset_id
            && x.revision == job.revision
            && (job.action != "test" || x.installed)
            && (job.action != "install" || x.can_install)
    });
    if !matches
        || t - job.created_at > TTL
        || !validate(&s, job.preset_id, job.revision)
            .await
            .is_ok_and(|p| p.engine == job.engine)
    {
        sqlx::query("UPDATE engine_lab_jobs SET status='cancelled',updated_at=? WHERE id=? AND status='queued'")
            .bind(t)
            .bind(job.id)
            .execute(s.db())
            .await?;
        return Ok(Json(json!({"job":null})));
    }
    let n = sqlx::query("UPDATE engine_lab_jobs SET status='running',updated_at=? WHERE id=? AND status='queued'")
        .bind(t)
        .bind(job.id)
        .execute(s.db())
        .await?;
    if n.rows_affected() == 0 {
        return Ok(Json(json!({"job":null})));
    }
    Ok(Json(json!({"job":Job{status:"running".into(),updated_at:t,..job}})))
}
