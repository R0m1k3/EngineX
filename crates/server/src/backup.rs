//! Sauvegarde quotidienne de ce qui ne se retrouve pas : base, clé du coffre, mémoire,
//! skills et tâches, dans une archive `enginex-AAAA-MM-JJ.tar.gz`. Elle va dans
//! `ENGINEX_BACKUPS` si ce dossier est monté, sinon dans `<data>/backups`.
//!
//! L'archive contient les secrets et la clé qui les ouvre : droits 600, et l'API ne la
//! sert jamais. `enginex restore` la remet en place, EngineX arrêté ([`restore`]).

use std::{
    fs::{self, File},
    io::{self, BufReader, BufWriter, Write},
    os::fd::OwnedFd,
    path::{Component, Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::Duration,
};

use anyhow::Context;
use axum::{Json, extract::State};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    config::Config,
    db,
    error::ApiError,
    feed::{self, Note},
    files,
    state::AppState,
    vault, wsfiles,
};

/// Sauvegardes gardées, une par jour.
const KEPT: usize = 14;
/// Un redémarrage en boucle ne doit pas sauvegarder à chaque fois.
const FIRST: Duration = Duration::from_secs(5 * 60);
const EVERY: Duration = Duration::from_secs(3600);

const DB: &str = "enginex.db";
/// Le reste de l'archive, relatif à `<data>`. Un fichier de `<data>` qui ne se recrée pas
/// s'ajoute ici.
const PARTS: [&str; 5] = [
    vault::KEY_FILE,
    "vapid.key",
    "workspace/memory",
    "workspace/skills",
    "workspace/tasks.json",
];

static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^enginex-\d{4}-\d{2}-\d{2}\.tar\.gz$").expect("regex"));

#[derive(Default)]
pub struct Backups {
    /// Une sauvegarde à la fois.
    one: tokio::sync::Mutex<()>,
    /// Jour de la dernière réussie : les contrôles suivants ne réveillent pas le disque.
    done: Mutex<Option<String>>,
    /// Jour et raison du dernier échec.
    failed: Mutex<Option<(String, String)>>,
}

struct Folder {
    dir: PathBuf,
    /// Hors du volume de données.
    outside: bool,
    /// Pourquoi le dossier monté ne sert pas.
    problem: Option<String>,
}

fn folder(config: &Config) -> Folder {
    let mounted = &config.backups_dir;
    let problem = if mounted.is_dir() {
        match tempfile::tempfile_in(mounted) {
            Ok(_) => {
                return Folder {
                    dir: mounted.clone(),
                    outside: true,
                    problem: None,
                };
            }
            Err(e) => Some(format!("{} : {e}", mounted.display())),
        }
    } else {
        None
    };
    Folder {
        dir: config.data_dir.join("backups"),
        outside: false,
        problem,
    }
}

#[derive(Serialize)]
struct Item {
    name: String,
    bytes: u64,
    at: i64,
}

/// Sauvegardes de `dir`, la plus récente d'abord.
fn items(dir: &Path) -> Vec<Item> {
    let mut found: Vec<Item> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|f| {
            let name = f.file_name().into_string().ok().filter(|n| NAME.is_match(n))?;
            let m = f.metadata().ok()?;
            let at = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
            Some(Item {
                name,
                bytes: m.len(),
                at: at.as_secs() as i64,
            })
        })
        .collect();
    found.sort_by(|a, b| b.name.cmp(&a.name));
    found
}

/// Toutes les sauvegardes trouvées, pour `enginex restore`.
pub fn found(config: &Config) -> Vec<PathBuf> {
    [config.backups_dir.clone(), config.data_dir.join("backups")]
        .iter()
        .flat_map(|dir| items(dir).into_iter().map(|i| dir.join(i.name)))
        .collect()
}

fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

fn name_of(day: &str) -> String {
    format!("enginex-{day}.tar.gz")
}

/// Pas encore de sauvegarde aujourd'hui ?
pub fn due(state: &AppState) -> bool {
    let day = today();
    let mut done = state.0.backups.done.lock().expect("verrou");
    if done.as_ref() != Some(&day) && folder(state.config()).dir.join(name_of(&day)).is_file() {
        *done = Some(day.clone());
    }
    done.as_ref() != Some(&day)
}

// ---- Sauvegarder ----

async fn make(state: &AppState, day: &str) -> anyhow::Result<()> {
    // Sans la clé, les sauvegardes suivantes chasseraient les dernières qui l'ont.
    anyhow::ensure!(
        !state.vault_locked(),
        "la clé du coffre manque : les sauvegardes existantes sont gardées"
    );
    let data = state.config().data_dir.clone();
    let dir = folder(state.config()).dir;
    fs::create_dir_all(&dir).with_context(|| dir.display().to_string())?;
    // SQLite n'écrit que sur le volume de données : un partage monté gère mal ses verrous.
    let tmp = data.join("tmp");
    fs::create_dir_all(&tmp)?;
    let size: i64 = sqlx::query_scalar("SELECT page_count * page_size FROM pragma_page_count, pragma_page_size")
        .fetch_one(state.db())
        .await?;
    for d in [&tmp, &dir] {
        let free = enginex_hub::download::free_bytes(d)?;
        anyhow::ensure!(
            enginex_hub::download::enough_space(free, size as u64),
            "pas assez de place dans {}",
            d.display()
        );
    }
    // Noms fixes : ce qu'un arrêt brutal a laissé est repris, jamais accumulé.
    let _ = fs::remove_dir_all(tmp.join("backup"));
    let work = tempfile::Builder::new()
        .prefix("backup")
        .rand_bytes(0)
        .tempdir_in(&tmp)?;
    let copy = work.path().join(DB);
    db::backup(state.db(), &copy).await?;
    let dest = dir.join(name_of(day));
    tokio::task::spawn_blocking(move || {
        pack(&data, &copy, &dest)?;
        for old in items(&dir).into_iter().skip(KEPT) {
            let _ = fs::remove_file(dir.join(old.name));
        }
        drop(work);
        Ok(())
    })
    .await?
}

/// Écrit l'archive à côté de sa place, la relit en entier, puis la publie.
fn pack(data: &Path, copy: &Path, dest: &Path) -> anyhow::Result<()> {
    const PARTIAL: &str = ".enginex-en-cours";
    let dir = dest.parent().context("dossier de sauvegarde")?;
    let _ = fs::remove_file(dir.join(PARTIAL));
    let file = tempfile::Builder::new()
        .prefix(PARTIAL)
        .rand_bytes(0)
        .tempfile_in(dir)?;
    let mut tar = tar::Builder::new(GzEncoder::new(BufWriter::new(file.as_file()), Compression::default()));
    tar.append_file(DB, &mut File::open(copy)?)?;
    let root = files::open_root(data)?;
    for part in PARTS {
        add(&mut tar, &root, part)?;
    }
    tar.into_inner()?.finish()?.into_inner().map_err(|e| e.into_error())?;
    file.as_file().sync_all()?;
    read(file.path(), |_, entry| io::copy(entry, &mut io::sink()).map(drop)).context("archive relue")?;
    file.persist(dest)?;
    let _ = File::open(dir).and_then(|d| d.sync_all());
    Ok(())
}

/// Ajoute le fichier ou le dossier `rel`, sans suivre de lien ; absent : rien.
fn add(tar: &mut tar::Builder<impl Write>, root: &OwnedFd, rel: &str) -> io::Result<()> {
    let fd = match files::open_beneath(root, rel, libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK) {
        Ok(fd) => fd,
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ELOOP)) => return Ok(()),
        Err(e) => return Err(e),
    };
    let kind = File::from(fd.try_clone()?).metadata()?;
    if kind.is_dir() {
        for name in wsfiles::names_in(&fd)? {
            match name.to_str() {
                Ok(name) => add(tar, root, &format!("{rel}/{name}"))?,
                Err(_) => tracing::warn!("sauvegarde : nom illisible ignoré dans {rel}"),
            }
        }
    } else if kind.is_file() {
        tar.append_file(rel, &mut File::from(fd))?;
    }
    Ok(())
}

/// Donne chaque fichier de l'archive à `each`, puis lit jusqu'au bout : la somme de
/// contrôle est à la fin.
fn read(
    archive: &Path,
    mut each: impl FnMut(&Path, &mut tar::Entry<GzDecoder<BufReader<File>>>) -> io::Result<()>,
) -> anyhow::Result<()> {
    let mut tar = tar::Archive::new(GzDecoder::new(BufReader::new(File::open(archive)?)));
    for entry in tar.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let ours = path.components().all(|c| matches!(c, Component::Normal(_)))
            && (path == Path::new(DB) || PARTS.iter().any(|p| path.starts_with(p)));
        anyhow::ensure!(
            ours && entry.header().entry_type().is_file(),
            "contenu inattendu : {}",
            path.display()
        );
        each(&path, &mut entry)?;
    }
    io::copy(&mut tar.into_inner(), &mut io::sink())?;
    Ok(())
}

/// Sauvegarde du jour (remplace celle du même jour). Un échec va au fil, une fois par jour.
async fn run(state: &AppState) -> Result<(), String> {
    let b = &state.0.backups;
    let _one = b.one.lock().await;
    let day = today();
    match make(state, &day).await {
        Ok(()) => {
            *b.done.lock().expect("verrou") = Some(day);
            *b.failed.lock().expect("verrou") = None;
            Ok(())
        }
        Err(e) => {
            let reason = format!("{e:#}");
            tracing::error!("sauvegarde impossible : {reason}");
            let before = b.failed.lock().expect("verrou").replace((day.clone(), reason.clone()));
            if before.is_none_or(|(d, _)| d != day) {
                let note = Note::new("app", "error", "Sauvegarde impossible");
                feed::emit(state, note.body(&reason).link("#settings/backup"));
            }
            Err(reason)
        }
    }
}

pub async fn tick(state: &AppState) {
    if due(state) {
        let _ = run(state).await;
    }
}

/// Boucle de fond (lancée par `start_background` si `timings.auto_loop`).
pub async fn watch(state: AppState) {
    tokio::time::sleep(FIRST).await;
    loop {
        tick(&state).await;
        tokio::time::sleep(EVERY).await;
    }
}

// ---- Remettre en place ----

/// Remplace la base, la clé, la mémoire, les skills et les tâches de `data` par ceux de
/// l'archive. Ce qui était là est mis de côté dans le dossier rendu. Rien ne change si
/// l'archive est abîmée ou si EngineX tourne.
pub async fn restore(data: &Path, archive: &Path) -> anyhow::Result<Option<PathBuf>> {
    fs::create_dir_all(data)?;
    let new = tempfile::Builder::new().prefix(".restore-").tempdir_in(data)?;
    read(archive, |path, entry| {
        let dest = new.path().join(path);
        fs::create_dir_all(dest.parent().unwrap_or(new.path()))?;
        entry.unpack(&dest).map(drop)
    })
    .with_context(|| format!("sauvegarde illisible : {}", archive.display()))?;
    db::check(&new.path().join(DB)).await?;
    anyhow::ensure!(
        vault::read_key(&new.path().join(vault::KEY_FILE)).is_some(),
        "sauvegarde sans la clé du coffre"
    );
    db::release(&data.join(DB)).await?;

    let aside = data.join(
        chrono::Local::now()
            .format("before-restore-%Y-%m-%d-%H%M%S")
            .to_string(),
    );
    // Une base abîmée garde son journal à côté d'elle.
    let olds = [DB, "enginex.db-wal", "enginex.db-shm"].into_iter().chain(PARTS);
    let news = [DB].into_iter().chain(PARTS);
    let moves: Vec<(PathBuf, PathBuf)> = olds
        .map(|p| (data.join(p), aside.join(p)))
        .chain(news.map(|p| (new.path().join(p), data.join(p))))
        .collect();
    let mut done: Vec<&(PathBuf, PathBuf)> = Vec::new();
    for m in &moves {
        if fs::symlink_metadata(&m.0).is_err() {
            continue;
        }
        if let Err(e) = fs::create_dir_all(m.1.parent().unwrap_or(data)).and_then(|()| fs::rename(&m.0, &m.1)) {
            for (from, to) in done.into_iter().rev() {
                fs::rename(to, from).with_context(|| format!("{} à remettre à la main", to.display()))?;
            }
            return Err(e).with_context(|| m.1.display().to_string());
        }
        done.push(m);
    }
    Ok(done.iter().any(|m| m.1.starts_with(&aside)).then_some(aside))
}

// ---- Routes ----

async fn view(state: AppState) -> Result<Json<Value>, ApiError> {
    tokio::task::spawn_blocking(move || {
        let f = folder(state.config());
        let failed = state.0.backups.failed.lock().expect("verrou").clone();
        Json(json!({
            "dir": f.dir, "outside": f.outside, "problem": f.problem, "kept": KEPT,
            "items": items(&f.dir), "last_error": failed.map(|(_, reason)| reason),
        }))
    })
    .await
    .map_err(|e| ApiError::Internal(e.into()))
}

pub async fn list(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    view(state).await
}

pub async fn create(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    // Tâche à part : la sauvegarde va au bout même si le navigateur s'en va.
    let s = state.clone();
    tokio::spawn(async move { run(&s).await })
        .await
        .map_err(|e| ApiError::Internal(e.into()))?
        .map_err(ApiError::Invalid)?;
    view(state).await
}
