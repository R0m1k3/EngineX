//! Hugging Face (recherche, fiche d'un dépôt, verdict de place),
//! file des téléchargements et modèles locaux.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Component, Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Json,
    extract::{Path as UrlPath, Query, State},
};
use enginex_hub::{
    download::{self, DownloadError},
    fit::{self, CardVram, FitInput, FitReport, KvType},
    gguf::{self, GgufMeta},
    hf::{FileSpec, RepoInfo},
};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::native::venus;
use crate::{
    error::{ApiError, ApiJson},
    state::{AppState, now},
    stores,
};

static REPO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]*/[A-Za-z0-9._-]+$").expect("motif"));

const SEARCH_TTL: Duration = Duration::from_secs(60);
const REPO_TTL: Duration = Duration::from_secs(600);
const HEADER_TTL: Duration = Duration::from_secs(24 * 3600);
const CACHE_MAX: usize = 500;

pub fn valid_repo(repo: &str) -> bool {
    REPO.is_match(repo) && !repo.contains("..")
}

/// Nom de fichier venu de Hugging Face : relatif, sans `..`, `.gguf`.
pub fn valid_file(name: &str) -> bool {
    let p = Path::new(name);
    name.to_ascii_lowercase().ends_with(".gguf")
        && !name.starts_with('/')
        && p.components().all(|c| matches!(c, Component::Normal(_)))
}

/// Chemin local d'un fichier d'un dépôt, vérifié sous `models_dir`.
pub fn model_path(models_dir: &Path, repo: &str, file: &str) -> Result<PathBuf, ApiError> {
    if !valid_repo(repo) || !(valid_file(file) || crate::native::owns(repo, file)) {
        return Err(ApiError::BadRequest);
    }
    let p = models_dir.join(crate::native::folder(repo)).join(file);
    if !p.starts_with(models_dir) {
        return Err(ApiError::BadRequest);
    }
    Ok(p)
}

fn part_of(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

// ---- Cache des réponses Hugging Face ----

fn cache_get(state: &AppState, key: &str, ttl: Duration) -> Option<Value> {
    let c = state.0.hf_cache.lock().expect("cache");
    c.get(key).filter(|(t, _)| t.elapsed() < ttl).map(|(_, v)| v.clone())
}

fn cache_put(state: &AppState, key: String, v: Value) {
    let mut c = state.0.hf_cache.lock().expect("cache");
    if c.len() >= CACHE_MAX {
        c.clear();
    }
    c.insert(key, (Instant::now(), v));
}

pub async fn repo_info(state: &AppState, repo: &str) -> Result<RepoInfo, ApiError> {
    if repo == venus::REPO {
        return Ok(venus::info());
    }
    let key = format!("repo:{repo}");
    if let Some(v) = cache_get(state, &key, REPO_TTL) {
        return Ok(serde_json::from_value(v)?);
    }
    let info = state.0.hf.repo(repo).await?;
    cache_put(state, key, serde_json::to_value(&info)?);
    Ok(info)
}

async fn header(state: &AppState, repo: &str, file: &str) -> Result<GgufMeta, ApiError> {
    let key = format!("header:{repo}/{file}");
    if let Some(v) = cache_get(state, &key, HEADER_TTL) {
        return Ok(serde_json::from_value(v)?);
    }
    let meta = state.0.hf.header(repo, file).await?;
    cache_put(state, key, serde_json::to_value(&meta)?);
    Ok(meta)
}

// ---- Routes Hugging Face ----

mod discovery;
pub use discovery::{libraries, search};

#[derive(Deserialize)]
pub struct RepoQuery {
    repo: String,
}

pub async fn repo(State(state): State<AppState>, Query(q): Query<RepoQuery>) -> Result<Json<RepoInfo>, ApiError> {
    if !valid_repo(&q.repo) {
        return Err(ApiError::BadRequest);
    }
    Ok(Json(repo_info(&state, &q.repo).await?))
}

/// VRAM disponible par carte : totale (nvidia-smi) moins la part des autres.
pub async fn cards(state: &AppState) -> (Vec<CardVram>, Option<i64>) {
    let gpus = crate::engine_api::sample_gpus(state).await;
    let others = state.0.vram_others.lock().expect("vram").clone();
    let cards = gpus
        .iter()
        .enumerate()
        .map(|(i, g)| CardVram {
            total_mib: g.total_mib.max(0) as u64,
            others_mib: others.as_ref().and_then(|(_, o)| o.get(i).copied()).unwrap_or(0),
        })
        .collect();
    (cards, others.map(|(t, _)| t))
}

#[derive(Deserialize)]
pub struct FitQuery {
    repo: String,
    file: String,
    ctx: Option<u64>,
    kv: Option<String>,
    mmproj: Option<String>,
}

pub async fn fit_route(State(state): State<AppState>, Query(q): Query<FitQuery>) -> Result<Json<Value>, ApiError> {
    if !valid_repo(&q.repo) || !valid_file(&q.file) {
        return Err(ApiError::BadRequest);
    }
    let kv = KvType::parse(q.kv.as_deref().unwrap_or("q8_0")).ok_or(ApiError::BadRequest)?;
    let ctx = q.ctx.unwrap_or(65536);
    if !(512..=1_048_576).contains(&ctx) {
        return Err(ApiError::BadRequest);
    }
    let info = repo_info(&state, &q.repo).await?;
    let group = info
        .groups
        .iter()
        .find(|g| g.files.iter().any(|f| f.name == q.file))
        .ok_or(ApiError::NotFound)?;
    let mmproj_bytes = match &q.mmproj {
        Some(m) => {
            info.mmproj
                .iter()
                .find(|f| &f.name == m)
                .ok_or(ApiError::BadRequest)?
                .size
        }
        None => 0,
    };
    let mut meta = header(&state, &q.repo, &group.files[0].name)
        .await?
        .with_file_len(group.files[0].size);
    // Table engram (Qwen4) : Unsloth la met dans le dernier fragment, dont
    // l'en-tête donne la taille (hors VRAM).
    if meta.per_layer_embd && meta.engram_bytes.is_none() {
        for f in group.files.iter().skip(1).rev() {
            let h = header(&state, &q.repo, &f.name).await?.with_file_len(f.size);
            if h.engram_bytes.is_some() {
                meta.engram_bytes = h.engram_bytes;
                break;
            }
        }
    }
    let (cards, measured_at) = cards(&state).await;
    let report = fit::estimate(
        &FitInput {
            meta: &meta,
            weights_bytes: group.total_size,
            mmproj_bytes,
            ctx,
            parallel: 1,
            kv,
            fit_target_mib: 1024,
            draft_bytes: 0,
            flash_attn: true,
            ubatch: 0,
            mtp: false,
            engram_bytes: meta.engram_bytes.unwrap_or(0),
        },
        &cards,
    );
    Ok(Json(
        json!({ "report": report, "meta": meta, "measured_at": measured_at }),
    ))
}

// ---- File des téléchargements ----

/// File unique : un téléchargement actif à la fois.
#[derive(Default)]
pub struct DownloadQueue {
    notify: Notify,
    // Une réservation couvre toutes les quantifications et tous les supports du dépôt.
    repos: Mutex<HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>,
    /// Téléchargement en cours : id, jeton d'annulation, octets reçus.
    current: Mutex<Option<(i64, CancellationToken, u64)>>,
    /// Octets reçus des dernières secondes (vitesse).
    samples: Mutex<VecDeque<(Instant, u64)>>,
}

impl DownloadQueue {
    pub(crate) async fn reserve(&self, repo: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut repos = self.repos.lock().expect("dépôts");
            repos.retain(|_, w| w.strong_count() > 0);
            let slot = repos.entry(repo.to_owned()).or_default();
            slot.upgrade().unwrap_or_else(|| {
                let lock = std::sync::Arc::new(tokio::sync::Mutex::new(()));
                *slot = std::sync::Arc::downgrade(&lock);
                lock
            })
        };
        lock.lock_owned().await
    }

    /// Un téléchargement de modèle est en cours.
    pub fn busy(&self) -> bool {
        self.current.lock().expect("file").is_some()
    }

    fn progress(&self, id: i64, bytes: u64) {
        if let Some(c) = self.current.lock().expect("file").as_mut()
            && c.0 == id
        {
            c.2 = bytes;
        }
        let mut s = self.samples.lock().expect("file");
        let now = Instant::now();
        s.push_back((now, bytes));
        while s
            .front()
            .is_some_and(|(t, _)| now.duration_since(*t) > Duration::from_secs(5))
        {
            s.pop_front();
        }
    }

    fn speed(&self) -> u64 {
        let s = self.samples.lock().expect("file");
        match (s.front(), s.back()) {
            (Some((t0, b0)), Some((t1, b1))) if t1 > t0 && b1 >= b0 => {
                ((b1 - b0) as f64 / t1.duration_since(*t0).as_secs_f64()) as u64
            }
            _ => 0,
        }
    }

    fn cancel(&self, id: i64) -> bool {
        match self.current.lock().expect("file").as_ref() {
            Some((cur, tok, _)) if *cur == id => {
                tok.cancel();
                true
            }
            _ => false,
        }
    }
}

#[derive(Deserialize)]
pub struct NewDownload {
    repo: String,
    #[serde(default)]
    quant: String,
    mtp: Option<String>,
    /// Brouillon DFlash, téléchargé seul comme un fichier MTP.
    dflash: Option<String>,
    mmproj: Option<String>,
    /// Emplacement (id de `/api/stores`) ; absent = emplacement par défaut.
    store: Option<String>,
}

pub async fn create_download(
    State(state): State<AppState>,
    ApiJson(b): ApiJson<NewDownload>,
) -> Result<Json<Value>, ApiError> {
    if !valid_repo(&b.repo) {
        return Err(ApiError::BadRequest);
    }
    let info = repo_info(&state, &b.repo).await?;
    if info.gated {
        return Err(ApiError::GatedRepo);
    }
    let draft = match (&b.mtp, &b.dflash) {
        (Some(_), Some(_)) => return Err(ApiError::BadRequest),
        (Some(name), None) => Some((name, &info.mtp)),
        (None, Some(name)) => Some((name, &info.dflash)),
        (None, None) => None,
    };
    let mut files = if let Some((name, list)) = draft {
        if !b.quant.is_empty() || b.mmproj.is_some() {
            return Err(ApiError::BadRequest);
        }
        vec![
            list.iter()
                .find(|f| f.name == *name)
                .ok_or(ApiError::BadRequest)?
                .clone(),
        ]
    } else {
        info.groups
            .iter()
            .find(|g| g.quant == b.quant)
            .ok_or(ApiError::BadRequest)?
            .files
            .clone()
    };
    if let Some(m) = &b.mmproj {
        files.push(
            info.mmproj
                .iter()
                .find(|f| &f.name == m)
                .ok_or(ApiError::BadRequest)?
                .clone(),
        );
    }
    if files.is_empty()
        || files
            .iter()
            .any(|f| model_path(Path::new("/"), &b.repo, &f.name).is_err())
    {
        return Err(ApiError::BadRequest);
    }
    let _repo = state.0.downloads.reserve(&b.repo).await;
    let main = files[0].name.clone();
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM models WHERE repo = ? AND file = ?")
        .bind(&b.repo)
        .bind(&main)
        .fetch_optional(&state.0.db)
        .await?;
    if exists.is_some() {
        return Err(ApiError::AlreadyDownloaded);
    }
    let pending: Vec<String> =
        sqlx::query_scalar("SELECT files FROM downloads WHERE repo = ? AND state IN ('queued','running','paused')")
            .bind(&b.repo)
            .fetch_all(&state.0.db)
            .await?;
    for f in pending {
        let specs: Vec<FileSpec> = serde_json::from_str(&f)?;
        if specs.first().is_some_and(|s| s.name == main) {
            return Err(ApiError::AlreadyQueued);
        }
    }
    let total: u64 = files.iter().map(|f| f.size).sum();
    let store = match &b.store {
        Some(id) => stores::db_value(state.config(), id)?,
        None => stores::default_store(&state).await?,
    };
    let dir = stores::root(state.config(), store.as_deref())?;
    stores::check_room(&dir, total)?;
    let t = now();
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO downloads (repo, files, mmproj, total_bytes, state, created_at, updated_at, store) \
         VALUES (?, ?, ?, ?, 'queued', ?, ?, ?) RETURNING id",
    )
    .bind(&b.repo)
    .bind(serde_json::to_string(&files)?)
    .bind(&b.mmproj)
    .bind(total as i64)
    .bind(t)
    .bind(t)
    .bind(&store)
    .fetch_one(&state.0.db)
    .await?;
    state.0.downloads.notify.notify_one();
    Ok(Json(json!({ "id": id })))
}

#[derive(sqlx::FromRow)]
struct DownloadRow {
    id: i64,
    repo: String,
    files: String,
    mmproj: Option<String>,
    received_bytes: i64,
    total_bytes: i64,
    state: String,
    error: Option<String>,
    store: Option<String>,
}

pub async fn list_downloads(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let rows: Vec<DownloadRow> = sqlx::query_as(
        "SELECT id, repo, files, mmproj, received_bytes, total_bytes, state, error, store FROM downloads \
         ORDER BY id DESC LIMIT 50",
    )
    .fetch_all(&state.0.db)
    .await?;
    let q = &state.0.downloads;
    let cur = q.current.lock().expect("file").as_ref().map(|(id, _, b)| (*id, *b));
    let speed = q.speed();
    let mut out = Vec::new();
    for r in rows {
        let files: Vec<FileSpec> = serde_json::from_str(&r.files)?;
        let (received, speed) = match cur {
            Some((id, b)) if id == r.id && r.state == "running" => (b, speed),
            _ => (r.received_bytes.max(0) as u64, 0),
        };
        // En cours, mais le disque sert au chargement d'un modèle.
        let held = r.state == "running"
            && stores::root(state.config(), r.store.as_deref())
                .is_ok_and(|d| crate::engine_api::loading_from(&state, crate::engine_api::disk_of(&d)));
        out.push(json!({
            "id": r.id, "repo": r.repo, "files": files, "mmproj": r.mmproj,
            "received_bytes": received, "total_bytes": r.total_bytes, "state": r.state,
            "error": r.error, "speed_bps": speed, "store": r.store, "held": held,
        }));
    }
    Ok(Json(Value::Array(out)))
}

async fn download_state(state: &AppState, id: i64) -> Result<String, ApiError> {
    sqlx::query_scalar("SELECT state FROM downloads WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.0.db)
        .await?
        .ok_or(ApiError::NotFound)
}

async fn set_download_state(state: &AppState, id: i64, st: &str, error: Option<&str>) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE downloads SET state = ?, error = ?, updated_at = ? WHERE id = ?")
        .bind(st)
        .bind(error)
        .bind(now())
        .bind(id)
        .execute(&state.0.db)
        .await
        .map(|_| ())
}

pub async fn pause_download(State(state): State<AppState>, UrlPath(id): UrlPath<i64>) -> Result<Json<Value>, ApiError> {
    let st = download_state(&state, id).await?;
    if !matches!(st.as_str(), "queued" | "running") {
        return Err(ApiError::BadRequest);
    }
    set_download_state(&state, id, "paused", None).await?;
    state.0.downloads.cancel(id);
    Ok(Json(json!({ "ok": true })))
}

pub async fn resume_download(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<i64>,
) -> Result<Json<Value>, ApiError> {
    let st = download_state(&state, id).await?;
    if !matches!(st.as_str(), "paused" | "failed") {
        return Err(ApiError::BadRequest);
    }
    set_download_state(&state, id, "queued", None).await?;
    state.0.downloads.notify.notify_one();
    Ok(Json(json!({ "ok": true })))
}

/// Annule (et supprime les `.part`) ; un téléchargement fini, échoué ou
/// annulé est retiré de la liste.
pub async fn delete_download(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<i64>,
) -> Result<Json<Value>, ApiError> {
    let st = download_state(&state, id).await?;
    if matches!(st.as_str(), "done" | "cancelled" | "failed") {
        if st == "failed" {
            remove_parts(&state, id).await?;
        }
        sqlx::query("DELETE FROM downloads WHERE id = ?")
            .bind(id)
            .execute(&state.0.db)
            .await?;
        return Ok(Json(json!({ "ok": true })));
    }
    set_download_state(&state, id, "cancelled", None).await?;
    // En cours : la boucle supprime les `.part` en voyant l'annulation.
    if !state.0.downloads.cancel(id) {
        remove_parts(&state, id).await?;
    }
    Ok(Json(json!({ "ok": true })))
}

async fn remove_parts(state: &AppState, id: i64) -> Result<(), ApiError> {
    let (repo, files, store): (String, String, Option<String>) =
        sqlx::query_as("SELECT repo, files, store FROM downloads WHERE id = ?")
            .bind(id)
            .fetch_one(&state.0.db)
            .await?;
    let Ok(dir) = stores::root(state.config(), store.as_deref()) else {
        return Ok(());
    };
    let specs: Vec<FileSpec> = serde_json::from_str(&files)?;
    for f in specs {
        if let Ok(p) = model_path(&dir, &repo, &f.name) {
            let _ = tokio::fs::remove_file(part_of(&p)).await;
        }
    }
    Ok(())
}

/// Inscrit les poids natifs déjà installés. À faire avant de relancer le
/// moteur : le preset en service peut changer de modèle. Un échec n'empêche
/// pas l'appli de démarrer, il sera retenté au prochain lancement.
pub async fn adopt(state: &AppState) {
    if let Err(e) = crate::native::nemo::adopt(state).await {
        tracing::warn!("inscription des poids de NemoChonk : {e:#}");
    }
}

/// Au lancement : `running` → `queued`, `.part` orphelins supprimés, boucle.
pub async fn boot(state: &AppState) -> anyhow::Result<()> {
    sqlx::query("UPDATE downloads SET state = 'queued' WHERE state = 'running'")
        .execute(&state.0.db)
        .await?;
    let rows: Vec<(String, String, Option<String>)> =
        sqlx::query_as("SELECT repo, files, store FROM downloads WHERE state IN ('queued','paused','failed')")
            .fetch_all(&state.0.db)
            .await?;
    let mut keep = HashSet::new();
    for (repo, files, store) in rows {
        let Ok(dir) = stores::root(state.config(), store.as_deref()) else {
            continue;
        };
        for f in serde_json::from_str::<Vec<FileSpec>>(&files)? {
            if let Ok(p) = model_path(&dir, &repo, &f.name) {
                keep.insert(part_of(&p));
            }
        }
    }
    // Emplacements présents seulement : un disque absent n'est pas touché.
    let dirs: Vec<PathBuf> = stores::list(state.config()).into_iter().map(|s| s.path).collect();
    tokio::task::spawn_blocking(move || {
        for d in dirs {
            remove_orphans(&d, &keep, 0);
        }
    })
    .await?;
    for repo in sqlx::query_scalar::<_, String>("SELECT DISTINCT repo FROM model_cleanup")
        .fetch_all(state.db())
        .await?
    {
        cleanup(state, &repo).await?;
    }
    let r = state.clone();
    tokio::spawn(async move { refresh_meta(&r).await });
    let s = state.clone();
    tokio::spawn(async move { download_loop(s).await });
    Ok(())
}

/// Relit l'en-tête des modèles locaux : un modèle téléchargé avant l'ajout
/// d'un champ (experts MoE, couches MTP…) le reçoit sans retéléchargement.
async fn refresh_meta(state: &AppState) {
    let rows: Vec<(i64, String, String, String, Option<String>)> =
        sqlx::query_as("SELECT id, repo, shards, meta, store FROM models")
            .fetch_all(&state.0.db)
            .await
            .unwrap_or_default();
    for (id, repo, shards, old, store) in rows {
        if crate::native::standalone(&repo) {
            continue;
        }
        let Ok(dir) = stores::root(state.config(), store.as_deref()) else {
            continue;
        };
        let names: Vec<String> = serde_json::from_str(&shards).unwrap_or_default();
        let Ok(paths) = names
            .iter()
            .map(|n| model_path(&dir, &repo, n))
            .collect::<Result<Vec<_>, _>>()
        else {
            continue;
        };
        let read = tokio::task::spawn_blocking(move || gguf::read_shards(&paths)).await;
        let Ok(Ok(meta)) = read else { continue };
        let Ok(new) = serde_json::to_string(&meta) else {
            continue;
        };
        let same = serde_json::from_str::<Value>(&old).ok() == serde_json::from_str::<Value>(&new).ok();
        if !same {
            let _ = sqlx::query("UPDATE models SET meta = ? WHERE id = ?")
                .bind(&new)
                .bind(id)
                .execute(&state.0.db)
                .await;
        }
    }
}

fn remove_orphans(dir: &Path, keep: &HashSet<PathBuf>, depth: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() && depth < 4 {
            remove_orphans(&p, keep, depth + 1);
        } else if ft.is_file() && p.extension().is_some_and(|x| x == "part") && !keep.contains(&p) {
            tracing::info!("fichier partiel orphelin supprimé : {}", p.display());
            let _ = std::fs::remove_file(&p);
        }
    }
}

async fn download_loop(state: AppState) {
    loop {
        let next: Result<Option<DownloadRow>, _> = sqlx::query_as(
            "SELECT id, repo, files, mmproj, received_bytes, total_bytes, state, error, store FROM downloads \
             WHERE state = 'queued' ORDER BY id LIMIT 1",
        )
        .fetch_optional(&state.0.db)
        .await;
        match next {
            Ok(Some(row)) => run_download(&state, row).await,
            Ok(None) => {
                let _ = tokio::time::timeout(Duration::from_secs(30), state.0.downloads.notify.notified()).await;
            }
            Err(e) => {
                tracing::error!("file des téléchargements : {e}");
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    }
}

fn error_code(e: &DownloadError) -> String {
    match e {
        DownloadError::Cancelled => "cancelled".into(),
        DownloadError::Sha256Mismatch => "sha256_mismatch".into(),
        DownloadError::Status(s) => format!("http_{s}"),
        DownloadError::Network(_) => "network".into(),
        DownloadError::Io(m) if m == "disk_full" => "disk_full".into(),
        DownloadError::Io(m) if m == "store_missing" => "store_missing".into(),
        DownloadError::Io(m) if m == "qengine_install" => "qengine_install".into(),
        DownloadError::Io(_) => "io".into(),
    }
}

async fn run_download(state: &AppState, row: DownloadRow) {
    let id = row.id;
    let token = CancellationToken::new();
    *state.0.downloads.current.lock().expect("file") = Some((id, token.clone(), 0));
    state.0.downloads.samples.lock().expect("file").clear();
    let _ = set_download_state(state, id, "running", None).await;
    let _repo = state.0.downloads.reserve(&row.repo).await;
    let res = download_files(state, &row, &token).await;
    let got = state
        .0
        .downloads
        .current
        .lock()
        .expect("file")
        .take()
        .map(|(_, _, b)| b);
    // Octets reçus gardés pour l'affichage (pause, échec).
    if let Some(b) = got.filter(|b| *b > 0) {
        let _ = sqlx::query("UPDATE downloads SET received_bytes = ? WHERE id = ?")
            .bind(b as i64)
            .bind(id)
            .execute(&state.0.db)
            .await;
    }
    match res {
        Ok(()) => {
            if let Err(e) = finish(state, &row).await {
                tracing::error!("téléchargement {id} : enregistrement du modèle : {e:#}");
                let _ = set_download_state(state, id, "failed", Some("register_failed")).await;
            } else {
                let _ = set_download_state(state, id, "done", None).await;
                crate::feed::emit(
                    state,
                    crate::feed::Note::new("download", "success", format!("Téléchargement fini : {}", row.repo))
                        .link("#models"),
                );
            }
        }
        Err(DownloadError::Cancelled) => {
            // Pause ou annulation : la route a déjà écrit l'état voulu.
            if download_state(state, id).await.ok().as_deref() == Some("cancelled") {
                let _ = remove_parts(state, id).await;
            }
        }
        Err(e) => {
            tracing::warn!("téléchargement {id} : {e}");
            let code = error_code(&e);
            if e == DownloadError::Sha256Mismatch {
                let _ = remove_parts(state, id).await;
            }
            let _ = set_download_state(state, id, "failed", Some(&code)).await;
            crate::feed::emit(
                state,
                crate::feed::Note::new("download", "error", format!("Téléchargement en échec : {}", row.repo))
                    .body(e.to_string())
                    .link("#models"),
            );
        }
    }
}

async fn download_files(state: &AppState, row: &DownloadRow, token: &CancellationToken) -> Result<(), DownloadError> {
    let files: Vec<FileSpec> = serde_json::from_str(&row.files).map_err(|e| DownloadError::Io(e.to_string()))?;
    let dir =
        &stores::root(state.config(), row.store.as_deref()).map_err(|_| DownloadError::Io("store_missing".into()))?;
    if row.repo == venus::REPO {
        if files != *venus::FILES {
            return Err(DownloadError::Io(
                "Manifeste Agent-Venus différent de la version prévue.".into(),
            ));
        }
        if let Err(e) = crate::native::prepare_venus(state, token).await {
            if token.is_cancelled() {
                return Err(DownloadError::Cancelled);
            }
            tracing::warn!("Installation de QEngine pour Agent-Venus : {e:#}");
            return Err(DownloadError::Io("qengine_install".into()));
        }
    }
    let disk = crate::engine_api::disk_of(dir);
    let hold = || crate::engine_api::loading_from(state, disk);
    let mut done: u64 = 0;
    for f in &files {
        let dest =
            model_path(dir, &row.repo, &f.name).map_err(|_| DownloadError::Io("nom de fichier refusé".into()))?;
        if tokio::fs::try_exists(&dest).await? {
            if !download::matches_file(&dest, f, token).await? {
                return Err(DownloadError::Sha256Mismatch);
            }
            done += f.size;
            continue;
        }
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let part = part_of(&dest);
        let have = tokio::fs::metadata(&part).await.map(|m| m.len()).unwrap_or(0);
        let free = download::free_bytes(dir)?;
        if !download::enough_space(free, f.size.saturating_sub(have)) {
            return Err(DownloadError::Io("disk_full".into()));
        }
        let q = &state.0.downloads;
        let base = done;
        let url = if row.repo == venus::REPO {
            state.0.hf.revision_url(&row.repo, venus::REV, &f.name)
        } else {
            state.0.hf.file_url(&row.repo, &f.name)
        };
        let progress = |n| q.progress(row.id, base + n);
        download::fetch_yielding(&state.0.http, &url, &part, f, token, &progress, &hold).await?;
        tokio::fs::rename(&part, &dest).await?;
        done += f.size;
        let _ = sqlx::query("UPDATE downloads SET received_bytes = ?, updated_at = ? WHERE id = ?")
            .bind(done as i64)
            .bind(now())
            .bind(row.id)
            .execute(&state.0.db)
            .await;
    }
    Ok(())
}

/// Fin d'un téléchargement : ligne `models`, GGUF relu, preset auto.
async fn finish(state: &AppState, row: &DownloadRow) -> anyhow::Result<()> {
    let files: Vec<FileSpec> = serde_json::from_str(&row.files)?;
    let shards: Vec<&FileSpec> = files
        .iter()
        .filter(|f| row.mmproj.as_deref() != Some(f.name.as_str()))
        .collect();
    let main = shards
        .first()
        .ok_or_else(|| anyhow::anyhow!("aucun fichier de poids"))?;
    let dir = stores::root(state.config(), row.store.as_deref()).map_err(|e| anyhow::anyhow!("{e}"))?;
    let paths = shards
        .iter()
        .map(|f| model_path(&dir, &row.repo, &f.name))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let meta = if row.repo == venus::REPO {
        venus::meta()
    } else {
        tokio::task::spawn_blocking(move || gguf::read_shards(&paths)).await??
    };
    let sha: HashMap<&str, &str> = files.iter().map(|f| (f.name.as_str(), f.sha256.as_str())).collect();
    let names: Vec<&str> = shards.iter().map(|f| f.name.as_str()).collect();
    let size: u64 = shards.iter().map(|f| f.size).sum();
    let model_id: i64 = sqlx::query_scalar(
        "INSERT INTO models (repo, file, shards, mmproj, size_bytes, sha256, meta, created_at, store) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
    )
    .bind(&row.repo)
    .bind(&main.name)
    .bind(serde_json::to_string(&names)?)
    .bind(&row.mmproj)
    .bind(size as i64)
    .bind(serde_json::to_string(&sha)?)
    .bind(serde_json::to_string(&meta)?)
    .bind(now())
    .bind(&row.store)
    .fetch_one(&state.0.db)
    .await?;
    if !enginex_hub::hf::is_mtp_file(&row.repo, &main.name) && !meta.is_dflash() {
        crate::presets::create_auto(state, model_id).await?;
    }
    Ok(())
}

// ---- Modèles locaux ----

#[derive(sqlx::FromRow)]
pub struct ModelRow {
    pub id: i64,
    pub repo: String,
    pub file: String,
    pub shards: String,
    pub mmproj: Option<String>,
    pub size_bytes: i64,
    pub meta: String,
    /// Emplacement (`None` = dossier historique).
    pub store: Option<String>,
}

impl ModelRow {
    /// Racine de l'emplacement du modèle ; refus clair si le disque manque.
    pub fn root(&self, state: &AppState) -> Result<PathBuf, ApiError> {
        stores::root(state.config(), self.store.as_deref())
    }

    /// Brouillon (MTP à part ou DFlash) : accélère un modèle, ne répond pas seul.
    pub fn draft_only(&self) -> Result<bool, ApiError> {
        Ok(enginex_hub::hf::is_mtp_file(&self.repo, &self.file)
            || serde_json::from_str::<GgufMeta>(&self.meta)?.is_dflash())
    }

    /// Nom à montrer : le fichier, ou le dépôt pour des poids en plusieurs morceaux.
    pub fn label(&self) -> &str {
        if crate::native::standalone(&self.repo) {
            self.repo.rsplit('/').next().unwrap_or(&self.repo)
        } else {
            &self.file
        }
    }

    /// Fichiers du modèle : tranches puis mmproj.
    pub fn files(&self) -> Result<Vec<String>, ApiError> {
        let mut names: Vec<String> = serde_json::from_str(&self.shards)?;
        names.extend(self.mmproj.clone());
        Ok(names)
    }
}

pub async fn model(state: &AppState, id: i64) -> Result<ModelRow, ApiError> {
    sqlx::query_as("SELECT id, repo, file, shards, mmproj, size_bytes, meta, store FROM models WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.0.db)
        .await?
        .ok_or(ApiError::NotFound)
}

pub async fn list_models(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let rows: Vec<ModelRow> = sqlx::query_as(
        "SELECT id, repo, file, shards, mmproj, size_bytes, meta, store FROM models ORDER BY repo, file",
    )
    .fetch_all(&state.0.db)
    .await?;
    let presets: Vec<(i64, i64)> = sqlx::query_as("SELECT id, model_id FROM presets ORDER BY id")
        .fetch_all(&state.0.db)
        .await?;
    let mut out = Vec::new();
    for r in rows {
        let ids: Vec<i64> = presets.iter().filter(|(_, m)| *m == r.id).map(|(p, _)| *p).collect();
        let available = match r.root(&state) {
            Ok(d) => model_path(&d, &r.repo, &r.file).is_ok_and(|p| p.is_file()),
            Err(_) => false,
        };
        let store = match &r.store {
            Some(s) => s.clone(),
            None => state.config().models_dir.to_string_lossy().into_owned(),
        };
        out.push(json!({
            "store": store, "available": available,
            "moving": state.0.stores.moving(r.id),
            "id": r.id, "repo": r.repo, "file": r.file,
            "mtp_file": enginex_hub::hf::is_mtp_file(&r.repo, &r.file),
            "shards": serde_json::from_str::<Value>(&r.shards)?,
            "mmproj": r.mmproj, "size_bytes": r.size_bytes,
            "meta": serde_json::from_str::<Value>(&r.meta)?, "presets": ids,
        }));
    }
    Ok(Json(Value::Array(out)))
}

pub async fn delete_model(State(state): State<AppState>, UrlPath(id): UrlPath<i64>) -> Result<Json<Value>, ApiError> {
    let m = model(&state, id).await?;
    if crate::model_move::in_use(&state, id).await? {
        return Err(ApiError::ModelInUse);
    }
    if m.draft_only()? {
        let linked: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM presets WHERE json_extract(settings, '$.spec.draft_model_id') = ?)",
        )
        .bind(id)
        .fetch_one(&state.0.db)
        .await?;
        if linked {
            return Err(ApiError::Invalid(
                "Désactivez ce brouillon dans les presets qui l’utilisent.".into(),
            ));
        }
    }
    remove_model(&state, &m).await?;
    Ok(Json(json!({ "ok": true })))
}

/// Supprime les fichiers d'un modèle et sa ligne (ses presets partent avec,
/// `ON DELETE CASCADE`).
pub async fn remove_model(state: &AppState, m: &ModelRow) -> Result<(), ApiError> {
    if state.0.stores.moving(m.id) {
        return Err(ApiError::ModelInUse);
    }
    let _repo = state.0.downloads.reserve(&m.repo).await;
    let current = model(state, m.id).await?;
    if current.repo != m.repo || current.file != m.file || crate::model_move::in_use(state, m.id).await? {
        return Err(ApiError::ModelInUse);
    }
    current.root(state)?;
    let mut tx = state.db().begin().await?;
    let linked: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM presets p WHERE json_extract(p.settings, '$.spec.draft_model_id')=? OR (p.model_id=? AND (EXISTS(SELECT 1 FROM turn_requests WHERE preset_id=p.id AND phase IN ('queued','sending','inProgress')) OR EXISTS(SELECT 1 FROM bench_runs WHERE preset_id=p.id AND status='running'))))")
        .bind(m.id).bind(m.id).fetch_one(&mut *tx).await?;
    if linked {
        return Err(ApiError::ModelInUse);
    }
    sqlx::query("DELETE FROM settings WHERE key='preset.default' AND value IN (SELECT CAST(id AS TEXT) FROM presets WHERE model_id=?)").bind(m.id).execute(&mut *tx).await?;
    sqlx::query("DELETE FROM models WHERE id=?")
        .bind(m.id)
        .execute(&mut *tx)
        .await?;
    retire(state, &current, tx).await
}

pub(crate) async fn retire(
    state: &AppState,
    m: &ModelRow,
    mut tx: sqlx::Transaction<'_, sqlx::Sqlite>,
) -> Result<(), ApiError> {
    for file in m.files()? {
        sqlx::query("INSERT INTO model_cleanup(repo,store,file) VALUES(?,?,?)")
            .bind(&m.repo)
            .bind(&m.store)
            .bind(file)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    cleanup(state, &m.repo).await
}

// Sous réservation du dépôt, ou au démarrage avant les téléchargements.
async fn cleanup(state: &AppState, repo: &str) -> Result<(), ApiError> {
    let rows: Vec<(i64, Option<String>, String)> =
        sqlx::query_as("SELECT id,store,file FROM model_cleanup WHERE repo=?")
            .bind(repo)
            .fetch_all(state.db())
            .await?;
    for (id, store, file) in rows {
        let Ok(dir) = stores::root(state.config(), store.as_deref()) else {
            continue;
        };
        let owned:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM models WHERE repo=?1 AND store IS ?2 AND (file=?3 OR mmproj=?3 OR EXISTS(SELECT 1 FROM json_each(shards) WHERE value=?3)))").bind(repo).bind(&store).bind(&file).fetch_one(state.db()).await?;
        if !owned {
            let pending:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM downloads WHERE repo=? AND store IS ? AND state IN ('queued','paused','running') AND EXISTS(SELECT 1 FROM json_each(files) WHERE json_extract(value,'$.name')=?))").bind(repo).bind(&store).bind(&file).fetch_one(state.db()).await?;
            if pending {
                continue;
            }
            if let Err(e) = remove_files(&dir, repo, &[file]).await {
                tracing::warn!("nettoyage différé {id} : {e}");
                sqlx::query("UPDATE model_cleanup SET last_error=? WHERE id=?")
                    .bind(e.to_string())
                    .bind(id)
                    .execute(state.db())
                    .await?;
                continue;
            }
        }
        sqlx::query("DELETE FROM model_cleanup WHERE id=?")
            .bind(id)
            .execute(state.db())
            .await?;
    }
    Ok(())
}

/// Supprime des fichiers d'un dépôt et les dossiers vidés jusqu'à `dir`.
pub(crate) async fn remove_files(dir: &Path, repo: &str, names: &[String]) -> Result<(), ApiError> {
    for n in names {
        let p = model_path(dir, repo, n)?;
        if let Err(e) = tokio::fs::remove_file(&p).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(ApiError::Internal(e.into()));
        }
        let mut d = p.parent().map(Path::to_path_buf);
        while let Some(x) = d {
            if x == *dir || tokio::fs::remove_dir(&x).await.is_err() {
                break;
            }
            d = x.parent().map(Path::to_path_buf);
        }
    }
    Ok(())
}

/// Verdict de place d'un modèle local avec les réglages d'un preset.
pub async fn local_fit(
    state: &AppState,
    m: &ModelRow,
    s: &enginex_engine::args::PresetSettings,
) -> Result<FitReport, ApiError> {
    let mut meta: GgufMeta = serde_json::from_str(&m.meta)?;
    // Les modèles importés avant la lecture du tableau KV n'ont gardé que son maximum.
    if meta.arch == "nemochonk"
        && meta.attention_layers.is_none()
        && let Ok(path) = m.root(state).and_then(|d| model_path(&d, &m.repo, &m.file))
        && let Ok(Ok(new)) = tokio::task::spawn_blocking(move || gguf::read_file(&path)).await
        && new.arch == meta.arch
        && new.attention_layers.is_some()
    {
        meta.attention_layers = new.attention_layers;
        meta.indexer_key_length = new.indexer_key_length;
        sqlx::query("UPDATE models SET meta = ? WHERE id = ? AND meta = ?")
            .bind(serde_json::to_string(&meta)?)
            .bind(m.id)
            .bind(&m.meta)
            .execute(&state.0.db)
            .await?;
    }
    let mmproj_bytes = match (&m.mmproj, s.mmproj) {
        (Some(f), true) => match m.root(state).and_then(|d| model_path(&d, &m.repo, f)) {
            Ok(p) => tokio::fs::metadata(p).await.map(|x| x.len()).unwrap_or(0),
            Err(_) => 0,
        },
        _ => 0,
    };
    let draft_bytes = match (s.spec.draft, s.spec.draft_model_id) {
        (enginex_engine::args::DraftKind::Model | enginex_engine::args::DraftKind::Mtp, Some(d)) if d != m.id => {
            model(state, d).await.map(|d| d.size_bytes.max(0) as u64).unwrap_or(0)
        }
        _ => 0,
    };
    let (cards, _) = cards(state).await;
    let devices = s.cuda_devices(cards.len());
    let selected: Vec<_> = devices.iter().map(|&i| cards[i]).collect();
    let mut report = fit::estimate(
        &FitInput {
            meta: &meta,
            weights_bytes: m.size_bytes.max(0) as u64,
            mmproj_bytes,
            ctx: s.ctx,
            parallel: s.parallel,
            kv: KvType::parse(&s.kv_type).unwrap_or(KvType::Q8_0),
            fit_target_mib: s.fit_target_mib,
            draft_bytes,
            flash_attn: s.flash_attn,
            ubatch: s.ubatch.unwrap_or(0),
            mtp: s.spec.draft == enginex_engine::args::DraftKind::Mtp && (meta.has_mtp() || draft_bytes > 0),
            engram_bytes: meta.engram_bytes.unwrap_or(0),
        },
        &selected,
    );
    for (card, index) in report.cards.iter_mut().zip(devices) {
        card.device = index;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation() {
        assert!(valid_repo("unsloth/Qwen3-0.6B-GGUF"));
        assert!(!valid_repo("../etc"));
        assert!(!valid_repo("a/b/c"));
        assert!(!valid_repo("a/.."));
        assert!(valid_file("BF16/M-BF16-00001-of-00002.gguf"));
        assert!(!valid_file("../x.gguf"));
        assert!(!valid_file("/x.gguf"));
        assert!(!valid_file("x.bin"));
        let d = Path::new("/models");
        assert_eq!(model_path(d, "a/b", "c.gguf").unwrap(), Path::new("/models/a/b/c.gguf"));
        assert!(model_path(d, "a/b", "x/../../c.gguf").is_err());
    }
}
