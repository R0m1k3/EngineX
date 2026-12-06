//! Lanceur : le binaire de l'image démarre une version plus récente téléchargée dans
//! `<data>/app/current` (par `exec`), avec retour arrière automatique si elle plante.
//!
//! Fichiers de `<data>/app/` : `current` (+ `current.build`), `previous` (+ `.build`),
//! `next.part` (téléchargement), `trial` (build en essai), `skipped` (un build par ligne),
//! `rolled-back` (build écarté, lu puis supprimé par le serveur).
//! Tout passe par des fichiers : `choose` tourne avant la base et avant tout travail lourd.

use std::{
    fs,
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
fn read_build(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn skipped_list(app_dir: &Path) -> Vec<u64> {
    fs::read_to_string(app_dir.join("skipped"))
        .map(|s| s.lines().filter_map(|l| l.trim().parse().ok()).collect())
        .unwrap_or_default()
}

fn skip(app_dir: &Path, build: u64) {
    let mut list = skipped_list(app_dir);
    if !list.contains(&build) {
        list.push(build);
    }
    let text: String = list.iter().map(|b| format!("{b}\n")).collect();
    let _ = fs::write(app_dir.join("skipped"), text);
}

/// Retour arrière : `previous` redevient `current`, sinon `current` disparaît.
fn roll_back(app_dir: &Path) {
    let (cur, cur_b) = (app_dir.join("current"), app_dir.join("current.build"));
    let (prev, prev_b) = (app_dir.join("previous"), app_dir.join("previous.build"));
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
}

pub fn choose(app_dir: &Path, own_build: u64) -> Choice {
    let trial = app_dir.join("trial");
    if trial.exists() {
        let build = read_build(&trial);
        roll_back(app_dir);
        if let Some(b) = build {
            skip(app_dir, b);
            let _ = fs::write(app_dir.join("rolled-back"), format!("{b}\n"));
        }
        let _ = fs::remove_file(&trial);
        if let Some(build) = build {
            return Choice::RolledBack { build };
        }
    }
    // Un build local ou de branche (0) n'applique jamais de mise à jour.
    if own_build == 0 {
        return Choice::RunSelf;
    }
    let cur = app_dir.join("current");
    match read_build(&app_dir.join("current.build")) {
        Some(b) if b > own_build && !skipped_list(app_dir).contains(&b) && is_executable(&cur) => Choice::Exec(cur),
        _ => Choice::RunSelf,
    }
}

/// La version en essai a tenu : le marqueur disparaît. Vrai s'il contenait `own_build`.
pub fn mark_healthy(app_dir: &Path, own_build: u64) -> bool {
    let trial = app_dir.join("trial");
    if read_build(&trial) == Some(own_build) {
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
    fn trial_left_rolls_back_and_skips() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        exe(&p.join("current"));
        put(p, "current.build", "5");
        exe(&p.join("previous"));
        put(p, "previous.build", "4");
        put(p, "trial", "5\n");
        assert_eq!(choose(p, 3), Choice::RolledBack { build: 5 });
        assert_eq!(read_build(&p.join("current.build")), Some(4));
        assert!(!p.join("previous").exists() && !p.join("previous.build").exists());
        assert!(skipped_list(p).contains(&5));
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
        put(d.path(), "trial", "5");
        choose(d.path(), 3);
        assert_eq!(read_build(&d.path().join("rolled-back")), Some(5));
    }

    #[test]
    fn trial_without_previous_removes_current() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        exe(&p.join("current"));
        put(p, "current.build", "5");
        put(p, "trial", "5");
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
    }
}
