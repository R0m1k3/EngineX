//! Inventaire et diagnostic sans bascule. Les essais externes passent par
//! un banc séparé. Aucun chemin d'exécutable ni URL fourni dans la requête.
use crate::{
    drivers, engine_api,
    error::{ApiError, ApiJson},
    presets,
    state::AppState,
    system,
};
use axum::{
    Json,
    extract::{Path, State},
};
use enginex_engine::{probe, update};
use serde::Deserialize;
use serde_json::{Value, json};

pub async fn list(State(s): State<AppState>) -> Result<Json<Value>, ApiError> {
    let (binary, origin) = system::current_bin(&s).await?;
    let loaded = presets::running(&s);
    let agent = crate::lab::available(&s).await?;
    let mut entries = Vec::new();
    for name in drivers::ENGINES {
        let local = match name {
            "llama.cpp" => Some(&binary),
            "maxwell" => Some(&s.config().maxwell_bin),
            _ => None,
        };
        let profiles = agent.iter().filter(|p| p.engine == name).collect::<Vec<_>>();
        let installed = local.map(|p| p.is_file());
        let running = loaded.as_ref().is_some_and(|p| p.engine == name)
            && matches!(
                s.supervisor().state(),
                enginex_engine::supervisor::EngineState::Ready { .. }
            );
        let status = match installed {
            Some(_) if running => "ready",
            Some(true) => "installed",
            Some(false) => "missing",
            None if profiles.is_empty() => "lab_offline",
            None => "lab_connected",
        };
        entries.push(
            json!({"name":name,"status":status,"installed":installed,"in_use":running,
            "sessions":installed==Some(true),"profiles":profiles,
            "check":local.map(|_|format!("/api/engines/{name}/check")),
            "lab":local.is_none().then_some("/api/engine/lab/jobs")}),
        );
    }
    let Json(versions) = engine_api::versions(State(s.clone())).await?;
    let jobs = crate::lab::recent(&s, 1).await?;
    Ok(Json(
        json!({"lab_jobs":jobs,"engines":entries,"versions":versions,"origin":origin,
        "loaded_preset":loaded.map(|p|p.id),"default_preset":presets::default_id(&s).await?,
        "harnesses":["codex","mini-swe-agent","openhands"]}),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Check {
    tag: Option<String>,
}

pub async fn check(
    State(s): State<AppState>,
    Path(driver): Path<String>,
    ApiJson(body): ApiJson<Check>,
) -> Result<Json<Value>, ApiError> {
    let (bin, expected) = match (driver.as_str(), body.tag.as_deref()) {
        ("llama.cpp", None) => (system::current_bin(&s).await?.0, None),
        ("llama.cpp", Some(tag)) if engine_api::valid_tag(tag) => {
            let build: String = sqlx::query_scalar("SELECT build FROM engine_versions WHERE tag=?")
                .bind(tag)
                .fetch_optional(s.db())
                .await?
                .ok_or(ApiError::NotFound)?;
            (engine_api::bin_of(&s, tag), Some(build))
        }
        ("maxwell", None) => (s.config().maxwell_bin.clone(), None),
        ("strata" | "ik_llama.cpp" | "qengine", None) => {
            return Err(ApiError::Invalid(
                "Utilisez le banc isolé avec un preset enregistré.".into(),
            ));
        }
        _ => return Err(ApiError::BadRequest),
    };
    if !bin.is_file() {
        return Err(ApiError::NotFound);
    }
    let _guard = s.0.probe_lock.try_lock().map_err(|_| ApiError::Busy)?;
    if !s.queue().is_idle()
        || crate::bridge::any_busy(&s)
        || s.0
            .engine_job
            .lock()
            .expect("job")
            .as_ref()
            .is_some_and(|j| !j.finished)
    {
        return Err(ApiError::Busy);
    }
    let gpus = engine_api::sample_gpus(&s).await.len();
    let result = if driver == "maxwell" {
        update::describe(&bin).await
    } else {
        update::test_engine(&bin, expected.as_deref(), gpus).await
    };
    let mut value: Value = serde_json::from_str(&engine_api::test_json(&result))?;
    value["engine"] = json!(driver);
    value["build"] = json!(result.ok().map(|r| r.build));
    value["expected_gpus"] = json!(gpus);
    if value["ok"] == true {
        let caps = probe::help(&bin)
            .await
            .map(|h| probe::caps(&h))
            .unwrap_or(enginex_engine::args::Caps::NONE);
        value["capabilities"] = json!({"fit":caps.fit,"moe":caps.moe,"spec":caps.spec,"reasoning_budget":caps.budget});
    }
    Ok(Json(value))
}
