//! Fichiers de `<data>/app` : mise en service de `next`, retour arrière, copie de la base.

use std::{
    fs,
    path::{Path, PathBuf},
};

use super::{NextMeta, app_dir, blocked, blocked_message, calm, pending, record};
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

/// Copie cohérente de la base avant d'appliquer (5 gardées, vérifiées avant publication).
async fn backup_db(state: &AppState, build: u64) -> anyhow::Result<()> {
    let dir = app_dir(state);
    let path = dir.join(format!("db-before-{build}.sqlite"));
    crate::db::backup(state.db(), &path).await?;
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
    Ok(())
}

/// Échec d'une mise en service.
pub(super) enum ApplyError {
    /// Plus calme (tour démarré pendant la copie de la base) : `next` gardé, nouvel essai.
    Busy,
    /// `next` inutilisable (image trop vieille, méta absente…) : à jeter.
    Refused(String),
    /// Échec passager (fichiers) : `next` gardé.
    Failed(String),
}

impl ApplyError {
    pub(super) fn message(&self) -> String {
        match self {
            Self::Busy => "EngineX occupé : application au prochain moment calme".into(),
            Self::Refused(m) | Self::Failed(m) => m.clone(),
        }
    }
}

/// Met `next` en service : `current*` → `previous*`, `next*` → `current*`, `trial`
/// armé, relance demandée. Refusé si l'image est trop vieille.
pub async fn apply(state: &AppState) -> Result<(), String> {
    try_apply(state).await.map_err(|e| e.message())
}

pub(super) async fn try_apply(state: &AppState) -> Result<(), ApplyError> {
    if state.config().build == 0 {
        return Err(ApplyError::Refused("build local : pas de mise à jour".into()));
    }
    let n = pending(state).ok_or_else(|| ApplyError::Failed("aucune version téléchargée en attente".into()))?;
    // Téléchargement en cours : il remplacera `next` (et sa méta).
    let _download = state.0.app.download.try_lock().map_err(|_| ApplyError::Busy)?;
    let meta: Option<NextMeta> = setting(state, "app.next")
        .await
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_str(&v).ok());
    // Sans méta, l'image requise est inconnue : refus (nouveau téléchargement ensuite).
    let Some(m) = meta.filter(|m| m.build == n) else {
        return Err(ApplyError::Refused(format!(
            "build {n} : métadonnées du téléchargement absentes, nouveau téléchargement à la prochaine vérification"
        )));
    };
    if blocked(state, m.min_image_build) {
        return Err(ApplyError::Refused(blocked_message(state, n, m.min_image_build)));
    }
    backup_db(state, n)
        .await
        .map_err(|e| ApplyError::Failed(format!("Sauvegarde SQLite impossible, installation suspendue : {e}")))?;
    let dir = app_dir(state);
    {
        let _g = state.0.app.files.lock().expect("app");
        // La copie de la base a pris du temps : un tour a pu démarrer.
        if !calm(state) {
            return Err(ApplyError::Busy);
        }
        if pending(state) != Some(n) {
            return Err(ApplyError::Failed("la version en attente a changé".into()));
        }
        // Marqueur avant l'échange : un arrêt avant l'échange laisse un marqueur dont le
        // build n'est pas `current.build`, que le lanceur retire.
        launcher::arm_trial(&dir, n).map_err(|e| ApplyError::Failed(format!("marqueur d'essai : {e}")))?;
        if let Err(e) = swap_in(&dir) {
            let _ = fs::remove_file(dir.join("trial"));
            return Err(ApplyError::Failed(format!("mise en service impossible : {e}")));
        }
        state.supervisor().close();
    }
    let _ = set_setting(state, "app.next", None).await;
    let msg = format!("Build {n} appliqué : redémarrage");
    record(state, true, &msg).await;
    feed::emit(state, feed::Note::new("app", "info", msg).link("#settings/engine"));
    tracing::info!("mise à jour de l'appli : build {n}, relance");
    state.request_restart(true);
    Ok(())
}

// Les chemins historiques restent lisibles par le lanceur de l’image.
// Les deux liens suivent le même pointeur, remplacé par un seul renommage.
fn swap_in(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::symlink;
    let p = |n: &str| dir.join(n);
    let point = |name: &str, dest: &str| -> std::io::Result<()> {
        let tmp = p(&format!(".link-{}", uuid::Uuid::new_v4()));
        symlink(dest, &tmp)?;
        fs::rename(tmp, p(name))
    };
    let slot = |src: &str| -> std::io::Result<String> {
        let name = format!(".release-{}", uuid::Uuid::new_v4());
        let d = p(&name);
        fs::create_dir(&d)?;
        for (file, suffix) in [("binary", ""), ("build", ".build")] {
            let original = p(&format!("{src}{suffix}")).canonicalize()?;
            fs::hard_link(original, d.join(file))?;
            fs::File::open(d.join(file))?.sync_all()?;
        }
        fs::File::open(d)?.sync_all()?;
        Ok(name)
    };
    let next = slot("next")?;
    let old = if p("current").is_file() && p("current.build").is_file() {
        let old = slot("current")?;
        point("previous", &format!("{old}/binary"))?;
        point("previous.build", &format!("{old}/build"))?;
        point(".active", &old)?;
        Some(old)
    } else {
        for file in ["previous", "previous.build", ".active"] {
            let _ = fs::remove_file(p(file));
        }
        None
    };
    point("current", ".active/binary")?;
    point("current.build", ".active/build")?;
    fs::File::open(dir)?.sync_all()?;
    point(".active", &next)?;
    // Après la bascule le marqueur d’essai doit survivre même si le nettoyage échoue.
    for f in ["next", "next.build"] {
        let _ = fs::remove_file(p(f));
    }
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name
                .strip_prefix(".release-")
                .is_some_and(|s| uuid::Uuid::parse_str(s).is_ok())
                && name != next
                && old.as_ref() != Some(&name)
            {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }
    let _ = fs::File::open(dir).and_then(|d| d.sync_all());
    Ok(())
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
        launcher::roll_back(&dir).map_err(|e| format!("Retour arrière interrompu. {e}"))?;
    }
    feed::emit(
        state,
        feed::Note::new("app", "warning", "Retour à la version précédente : redémarrage").link("#settings/engine"),
    );
    state.request_restart(false);
    Ok(())
}

pub(super) fn discard_next(state: &AppState) {
    let _g = state.0.app.files.lock().expect("app");
    let dir = app_dir(state);
    for f in ["next", "next.build"] {
        let _ = fs::remove_file(dir.join(f));
    }
}

#[cfg(test)]
mod atomic_tests {
    use super::*;
    #[test]
    fn published_and_restored_binary_always_matches_build() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        for n in 1..=4 {
            fs::write(dir.join("next"), n.to_string()).unwrap();
            write_atomic(dir, "next.build", n).unwrap();
            swap_in(dir).unwrap();
            assert_eq!(launcher::read_build(&dir.join("current")), Some(n));
            assert_eq!(launcher::read_build(&dir.join("current.build")), Some(n));
        }
        launcher::arm_trial(dir, 4).unwrap();
        fs::write(dir.join("trial"), "4 started\n").unwrap();
        launcher::roll_back(dir).unwrap();
        // Une coupure après le renommage ne doit pas annuler deux versions.
        assert_eq!(launcher::choose(dir, 1), launcher::Choice::RolledBack { build: 4 });
        assert_eq!(launcher::read_build(&dir.join("current")), Some(3));
        assert_eq!(launcher::read_build(&dir.join("current.build")), Some(3));
    }
}
