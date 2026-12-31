//! Essai exclusif. Le candidat rend sa place au moteur précédent, sauf si
//! l'essai réussit et que la demande est de le garder en service.
use crate::{
    engine_api,
    error::{ApiError, ApiJson},
    presets::{self, PresetRow},
    state::{AppState, now},
    v1,
};
use axum::{
    Json,
    extract::{Path, State},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

struct Exclusive(AppState);
impl Drop for Exclusive {
    fn drop(&mut self) {
        self.0.0.trial.store(false, Ordering::SeqCst);
    }
}

pub(crate) async fn configuration(state: &AppState, p: &PresetRow) -> Result<Value, ApiError> {
    let (repo, file, sha, store): (String, String, String, Option<String>) =
        sqlx::query_as("SELECT repo,file,sha256,store FROM models WHERE id=?")
            .bind(p.model_id)
            .fetch_one(state.db())
            .await?;
    let tag = if let Some(v) = crate::native::version(crate::native::package(p)) {
        v.to_string()
    } else if p.engine == "maxwell" {
        "maxwell".to_string()
    } else {
        engine_api::active_tag(state).await?
    };
    let build: Option<String> = match p.engine.as_str() {
        "maxwell" => enginex_engine::update::describe(&state.config().maxwell_bin)
            .await
            .ok()
            .map(|r| r.build),
        "llama.cpp" => {
            sqlx::query_scalar("SELECT build FROM engine_versions WHERE tag=?")
                .bind(&tag)
                .fetch_optional(state.db())
                .await?
        }
        // Le partage inégal des experts tourne sur une bibliothèque à part.
        "qengine" => {
            let q = serde_json::from_str::<crate::drivers::Options>(&p.driver_options)?.qengine;
            q.share
                .and_then(|_| crate::native::version(crate::native::share::PACKAGE))
                .map(str::to_string)
                .or_else(|| Some(tag.clone()))
        }
        _ => Some(tag.clone()),
    };
    Ok(
        json!({"name":p.name,"id":p.id,"engine":p.engine,"revision":p.revision,"repo":repo,"file":file,"sha256":serde_json::from_str::<Value>(&sha)?,"store":store,"settings":serde_json::from_str::<Value>(&p.settings)?,"driver_options":serde_json::from_str::<Value>(&p.driver_options)?,"tag":tag,"build":build}),
    )
}

// Le superviseur vide le journal au prochain démarrage. Garder uniquement
// le diagnostic du candidat, sans les arguments ni les variables du processus.
fn candidate_failure(state: &AppState, id: i64, cause: String) -> String {
    use enginex_engine::supervisor::EngineState;
    let EngineState::Failed {
        preset_id, last_lines, ..
    } = state.supervisor().state()
    else {
        return cause;
    };
    if id != preset_id {
        return cause;
    }
    let reason = if cause == "llama-server s'est arrêté" {
        "Le moteur candidat s’est arrêté."
    } else {
        &cause
    };
    let masker = state.masker();
    let mut notes = last_lines
        .iter()
        .rev()
        .filter(|s| !s.starts_with("[enginex]") && !s.starts_with("env:") && !s.starts_with("argv:"))
        .filter(|s| {
            let line = s.to_ascii_lowercase();
            [
                "error",
                "not enough",
                "cannot",
                "failed",
                "not supported",
                "not fit",
                "insufficient",
                "requires",
                "out of memory",
                "mistral5:",
                "ncx:",
                "exception",
                "not found",
                "unsupported",
            ]
            .iter()
            .any(|k| line.contains(k))
        })
        .take(4)
        .map(|s| masker.mask(s).chars().take(360).collect::<String>())
        .collect::<Vec<_>>();
    notes.reverse();
    notes.insert(0, reason.to_owned());
    notes.join("\n")
}

/// Vitesse d'un moteur local, pour comparer les presets entre eux. Une mesure
/// refusée ne change pas le verdict des contrôles ; un moteur mort, si.
async fn add_speed(state: &AppState, active: v1::Active, result: &mut Value) -> Result<(), String> {
    use enginex_engine::supervisor::EngineState;
    let sample = crate::speedtest::sample(state, active, 2048, 128);
    if let Ok(Ok((_, speed))) = tokio::time::timeout(Duration::from_secs(180), sample).await {
        for key in [
            "prompt_per_second",
            "predicted_per_second",
            "draft_n",
            "draft_n_accepted",
        ] {
            result[key] = speed[key].clone();
        }
        return Ok(());
    }
    let mut rx = state.supervisor().subscribe();
    let stopped = rx.wait_for(|s| !matches!(s, EngineState::Ready { .. }));
    if tokio::time::timeout(Duration::from_secs(1), stopped).await.is_ok() {
        return Err("Le moteur s’est arrêté pendant la mesure de vitesse.".into());
    }
    Ok(())
}

async fn restore(state: &AppState, old: PresetRow, epoch: u64) -> Result<(), String> {
    let id = old.id;
    for attempt in 0..2 {
        if state.0.stop_pending.load(Ordering::SeqCst) || epoch != *state.0.stop_epoch.borrow() {
            return Err("Arrêt demandé".into());
        }
        engine_api::launch_row(state, old.clone())
            .await
            .map_err(engine_api::launch_error)?;
        let result = engine_api::activation_result(state, id).await;
        if attempt > 0 || result.as_ref().err().map(String::as_str) != Some("VRAM insuffisante") {
            return result;
        }
        tracing::warn!("VRAM indisponible au retour de l’essai, nouvelle mesure et reprise du preset {id}");
        let mut stop = state.0.stop_epoch.subscribe();
        tokio::select! {_=stop.changed()=>return Err("Arrêt demandé".into()),_=tokio::time::sleep(Duration::from_secs(5))=>{}}
    }
    unreachable!()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TryBody {
    /// Essai réussi : garder ce preset en service. Un gros modèle met un quart
    /// d'heure à se charger, le rendre puis le reprendre coûterait deux
    /// chargements de plus.
    #[serde(default)]
    keep: bool,
}

pub async fn start(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    ApiJson(b): ApiJson<TryBody>,
) -> Result<Json<Value>, ApiError> {
    let mut stop = state.0.stop_epoch.subscribe();
    let mut cancel = state.0.cancel_trial.subscribe();
    let epoch = *stop.borrow();
    let _admit = state.0.admissions.lock().await;
    let p = presets::preset(&state, id).await?;
    let native = crate::native::trial_ready(&state, &p);
    if !native {
        p.usable()?;
    }
    if state.0.trial.swap(true, Ordering::SeqCst) {
        return Err(ApiError::Busy);
    }
    let exclusive = Exclusive(state.clone());
    if !state.queue().is_idle()
        || crate::bridge::any_busy(&state)
        || sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM bench_runs WHERE status='running')")
            .fetch_one(state.db())
            .await?
    {
        return Err(ApiError::Busy);
    }
    let initial = match state.supervisor().state() {
        enginex_engine::supervisor::EngineState::Stopped => None,
        enginex_engine::supervisor::EngineState::Ready { .. } => {
            Some(presets::running(&state).ok_or(ApiError::EngineNotReady)?)
        }
        _ => return Err(ApiError::EngineNotReady),
    };
    let job = engine_api::begin_job(&state, "trial", &id.to_string())?;
    let config = configuration(&state, &p).await?;
    let trial:i64=sqlx::query_scalar("INSERT INTO engine_trials(created_at,configuration,initial_id,epoch,status) VALUES(?,?,?,?,'running') RETURNING id")
        .bind(now()).bind(config.to_string()).bind(initial.as_ref().map(|p|p.id)).bind(epoch as i64).fetch_one(state.db()).await?;
    drop(_admit);
    tokio::spawn(async move {
        let _job = job;
        let _exclusive = exclusive;
        let started = Instant::now();
        let gate = engine_api::take_gate(&state).await;
        let mut prepared = false;
        let attempt = async {
            if epoch != *state.0.stop_epoch.borrow() {
                return Err("Arrêt demandé".to_owned());
            }
            engine_api::launch_candidate(&state, p)
                .await
                .map_err(engine_api::launch_error)?;
            prepared = true;
            engine_api::activation_result(&state, id).await.map_err(|cause| {
                if native {
                    candidate_failure(&state, id, cause)
                } else {
                    cause
                }
            })?;
            let load_ms = started.elapsed().as_millis() as u64;
            let gpus = engine_api::sample_gpus(&state).await;
            engine_api::wait_probe(&state).await;
            let probe = state
                .0
                .probe
                .lock()
                .expect("sonde")
                .clone()
                .filter(|p| p.preset_id == id);
            drop(gate);
            let active = v1::active(&state)
                .await
                .map_err(|e| e.message)?
                .ok_or("Moteur indisponible")?;
            let (served, asked) = (probe.as_ref().and_then(|p| p.n_ctx), active.settings.ctx);
            if native && let Some(served) = served.filter(|n| *n < asked) {
                return Err(format!(
                    "Le moteur ne sert que {served} jetons de contexte sur les {asked} demandés, faute de place."
                ));
            }
            let mut result = if native {
                let mut checks = crate::native::exercise(&state, &active.name).await?;
                add_speed(&state, active, &mut checks)
                    .await
                    .map_err(|cause| candidate_failure(&state, id, cause))?;
                checks
            } else {
                let (_, mut result) = crate::speedtest::sample(&state, active, 2048, 128)
                    .await
                    .map_err(|e| e.to_string())?;
                result["tools_ok"] = json!(probe.as_ref().and_then(|p| p.tools_ok));
                result
            };
            result["load_ms"] = json!(load_ms);
            result["gpus"] = json!(gpus);
            result["n_ctx"] = json!(served);
            result["fallback"] = json!(state.supervisor().fell_back());
            Ok::<_, String>(result)
        };
        let mut outcome = tokio::select! {
            biased;
            _=stop.changed()=>Err("Arrêt demandé".into()),
            _=cancel.changed()=>Err("Essai annulé".into()),
            result=tokio::time::timeout(Duration::from_secs(3000),attempt)=>result.unwrap_or_else(|_|Err("Délai dépassé".into()))
        };
        let _gate = engine_api::take_gate(&state).await;
        // Conserver les mesures si seul le retour échoue. La qualification
        // exige toujours un essai terminé avec le statut « done ».
        let measures = outcome.as_ref().ok().map(Value::to_string);
        if b.keep
            && outcome.is_ok()
            && let Err(reason) = presets::keep_candidate(&state, id, epoch).await
        {
            outcome = Err(reason);
        }
        let kept = b.keep && outcome.is_ok();
        if !kept && (prepared || state.supervisor().state().preset_id() != initial.as_ref().map(|p| p.id)) {
            if !state.supervisor().stop(true).await {
                outcome = Err("Arrêt du candidat non confirmé".into())
            } else if let Some(old) = initial
                && epoch == *state.0.stop_epoch.borrow()
            {
                let previous_id = old.id;
                let restored = restore(&state, old, epoch).await;
                if let Err(reason) = restored {
                    let failure = outcome.err().map(|e| format!("{e} ")).unwrap_or_default();
                    outcome = Err(format!(
                        "{failure}Impossible de rétablir le preset n° {previous_id}. {reason}"
                    ));
                }
            }
        }
        let status = if outcome.is_ok() { "done" } else { "failed" };
        let saved = sqlx::query("UPDATE engine_trials SET status=?,finished_at=?,result=?,error=? WHERE id=?")
            .bind(status)
            .bind(now())
            .bind(measures)
            .bind(outcome.as_ref().err())
            .bind(trial)
            .execute(state.db())
            .await;
        if kept
            && native
            && saved.is_ok()
            && let Some(p) = state.0.probe.lock().expect("sonde").as_mut()
        {
            // La sonde a répondu avant que l'essai ne valide les outils.
            p.tools_ok = Some(true);
        }
        let done = if kept {
            "Essai réussi, preset en service"
        } else {
            "Essai terminé"
        };
        engine_api::end_job(
            &state,
            saved.map_err(|e| e.to_string()).and(outcome.map(|_| done.into())),
        );
    });
    Ok(Json(json!({"id":trial})))
}

pub async fn cancel(State(s): State<AppState>) -> Json<Value> {
    s.0.cancel_trial.send_modify(|e| *e += 1);
    Json(json!({"ok":true}))
}

pub async fn list(State(s): State<AppState>) -> Result<Json<Value>, ApiError> {
    let rows:Vec<String>=sqlx::query_scalar("SELECT json_object('id',id,'created_at',created_at,'finished_at',finished_at,'configuration',json(configuration),'status',status,'result',json(result),'error',error) FROM engine_trials ORDER BY id DESC LIMIT 100").fetch_all(s.db()).await?;
    Ok(Json(Value::Array(
        rows.into_iter()
            .map(|s| serde_json::from_str(&s))
            .collect::<Result<_, _>>()?,
    )))
}
