//! Stockage des compétences : écriture par échange de dossier, versions gardées
//! dans `<skills>/.versions/<nom>/<ms>/` (`tree/` + `meta.json`), retour arrière.

use std::{
    collections::BTreeMap,
    io,
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use super::dir;
use crate::{error::ApiError, state::AppState};

pub const KEEP_VERSIONS: usize = 20;
pub const AVANT_HISTORIQUE: &str = "avant historique";

/// Un seul verrou pour toutes les écritures de compétences.
static LOCK: Mutex<()> = Mutex::const_new(());

/// Chemin relatif (séparateur `/`) → contenu texte.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Files(pub BTreeMap<String, String>);

#[derive(Debug, Serialize)]
pub struct Version {
    pub id: i64,
    pub author: String,
    pub files: usize,
    pub bytes: usize,
}

#[derive(Serialize, Deserialize)]
struct Meta {
    author: String,
    files: usize,
    bytes: usize,
}

fn versions_dir(state: &AppState, name: &str) -> PathBuf {
    dir(state).join(".versions").join(name)
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.to_string())
}

/// Lit une compétence enregistrée : fichiers réguliers seulement (liens,
/// fichiers spéciaux et entrées dont le nom commence par un point sautés),
/// contenu UTF-8 exigé : sinon erreur `InvalidData` dont le texte est le
/// chemin relatif du fichier.
pub fn read_tree(dir: &Path) -> io::Result<Files> {
    fn walk(base: &Path, rel: &str, out: &mut BTreeMap<String, String>) -> io::Result<()> {
        for entry in std::fs::read_dir(base)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let rel = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            let ft = entry.file_type()?;
            if ft.is_dir() {
                walk(&entry.path(), &rel, out)?;
            } else if ft.is_file() {
                let text = match std::fs::read_to_string(entry.path()) {
                    Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, rel));
                    }
                    r => r?,
                };
                out.insert(rel, text);
            }
        }
        Ok(())
    }
    let mut out = BTreeMap::new();
    walk(dir, "", &mut out)?;
    Ok(Files(out))
}

fn write_tree(dir: &Path, files: &Files) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    for (rel, content) in &files.0 {
        let p = Path::new(rel);
        if rel.is_empty() || !p.components().all(|c| matches!(c, Component::Normal(_))) {
            return Err(bad("chemin de fichier invalide"));
        }
        let to = dir.join(p);
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(to, content)?;
    }
    Ok(())
}

fn ids(state: &AppState, name: &str) -> Vec<i64> {
    let mut out: Vec<i64> = std::fs::read_dir(versions_dir(state, name))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .collect();
    out.sort_unstable_by(|a, b| b.cmp(a));
    out
}

/// Versions, récentes d'abord ; une version sans `meta.json` (écriture
/// interrompue) est ignorée.
pub fn versions(state: &AppState, name: &str) -> Vec<Version> {
    ids(state, name)
        .into_iter()
        .filter_map(|id| {
            let raw = std::fs::read(versions_dir(state, name).join(id.to_string()).join("meta.json")).ok()?;
            let m: Meta = serde_json::from_slice(&raw).ok()?;
            Some(Version {
                id,
                author: m.author,
                files: m.files,
                bytes: m.bytes,
            })
        })
        .collect()
}

/// Contenu d'une version, `None` si elle n'existe pas.
pub fn version_tree(state: &AppState, name: &str, id: i64) -> io::Result<Option<Files>> {
    let d = versions_dir(state, name).join(id.to_string());
    if !d.join("meta.json").is_file() {
        return Ok(None);
    }
    read_tree(&d.join("tree")).map(Some)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Enregistre `files` comme une version ; rend son `ms` (jamais égal ni
/// inférieur à celui de la dernière version).
fn record(state: &AppState, name: &str, files: &Files, author: &str) -> io::Result<i64> {
    let base = versions_dir(state, name);
    let last = ids(state, name).first().copied().unwrap_or(0);
    let id = now_ms().max(last + 1);
    let d = base.join(id.to_string());
    let res = write_tree(&d.join("tree"), files).and_then(|()| {
        let meta = Meta {
            author: author.to_string(),
            files: files.0.len(),
            bytes: files.0.values().map(String::len).sum(),
        };
        std::fs::write(d.join("meta.json"), serde_json::to_vec(&meta)?)
    });
    if let Err(e) = res {
        let _ = std::fs::remove_dir_all(&d);
        return Err(e);
    }
    for old in ids(state, name).into_iter().skip(KEEP_VERSIONS) {
        let _ = std::fs::remove_dir_all(base.join(old.to_string()));
    }
    Ok(id)
}

/// Reporte dans le nouveau dossier les entrées de premier niveau en point de
/// l'ancien (`.git` d'une compétence clonée…), par `rename` : jamais lues ni
/// gardées dans les versions, mais pas effacées par une écriture.
fn carry_dot_entries(old: &Path, new: &Path) {
    let Ok(entries) = std::fs::read_dir(old) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with('.') {
            continue;
        }
        let to = new.join(&name);
        if std::fs::symlink_metadata(&to).is_ok() {
            tracing::warn!("compétence : {} déjà présent, ancien non reporté", to.display());
            continue;
        }
        if let Err(e) = std::fs::rename(entry.path(), &to) {
            tracing::warn!("compétence : {} non reporté : {e}", to.display());
        }
    }
}

/// Écrit la compétence `name` (arbre complet, entrées de premier niveau en
/// point de l'ancien dossier reportées) et enregistre sa version.
pub async fn save(state: &AppState, name: &str, files: &Files, author: &str) -> io::Result<i64> {
    let _guard = LOCK.lock().await;
    let root = dir(state);
    let target = root.join(name);
    let existing = match std::fs::symlink_metadata(&target) {
        Ok(m) if m.is_dir() => true,
        Ok(_) => return Err(bad("la compétence n'est pas un dossier")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e),
    };
    if existing && versions(state, name).is_empty() {
        // Posée à la main : gardée comme première version si elle se relit.
        match read_tree(&target) {
            Ok(before) => {
                record(state, name, &before, AVANT_HISTORIQUE)?;
            }
            Err(e) => tracing::warn!("compétence {name} : version « {AVANT_HISTORIQUE} » sautée ({e})"),
        }
    }
    let tmp = root.join(format!(".tmp-{}", uuid::Uuid::new_v4()));
    if let Err(e) = write_tree(&tmp, files) {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(e);
    }
    let trash = root.join(format!(".trash-{}", uuid::Uuid::new_v4()));
    if existing {
        std::fs::rename(&target, &trash).inspect_err(|_| {
            let _ = std::fs::remove_dir_all(&tmp);
        })?;
    }
    if let Err(e) = std::fs::rename(&tmp, &target) {
        if existing {
            let _ = std::fs::rename(&trash, &target);
        }
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(e);
    }
    let version = match record(state, name, files, author) {
        Ok(id) => id,
        Err(e) => {
            if std::fs::rename(&target, &tmp).is_ok() {
                if existing {
                    std::fs::rename(&trash, &target)?;
                }
                let _ = std::fs::remove_dir_all(&tmp);
            }
            return Err(e);
        }
    };
    if existing {
        carry_dot_entries(&trash, &target);
        let _ = std::fs::remove_dir_all(&trash);
    }
    Ok(version)
}

/// Rétablit une version : relit son `tree/` et l'enregistre comme nouvelle version.
pub async fn restore(state: &AppState, name: &str, id: i64) -> Result<i64, ApiError> {
    let files = version_tree(state, name, id)?.ok_or(ApiError::NotFound)?;
    save(state, name, &files, &format!("michael (retour à la version {id})")).await?;
    Ok(id)
}
