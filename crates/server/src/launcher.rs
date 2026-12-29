//! Lanceur : le binaire de l'image démarre une version plus récente téléchargée dans
//! `<data>/app/current` (par `exec`), avec retour arrière automatique si elle plante.
//!
//! Fichiers de `<data>/app/` : `current` (+ `current.build`), `previous` (+ `.build`),
//! `next.part` (téléchargement), `trial` (build en essai), `skipped` (un build par ligne),
//! `rolled-back` (build écarté, lu puis supprimé par le serveur).
//! Tout passe par des fichiers : `choose` tourne avant la base et avant tout travail lourd.

use std::{
    fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

#[derive(Debug, PartialEq, Eq)]
pub enum Choice {
    /// Continuer avec ce binaire.
    RunSelf,
    /// Remplacer le processus par ce binaire.
    Exec(PathBuf),
    /// Une version en essai n'a pas tenu : elle est écartée (on continue comme `RunSelf`
    /// ou on rappelle `choose`, qui peut alors proposer la version précédente).
    RolledBack { build: u64 },
}

/// Numéro écrit dans un fichier ; absent, vide ou illisible = `None`.
pub(crate) fn read_build(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

pub(crate) fn read_skipped(app_dir: &Path) -> Vec<u64> {
    fs::read_to_string(app_dir.join("skipped"))
        .map(|s| s.lines().filter_map(|l| l.trim().parse().ok()).collect())
        .unwrap_or_default()
}

pub(crate) fn add_skipped(app_dir: &Path, build: u64) {
    let mut list = read_skipped(app_dir);
    if !list.contains(&build) {
        list.push(build);
    }
    let text: String = list.iter().map(|b| format!("{b}\n")).collect();
    let _ = fs::write(app_dir.join("skipped"), text);
}

/// Retour arrière : `previous` redevient `current`, sinon `current` disparaît.
pub(crate) fn roll_back(app_dir: &Path) -> io::Result<()> {
    let (cur, cur_b) = (app_dir.join("current"), app_dir.join("current.build"));
    let (prev, prev_b) = (app_dir.join("previous"), app_dir.join("previous.build"));
    // Disposition par répertoire de version. Les deux liens publics
    // suivent le même renommage, y compris au retour arrière.
    if fs::read_link(&cur).as_deref().ok() == Some(Path::new(".active/binary"))
        && fs::read_link(&cur_b).as_deref().ok() == Some(Path::new(".active/build"))
    {
        if prev.exists() {
            let path = fs::read_link(&prev)?;
            let slot = path.parent().ok_or(io::ErrorKind::InvalidData)?;
            if slot.components().count() != 1
                || !slot
                    .to_str()
                    .and_then(|s| s.strip_prefix(".release-"))
                    .is_some_and(|s| uuid::Uuid::parse_str(s).is_ok())
                || fs::read_link(&prev_b)? != slot.join("build")
                || read_build(&prev_b).is_none()
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let tmp = app_dir.join(format!(".rollback-{}", uuid::Uuid::new_v4()));
            std::os::unix::fs::symlink(slot, &tmp)?;
            fs::rename(tmp, app_dir.join(".active"))?;
        } else {
            fs::remove_file(app_dir.join(".active"))?;
        }
        fs::File::open(app_dir)?.sync_all()?;
        let _ = fs::remove_file(&prev);
        let _ = fs::remove_file(&prev_b);
        return Ok(());
    }
    let _ = fs::remove_file(&cur_b);
    if prev.exists() && fs::rename(&prev, &cur).is_ok() {
        if read_build(&prev_b).is_some() {
            let _ = fs::rename(&prev_b, &cur_b);
        } else {
            let _ = fs::remove_file(&prev_b);
        }
    } else {
        let _ = fs::remove_file(&cur);
        let _ = fs::remove_file(&prev_b);
    }
    Ok(())
}

/// Marqueur d'essai « armé » : `<build>`, écrit avant la relance. Au démarrage suivant,
/// `choose` le passe à « démarré » (`<build> started`) juste avant d'exec la version.
pub fn arm_trial(app_dir: &Path, build: u64) -> io::Result<()> {
    write_trial(app_dir, &format!("{build}\n"))
}

fn write_trial(app_dir: &Path, text: &str) -> io::Result<()> {
    let tmp = app_dir.join("trial.tmp");
    fs::write(&tmp, text)?;
    fs::File::open(&tmp)?.sync_all()?;
    fs::rename(&tmp, app_dir.join("trial"))?;
    fs::File::open(app_dir)?.sync_all()
}

/// Contenu de `trial` : (build, démarré ?). Illisible = `None`.
fn read_trial(path: &Path) -> Option<(u64, bool)> {
    let text = fs::read_to_string(path).ok()?;
    let mut it = text.split_whitespace();
    let build = it.next()?.parse().ok()?;
    match it.next() {
        None => Some((build, false)),
        Some("started") => Some((build, true)),
        _ => None,
    }
}

pub fn choose(app_dir: &Path, own_build: u64) -> Choice {
    let trial = app_dir.join("trial");
    let mut armed = None;
    if trial.exists() {
        match read_trial(&trial) {
            // Armé par `apply` : la relance n'a pas encore démarré cette version.
            Some((b, false)) if read_build(&app_dir.join("current.build")) == Some(b) => armed = Some(b),
            Some((_, false)) => {
                // Marqueur périmé : rien à défaire.
                let _ = fs::remove_file(&trial);
            }
            _ => return roll_back_trial(app_dir, read_trial(&trial).map(|t| t.0)),
        }
    }
    // Un build local ou de branche (0) n'applique jamais de mise à jour.
    if own_build == 0 {
        if armed.is_some() {
            let _ = fs::remove_file(&trial);
        }
        return Choice::RunSelf;
    }
    let cur = app_dir.join("current");
    match read_build(&app_dir.join("current.build")) {
        Some(b) if b > own_build && !read_skipped(app_dir).contains(&b) && is_executable(&cur) => {
            if armed == Some(b) && write_trial(app_dir, &format!("{b} started\n")).is_err() {
                return Choice::RunSelf;
            }
            Choice::Exec(cur)
        }
        _ => {
            // Armé mais pas lancé (version non exécutable, écartée…) : plus d'essai à suivre.
            if armed.is_some() {
                let _ = fs::remove_file(&trial);
            }
            Choice::RunSelf
        }
    }
}

fn roll_back_trial(app_dir: &Path, build: Option<u64>) -> Choice {
    let trial = app_dir.join("trial");
    {
        if let Some(b) = build
            && read_build(&app_dir.join("current.build")) != Some(b)
        {
            let _ = fs::remove_file(&trial);
            return Choice::RolledBack { build: b };
        }
        if roll_back(app_dir).is_err() {
            return Choice::RunSelf;
        }
        if let Some(b) = build {
            add_skipped(app_dir, b);
            let _ = fs::write(app_dir.join("rolled-back"), format!("{b}\n"));
        }
        let _ = fs::remove_file(&trial);
    }
    match build {
        Some(build) => Choice::RolledBack { build },
        None => Choice::RunSelf,
    }
}

/// La version en essai a tenu : le marqueur disparaît. Vrai s'il contenait `own_build`.
pub fn mark_healthy(app_dir: &Path, own_build: u64) -> bool {
    let trial = app_dir.join("trial");
    if read_trial(&trial).map(|t| t.0) == Some(own_build) {
        return fs::remove_file(&trial).is_ok();
    }
    false
}

/// Build écarté au dernier démarrage (le fichier est supprimé).
pub fn take_rolled_back(app_dir: &Path) -> Option<u64> {
    let p = app_dir.join("rolled-back");
    let b = read_build(&p);
    let _ = fs::remove_file(&p);
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exe(p: &Path) {
        fs::write(p, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn put(dir: &Path, name: &str, text: &str) {
        fs::write(dir.join(name), text).unwrap();
    }

    #[test]
    fn no_app_dir_runs_self() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(choose(&d.path().join("absent"), 3), Choice::RunSelf);
    }

    #[test]
    fn newer_current_is_execed() {
        let d = tempfile::tempdir().unwrap();
        exe(&d.path().join("current"));
        put(d.path(), "current.build", "5\n");
        assert_eq!(choose(d.path(), 3), Choice::Exec(d.path().join("current")));
    }

    #[test]
    fn older_current_runs_self() {
        let d = tempfile::tempdir().unwrap();
        exe(&d.path().join("current"));
        put(d.path(), "current.build", "5");
        assert_eq!(choose(d.path(), 9), Choice::RunSelf);
    }

    #[test]
    fn unusable_current_runs_self() {
        let d = tempfile::tempdir().unwrap();
        put(d.path(), "current", "pas exécutable");
        put(d.path(), "current.build", "5");
        assert_eq!(choose(d.path(), 3), Choice::RunSelf);
        exe(&d.path().join("current"));
        put(d.path(), "current.build", "garbled");
        assert_eq!(choose(d.path(), 3), Choice::RunSelf);
        put(d.path(), "current.build", "5");
        put(d.path(), "skipped", "5\n");
        assert_eq!(choose(d.path(), 3), Choice::RunSelf);
        // Build local (0) : jamais de mise à jour.
        fs::remove_file(d.path().join("skipped")).unwrap();
        assert_eq!(choose(d.path(), 0), Choice::RunSelf);
    }

    #[test]
    fn started_trial_rolls_back_and_skips() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        exe(&p.join("current"));
        put(p, "current.build", "5");
        exe(&p.join("previous"));
        put(p, "previous.build", "4");
        put(p, "trial", "5 started\n");
        assert_eq!(choose(p, 3), Choice::RolledBack { build: 5 });
        assert_eq!(read_build(&p.join("current.build")), Some(4));
        assert!(!p.join("previous").exists() && !p.join("previous.build").exists());
        assert!(read_skipped(p).contains(&5));
        assert_eq!(take_rolled_back(p), Some(5));
        assert_eq!(take_rolled_back(p), None);
        assert!(!p.join("trial").exists());
        // Rappel : la version précédente est proposée.
        assert_eq!(choose(p, 3), Choice::Exec(p.join("current")));
    }

    #[test]
    fn rolled_back_file_is_written() {
        let d = tempfile::tempdir().unwrap();
        exe(&d.path().join("current"));
        put(d.path(), "current.build", "5");
        put(d.path(), "trial", "5 started");
        choose(d.path(), 3);
        assert_eq!(read_build(&d.path().join("rolled-back")), Some(5));
    }

    #[test]
    fn trial_without_previous_removes_current() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        exe(&p.join("current"));
        put(p, "current.build", "5");
        put(p, "trial", "5 started");
        assert_eq!(choose(p, 3), Choice::RolledBack { build: 5 });
        assert!(!p.join("current").exists() && !p.join("current.build").exists());
        assert_eq!(choose(p, 3), Choice::RunSelf);
    }

    #[test]
    fn mark_healthy_removes_matching_trial_only() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        put(p, "trial", "5");
        assert!(!mark_healthy(p, 4));
        assert!(p.join("trial").exists());
        assert!(mark_healthy(p, 5));
        assert!(!p.join("trial").exists());
        assert!(!mark_healthy(p, 5));
        put(p, "trial", "5 started\n");
        assert!(!mark_healthy(p, 4));
        assert!(mark_healthy(p, 5));
        assert!(!p.join("trial").exists());
    }

    #[test]
    fn armed_trial_is_started_and_execed() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        exe(&p.join("current"));
        put(p, "current.build", "5");
        arm_trial(p, 5).unwrap();
        assert_eq!(choose(p, 3), Choice::Exec(p.join("current")));
        assert_eq!(fs::read_to_string(p.join("trial")).unwrap().trim(), "5 started");
        // Le démarrage suivant sans mark_healthy : retour arrière.
        assert_eq!(choose(p, 3), Choice::RolledBack { build: 5 });
    }

    #[test]
    fn stale_armed_trial_removed() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        exe(&p.join("current"));
        put(p, "current.build", "4");
        arm_trial(p, 5).unwrap();
        assert_eq!(choose(p, 3), Choice::Exec(p.join("current")));
        assert!(!p.join("trial").exists() && !p.join("rolled-back").exists());
        assert_eq!(read_build(&p.join("current.build")), Some(4));
    }
}
