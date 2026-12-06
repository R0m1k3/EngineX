//! Fichiers de `<data>/app` : mise en service de `next`, retour arrière, copie de la base.

use std::{
    fs,
    path::{Path, PathBuf},
};

use super::{NextMeta, app_dir, blocked, blocked_message, pending, record};
use crate::{
    feed, launcher,
    state::AppState,
    system::{set_setting, setting},
};

pub(super) fn write_atomic(dir: &Path, name: &str, build: u64) -> std::io::Result<()> {
    let tmp = dir.join(format!("{name}.tmp"));
    fs::write(&tmp, format!("{build}\n"))?;
    fs::rename(&tmp, dir.join(name))
}

/// Copie cohérente de la base avant d'appliquer (5 gardées ; échec : journal seulement).
async fn backup_db(state: &AppState, build: u64) {
    let dir = app_dir(state);
    let path = dir.join(format!("db-before-{build}.sqlite"));
    let _ = fs::remove_file(&path);
    if let Err(e) = sqlx::query("VACUUM INTO ?")
        .bind(path.to_string_lossy().into_owned())
        .execute(state.db())
        .await
    {
        tracing::warn!("copie de la base avant mise à jour : {e}");
    }
    let mut olds: Vec<(u64, PathBuf)> = fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let b = name.strip_prefix("db-before-")?.strip_suffix(".sqlite")?.parse().ok()?;
            Some((b, e.path()))
        })
        .collect();
    olds.sort();
    let extra = olds.len().saturating_sub(5);
    for (_, p) in olds.into_iter().take(extra) {
        let _ = fs::remove_file(p);
    }
}

/// Met `next` en service : `current*` → `previous*`, `next*` → `current*`, `trial`
/// armé, relance demandée. Refusé si l'image est trop vieille.
pub async fn apply(state: &AppState) -> Result<(), String> {
    if state.config().build == 0 {
        return Err("build local : pas de mise à jour".into());
    }
    let n = pending(state).ok_or("aucune version téléchargée en attente")?;
    let meta: Option<NextMeta> = setting(state, "app.next")
        .await
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_str(&v).ok());
    if let Some(m) = meta.filter(|m| m.build == n)
        && blocked(state, m.min_image_build)
    {
        return Err(blocked_message(state, n, m.min_image_build));
    }
    backup_db(state, n).await;
    let dir = app_dir(state);
    {
        let _g = state.0.app.files.lock().expect("app");
        if pending(state) != Some(n) {
            return Err("la version en attente a changé".into());
        }
        swap_in(&dir).map_err(|e| format!("mise en service impossible : {e}"))?;
        launcher::arm_trial(&dir, n).map_err(|e| format!("marqueur d'essai : {e}"))?;
    }
    let _ = set_setting(state, "app.next", None).await;
    let msg = format!("Build {n} appliqué : redémarrage");
    record(state, true, &msg).await;
    feed::emit(state, feed::Note::new("app", "info", msg).link("#settings/engine"));
    tracing::info!("mise à jour de l'appli : build {n}, relance");
    state.request_restart();
    Ok(())
}

fn swap_in(dir: &Path) -> std::io::Result<()> {
    let p = |n: &str| dir.join(n);
    let _ = fs::remove_file(p("previous.build"));
    if p("current").exists() {
        fs::rename(p("current"), p("previous"))?;
        if p("current.build").exists() {
            fs::rename(p("current.build"), p("previous.build"))?;
        }
    } else {
        // Pas de version téléchargée en service : retour arrière = l'image.
        let _ = fs::remove_file(p("previous"));
        let _ = fs::remove_file(p("current.build"));
    }
    fs::rename(p("next"), p("current"))?;
    fs::rename(p("next.build"), p("current.build"))
}

/// Retour à `previous` (sinon à l'image) ; la version quittée est écartée.
pub fn rollback(state: &AppState) -> Result<(), String> {
    let dir = app_dir(state);
    {
        let _g = state.0.app.files.lock().expect("app");
        if !dir.join("current").exists() && !dir.join("previous").exists() {
            return Err("aucune version à défaire".into());
        }
        if let Some(b) = launcher::read_build(&dir.join("current.build")) {
            launcher::add_skipped(&dir, b);
        }
        // Avant la relance : un marqueur « démarré » ferait défaire la version rendue.
        let _ = fs::remove_file(dir.join("trial"));
        launcher::roll_back(&dir);
    }
    feed::emit(
        state,
        feed::Note::new("app", "warning", "Retour à la version précédente : redémarrage").link("#settings/engine"),
    );
    state.request_restart();
    Ok(())
}

pub(super) fn discard_next(state: &AppState) {
    let _g = state.0.app.files.lock().expect("app");
    let dir = app_dir(state);
    for f in ["next", "next.build"] {
        let _ = fs::remove_file(dir.join(f));
    }
}
