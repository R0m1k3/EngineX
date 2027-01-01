//! Moteur : lancement du preset actif, état, logs, versions de llama.cpp
//! (vérifier, installer, utiliser, revenir à la précédente).

use std::{
    path::{Path, PathBuf},
    sync::{LazyLock, atomic::Ordering},
    time::Duration,
};

use axum::{
    Json,
    extract::{Path as UrlPath, Query, State},
};
use enginex_engine::{
    args::{Caps, DraftKind, Launch, PresetSettings, build_argv, fallback_argv, launch_env},
    oci::{Release, UpdateError},
    probe,
    resolve::{IMAGE_TAG, Origin, installed_bin},
    supervisor::{EngineState, LaunchSpec},
    update::{self, TestReport},
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::OwnedRwLockWriteGuard;

use crate::{
    error::{ApiError, ApiJson},
    models::{self, model_path},
    presets,
    state::{AppState, EngineProbe, LOAD_LIMIT, now},
    system::{current_bin, reset_cache, set_setting, setting},
};

/// Variante suivie des images llama.cpp.
pub const VARIANT: &str = "server-cuda";

static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(image|server-cuda-b[0-9]+)$").expect("motif"));

/// Installation ou bascule de moteur (la dernière reste visible une fois finie).
#[derive(Clone, Debug, Serialize)]
pub struct JobState {
    #[serde(skip)]
    owner: std::sync::Arc<()>,
    pub kind: &'static str,
    pub tag: String,
    /// `kind` : `install`, `use`, `rollback`, `auto_update`, `activate`,
    /// `stop`, `delete`. `step` : `download`, `test`, `wait_requests` (attente
    /// de la fin des requêtes /v1), `loading`, `done`, `failed`.
    pub step: &'static str,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub finished: bool,
    pub error: Option<String>,
    pub message: Option<String>,
}

pub(crate) fn set_job(state: &AppState, f: impl FnOnce(&mut JobState)) {
    if let Some(j) = state.0.engine_job.lock().expect("job").as_mut() {
        f(j);
    }
}

pub(crate) struct Reservation(AppState, std::sync::Arc<()>);
impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(j) = self.0.0.engine_job.lock().expect("job").as_mut()
            && !j.finished
            && std::sync::Arc::ptr_eq(&j.owner, &self.1)
        {
            j.finished = true;
            j.step = "failed";
            j.error = Some("Opération interrompue.".into());
        }
    }
}

/// Réserve le créneau de tâche (409 si une tâche tourne déjà). Toujours
/// avant la porte de service, jamais l'inverse.
pub(crate) fn begin_job(state: &AppState, kind: &'static str, tag: &str) -> Result<Reservation, ApiError> {
    if kind != "stop" && state.0.stop_pending.load(Ordering::SeqCst) {
        return Err(ApiError::JobRunning);
    }
    let mut g = state.0.engine_job.lock().expect("job");
    if g.as_ref().is_some_and(|j| !j.finished) {
        return Err(ApiError::JobRunning);
    }
    let owner = std::sync::Arc::new(());
    *g = Some(JobState {
        owner: owner.clone(),
        kind,
        tag: tag.to_string(),
        step: "test",
        done_bytes: 0,
        total_bytes: 0,
        finished: false,
        error: None,
        message: None,
    });
    Ok(Reservation(state.clone(), owner))
}

pub(crate) fn end_job(state: &AppState, res: Result<String, String>) {
    set_job(state, |j| {
        j.finished = true;
        match res {
            Ok(m) => {
                j.step = "done";
                j.message = Some(m);
            }
            Err(e) => {
                j.step = "failed";
                j.error = Some(e);
            }
        }
    });
}

/// Prend la porte de service en écriture (étape `wait_requests` tant que des
/// requêtes /v1 sont en cours).
pub(crate) async fn take_gate(state: &AppState) -> OwnedRwLockWriteGuard<()> {
    set_job(state, |j| j.step = "wait_requests");
    let g = state.serve_gate().clone().write_owned().await;
    set_job(state, |j| j.step = "loading");
    g
}

// ---- Lancement ----

/// Ne retenir un relevé comme consommation des autres programmes que si
/// le moteur est resté arrêté pendant toute la sonde (y compris un redémarrage rapide).
pub(crate) async fn sample_gpus(state: &AppState) -> Vec<probe::Gpu> {
    let rx = state.supervisor().subscribe();
    let idle = matches!(*rx.borrow(), EngineState::Stopped | EngineState::Failed { .. });
    let gpus = probe::read_gpus(&state.config().nvidia_smi).await.unwrap_or_default();
    if idle && !gpus.is_empty() && matches!(rx.has_changed(), Ok(false)) {
        let used = gpus.iter().map(|g| g.used_mib.max(0) as u64).collect();
        *state.0.vram_others.lock().expect("vram") = Some((now(), used));
    }
    gpus
}

/// Un moteur resté chargé pendant une mise à jour n'est pas un autre programme : c'est le
/// relevé d'avant son lancement qui compte.
pub async fn measure_vram_others(state: &AppState) {
    match state.supervisor().vram_before().await {
        Some(used) => {
            let used = used.into_iter().map(|u| u.max(0) as u64).collect();
            *state.0.vram_others.lock().expect("vram") = Some((now(), used));
        }
        None => {
            sample_gpus(state).await;
        }
    }
}

/// Contexte à annoncer aux clients (Codex) : celui que llama-server a
/// réellement chargé (`/props`), `--fit` pouvant le réduire quand la VRAM
/// manque ; le contexte du preset tant que la sonde n'a pas répondu.
pub fn effective_ctx(state: &AppState, preset_id: i64, preset_ctx: u64) -> u64 {
    let probed = state
        .0
        .probe
        .lock()
        .expect("sonde")
        .as_ref()
        .filter(|p| p.preset_id == preset_id)
        .and_then(|p| p.n_ctx)
        .filter(|n| *n > 0);
    probed.map_or(preset_ctx, |n| n.min(preset_ctx))
}

/// Lance le preset `id` avec le moteur courant (arrête l'éventuel précédent).
pub async fn launch(state: &AppState, id: i64) -> Result<(), ApiError> {
    let p = presets::preset(state, id).await?;
    launch_row(state, p).await
}

pub(crate) async fn launch_row(state: &AppState, p: presets::PresetRow) -> Result<(), ApiError> {
    launch_inner(state, p, false).await
}

pub(crate) async fn launch_candidate(state: &AppState, p: presets::PresetRow) -> Result<(), ApiError> {
    if !state.0.trial.load(Ordering::SeqCst) {
        return Err(ApiError::Busy);
    }
    launch_inner(state, p, true).await
}

async fn launch_inner(state: &AppState, p: presets::PresetRow, candidate: bool) -> Result<(), ApiError> {
    let native = crate::native::trial_ready(state, &p);
    if !native || !candidate {
        crate::native::allowed(state, &p).await?;
    }
    let id = p.id;
    let s: PresetSettings = serde_json::from_str(&p.settings)?;
    let epoch = *state.0.stop_epoch.borrow();
    let m = models::model(state, p.model_id).await?;
    let borrowed = crate::native::borrowed(state, &p).await?;
    if state.0.stores.moving(m.id) || borrowed.is_some_and(|id| state.0.stores.moving(id)) {
        return Err(ApiError::Invalid(format!("{} est en cours de déplacement.", m.label())));
    }
    let dir = m.root(state)?;
    let model = model_path(&dir, &m.repo, &m.file)?;
    let (spec, parallel) = if native {
        if !model.is_file() {
            return Err(ApiError::Invalid("Modèle absent.".into()));
        }
        (
            crate::native::spec(state, &p, &model, m.size_bytes.max(1) as u64, &s).await?,
            1,
        )
    } else {
        let mmproj = match (&m.mmproj, s.mmproj) {
            (Some(f), true) => Some(model_path(&dir, &m.repo, f)?),
            _ => None,
        };
        let meta: enginex_hub::gguf::GgufMeta = serde_json::from_str(&m.meta)?;
        // Petit modèle brouillon : son fichier, et sa taille ajoutée à la marge
        // de `--fit` (qui ne compte que le modèle principal), répartie par carte.
        let mut dflash = false;
        let (draft, draft_bytes) = match (s.spec.draft, s.spec.draft_model_id) {
            (DraftKind::Mtp, Some(did)) => {
                let d = models::model(state, did).await?;
                if !presets::compatible_mtp(&m, &d)? || state.0.stores.moving(did) {
                    return Err(ApiError::Invalid(
                        "Fichier MTP incompatible ou en cours de déplacement.".into(),
                    ));
                }
                (
                    Some(model_path(&d.root(state)?, &d.repo, &d.file)?),
                    d.size_bytes.max(0) as u64,
                )
            }
            (DraftKind::Model, Some(did)) if did != m.id => match models::model(state, did).await {
                Ok(d) if !state.0.stores.moving(did) => {
                    dflash = serde_json::from_str::<enginex_hub::gguf::GgufMeta>(&d.meta)?.is_dflash();
                    (
                        Some(model_path(&d.root(state)?, &d.repo, &d.file)?),
                        d.size_bytes.max(0) as u64,
                    )
                }
                Ok(_) => {
                    tracing::warn!("preset {id} : modèle brouillon {did} en cours de déplacement, ignoré");
                    (None, 0)
                }
                Err(_) => {
                    tracing::warn!("preset {id} : modèle brouillon {did} introuvable, ignoré");
                    (None, 0)
                }
            },
            _ => (None, 0),
        };
        let bin = match engine_for_arch(state, &meta.arch) {
            Some(b) => {
                if !b.exists() {
                    tracing::error!(
                        "preset {id} : architecture {} : moteur {} absent",
                        meta.arch,
                        b.display()
                    );
                }
                b
            }
            None => current_bin(state).await?.0,
        };
        let caps = probe::help(&bin).await.map(|h| probe::caps(&h)).unwrap_or(Caps::NONE);
        // Brouillon que ce moteur ne sait pas lancer : ni marge, ni fichier.
        let (draft, draft_bytes) = if dflash && !caps.dflash {
            tracing::warn!("preset {id} : brouillon DFlash demandé mais moteur trop ancien, ignoré");
            (None, 0)
        } else {
            (draft, draft_bytes)
        };
        let gpus = s.cuda_devices(sample_gpus(state).await.len()).len();
        let n_gpus = gpus.max(1) as u64;
        let extra_margin_mib = if draft_bytes > 0 {
            (draft_bytes >> 20).div_ceil(n_gpus) + 256
        } else {
            0
        };
        // Projecteur de vision : chargé après le modèle, sur la première carte,
        // hors du calcul de `--fit` ; on lui garde sa taille + ses tampons de
        // préchauffage (une image de taille maximale).
        let mmproj_margin_mib = match &mmproj {
            Some(f) if gpus > 0 => {
                let bytes = tokio::fs::metadata(f).await.map(|m| m.len()).unwrap_or(0);
                (bytes >> 20) + enginex_hub::fit::MMPROJ_COMPUTE_MIB
            }
            _ => 0,
        };
        let has_mtp = meta.has_mtp() || (s.spec.draft == DraftKind::Mtp && draft.is_some());
        if s.spec.draft == DraftKind::Mtp && !(has_mtp && caps.spec) {
            tracing::warn!("preset {id} : MTP demandé mais indisponible (modèle ou moteur), ignoré");
        }
        let l = Launch {
            model: &model,
            mmproj: mmproj.as_deref(),
            draft: draft.as_deref(),
            dflash,
            has_mtp,
            engram: meta.engram_bytes.is_some(),
            port: state.config().llama_port,
            caps,
            extra_margin_mib,
            mmproj_margin_mib,
            gpus,
        };
        let argv = build_argv(&s, &l);
        let fallback_argv = fallback_argv(&s, &l);
        let env = launch_env(&s, &l, gpus);
        if !model.is_file() || mmproj.as_ref().is_some_and(|p| !p.is_file()) || !bin.is_file() {
            return Err(ApiError::Invalid(
                "Fichier du modèle, projecteur ou moteur absent.".into(),
            ));
        }
        (
            LaunchSpec {
                isolated_dir: None,
                bin,
                argv,
                // L'engram reste sur disque : hors de la progression du chargement.
                model_bytes: meta.gpu_weights(m.size_bytes.max(0) as u64).max(1),
                preset_id: id,
                env,
                fallback_argv,
            },
            s.parallel,
        )
    };
    if state.0.stop_pending.load(Ordering::SeqCst) || epoch != *state.0.stop_epoch.borrow() {
        return Err(ApiError::EngineNotReady);
    }
    *state.0.probe.lock().expect("sonde") = None;
    // Un moteur natif peut lire ses propres poids plutôt que le GGUF.
    let own = spec.argv.iter().position(|a| a == "--model");
    let weights = own
        .and_then(|i| spec.argv.get(i + 1))
        .map_or(model.as_path(), Path::new);
    *state.0.weights_disk.lock().expect("disque") = disk_of(weights);
    state
        .supervisor()
        .start_if(spec, || {
            !state.0.stop_pending.load(Ordering::SeqCst) && epoch == *state.0.stop_epoch.borrow()
        })
        .await
        .map_err(|e| {
            if e == enginex_engine::supervisor::PORT_BUSY {
                ApiError::EngineStopped(e)
            } else {
                ApiError::Internal(anyhow::anyhow!(e))
            }
        })?;
    *state.0.loaded.lock().expect("preset") = Some(p);
    state.0.reload.store(false, Ordering::SeqCst);
    state.queue().note_launch(id, parallel);
    Ok(())
}

/// Disque où se trouve `path` (`None` s'il n'existe pas).
pub(crate) fn disk_of(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| m.dev())
}

/// Un modèle se charge depuis ce disque. Deux flux sur un même disque dur se
/// ralentissent de plus de moitié (mesuré : 26 % → 12 % en cinq minutes).
pub(crate) fn loading_from(state: &AppState, disk: Option<u64>) -> bool {
    matches!(state.supervisor().state(), EngineState::Starting { .. })
        && disk.is_some()
        && *state.0.weights_disk.lock().expect("disque") == disk
}

/// Attend la fin du chargement : `true` si prêt.
pub(crate) async fn wait_loaded(state: &AppState) -> bool {
    let mut rx = state.supervisor().subscribe();
    let mut stopped = state.0.stop_epoch.subscribe();
    if state.0.stop_pending.load(Ordering::SeqCst) {
        return false;
    }
    let wait = tokio::time::timeout(
        LOAD_LIMIT + Duration::from_secs(30),
        rx.wait_for(|s| {
            matches!(
                s,
                EngineState::Ready { .. } | EngineState::Failed { .. } | EngineState::Stopped
            )
        }),
    );
    let r = tokio::select! {r=wait=>r,_=stopped.changed()=>return false};
    matches!(r, Ok(Ok(s)) if matches!(*s, EngineState::Ready { .. }))
}

pub(crate) fn launch_error(error: ApiError) -> String {
    match error {
        ApiError::Invalid(reason) | ApiError::EngineStopped(reason) => reason,
        other => other.to_string(),
    }
}

/// Même verdict pour la reprise au démarrage et le chargement à la demande.
pub(crate) async fn activation_result(state: &AppState, id: i64) -> Result<(), String> {
    let ready = wait_loaded(state).await;
    match state.supervisor().state() {
        EngineState::Ready { preset_id, .. } if ready && preset_id == id => Ok(()),
        EngineState::Failed { preset_id, cause, .. } if preset_id == id => Err(cause),
        _ if state.0.stop_pending.load(Ordering::SeqCst) => Err("Arrêt demandé".into()),
        EngineState::Starting { .. } => Err("Délai de chargement dépassé.".into()),
        _ => Err("Chargement interrompu.".into()),
    }
}

/// Suit l'état du moteur : sondes à `ready`, VRAM des autres à l'arrêt.
fn watch_engine(state: &AppState) {
    let s = state.clone();
    let mut rx = state.supervisor().subscribe();
    tokio::spawn(async move {
        while rx.changed().await.is_ok() {
            let st = rx.borrow_and_update().clone();
            match st {
                EngineState::Ready { preset_id, .. } => {
                    let port = s.config().llama_port;
                    let props = probe::props(&s.0.http, port).await.ok();
                    let tools = match presets::running(&s) {
                        Some(p) if crate::native::version(&p.engine).is_some() => {
                            crate::native::qualified(&s, &p).await.ok().filter(|ok| *ok)
                        }
                        _ => probe::tools_probe(&s.0.http, port).await.ok(),
                    };
                    let n_ctx = props
                        .as_ref()
                        .and_then(|p| p.pointer("/default_generation_settings/n_ctx")?.as_u64());
                    let build = props
                        .as_ref()
                        .and_then(|p| p.get("build_info")?.as_str().map(str::to_string));
                    let effort_levels: Vec<String> = props
                        .as_ref()
                        .and_then(|p| {
                            p.pointer("/chat_template_caps/reasoning_effort_levels")?
                                .as_array()
                                .cloned()
                        })
                        .unwrap_or_default()
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect();
                    // Les moteurs complémentaires ont leurs propres règles (`native`).
                    let head = match presets::running(&s) {
                        Some(p) if crate::native::version(&p.engine).is_none() => {
                            probe::head_probe(&s.0.http, port, &effort_levels).await.ok()
                        }
                        _ => None,
                    };
                    if rx.has_changed().unwrap_or(true) {
                        continue;
                    }
                    *s.0.probe.lock().expect("sonde") = Some(EngineProbe {
                        preset_id,
                        n_ctx,
                        tools_ok: tools,
                        build,
                        effort_levels,
                        head: head.unwrap_or_default(),
                    });
                    if let Some(p) = presets::running(&s) {
                        let s = s.clone();
                        tokio::spawn(async move { crate::native::copy::make(&s, crate::native::package(&p)).await });
                    }
                }
                EngineState::Stopped => measure_vram_others(&s).await,
                EngineState::Failed { cause, .. } => crate::feed::emit(
                    &s,
                    crate::feed::Note::new("engine", "error", "Le moteur a échoué")
                        .body(cause)
                        .link("#models"),
                ),
                _ => {}
            }
        }
    });
}

fn mtime(p: &Path) -> i64 {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub(crate) fn test_json(r: &Result<TestReport, UpdateError>) -> String {
    let v = match r {
        Ok(t) => json!({"ok": true, "code": null, "message": null, "gpus": t.gpus, "has_fit": t.has_fit, "at": now()}),
        Err(e) => json!({"ok": false, "code": e.code(), "message": e.to_string(), "at": now()}),
    };
    v.to_string()
}

async fn record_version(state: &AppState, tag: &str, build: &str, bin: &Path, test: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO engine_versions (tag, build, path, bin_mtime, installed_at, last_test) VALUES (?, ?, ?, ?, ?, ?) \
         ON CONFLICT(tag) DO UPDATE SET build = excluded.build, path = excluded.path, \
         bin_mtime = excluded.bin_mtime, last_test = excluded.last_test",
    )
    .bind(tag)
    .bind(build)
    .bind(bin.display().to_string())
    .bind(mtime(bin))
    .bind(now())
    .bind(test)
    .execute(&state.0.db)
    .await
    .map(|_| ())
}

/// Au lancement d'EngineX : build de l'image relu, moteur actif testé s'il a
/// changé (sinon secours), puis relance du preset actif. Resté chargé pendant une mise à
/// jour, il n'est relancé que si son lancement a changé.
pub async fn boot(state: &AppState) -> anyhow::Result<()> {
    watch_engine(state);
    let cfg = state.config().clone();
    let image = update::describe(&cfg.image_bin).await;
    if let Ok(r) = &image {
        record_version(state, IMAGE_TAG, &r.build, &cfg.image_bin, &test_json(&image)).await?;
    }
    let (bin, origin) = current_bin(state).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    match origin {
        Origin::Active(tag) => {
            let row: Option<(String, i64, Option<String>)> =
                sqlx::query_as("SELECT build, bin_mtime, last_test FROM engine_versions WHERE tag = ?")
                    .bind(&tag)
                    .fetch_optional(&state.0.db)
                    .await?;
            let tested_ok = row.as_ref().is_some_and(|(_, m, t)| {
                *m == mtime(&bin)
                    && t.as_deref()
                        .and_then(|t| serde_json::from_str::<Value>(t).ok())
                        .is_some_and(|v| v["ok"] == true)
            });
            if !tested_ok {
                let gpus = probe::read_gpus(&cfg.nvidia_smi).await.map(|g| g.len()).unwrap_or(0);
                let build = row.as_ref().map(|(b, _, _)| b.clone());
                let res = update::test_engine(&bin, build.as_deref(), gpus).await;
                let b = res
                    .as_ref()
                    .map(|r| r.build.clone())
                    .unwrap_or_else(|_| build.clone().unwrap_or_default());
                record_version(state, &tag, &b, &bin, &test_json(&res)).await?;
                if let Err(e) = res {
                    tracing::warn!("moteur {tag} refusé au lancement ({e}) : moteur de secours (image)");
                    state.0.fallback.store(true, Ordering::SeqCst);
                }
            }
        }
        Origin::Image => {
            // engine.active absent sur le disque : secours si un tag était choisi.
            if setting(state, "engine.active").await?.is_some_and(|t| t != IMAGE_TAG) {
                state.0.fallback.store(true, Ordering::SeqCst);
            }
        }
        Origin::Env => {}
    }
    if sqlx::query("UPDATE engine_trials SET status='interrupted',finished_at=?,error='Serveur redémarré. Vérifiez le moteur avant de recharger.' WHERE status='running'").bind(now()).execute(state.db()).await?.rows_affected()>0 {
        set_setting(state,"preset.active",None).await?;
        state.supervisor().stop_unclaimed().await;
        return Ok(());
    }
    if let Some(epoch) = setting(state, "engine.stop_epoch").await? {
        state.0.stop_epoch.send_replace(epoch.parse()?);
    }
    let active = presets::active_id(state).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    if active.is_none() {
        state.supervisor().stop_unclaimed().await;
    }
    if let Some(id) = active {
        let reservation = begin_job(state, "activate", &id.to_string())?;
        // Chargement en fond, porte prise : le serveur démarre tout de suite et
        // les requêtes /v1 attendent la fin du chargement.
        let gate = take_gate(state).await;
        let s = state.clone();
        tokio::spawn(async move {
            let _job = reservation;
            let _gate = gate;
            let result = match launch(&s, id).await {
                Ok(()) => activation_result(&s, id)
                    .await
                    .map(|()| format!("Preset n° {id} chargé")),
                Err(e) => Err(launch_error(e)),
            };
            if let Err(e) = &result {
                tracing::warn!("relance du preset {id} : {e}");
                s.supervisor().stop_unclaimed().await;
            }
            end_job(&s, result);
        });
    }
    Ok(())
}

// ---- Routes : état ----

pub async fn engine(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let st = state.supervisor().state();
    let (bin, origin) = current_bin(&state).await?;
    let fallback = state.0.fallback.load(Ordering::SeqCst) && state.config().llama_bin.is_none();
    let origin = match origin {
        Origin::Env => "env",
        Origin::Active(_) => "active",
        Origin::Image if fallback => "secours",
        Origin::Image => "image",
    };
    let gpus = probe::read_gpus_cached(&state.config().nvidia_smi)
        .await
        .unwrap_or_default();
    let loaded = presets::running(&state);
    let driver = loaded.as_ref().map(|p| p.engine.as_str()).unwrap_or("llama.cpp");
    let help = match driver {
        "maxwell" => probe::help(&state.config().maxwell_bin).await.ok(),
        "llama.cpp" => probe::help(&bin).await.ok(),
        _ => None,
    };
    let probe = state
        .0
        .probe
        .lock()
        .expect("sonde")
        .clone()
        .filter(|p| Some(p.preset_id) == st.preset_id());
    let tag = active_tag(&state).await?;
    let build: Option<String> = sqlx::query_scalar("SELECT build FROM engine_versions WHERE tag = ?")
        .bind(if origin == "active" { tag.as_str() } else { IMAGE_TAG })
        .fetch_optional(&state.0.db)
        .await?;
    let build = match driver {
        "maxwell" => probe.as_ref().and_then(|p| p.build.clone()),
        "llama.cpp" => build,
        _ => loaded
            .as_ref()
            .and_then(|p| crate::native::version(crate::native::package(p)))
            .map(str::to_owned),
    };
    let has_fit = help.as_deref().is_some_and(probe::has_fit);
    let others = if matches!(st, EngineState::Stopped | EngineState::Failed { .. }) && !gpus.is_empty() {
        Some((now(), gpus.iter().map(|g| g.used_mib.max(0) as u64).collect()))
    } else {
        state.0.vram_others.lock().expect("vram").clone()
    };
    Ok(Json(json!({
        "state": st,
        "preset_id":st.preset_id(),
        "loaded":presets::running(&state).filter(|_| matches!(st,EngineState::Ready{..})).map(|p|json!({"id":p.id,"name":p.name,"revision":p.revision,"engine":p.engine})),
        "trial":state.0.trial.load(Ordering::SeqCst),
        "reload_needed":state.0.reload.load(Ordering::SeqCst),
        "gpus": gpus,
        "tools_ok": probe.as_ref().and_then(|p| p.tools_ok),
        "n_ctx": probe.as_ref().and_then(|p| p.n_ctx),
        "build": build,
        "origin": origin,
        "has_fit": has_fit,
        "vram_others": others.as_ref().map(|(_, v)| v.clone()),
        "measured_at": others.map(|(t, _)| t),
        "ram_available_mib": crate::system::available_ram_mib().await,
        "caps": help.as_deref().map(|h| {
            let c = probe::caps(h);
            json!({"fit": c.fit, "spec": c.spec, "moe": c.moe, "budget": c.budget, "dflash": c.dflash})
        }),
        "last_gen": state.0.last_gen.lock().expect("stats").clone(),
        "spec_fallback": state.supervisor().fell_back().map(|(preset_id, why)| json!({"preset_id": preset_id, "why": why})),
        "auto_update": crate::autoupdate::enabled(&state).await,
        "pending": crate::autoupdate::pending(&state).await,
        "auto_last": crate::autoupdate::auto_last(&state).await,
        "skipped": crate::autoupdate::skipped(&state).await,
    })))
}

/// `POST /api/engine/force` : la tâche en attente de la fin des requêtes
/// (`wait_requests`) les interrompt et passe tout de suite. Les tours
/// concernés finissent en erreur.
pub async fn force(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let waiting = state
        .0
        .engine_job
        .lock()
        .expect("job")
        .as_ref()
        .is_some_and(|j| !j.finished && j.step == "wait_requests");
    if !waiting {
        return Err(ApiError::Invalid("aucune tâche n'attend la fin des requêtes".into()));
    }
    tracing::info!("tâche moteur forcée : requêtes /v1 en cours interrompues");
    state.abort_v1();
    Ok(Json(json!({ "ok": true })))
}

/// Arrêt du moteur : tâche en fond qui attend la fin des requêtes en cours.
pub async fn stop(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let command = state.0.command.lock().await;
        state.0.stop_pending.store(true, Ordering::SeqCst);
        state.0.stop_epoch.send_modify(|e| *e += 1);
        state.abort_v1();
        let epoch = *state.0.stop_epoch.borrow();
        let record=async {
            let mut db=state.db().begin().await?;
            sqlx::query("DELETE FROM settings WHERE key='preset.active'").execute(&mut *db).await?;
            sqlx::query("INSERT INTO settings(key,value) VALUES('engine.stop_epoch',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value").bind(epoch.to_string()).execute(&mut *db).await?;
            db.commit().await
        }.await;
        let saved = record.is_ok();
        let _ = tx.send(record);
        drop(command);
        let _job = loop {
            if let Ok(job) = begin_job(&state, "stop", "") {
                break job;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let _gate = take_gate(&state).await;
        let exited = state.supervisor().stop(false).await;
        if exited && saved && epoch == *state.0.stop_epoch.borrow() {
            state.0.stop_pending.store(false, Ordering::SeqCst)
        }
        end_job(
            &state,
            if exited && saved {
                Ok("Moteur arrêté".into())
            } else {
                Err("Arrêt ou enregistrement non confirmé. Réessayez l’arrêt.".into())
            },
        );
    });
    rx.await.map_err(anyhow::Error::from)??;
    Ok(Json(json!({"started":true})))
}

#[derive(Deserialize)]
pub struct LogsQuery {
    tail: Option<usize>,
}

pub async fn logs(State(state): State<AppState>, Query(q): Query<LogsQuery>) -> Json<Value> {
    Json(json!({ "lines": state.supervisor().logs(q.tail.unwrap_or(200).min(2000)) }))
}

// ---- Routes : versions ----

pub(crate) async fn active_tag(state: &AppState) -> Result<String, ApiError> {
    Ok(setting(state, "engine.active")
        .await?
        .unwrap_or_else(|| IMAGE_TAG.to_string()))
}

/// Moteur dédié à une architecture que llama.cpp officiel ne charge pas.
pub(crate) fn engine_for_arch(state: &AppState, arch: &str) -> Option<PathBuf> {
    (arch == MAXWELL_ARCH).then(|| state.config().maxwell_bin.clone())
}

/// Architecture de Maxwell-V1-Flash (port AtomicChat, hors llama.cpp officiel).
pub const MAXWELL_ARCH: &str = "maxwell-moe";

pub(crate) fn valid_tag(tag: &str) -> bool {
    TAG.is_match(tag)
}

pub(crate) fn bin_of(state: &AppState, tag: &str) -> PathBuf {
    if tag == IMAGE_TAG {
        state.config().image_bin.clone()
    } else {
        installed_bin(&state.config().engines_dir(), tag)
    }
}

pub async fn versions(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let rows: Vec<(String, String, i64, Option<String>)> =
        sqlx::query_as("SELECT tag, build, installed_at, last_test FROM engine_versions ORDER BY installed_at DESC")
            .fetch_all(&state.0.db)
            .await?;
    let installed: Vec<Value> = rows
        .into_iter()
        .map(|(tag, build, at, t)| {
            json!({"tag": tag, "build": build, "installed_at": at,
                   "last_test": t.and_then(|t| serde_json::from_str::<Value>(&t).ok())})
        })
        .collect();
    let latest = state.0.latest.lock().expect("latest").clone();
    let job = state.0.engine_job.lock().expect("job").clone();
    Ok(Json(json!({
        "active": active_tag(&state).await?,
        "previous": setting(&state, "engine.previous").await?,
        "installed": installed,
        "latest": latest.map(|r| json!({"tag": r.tag, "build": r.build})),
        "job": job,
        "env_override": state.config().llama_bin.is_some(),
    })))
}

fn upstream(e: UpdateError) -> ApiError {
    ApiError::Upstream(e.to_string())
}

pub async fn check(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let rel = state.0.registry.latest(VARIANT).await.map_err(upstream)?;
    let out = json!({"tag": rel.tag, "build": rel.build});
    *state.0.latest.lock().expect("latest") = Some(rel);
    Ok(Json(out))
}

#[derive(Deserialize)]
pub struct InstallBody {
    tag: Option<String>,
    activate: Option<bool>,
}

pub async fn install(State(state): State<AppState>, ApiJson(b): ApiJson<InstallBody>) -> Result<Json<Value>, ApiError> {
    if state.config().llama_bin.is_some() {
        return Err(ApiError::EnvOverride);
    }
    let cached = state.0.latest.lock().expect("latest").clone();
    let rel: Release = match cached {
        Some(r) => r,
        None => state.0.registry.latest(VARIANT).await.map_err(upstream)?,
    };
    if b.tag.as_ref().is_some_and(|t| *t != rel.tag) {
        // Seule la dernière version publiée s'installe.
        return Err(ApiError::BadRequest);
    }
    let activate = b.activate.unwrap_or(true);
    if !activate && (active_tag(&state).await? == rel.tag || bin_of(&state, &rel.tag).is_file()) {
        return Err(ApiError::Invalid(
            "Version déjà installée. Utilisez le contrôle du binaire sans bascule.".into(),
        ));
    }
    let reservation = begin_job(&state, "install", &rel.tag)?;
    let s = state.clone();
    tokio::spawn(async move {
        // Installer à la main une version écartée la remet en jeu.
        crate::autoupdate::unskip(&s, &rel.tag).await;
        let r = match download_version(&s, &rel).await {
            Ok(()) if !activate => Ok(format!("{} installé et contrôlé", rel.tag)),
            Ok(()) => {
                let gate = take_gate(&s).await;
                switch_to(&s, &rel.tag, SwitchOrigin::Manual, gate)
                    .await
                    .map_err(|e| e.message)
            }
            Err(e) => Err(e),
        };
        end_job(&s, r);
        drop(reservation);
    });
    Ok(Json(json!({ "started": true })))
}

/// Téléchargement, enregistrement et test du binaire de `rel`, sans la porte
/// de service (les requêtes /v1 passent pendant ce temps).
pub(crate) async fn download_version(state: &AppState, rel: &Release) -> Result<(), String> {
    let dir = state.config().engines_dir();
    tokio::fs::create_dir_all(&dir).await.map_err(|e| e.to_string())?;
    set_job(state, |j| j.step = "download");
    let s = state.clone();
    let bin = state
        .0
        .registry
        .install(rel, &dir, &move |done, total| {
            set_job(&s, |j| {
                j.done_bytes = done;
                j.total_bytes = total;
            })
        })
        .await;
    let bin = match bin {
        Ok(b) => b,
        Err(e) => {
            let _ = sqlx::query("UPDATE engine_versions SET last_test = ? WHERE tag = ?")
                .bind(test_json(&Err(e.clone())))
                .bind(&rel.tag)
                .execute(&state.0.db)
                .await;
            return Err(format!("{} : {e}", e.code()));
        }
    };
    set_job(state, |j| j.step = "test");
    let gpus = sample_gpus(state).await.len();
    let res = update::test_engine(&bin, Some(&rel.build), gpus).await;
    record_version(state, &rel.tag, &rel.build, &bin, &test_json(&res))
        .await
        .map_err(|e| e.to_string())?;
    res.map(|_| ()).map_err(|e| format!("{} : {e}", e.code()))
}

pub async fn use_version(
    State(state): State<AppState>,
    UrlPath(tag): UrlPath<String>,
) -> Result<Json<Value>, ApiError> {
    if !TAG.is_match(&tag) {
        return Err(ApiError::BadRequest);
    }
    if state.config().llama_bin.is_some() {
        return Err(ApiError::EnvOverride);
    }
    if !bin_of(&state, &tag).is_file() {
        return Err(ApiError::NotFound);
    }
    let reservation = begin_job(&state, "use", &tag)?;
    spawn_switch(state, tag, reservation);
    Ok(Json(json!({ "started": true })))
}

fn spawn_switch(state: AppState, tag: String, reservation: Reservation) {
    tokio::spawn(async move {
        let gate = take_gate(&state).await;
        let r = switch_to(&state, &tag, SwitchOrigin::Manual, gate)
            .await
            .map_err(|e| e.message);
        end_job(&state, r);
        drop(reservation);
    });
}

pub async fn rollback(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    if state.config().llama_bin.is_some() {
        return Err(ApiError::EnvOverride);
    }
    let prev = setting(&state, "engine.previous").await?.ok_or(ApiError::NotFound)?;
    if !bin_of(&state, &prev).is_file() {
        return Err(ApiError::NotFound);
    }
    let reservation = begin_job(&state, "rollback", &prev)?;
    spawn_switch(state, prev, reservation);
    Ok(Json(json!({ "started": true })))
}

/// Qui a demandé la bascule.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SwitchOrigin {
    Manual,
    Auto,
}

/// Échec d'une bascule ; le moteur d'avant est de nouveau en service.
#[derive(Debug)]
pub struct SwitchError {
    pub message: String,
    pub kind: SwitchFail,
}

#[derive(Debug, PartialEq)]
pub enum SwitchFail {
    /// Test du binaire ou chargement raté.
    Failed,
    /// La sonde « outils » passait avant, elle échoue avec la nouvelle version
    /// (tag ajouté à `engine.skipped`).
    ToolsBroken,
    /// La sonde passait avant, elle n'a pas répondu (erreur passagère possible).
    ToolsUnknown,
    /// Chargement raté avec la nouvelle version ET avec l'ancienne : la cause
    /// n'est pas la version (VRAM prise ailleurs…), elle n'est pas écartée.
    NotTheEngine,
}

fn fail(kind: SwitchFail, message: String) -> SwitchError {
    SwitchError { message, kind }
}

fn tools_ok(state: &AppState) -> Option<bool> {
    state.0.probe.lock().expect("sonde").as_ref().and_then(|p| p.tools_ok)
}

/// Attend que `watch_engine` ait rempli la sonde du nouveau chargement.
pub(crate) async fn wait_probe(state: &AppState) -> Option<bool> {
    let deadline = tokio::time::Instant::now() + state.config().timings.probe_wait;
    while tokio::time::Instant::now() < deadline {
        if let Some(p) = state.0.probe.lock().expect("sonde").as_ref() {
            return p.tools_ok;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    None
}

/// Teste `tag`, bascule (`previous` ← actif), relance le preset actif ; si le
/// chargement échoue ou si la sonde « outils » régresse, revient au moteur
/// d'avant (chargement attendu). Reçoit la porte en écriture déjà prise et la
/// garde jusqu'au bout.
pub(crate) async fn switch_to(
    state: &AppState,
    tag: &str,
    origin: SwitchOrigin,
    gate: OwnedRwLockWriteGuard<()>,
) -> Result<String, SwitchError> {
    let _gate = gate;
    let failed = |m: String| fail(SwitchFail::Failed, m);
    let bin = bin_of(state, tag);
    let (cur, _) = current_bin(state).await.map_err(|e| failed(e.to_string()))?;
    let gpus = update::describe(&cur).await.map(|r| r.gpus).unwrap_or(0);
    set_job(state, |j| j.step = "test");
    let res = if tag == IMAGE_TAG {
        update::describe(&bin).await
    } else {
        let build: Option<String> = sqlx::query_scalar("SELECT build FROM engine_versions WHERE tag = ?")
            .bind(tag)
            .fetch_optional(&state.0.db)
            .await
            .map_err(|e| failed(e.to_string()))?;
        update::test_engine(&bin, build.as_deref(), gpus).await
    };
    let build = res.as_ref().map(|r| r.build.clone()).unwrap_or_default();
    let _ = sqlx::query("UPDATE engine_versions SET last_test = ?, bin_mtime = ? WHERE tag = ?")
        .bind(test_json(&res))
        .bind(mtime(&bin))
        .bind(tag)
        .execute(&state.0.db)
        .await;
    if let Err(e) = res {
        let msg = format!("{} : {e}", e.code());
        // Cartes manquantes au test : état des GPU, pas la version.
        return Err(match e {
            update::UpdateError::GpusMissing(_) => fail(SwitchFail::NotTheEngine, msg),
            _ => failed(msg),
        });
    }
    let old_active = active_tag(state).await.map_err(|e| failed(e.to_string()))?;
    let old_prev = setting(state, "engine.previous")
        .await
        .map_err(|e| failed(e.to_string()))?;
    let old_tools = tools_ok(state);
    let _guard = state.0.auto.activation.lock().await;
    if origin == SwitchOrigin::Auto && !crate::autoupdate::enabled(state).await {
        return Ok(format!(
            "{tag} téléchargé. Mise à jour automatique désactivée, moteur inchangé."
        ));
    }
    let was_fallback = state.0.fallback.swap(false, Ordering::SeqCst);
    set_settings(state, tag, Some(&old_active)).await.map_err(failed)?;
    drop(_guard);
    reset_cache(state).await;
    // QEngine, Strata, ik_llama.cpp et Maxwell ont leur propre programme : les
    // recharger les arrêterait plusieurs minutes pour rien, et leur échec
    // ferait écarter une version saine de llama.cpp.
    let active = presets::active_id(state).await.map_err(|e| failed(e.to_string()))?;
    if let Some(id) = active
        && uses_llama(state, id).await
    {
        set_job(state, |j| j.step = "loading");
        let ok = launch(state, id).await.is_ok() && wait_loaded(state).await;
        let verdict = if !ok {
            let cause = match state.supervisor().state() {
                EngineState::Failed { cause, .. } => cause,
                _ => "chargement échoué".into(),
            };
            Some(fail(SwitchFail::Failed, format!("load_failed : {cause}")))
        } else {
            match (old_tools, wait_probe(state).await) {
                (Some(true), Some(false)) => Some(fail(
                    SwitchFail::ToolsBroken,
                    "tools_broken : la nouvelle version ne rend plus les appels d'outils".into(),
                )),
                (Some(true), None) => Some(fail(
                    SwitchFail::ToolsUnknown,
                    "tools_unknown : la sonde « outils » n'a pas répondu".into(),
                )),
                _ => None,
            }
        };
        if let Some(mut err) = verdict {
            set_settings(state, &old_active, old_prev.as_deref())
                .await
                .map_err(failed)?;
            state.0.fallback.store(was_fallback, Ordering::SeqCst);
            reset_cache(state).await;
            let back_ok = launch(state, id).await.is_ok() && wait_loaded(state).await;
            if err.kind == SwitchFail::Failed && !back_ok {
                err.kind = SwitchFail::NotTheEngine;
                err.message = format!(
                    "{} ; le modèle ne charge pas non plus avec {old_active} : la version n'est pas en cause",
                    err.message
                );
            }
            if err.kind == SwitchFail::ToolsBroken {
                crate::autoupdate::skip(state, tag).await;
            }
            tracing::warn!("bascule vers {tag} ({origin:?}) annulée : {}", err.message);
            err.message = format!("{} ; retour à {old_active}", err.message);
            return Err(err);
        }
    }
    cleanup(state).await;
    tracing::info!("moteur {tag} ({build}) actif ({origin:?})");
    Ok(format!("moteur {tag} ({build}) actif"))
}

/// Le preset lance-t-il le binaire llama.cpp choisi dans Paramètres → Moteur ?
async fn uses_llama(state: &AppState, id: i64) -> bool {
    presets::preset(state, id).await.is_ok_and(|p| p.engine == "llama.cpp")
}

async fn set_settings(state: &AppState, active: &str, previous: Option<&str>) -> Result<(), String> {
    set_setting(state, "engine.active", Some(active))
        .await
        .map_err(|e| e.to_string())?;
    set_setting(state, "engine.previous", previous)
        .await
        .map_err(|e| e.to_string())
}

/// Garde l'actif, le précédent, `image` et la version en attente ; supprime
/// les autres.
pub(crate) async fn cleanup(state: &AppState) {
    let keep = [
        active_tag(state).await.ok(),
        setting(state, "engine.previous").await.ok().flatten(),
        Some(IMAGE_TAG.to_string()),
        crate::autoupdate::pending(state).await.map(|p| p.tag),
    ];
    let tags: Vec<String> = sqlx::query_scalar("SELECT tag FROM engine_versions")
        .fetch_all(&state.0.db)
        .await
        .unwrap_or_default();
    for t in tags {
        if !keep.iter().flatten().any(|k| *k == t) {
            let _ = remove_version(state, &t).await;
        }
    }
}

pub(crate) async fn remove_version(state: &AppState, tag: &str) -> Result<(), ApiError> {
    if tag != IMAGE_TAG && TAG.is_match(tag) {
        let dir = state.config().engines_dir().join(tag);
        if tokio::fs::metadata(&dir).await.is_ok() {
            tokio::fs::remove_dir_all(&dir).await?;
        }
    }
    sqlx::query("DELETE FROM engine_versions WHERE tag = ?")
        .bind(tag)
        .execute(&state.0.db)
        .await?;
    Ok(())
}

pub async fn delete_version(
    State(state): State<AppState>,
    UrlPath(tag): UrlPath<String>,
) -> Result<Json<Value>, ApiError> {
    if !TAG.is_match(&tag) {
        return Err(ApiError::BadRequest);
    }
    if tag == IMAGE_TAG || tag == active_tag(&state).await? {
        return Err(ApiError::EngineInUse);
    }
    if state
        .0
        .engine_job
        .lock()
        .expect("job")
        .as_ref()
        .is_some_and(|j| !j.finished)
    {
        return Err(ApiError::JobRunning);
    }
    if setting(&state, "engine.previous").await?.as_deref() == Some(tag.as_str()) {
        set_setting(&state, "engine.previous", None).await?;
    }
    remove_version(&state, &tag).await?;
    Ok(Json(json!({ "ok": true })))
}
