//! Emplacements des modèles : le dossier historique (`ENGINEX_MODELS`) et
//! chaque sous-dossier de `ENGINEX_STORES` (un SSD monté en `/stores/ssd`…).
//! Le conteneur ne voit que ce qui est monté : l'appli cherche parmi ces
//! dossiers, dit ce qu'ils sont (SSD, HDD, FUSE d'Unraid) et mesure leur débit.

use std::{
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Instant,
};

use axum::{Json, extract::State};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    config::Config,
    error::{ApiError, ApiJson},
    state::{AppState, now},
    system::{set_setting, setting},
};

/// Réglage : chemin de l'emplacement par défaut des téléchargements.
pub const DEFAULT_KEY: &str = "models.store";
/// Taille du fichier d'essai de la mesure.
pub const MEASURE_BYTES: u64 = 1 << 30;
/// Au-delà, téléchargement et déplacement refusés (seuil critique d'Unraid).
pub const FULL_PCT: f64 = 90.0;
/// Au-delà, avertissement dans l'UI.
pub const WARN_PCT: f64 = 70.0;
const CHUNK: usize = 8 << 20;
const PROBE_NAME: &str = ".enginex-speedtest";

/// Mesure ou déplacement en cours (un seul à la fois).
#[derive(Default)]
pub struct StoreJobs {
    pub(crate) current: Mutex<Option<Job>>,
}

#[derive(Clone, Serialize)]
pub(crate) struct Job {
    pub kind: &'static str,
    pub model_id: Option<i64>,
    pub to: Option<String>,
    pub done_bytes: u64,
    pub total_bytes: u64,
    #[serde(skip)]
    pub token: tokio_util::sync::CancellationToken,
}

impl StoreJobs {
    /// Prend la place ; `Busy` si une mesure ou un déplacement tourne.
    pub(crate) fn begin(&self, job: Job) -> Result<(), ApiError> {
        let mut c = self.current.lock().expect("stores");
        if c.is_some() {
            return Err(ApiError::Invalid(
                "Une mesure ou un déplacement est déjà en cours.".into(),
            ));
        }
        *c = Some(job);
        Ok(())
    }

    pub(crate) fn end(&self) {
        *self.current.lock().expect("stores") = None;
    }

    pub(crate) fn progress(&self, done: u64) {
        if let Some(j) = self.current.lock().expect("stores").as_mut() {
            j.done_bytes = done;
        }
    }

    /// Le modèle est en cours de déplacement (lancement refusé).
    pub fn moving(&self, model_id: i64) -> bool {
        self.current
            .lock()
            .expect("stores")
            .as_ref()
            .is_some_and(|j| j.model_id == Some(model_id))
    }

    pub(crate) fn snapshot(&self) -> Option<Job> {
        self.current.lock().expect("stores").clone()
    }
}

/// Un emplacement : `id` = chemin dans le conteneur ; `main` = dossier
/// historique (NULL en base).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Store {
    pub path: PathBuf,
    pub name: String,
    pub main: bool,
}

impl Store {
    pub fn id(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }
}

/// Emplacements présents : le dossier historique puis les sous-dossiers de
/// `stores_dir` (triés, dossiers cachés ignorés).
pub fn list(cfg: &Config) -> Vec<Store> {
    list_in(&cfg.models_dir, &cfg.stores_dir)
}

fn list_in(models_dir: &Path, stores_dir: &Path) -> Vec<Store> {
    let mut out = vec![Store {
        path: models_dir.to_path_buf(),
        name: "models".into(),
        main: true,
    }];
    let mut extra: Vec<Store> = std::fs::read_dir(stores_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            (!name.starts_with('.')).then(|| Store {
                path: e.path(),
                name,
                main: false,
            })
        })
        .filter(|s| s.path != models_dir)
        .collect();
    extra.sort_by(|a, b| a.name.cmp(&b.name));
    out.extend(extra);
    out
}

/// Racine d'un emplacement enregistré en base (`None` = dossier historique).
/// Refusé avec la raison si l'emplacement n'est plus monté.
pub fn root(cfg: &Config, store: Option<&str>) -> Result<PathBuf, ApiError> {
    root_in(&cfg.models_dir, &cfg.stores_dir, store)
}

fn root_in(models_dir: &Path, stores_dir: &Path, store: Option<&str>) -> Result<PathBuf, ApiError> {
    let Some(s) = store else {
        return Ok(models_dir.to_path_buf());
    };
    list_in(models_dir, stores_dir)
        .into_iter()
        .find(|x| x.id() == s)
        .map(|x| x.path)
        .ok_or_else(|| ApiError::Invalid(format!("Emplacement absent : {s} (disque non monté ?)")))
}

/// Valeur à écrire en base pour un emplacement choisi (`None` = historique).
pub fn db_value(cfg: &Config, id: &str) -> Result<Option<String>, ApiError> {
    db_value_in(&cfg.models_dir, &cfg.stores_dir, id)
}

fn db_value_in(models_dir: &Path, stores_dir: &Path, id: &str) -> Result<Option<String>, ApiError> {
    let s = list_in(models_dir, stores_dir)
        .into_iter()
        .find(|x| x.id() == id)
        .ok_or_else(|| ApiError::Invalid(format!("Emplacement inconnu : {id}")))?;
    Ok((!s.main).then(|| s.id()))
}

/// Emplacement des nouveaux téléchargements (valeur en base).
pub async fn default_store(state: &AppState) -> Result<Option<String>, ApiError> {
    match setting(state, DEFAULT_KEY).await? {
        Some(id) => {
            // Absent : refus clair plutôt que de remplir un autre disque.
            root(state.config(), Some(&id))?;
            Ok(Some(id))
        }
        None => Ok(None),
    }
}

// ---- Place ----

/// Libre et total (statvfs).
pub fn space(dir: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    // SAFETY: `c` est une chaîne C valide, `st` est initialisé par statvfs.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let f = st.f_frsize as u64;
    Ok((st.f_bavail as u64 * f, st.f_blocks as u64 * f))
}

/// Occupation (%) une fois `need` octets écrits.
pub fn used_pct_after(free: u64, total: u64, need: u64) -> f64 {
    if total == 0 {
        return 100.0;
    }
    let used = total.saturating_sub(free).saturating_add(need);
    used as f64 * 100.0 / total as f64
}

/// Refus si `need` octets ne tiennent pas (1 Gio de marge) ou mèneraient le
/// disque au-delà de `FULL_PCT`.
pub fn check_room(dir: &Path, need: u64) -> Result<(), ApiError> {
    let (free, total) = space(dir).map_err(|e| ApiError::Invalid(format!("{} : {e}", dir.display())))?;
    if !enginex_hub::download::enough_space(free, need) {
        return Err(ApiError::DiskFull);
    }
    let pct = used_pct_after(free, total, need);
    if pct > FULL_PCT {
        return Err(ApiError::Invalid(format!(
            "{} serait plein à {pct:.0} % (limite {FULL_PCT:.0} %).",
            dir.display()
        )));
    }
    Ok(())
}

/// Emplacement des téléchargements s'il a la place, sinon `/models`.
pub async fn roomy(state: &AppState, need: u64) -> PathBuf {
    let chosen = default_store(state)
        .await
        .and_then(|id| root(state.config(), id.as_deref()));
    match chosen {
        Ok(dir) if check_room(&dir, need).is_ok() => dir,
        _ => state.config().models_dir.clone(),
    }
}

// ---- Nature du disque ----

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Media {
    Ssd,
    Hdd,
    /// FUSE (shfs de `/mnt/user` sur Unraid) : lent, à éviter.
    Fuse,
    Unknown,
}

impl Media {
    fn rank(self) -> u8 {
        match self {
            Self::Ssd => 3,
            Self::Unknown => 2,
            Self::Hdd => 1,
            Self::Fuse => 0,
        }
    }
}

/// Montage le plus profond qui contient `path` : (type, source).
pub fn mount_for(mountinfo: &str, path: &Path) -> Option<(String, String)> {
    let mut best: Option<(usize, String, String)> = None;
    for line in mountinfo.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let Some(mp) = left.split(' ').nth(4) else { continue };
        let mp = unescape(mp);
        let mut r = right.split(' ');
        let (Some(fs), Some(src)) = (r.next(), r.next()) else {
            continue;
        };
        let mpp = Path::new(&mp);
        if path.starts_with(mpp) {
            let depth = mpp.components().count();
            if best.as_ref().is_none_or(|(d, ..)| depth >= *d) {
                best = Some((depth, fs.to_string(), src.to_string()));
            }
        }
    }
    best.map(|(_, fs, src)| (fs, src))
}

/// `\040` (espace) et autres échappements octaux de mountinfo.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 4], 8)
        {
            out.push(v);
            i += 4;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// SSD ou HDD d'après `/sys/class/block/<dev>/queue/rotational` (ou celui du
/// disque parent pour une partition).
pub fn media_of(fs: &str, source: &str, sys_block: &Path) -> Media {
    if fs.starts_with("fuse") {
        return Media::Fuse;
    }
    let Some(dev) = source.strip_prefix("/dev/").and_then(|d| d.rsplit('/').next()) else {
        return Media::Unknown;
    };
    let node = sys_block.join(dev);
    let mut cands = vec![node.join("queue/rotational")];
    if let Ok(real) = std::fs::canonicalize(&node)
        && let Some(parent) = real.parent()
    {
        cands.push(parent.join("queue/rotational"));
    }
    for c in cands {
        if let Ok(v) = std::fs::read_to_string(&c) {
            return match v.trim() {
                "0" => Media::Ssd,
                "1" => Media::Hdd,
                _ => Media::Unknown,
            };
        }
    }
    Media::Unknown
}

fn describe(path: &Path) -> (Option<String>, Option<String>, Media) {
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let info = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    match mount_for(&info, &real) {
        Some((fs, src)) => {
            let m = media_of(&fs, &src, Path::new("/sys/class/block"));
            (Some(fs), Some(src), m)
        }
        None => (None, None, Media::Unknown),
    }
}

// ---- Mesure ----

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Measure {
    pub read_mbps: f64,
    pub write_mbps: f64,
    /// Lecture sans cache (O_DIRECT) ; sinon le cache a pu gonfler le chiffre.
    pub direct: bool,
}

/// Tampon aligné sur 4 Kio (O_DIRECT).
struct Aligned {
    ptr: *mut u8,
    layout: std::alloc::Layout,
}

impl Aligned {
    fn new(len: usize) -> Self {
        let layout = std::alloc::Layout::from_size_align(len, 4096).expect("disposition");
        // SAFETY: taille non nulle, alignement puissance de 2.
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        assert!(!ptr.is_null(), "mémoire");
        Self { ptr, layout }
    }
    fn buf(&mut self) -> &mut [u8] {
        // SAFETY: `ptr` vaut `layout.size()` octets alloués, possédés par self.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.layout.size()) }
    }
}

impl Drop for Aligned {
    fn drop(&mut self) {
        // SAFETY: alloué avec ce même layout.
        unsafe { std::alloc::dealloc(self.ptr, self.layout) }
    }
}

fn is_einval(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(libc::EINVAL)
}

fn drop_cache(f: &std::fs::File) {
    use std::os::fd::AsRawFd;
    // SAFETY: descripteur valide pendant l'appel.
    unsafe {
        libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
    }
}

/// Écrit `bytes` octets dans `<dir>/.enginex-speedtest`, les relit, efface.
/// O_DIRECT quand le système de fichiers l'accepte (FUSE souvent non).
pub fn measure(dir: &Path, bytes: u64) -> std::io::Result<Measure> {
    let probe = dir.join(PROBE_NAME);
    struct Rm(PathBuf);
    impl Drop for Rm {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _rm = Rm(probe.clone());
    let mut buf = Aligned::new(CHUNK);
    // Données non compressibles (btrfs/zfs compressés).
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    for c in buf.buf().chunks_mut(8) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        c.copy_from_slice(&x.to_le_bytes()[..c.len()]);
    }
    let bytes = bytes.div_ceil(CHUNK as u64) * CHUNK as u64;
    let open_w = |direct: bool| {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create(true).truncate(true);
        if direct {
            o.custom_flags(libc::O_DIRECT);
        }
        o.open(&probe)
    };
    let write_all = |f: &mut std::fs::File, buf: &[u8]| -> std::io::Result<()> {
        let mut n = 0;
        while n < bytes {
            f.write_all(buf)?;
            n += buf.len() as u64;
        }
        f.sync_all()
    };
    let t = Instant::now();
    let direct_w = match open_w(true) {
        Ok(mut f) => match write_all(&mut f, buf.buf()) {
            Ok(()) => true,
            Err(e) if is_einval(&e) => false,
            Err(e) => return Err(e),
        },
        Err(e) if is_einval(&e) => false,
        Err(e) => return Err(e),
    };
    let t = if direct_w {
        t
    } else {
        let t = Instant::now();
        let mut f = open_w(false)?;
        write_all(&mut f, buf.buf())?;
        drop_cache(&f);
        t
    };
    let write_s = t.elapsed().as_secs_f64();

    let read_all = |f: &mut std::fs::File, buf: &mut [u8]| -> std::io::Result<u64> {
        let mut n = 0;
        loop {
            let r = f.read(buf)?;
            if r == 0 {
                return Ok(n);
            }
            n += r as u64;
        }
    };
    let t = Instant::now();
    let direct_r = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECT)
        .open(&probe)
    {
        Ok(mut f) => match read_all(&mut f, buf.buf()) {
            Ok(_) => true,
            Err(e) if is_einval(&e) => false,
            Err(e) => return Err(e),
        },
        Err(e) if is_einval(&e) => false,
        Err(e) => return Err(e),
    };
    let t = if direct_r {
        t
    } else {
        let mut f = std::fs::File::open(&probe)?;
        drop_cache(&f);
        let t = Instant::now();
        read_all(&mut f, buf.buf())?;
        t
    };
    let read_s = t.elapsed().as_secs_f64();
    let mb = bytes as f64 / 1e6;
    Ok(Measure {
        read_mbps: mb / read_s.max(1e-6),
        write_mbps: mb / write_s.max(1e-6),
        direct: direct_r,
    })
}

// ---- Routes ----

#[derive(Serialize)]
struct StoreView {
    id: String,
    name: String,
    main: bool,
    default: bool,
    writable: bool,
    free_bytes: Option<u64>,
    total_bytes: Option<u64>,
    used_pct: Option<f64>,
    fs_type: Option<String>,
    source: Option<String>,
    media: Media,
    read_mbps: Option<f64>,
    write_mbps: Option<f64>,
    direct: Option<bool>,
    measured_at: Option<i64>,
    models: i64,
    models_bytes: i64,
}

fn writable(dir: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: chaîne C valide.
    unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
}

/// Classement : débit de lecture mesuré, sinon la nature du disque.
fn best(views: &[StoreView]) -> Option<String> {
    views
        .iter()
        .filter(|v| v.writable)
        .max_by(|a, b| {
            let ka = (a.read_mbps.unwrap_or(-1.0), a.media.rank());
            let kb = (b.read_mbps.unwrap_or(-1.0), b.media.rank());
            ka.0.total_cmp(&kb.0).then(ka.1.cmp(&kb.1))
        })
        .map(|v| v.id.clone())
}

pub async fn list_route(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let cfg = state.config();
    let default = setting(&state, DEFAULT_KEY).await?;
    let measures: Vec<(String, f64, f64, i64, i64)> =
        sqlx::query_as("SELECT path, read_mbps, write_mbps, direct, measured_at FROM stores")
            .fetch_all(&state.0.db)
            .await?;
    let counts: Vec<(Option<String>, i64, i64)> =
        sqlx::query_as("SELECT store, COUNT(*), COALESCE(SUM(size_bytes), 0) FROM models GROUP BY store")
            .fetch_all(&state.0.db)
            .await?;
    let stores = list(cfg);
    let views = tokio::task::spawn_blocking(move || {
        stores
            .into_iter()
            .map(|s| {
                let id = s.id();
                let sp = space(&s.path).ok();
                let (fs_type, source, media) = describe(&s.path);
                let w = writable(&s.path);
                (s, id, sp, fs_type, source, media, w)
            })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|e| ApiError::Internal(e.into()))?;
    let mut out = Vec::new();
    for (s, id, sp, fs_type, source, media, w) in views {
        let m = measures.iter().find(|m| m.0 == id);
        let key = (!s.main).then(|| id.clone());
        let c = counts.iter().find(|c| c.0 == key);
        out.push(StoreView {
            default: if s.main {
                default.is_none()
            } else {
                default.as_deref() == Some(&id)
            },
            name: s.name,
            main: s.main,
            writable: w,
            free_bytes: sp.map(|x| x.0),
            total_bytes: sp.map(|x| x.1),
            used_pct: sp.map(|(f, t)| used_pct_after(f, t, 0)),
            fs_type,
            source,
            media,
            read_mbps: m.map(|m| m.1),
            write_mbps: m.map(|m| m.2),
            direct: m.map(|m| m.3 != 0),
            measured_at: m.map(|m| m.4),
            models: c.map_or(0, |c| c.1),
            models_bytes: c.map_or(0, |c| c.2),
            id,
        });
    }
    // Emplacement par défaut absent (disque non monté) : signalé.
    let missing_default = default.filter(|d| !out.iter().any(|v| &v.id == d));
    let suggested = best(&out);
    let job = state.0.stores.snapshot();
    Ok(Json(json!({
        "stores": out, "suggested": suggested, "missing_default": missing_default,
        "job": job, "warn_pct": WARN_PCT, "full_pct": FULL_PCT,
    })))
}

#[derive(Deserialize)]
pub struct StoreBody {
    store: String,
}

pub async fn set_default(
    State(state): State<AppState>,
    ApiJson(b): ApiJson<StoreBody>,
) -> Result<Json<Value>, ApiError> {
    let v = db_value(state.config(), &b.store)?;
    if !writable(&root(state.config(), v.as_deref())?) {
        return Err(ApiError::Invalid(format!("{} n'est pas inscriptible.", b.store)));
    }
    set_setting(&state, DEFAULT_KEY, v.as_deref()).await?;
    Ok(Json(json!({ "ok": true })))
}

pub async fn measure_route(
    State(state): State<AppState>,
    ApiJson(b): ApiJson<StoreBody>,
) -> Result<Json<Value>, ApiError> {
    let cfg = state.config();
    let dir = root(cfg, db_value(cfg, &b.store)?.as_deref())?;
    if state.0.downloads.busy() {
        return Err(ApiError::Invalid(
            "Un téléchargement est en cours : il fausserait la mesure.".into(),
        ));
    }
    if matches!(
        state.0.supervisor.state(),
        enginex_engine::supervisor::EngineState::Starting { .. }
    ) {
        return Err(ApiError::Invalid(
            "Un modèle est en cours de chargement : il fausserait la mesure.".into(),
        ));
    }
    check_room(&dir, MEASURE_BYTES)?;
    state.0.stores.begin(Job {
        kind: "measure",
        model_id: None,
        to: Some(b.store.clone()),
        done_bytes: 0,
        total_bytes: MEASURE_BYTES,
        token: Default::default(),
    })?;
    let res = tokio::task::spawn_blocking(move || measure(&dir, MEASURE_BYTES)).await;
    state.0.stores.end();
    let m = res
        .map_err(|e| ApiError::Internal(e.into()))?
        .map_err(|e| ApiError::Invalid(format!("Mesure impossible : {e}")))?;
    sqlx::query(
        "INSERT INTO stores (path, read_mbps, write_mbps, direct, measured_at) VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT(path) DO UPDATE SET read_mbps = excluded.read_mbps, write_mbps = excluded.write_mbps, \
         direct = excluded.direct, measured_at = excluded.measured_at",
    )
    .bind(&b.store)
    .bind(m.read_mbps)
    .bind(m.write_mbps)
    .bind(m.direct as i64)
    .bind(now())
    .execute(&state.0.db)
    .await?;
    Ok(Json(serde_json::to_value(m)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const INFO: &str = "\
22 1 0:21 / / rw,relatime - overlay overlay rw,lowerdir=/x
30 22 8:129 /appdata/enginex/data /data rw - btrfs /dev/sdi1 rw,ssd
31 22 0:45 /user/appdata/enginex/models /models rw - fuse.shfs shfs rw
32 22 8:129 /enginex-models /stores/ssd rw - btrfs /dev/sdi1 rw
33 22 8:1 /x /stores/mon\\040disque rw - xfs /dev/sda1 rw
";

    #[test]
    fn mountinfo() {
        assert_eq!(
            mount_for(INFO, Path::new("/models/a/b.gguf")),
            Some(("fuse.shfs".into(), "shfs".into()))
        );
        assert_eq!(
            mount_for(INFO, Path::new("/stores/ssd")),
            Some(("btrfs".into(), "/dev/sdi1".into()))
        );
        assert_eq!(
            mount_for(INFO, Path::new("/stores/mon disque/m")),
            Some(("xfs".into(), "/dev/sda1".into()))
        );
        // /stores lui-même : la racine du conteneur.
        assert_eq!(mount_for(INFO, Path::new("/stores")).unwrap().0, "overlay");
        assert_eq!(mount_for(INFO, Path::new("/storesx")).unwrap().0, "overlay");
    }

    #[test]
    fn media() {
        let d = tempfile::tempdir().unwrap();
        let sys = d.path();
        std::fs::create_dir_all(sys.join("sdi/queue")).unwrap();
        std::fs::write(sys.join("sdi/queue/rotational"), "0\n").unwrap();
        std::fs::create_dir_all(sys.join("sdi/sdi1")).unwrap();
        std::fs::create_dir_all(sys.join("sda/queue")).unwrap();
        std::fs::write(sys.join("sda/queue/rotational"), "1\n").unwrap();
        std::os::unix::fs::symlink(sys.join("sdi/sdi1"), sys.join("sdi1")).unwrap();
        assert_eq!(media_of("btrfs", "/dev/sdi1", sys), Media::Ssd);
        assert_eq!(media_of("btrfs", "/dev/sdi", sys), Media::Ssd);
        assert_eq!(media_of("xfs", "/dev/sda", sys), Media::Hdd);
        assert_eq!(media_of("fuse.shfs", "shfs", sys), Media::Fuse);
        assert_eq!(media_of("overlay", "overlay", sys), Media::Unknown);
        assert_eq!(media_of("ext4", "/dev/nvme9n1", sys), Media::Unknown);
    }

    #[test]
    fn room() {
        assert!((used_pct_after(50, 100, 30) - 80.0).abs() < 1e-9);
        assert_eq!(used_pct_after(0, 0, 0), 100.0);
    }

    #[test]
    fn measure_small() {
        let d = tempfile::tempdir().unwrap();
        let m = measure(d.path(), 16 << 20).unwrap();
        assert!(m.read_mbps > 0.0 && m.write_mbps > 0.0);
        assert!(!d.path().join(PROBE_NAME).exists());
    }

    #[test]
    fn listing_and_roots() {
        let d = tempfile::tempdir().unwrap();
        let (m, st) = (d.path().join("models"), d.path().join("stores"));
        std::fs::create_dir_all(&m).unwrap();
        assert_eq!(list_in(&m, &st).len(), 1);
        std::fs::create_dir_all(st.join("ssd")).unwrap();
        std::fs::create_dir_all(st.join(".cache")).unwrap();
        std::fs::create_dir_all(st.join("b")).unwrap();
        let l = list_in(&m, &st);
        assert_eq!(
            l.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["models", "b", "ssd"]
        );
        let ssd = st.join("ssd").to_string_lossy().into_owned();
        assert_eq!(root_in(&m, &st, None).unwrap(), m);
        assert_eq!(root_in(&m, &st, Some(&ssd)).unwrap(), st.join("ssd"));
        assert!(root_in(&m, &st, Some("/etc")).is_err());
        assert_eq!(db_value_in(&m, &st, &ssd).unwrap(), Some(ssd.clone()));
        assert_eq!(db_value_in(&m, &st, &m.to_string_lossy()).unwrap(), None);
        assert!(db_value_in(&m, &st, "/tmp").is_err());
        std::fs::remove_dir(st.join("ssd")).unwrap();
        assert!(matches!(root_in(&m, &st, Some(&ssd)), Err(ApiError::Invalid(_))));
    }
}
