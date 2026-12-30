//! Copie des moteurs natifs à côté des modèles. Python ouvre des centaines de
//! petits fichiers au démarrage, très lents sur un disque mécanique : le
//! programme part du disque choisi pour les modèles, l'installation reste.
use super::{CATALOG, diagnostic, home, programs, version};
use crate::{state::AppState, stores};
use std::{
    fs, io,
    path::{Path, PathBuf},
};
use tokio::sync::Mutex;

/// Dossier des copies dans un emplacement.
const DIR: &str = ".enginex-native";
static ONE: Mutex<()> = Mutex::const_new(());

/// Copie entière du moteur, s'il y en a une.
pub fn find(s: &AppState, name: &str) -> Option<PathBuf> {
    let version = version(name)?;
    stores::list(s.config())
        .into_iter()
        .filter(|x| !x.main)
        .map(|x| x.path.join(DIR).join(version))
        .find(|d| programs(d, name))
}

/// Copie le moteur qui vient de démarrer : ses fichiers sont encore en mémoire.
/// Un échec ne change rien, le moteur continue de partir de son installation.
pub async fn make(s: &AppState, name: &str) {
    let Ok(_one) = ONE.try_lock() else { return };
    match try_make(s, name).await {
        Ok(Some(dir)) => tracing::info!("moteur {name} copié dans {}", dir.display()),
        Ok(None) => {}
        Err(e) => tracing::warn!("copie du moteur {name} : {e:#}"),
    }
}

async fn try_make(s: &AppState, name: &str) -> anyhow::Result<Option<PathBuf>> {
    let (Some(version), Some(store)) = (version(name), stores::default_store(s).await?) else {
        return Ok(None);
    };
    let from = home(s, name);
    if find(s, name).is_some() || !programs(&from, name) {
        return Ok(None);
    }
    let store = stores::root(s.config(), Some(&store))?;
    let copies = store.join(DIR);
    let stage = {
        let (from, copies) = (from.clone(), copies.clone());
        tokio::task::spawn_blocking(move || {
            clean(&copies)?;
            stores::check_room(&store, size(&from)?)?;
            fs::create_dir_all(&copies)?;
            let stage = tempfile::Builder::new().prefix("copie-").tempdir_in(&copies)?;
            copy(&from, stage.path())?;
            anyhow::Ok(stage)
        })
        .await??
    };
    diagnostic(stage.path(), name).await?;
    let dir = copies.join(version);
    fs::rename(stage.path(), &dir)?;
    Ok(Some(dir))
}

/// Retire les versions que cette appli n'utilise plus et les copies interrompues.
fn clean(copies: &Path) -> io::Result<()> {
    let known: Vec<_> = CATALOG.keys().filter_map(|name| version(name)).collect();
    let entries = match fs::read_dir(copies) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        r => r?,
    };
    for entry in entries {
        let entry = entry?;
        if !known.iter().any(|v| entry.file_name() == *v) {
            fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

fn size(dir: &Path) -> io::Result<u64> {
    let mut total = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        total += if meta.is_dir() {
            size(&entry.path())?
        } else {
            meta.len()
        };
    }
    Ok(total)
}

/// Dossiers et fichiers simples, droits compris : une installation n'a rien d'autre.
fn copy(from: &Path, to: &Path) -> io::Result<()> {
    for entry in fs::read_dir(from)? {
        let (entry, dest) = entry.map(|e| (e.path(), to.join(e.file_name())))?;
        let kind = fs::symlink_metadata(&entry)?.file_type();
        if kind.is_dir() {
            fs::create_dir(&dest)?;
            copy(&entry, &dest)?;
        } else if kind.is_file() {
            fs::copy(&entry, &dest)?;
        }
    }
    Ok(())
}
