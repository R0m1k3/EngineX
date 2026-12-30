//! Page Système : version et périphériques vus par llama-server, GPU vus
//! par nvidia-smi (sondes dans `enginex_engine::probe`).

use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use axum::{
    Json,
    extract::{Query, State},
};
use enginex_engine::{
    probe::{Gpu, LlamaInfo, read_gpus, read_llama},
    resolve::{Origin, resolve_bin},
};
use serde::Deserialize;

use crate::{error::ApiError, state::AppState};

/// `--list-devices` initialise CUDA : lecture gardée 5 minutes.
const LLAMA_TTL: Duration = Duration::from_secs(300);
const GPU_TTL: Duration = Duration::from_secs(5);

#[derive(Default)]
pub struct SysCache {
    measured_at: Option<i64>,
    llama: Option<(Instant, LlamaInfo)>,
    gpus: Option<(Instant, Result<Vec<Gpu>, String>)>,
}

/// Valeur d'un réglage (`settings`), `None` si absent.
pub async fn setting(state: &AppState, key: &str) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
        .bind(key)
        .fetch_optional(&state.0.db)
        .await
}

/// Écrit (`Some`) ou efface (`None`) un réglage.
pub async fn set_setting(state: &AppState, key: &str, value: Option<&str>) -> Result<(), sqlx::Error> {
    match value {
        Some(v) => sqlx::query(
            "INSERT INTO settings (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(key)
        .bind(v)
        .execute(&state.0.db)
        .await
        .map(|_| ()),
        None => sqlx::query("DELETE FROM settings WHERE key = ?")
            .bind(key)
            .execute(&state.0.db)
            .await
            .map(|_| ()),
    }
}

/// Vide le cache de la page Système (à chaque bascule de moteur).
pub async fn reset_cache(state: &AppState) {
    *state.0.sys_cache.lock().await = SysCache::default();
}

/// Binaire llama-server à utiliser (voir `engine::resolve`).
pub async fn current_bin(state: &AppState) -> Result<(PathBuf, Origin), ApiError> {
    let cfg = state.config();
    let active = setting(state, "engine.active").await.map_err(anyhow::Error::from)?;
    let (bin, origin) = resolve_bin(
        cfg.llama_bin.as_deref(),
        active.as_deref(),
        &cfg.engines_dir(),
        &cfg.image_bin,
    );
    // Moteur de secours : l'actif a échoué au lancement d'EngineX.
    if matches!(origin, Origin::Active(_)) && state.0.fallback.load(std::sync::atomic::Ordering::SeqCst) {
        return Ok((cfg.image_bin.clone(), Origin::Image));
    }
    Ok((bin, origin))
}

#[derive(Deserialize)]
pub struct SystemQuery {
    refresh: Option<String>,
}

pub async fn system(
    State(state): State<AppState>,
    Query(q): Query<SystemQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let cfg = state.config();
    let (bin, origin) = current_bin(&state).await?;
    let force = q.refresh.as_deref().is_some_and(|v| matches!(v, "1" | "true"));
    let fresh = |cache: &SysCache| {
        let llama = cache
            .llama
            .as_ref()
            .is_some_and(|(t, l)| t.elapsed() < LLAMA_TTL && l.bin == bin.display().to_string());
        let gpu = cache.gpus.as_ref().is_some_and(|(t, _)| t.elapsed() < GPU_TTL);
        (llama, gpu)
    };
    let mut cache = state.0.sys_cache.lock().await;
    if force || fresh(&cache) != (true, true) {
        let first = cache
            .llama
            .as_ref()
            .is_none_or(|(_, l)| l.bin != bin.display().to_string());
        drop(cache);
        let lock = state.0.probe_lock.clone();
        let lease = if first || force {
            Some(lock.lock_owned().await)
        } else {
            lock.try_lock_owned().ok()
        };
        if let Some(lease) = lease {
            let (llama, gpu) = fresh(&*state.0.sys_cache.lock().await);
            let st = state.clone();
            let bin = bin.clone();
            let smi = cfg.nvidia_smi.clone();
            let task = tokio::spawn(async move {
                let _lease = lease;
                let (l, g) = tokio::join!(
                    async {
                        if force || !llama {
                            Some(read_llama(&bin).await)
                        } else {
                            None
                        }
                    },
                    async {
                        if force || !gpu {
                            Some(read_gpus(&smi).await)
                        } else {
                            None
                        }
                    }
                );
                let mut c = st.0.sys_cache.lock().await;
                if let Some(l) = l {
                    c.llama = Some((Instant::now(), l))
                }
                if let Some(g) = g {
                    c.gpus = Some((Instant::now(), g));
                    c.measured_at = Some(crate::state::now())
                }
            });
            if first || force {
                task.await.map_err(anyhow::Error::from)?;
            }
        }
        cache = state.0.sys_cache.lock().await;
    }
    let measured_at = cache.measured_at;
    let llama = cache.llama.as_ref().map(|(_, l)| l.clone());
    let (gpus, gpus_error) = match cache.gpus.as_ref().map(|(_, g)| g.clone()) {
        Some(Ok(g)) => (g, None),
        Some(Err(e)) => (Vec::new(), Some(e)),
        None => (Vec::new(), None),
    };
    drop(cache);
    let (readings, last_stop) = crate::blackbox::view(&state);
    Ok(Json(serde_json::json!({
        "measured_at":measured_at,
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_s": state.0.started.elapsed().as_secs(),
        "ram_available_mib": available_ram_mib().await,
        "llama": llama,
        "llama_origin": origin,
        "gpus": gpus,
        "gpus_error": gpus_error,
        "readings": readings,
        "last_stop": last_stop,
    })))
}

/// Mémoire récupérable indiquée par Linux, plafonnée par le budget cgroup v2.
pub(crate) async fn available_ram_mib() -> Option<u64> {
    let read = tokio::fs::read_to_string;
    let mem = read("/proc/meminfo").await.ok()?;
    let available = mem
        .lines()
        .find_map(|s| s.strip_prefix("MemAvailable:"))?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?
        / 1024;
    let limit = read("/sys/fs/cgroup/memory.max")
        .await
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok());
    if let Some(max) = limit {
        let used = read("/sys/fs/cgroup/memory.current")
            .await
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()?;
        return Some(available.min(max.saturating_sub(used) >> 20));
    }
    Some(available)
}
