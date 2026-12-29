//! Mise à jour de l'appli depuis les releases GitHub `app-N` (réglage `app.auto`, activé
//! par défaut), sans recréer le conteneur.
//!
//! Vérification toutes les `app_check` : une version plus récente est téléchargée dans
//! `<data>/app/next` (somme SHA-256, `--version`), puis appliquée au calme (file des tours
//! vide, aucune requête `/v1` depuis `idle_for`, ni téléchargement de modèle ni tâche
//! moteur) : `current` → `previous`, `next` → `current`, marqueur `trial`, relance par le
//! lanceur (voir `launcher`). Un build local (0) n'est jamais proposé ni appliqué.
//! Quand une version attend, les départs de fond sont retenus `background_hold` au plus.

mod files;
mod github;
mod routes;

use std::{
    fs,
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::{Duration, Instant};

use files::{ApplyError, discard_next, try_apply, write_atomic};
pub use files::{apply, rollback};
pub use github::{ASSET, Release};
pub use routes::{auto, check, rollback_route, update, version};

use crate::{
    feed, launcher,
    state::{AppState, now, now_ms},
    system::{set_setting, setting},
};

#[derive(Default)]
pub struct AppUpdate {
    /// Un seul téléchargement à la fois.
    download: tokio::sync::Mutex<()>,
    /// Déplacements de fichiers de `<data>/app` (courts, jamais pendant un réseau).
    files: Mutex<()>,
    next_check: Mutex<Option<Instant>>,
    latest: Mutex<Option<Release>>,
    /// Mise à jour demandée par `POST /api/app/update` en cours.
    job: AtomicBool,
    /// Retenue des départs de fond : (build attendu, depuis).
    hold: Mutex<Option<(u64, Instant)>>,
}

/// Méta du `next` téléchargé (réglage `app.next`).
#[derive(Serialize, Deserialize)]
struct NextMeta {
    build: u64,
    revision: String,
    min_image_build: u64,
}

pub(crate) fn app_dir(state: &AppState) -> PathBuf {
    state.config().data_dir.join("app")
}

pub async fn auto_enabled(state: &AppState) -> bool {
    setting(state, "app.auto").await.ok().flatten().as_deref() != Some("off")
}

pub(crate) async fn last_check(state: &AppState) -> Option<Value> {
    let raw = setting(state, "app.last_check").await.ok().flatten()?;
    serde_json::from_str(&raw).ok()
}

async fn record(state: &AppState, ok: bool, message: &str) {
    let v = json!({"at": now(), "ok": ok, "message": message}).to_string();
    if let Err(e) = set_setting(state, "app.last_check", Some(&v)).await {
        tracing::warn!("app.last_check : {e}");
    }
}

/// Échec rangé dans `last_check` et le fil.
async fn fail(state: &AppState, title: &str, message: &str) {
    tracing::warn!("{title} : {message}");
    record(state, false, message).await;
    feed::emit(
        state,
        feed::Note::new("app", "warning", title)
            .body(message)
            .link("#settings/engine"),
    );
}

/// Comme `fail`, mais un même message déjà rangé par un échec précédent n'est pas
/// republié au fil (échec durable : disque plein, lecture seule).
async fn fail_once(state: &AppState, title: &str, message: &str) {
    let same = last_check(state)
        .await
        .is_some_and(|v| v["ok"] == false && v["message"] == message);
    if same {
        record(state, false, message).await;
    } else {
        fail(state, title, message).await;
    }
}

pub(crate) fn cached_latest(state: &AppState) -> Option<Release> {
    state.0.app.latest.lock().expect("app").clone()
}

pub(crate) fn blocked(state: &AppState, min_image_build: u64) -> bool {
    min_image_build > state.config().image_build
}

fn blocked_message(state: &AppState, build: u64, min: u64) -> String {
    format!(
        "Le build {build} demande une image plus récente (build {min}, celle-ci : {}) : mettez à jour le conteneur",
        state.config().image_build
    )
}

/// Plus haut `app-N` utilisable ; `BUILD == 0` → `None`. Gardée pour `GET /api/app/version`.
pub async fn latest(state: &AppState) -> Result<Option<Release>, String> {
    let own = state.config().build;
    if own == 0 {
        return Ok(None);
    }
    let list = github::fetch(state).await?;
    let rel = github::pick(&list, own, &launcher::read_skipped(&app_dir(state)));
    *state.0.app.latest.lock().expect("app") = rel.clone();
    Ok(rel)
}

/// Build téléchargé qui attend son application (`next` + `next.build`).
pub fn pending(state: &AppState) -> Option<u64> {
    let dir = app_dir(state);
    let b = launcher::read_build(&dir.join("next.build"))?;
    (dir.join("next").is_file()
        && state.config().build != 0
        && b > state.config().build
        && !launcher::read_skipped(&dir).contains(&b))
    .then_some(b)
}

/// Télécharge `rel` dans `next` (vérifié), remplace un `next` plus ancien.
pub async fn download(state: &AppState, rel: &Release) -> Result<(), String> {
    if state.config().build == 0 {
        return Err("build local : pas de mise à jour".into());
    }
    let _one = state.0.app.download.lock().await;
    if pending(state) == Some(rel.build) {
        return Ok(());
    }
    let dir = app_dir(state);
    fs::create_dir_all(&dir).map_err(|e| format!("{} : {e}", dir.display()))?;
    let part = dir.join("next.part");
    if let Err(e) = github::fetch_binary(state, rel, &part).await {
        let _ = fs::remove_file(&part);
        return Err(e);
    }
    // Méta d'abord : un `next` sans méta serait refusé par `apply`.
    let meta = NextMeta {
        build: rel.build,
        revision: rel.revision.clone(),
        min_image_build: rel.min_image_build,
    };
    if let Err(e) = set_setting(state, "app.next", Some(&serde_json::to_string(&meta).expect("json"))).await {
        let _ = fs::remove_file(&part);
        return Err(format!("mise en attente impossible : {e}"));
    }
    {
        let _g = state.0.app.files.lock().expect("app");
        let _ = fs::remove_file(dir.join("next.build"));
        let moved = fs::rename(&part, dir.join("next")).and_then(|_| write_atomic(&dir, "next.build", rel.build));
        if let Err(e) = moved {
            let _ = fs::remove_file(&part);
            return Err(format!("mise en attente impossible : {e}"));
        }
    }
    tracing::info!("mise à jour de l'appli : build {} téléchargé", rel.build);
    Ok(())
}

/// Vérifie puis télécharge si besoin. `Ok(Some(N))` : `N` attend dans `next`.
async fn check_and_download(state: &AppState) -> Result<Option<u64>, String> {
    let Some(rel) = latest(state).await? else {
        record(state, true, "Aucune version plus récente").await;
        return Ok(None);
    };
    if blocked(state, rel.min_image_build) {
        return Err(blocked_message(state, rel.build, rel.min_image_build));
    }
    if pending(state) != Some(rel.build) {
        download(state, &rel).await?;
    }
    record(
        state,
        true,
        &format!("Build {} prêt, appliqué dès qu'aucun tour ne tourne", rel.build),
    )
    .await;
    Ok(Some(rel.build))
}

/// Rien ne tourne : file des tours vide, aucune session occupée (tour, attente d'un
/// accord, vérification), aucune requête `/v1` depuis `idle_for`, aucun téléchargement
/// de modèle, aucune tâche ni chargement moteur.
pub fn calm(state: &AppState) -> bool {
    use enginex_engine::supervisor::EngineState;
    let idle = state.config().timings.auto.idle_for.as_millis() as i64;
    let job = state
        .0
        .engine_job
        .lock()
        .expect("job")
        .as_ref()
        .is_some_and(|j| !j.finished);
    state.queue().is_idle()
        && !crate::bridge::any_busy(state)
        && !crate::deletions::busy(state)
        && now_ms() - state.last_done_ms() >= idle
        && !state.0.downloads.busy()
        && !job
        && !matches!(
            state.supervisor().state(),
            EngineState::Starting { .. } | EngineState::Stopping
        )
}

/// Départ de fond d'origine `origin` : retenu par `hold_background`, sauf le Tester
/// (lancé à la main par Michael).
pub async fn hold_start(state: &AppState, origin: &str) {
    if origin != "bench" {
        hold_background(state).await;
    }
}

/// En tête des départs de fond (crons, agents) : attend, par pas de 250 ms, tant qu'une
/// version attend une application voulue (auto, ou demandée à la main),
/// `background_hold` au plus par version.
pub async fn hold_background(state: &AppState) {
    let limit = state.config().timings.background_hold;
    loop {
        let wanted = state.0.app.job.load(Ordering::SeqCst) || auto_enabled(state).await;
        let Some(b) = pending(state).filter(|_| wanted) else {
            *state.0.app.hold.lock().expect("app") = None;
            return;
        };
        let since = {
            let mut h = state.0.app.hold.lock().expect("app");
            match *h {
                Some((hb, t)) if hb == b => t,
                _ => h.insert((b, Instant::now())).1,
            }
        };
        if since.elapsed() >= limit {
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Boucle de fond (lancée par `start_background` si `timings.auto_loop`).
pub async fn run(state: AppState) {
    let t = state.config().timings.auto.clone();
    tokio::time::sleep(t.first_check).await;
    loop {
        tick(&state).await;
        tokio::time::sleep(t.tick).await;
    }
}

/// Une itération : vérification si elle est due, puis application au calme.
pub async fn tick(state: &AppState) {
    if state.config().build == 0 || !auto_enabled(state).await || state.restart_requested() {
        return;
    }
    let due = {
        let mut n = state.0.app.next_check.lock().expect("app");
        let due = n.is_none_or(|t| t <= Instant::now());
        if due {
            *n = Some(Instant::now() + state.config().timings.app_check);
        }
        due
    };
    if due {
        discard_stale(state);
        if let Err(e) = check_and_download(state).await {
            // Même échec qu'à la vérification d'avant (GitHub injoignable, image trop
            // vieille) : pas de nouvelle note au fil toutes les 6 h.
            fail_once(state, "Mise à jour de l'appli refusée", &e).await;
        }
    }
    // Une mise à jour demandée à la main applique elle-même.
    let job = state.0.app.job.load(Ordering::SeqCst);
    if pending(state).is_some() && calm(state) && !job {
        apply_or_report(state).await;
    }
}

/// Application ; `true` si c'est fini (appliquée ou refusée), `false` : à retenter.
async fn apply_or_report(state: &AppState) -> bool {
    match try_apply(state).await {
        Ok(()) => true,
        Err(ApplyError::Busy) => false,
        Err(ApplyError::Refused(e)) => {
            discard_next(state);
            fail_once(state, "Mise à jour de l'appli refusée", &e).await;
            true
        }
        Err(ApplyError::Failed(e)) => {
            fail_once(state, "Mise à jour de l'appli refusée", &e).await;
            true
        }
    }
}

/// `next` qui n'attend plus rien (déjà appliqué par l'image, écarté) : supprimé.
fn discard_stale(state: &AppState) {
    if pending(state).is_none() && app_dir(state).join("next").exists() {
        discard_next(state);
    }
}

/// `POST /api/app/update` en fond : téléchargement si besoin, puis application au calme.
async fn update_job(state: &AppState) {
    let target = match pending(state) {
        Some(b) => Ok(Some(b)),
        None if state.config().build == 0 => Err("build local : pas de mise à jour".to_string()),
        None => check_and_download(state).await,
    };
    let n = match target {
        Ok(Some(n)) => n,
        Ok(None) => return,
        Err(e) => return fail(state, "Mise à jour de l'appli refusée", &e).await,
    };
    loop {
        if state.restart_requested() {
            return;
        }
        if pending(state) != Some(n) {
            return fail(
                state,
                "Mise à jour de l'appli refusée",
                "la version en attente a disparu",
            )
            .await;
        }
        if calm(state) && apply_or_report(state).await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}
