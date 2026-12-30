//! Superviseur : un seul llama-server à la fois, lancé par EngineX dans son
//! propre groupe de processus, écoutant sur 127.0.0.1. Suit le chargement,
//! garde les logs, rend la cause d'un échec, arrête proprement.

use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use serde::Serialize;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::watch,
};

use crate::probe;

/// Lignes de log gardées en mémoire.
const LOG_LINES: usize = 2000;
/// Taille du fichier de log avant rotation.
const LOG_MAX: u64 = 20 << 20;
const POLL: Duration = Duration::from_millis(500);
/// Sondage de `/health` pendant le chargement : le modèle sert dès qu'il est prêt.
const LOAD_POLL: Duration = Duration::from_millis(100);
const TERM_GRACE: Duration = Duration::from_secs(5);
const EXIT_WAIT: Duration = Duration::from_secs(10);
/// Un moteur sans SO_REUSEADDR peut laisser des connexions en TIME_WAIT pendant une minute.
const PORT_WAIT: Duration = Duration::from_secs(75);
pub const PORT_BUSY: &str = "Le port HTTP du moteur est encore occupé.";
const VRAM_WAIT: Duration = Duration::from_secs(15);
/// Écart toléré avec l'occupation d'avant le lancement (Mio par carte).
const VRAM_SLACK: i64 = 256;
/// Occupation inchangée depuis ce délai : le reste appartient à d'autres programmes.
const VRAM_STEADY: Duration = Duration::from_secs(4);

#[derive(Clone, Debug)]
pub struct SupervisorConfig {
    pub port: u16,
    pub log_path: PathBuf,
    pub nvidia_smi: PathBuf,
    /// Chargement arrêté après ce délai sans progrès (octets lus, mémoire, log).
    pub ready_timeout: Duration,
    /// Durée maximale d'un chargement, même s'il progresse.
    pub load_limit: Duration,
}

#[derive(Clone, Debug)]
pub struct LaunchSpec {
    pub bin: PathBuf,
    pub isolated_dir: Option<PathBuf>,
    pub argv: Vec<String>,
    pub model_bytes: u64,
    pub preset_id: i64,
    /// Variables d'environnement en plus (`CUDA_SCALE_LAUNCH_QUEUES`…).
    pub env: Vec<(String, String)>,
    /// Même lancement sans décodage spéculatif : tenté une fois si llama-server
    /// s'arrête pendant le chargement (contexte MTP ou brouillon refusé, VRAM).
    pub fallback_argv: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum EngineState {
    Stopped,
    Starting {
        preset_id: i64,
        progress: u8,
    },
    Ready {
        preset_id: i64,
        pid: u32,
    },
    Failed {
        preset_id: i64,
        cause: String,
        last_lines: Vec<String>,
    },
    Stopping,
}

impl EngineState {
    pub fn preset_id(&self) -> Option<i64> {
        match self {
            Self::Starting { preset_id, .. } | Self::Ready { preset_id, .. } | Self::Failed { preset_id, .. } => {
                Some(*preset_id)
            }
            _ => None,
        }
    }
}

/// Cause lisible d'un échec, tirée des dernières lignes de log.
pub fn failure_cause(lines: &[String]) -> String {
    let all = lines.join("\n").to_ascii_lowercase();
    if all.contains("couldn't bind http server socket")
        || all.contains("couldn't bind to server socket")
        || all.contains("address already in use")
    {
        PORT_BUSY.into()
    } else if all.contains("cudamalloc failed") || all.contains("out of memory") {
        "VRAM insuffisante".into()
    } else if all.contains("unknown model architecture") {
        "architecture non prise en charge par cette version de llama.cpp".into()
    } else if all.contains("failed to load model") || all.contains("error loading model") {
        "fichier du modèle illisible".into()
    } else if all.contains("segmentation fault") {
        "llama-server a planté (segmentation fault)".into()
    } else {
        "llama-server s'est arrêté".into()
    }
}

/// Ligne de log d'un échec propre au décodage spéculatif (motifs de
/// llama.cpp b12464, repris de Loki).
pub fn spec_failure(lines: &[String]) -> Option<String> {
    const PATTERNS: [&str; 4] = [
        "failed to create mtp context",
        "failed to load draft model",
        "failed to initialize speculative decoding context",
        "failed to create draft context",
    ];
    // Depuis le motif : sans l'horodatage ni le niveau de llama.cpp.
    lines.iter().find_map(|l| {
        let low = l.to_ascii_lowercase();
        let at = PATTERNS.iter().filter_map(|p| low.find(p)).min()?;
        Some(l[at..].trim().chars().take(200).collect())
    })
}

struct Running {
    pid: u32,
    child: tokio::process::Child,
    /// Occupation des cartes juste avant le lancement (Mio), si elle est lisible.
    vram: Option<Vec<i64>>,
}

struct Inner {
    cfg: SupervisorConfig,
    state: watch::Sender<EngineState>,
    running: tokio::sync::Mutex<Option<Running>>,
    logs: Mutex<VecDeque<String>>,
    /// Lignes de log reçues depuis le démarrage (signe de progrès).
    lines: AtomicU64,
    /// Numéro du lancement en cours : les tâches d'un ancien lancement s'arrêtent.
    generation: AtomicU64,
    http: reqwest::Client,
    /// Lancements (binaire + argv) qui n'ont chargé que sans brouillon : lancés
    /// directement sans, jusqu'au redémarrage d'EngineX.
    no_spec: Mutex<HashMap<Vec<String>, String>>,
    /// Dernier repli : preset et ligne de log de l'échec.
    fell_back: Mutex<Option<(i64, String)>>,
}

#[derive(Clone)]
pub struct Supervisor(Arc<Inner>);

impl Supervisor {
    pub fn new(cfg: SupervisorConfig) -> Self {
        Self(Arc::new(Inner {
            cfg,
            state: watch::channel(EngineState::Stopped).0,
            running: tokio::sync::Mutex::new(None),
            logs: Mutex::new(VecDeque::with_capacity(LOG_LINES)),
            lines: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            no_spec: Mutex::new(HashMap::new()),
            fell_back: Mutex::new(None),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .no_proxy()
                .build()
                .expect("client HTTP"),
        }))
    }

    pub fn state(&self) -> EngineState {
        self.0.state.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<EngineState> {
        self.0.state.subscribe()
    }

    pub fn logs(&self, tail: usize) -> Vec<String> {
        let l = self.0.logs.lock().expect("logs");
        l.iter().skip(l.len().saturating_sub(tail)).cloned().collect()
    }

    pub fn port(&self) -> u16 {
        self.0.cfg.port
    }

    /// Preset relancé sans décodage spéculatif, et pourquoi.
    pub fn fell_back(&self) -> Option<(i64, String)> {
        self.0.fell_back.lock().expect("repli").clone()
    }

    fn key(spec: &LaunchSpec) -> Vec<String> {
        std::iter::once(spec.bin.display().to_string())
            .chain(spec.argv.iter().cloned())
            .collect()
    }

    fn spawn_child(&self, spec: &LaunchSpec) -> Result<Running, String> {
        let mut cmd = tokio::process::Command::new(&spec.bin);
        cmd.args(&spec.argv)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        if let Some(dir) = &spec.isolated_dir {
            cmd.current_dir(dir)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("CUDA_DEVICE_ORDER", "PCI_BUS_ID");
        }
        if let Some(dir) = probe::lib_dir(&spec.bin) {
            cmd.env("LD_LIBRARY_PATH", dir);
        }
        cmd.envs(spec.env.iter().map(|(k, v)| (k, v)));
        // « Text file busy » : le binaire vient d'être écrit (mise à jour du
        // moteur) et un autre processus en tient encore un descripteur
        // ouvert le temps de son propre lancement. Bref : réessayé.
        let mut tries = 0;
        let mut child = loop {
            match cmd.spawn() {
                Ok(c) => break c,
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 10 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => return Err(format!("lancement de {} : {e}", spec.bin.display())),
            }
        };
        let pid = child.id().ok_or("pid introuvable")?;
        let env: String = spec.env.iter().map(|(k, v)| format!("{k}={v} ")).collect();
        self.log_line(format!("[enginex] {env}{} {}", spec.bin.display(), spec.argv.join(" ")));
        if let Some(out) = child.stdout.take() {
            self.pump(out);
        }
        if let Some(err) = child.stderr.take() {
            self.pump(err);
        }
        Ok(Running { pid, child, vram: None })
    }

    /// Lance llama-server (après avoir arrêté le précédent). Rend la main dès
    /// que le processus tourne ; l'état passe ensuite seul à `Ready` ou `Failed`.
    pub async fn start(&self, spec: LaunchSpec) -> Result<(), String> {
        self.start_if(spec, || true).await
    }

    /// Ne pas lancer le processus si un arrêt a été demandé pendant la bascule.
    pub async fn start_if(&self, mut spec: LaunchSpec, allowed: impl Fn() -> bool) -> Result<(), String> {
        if !allowed() {
            return Err("Arrêt demandé".into());
        }
        let running = self.0.running.lock().await.is_some();
        if running && !self.stop(true).await {
            return Err("Arrêt du processus précédent non confirmé".into());
        }
        let generation = self.0.generation.fetch_add(1, Ordering::SeqCst) + 1;
        // ik_llama.cpp utilise SO_REUSEPORT sans SO_REUSEADDR. Le bind
        // par défaut de Tokio réussirait trop tôt après un arrêt de llama.cpp.
        let strict = spec.isolated_dir.is_some() && spec.bin.ends_with("llama-server");
        let probe_port = || -> std::io::Result<()> {
            let socket = tokio::net::TcpSocket::new_v4()?;
            socket.set_reuseaddr(!strict)?;
            socket.bind((std::net::Ipv4Addr::LOCALHOST, self.port()).into())?;
            socket.listen(1)?;
            Ok(())
        };
        let until = Instant::now() + PORT_WAIT;
        let mut warned = false;
        loop {
            if !self.current(generation) || !allowed() {
                return Err("Arrêt demandé".into());
            }
            // Tester l'écoute réelle sur loopback sans contacter un éventuel serveur tiers.
            match probe_port() {
                Ok(_) => break,
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                    if Instant::now() >= until {
                        return Err(PORT_BUSY.into());
                    }
                    if !warned {
                        self.log_line(format!("[enginex] attente du port local {}", self.port()));
                        warned = true;
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                Err(e) => return Err(format!("Vérification du port local impossible ({e})")),
            }
        }
        let mut running = self.0.running.lock().await;
        if !self.current(generation) || !allowed() || running.is_some() {
            return Err("Chargement interrompu".into());
        }
        self.0.logs.lock().expect("logs").clear();
        let known = self.0.no_spec.lock().expect("repli").get(&Self::key(&spec)).cloned();
        let mut fell_back = None;
        if let Some(why) = known
            && let Some(fb) = spec.fallback_argv.take()
        {
            self.log_line(format!(
                "[enginex] lancé sans décodage spéculatif (échec précédent : {why})"
            ));
            spec.argv = fb;
            fell_back = Some((spec.preset_id, why));
        }
        *self.0.fell_back.lock().expect("repli") = fell_back;
        let vram = self.vram().await;
        let r = self.spawn_child(&spec)?;
        let pid = r.pid;
        *running = Some(Running { vram, ..r });
        self.0.state.send_replace(EngineState::Starting {
            preset_id: spec.preset_id,
            progress: 0,
        });
        let me = self.clone();
        tokio::spawn(async move { me.watch(generation, pid, spec).await });
        Ok(())
    }

    /// Arrête llama-server : SIGTERM au groupe, puis SIGKILL. Avec `wait_vram`,
    /// attend aussi que la VRAM soit rendue (changement de preset).
    pub async fn stop(&self, wait_vram: bool) -> bool {
        let mut running = self.0.running.lock().await;
        self.0.generation.fetch_add(1, Ordering::SeqCst);
        let Some(r) = running.as_mut() else {
            self.0.state.send_replace(EngineState::Stopped);
            return true;
        };
        self.0.state.send_replace(EngineState::Stopping);
        signal_group(r.pid, libc::SIGTERM);
        let exited = matches!(tokio::time::timeout(TERM_GRACE, r.child.wait()).await, Ok(Ok(_)));
        signal_group(r.pid, libc::SIGKILL);
        if !exited && !matches!(tokio::time::timeout(EXIT_WAIT, r.child.wait()).await, Ok(Ok(_))) {
            self.log_line("[enginex] sortie du processus non confirmée".into());
            return false;
        }
        let before = running.take().and_then(|r| r.vram);
        if wait_vram {
            self.wait_vram_released(before).await;
        }
        self.log_line("[enginex] arrêté".into());
        self.0.state.send_replace(EngineState::Stopped);
        true
    }

    async fn vram(&self) -> Option<Vec<i64>> {
        let gpus = probe::read_gpus(&self.0.cfg.nvidia_smi).await.ok()?;
        Some(gpus.iter().map(|g| g.used_mib).collect())
    }

    /// Attend que les cartes retrouvent leur occupation d'avant le lancement.
    /// Le pilote rend la mémoire une à deux secondes après la sortie du
    /// processus. Partir plus tôt fausse la répartition des couches, calculée
    /// par llama.cpp sur la place libre à cet instant.
    async fn wait_vram_released(&self, before: Option<Vec<i64>>) {
        let start = Instant::now();
        let (mut last, mut since) = (Vec::new(), start);
        while start.elapsed() < VRAM_WAIT {
            let Some(used) = self.vram().await else { return };
            let back = |b: &Vec<i64>| used.iter().zip(b).all(|(u, b)| *u <= b + VRAM_SLACK);
            if before.as_ref().is_some_and(back) {
                return;
            }
            if used != last {
                (last, since) = (used, Instant::now());
            } else if since.elapsed() >= VRAM_STEADY {
                return;
            }
            tokio::time::sleep(POLL).await;
        }
    }

    fn current(&self, generation: u64) -> bool {
        self.0.generation.load(Ordering::SeqCst) == generation
    }

    async fn watch(&self, generation: u64, mut pid: u32, mut spec: LaunchSpec) {
        let mut started = Instant::now();
        // Argv d'origine, à retenir si seul le repli charge.
        let mut retried: Option<(Vec<String>, String)> = None;
        let health = format!("http://127.0.0.1:{}/health", self.0.cfg.port);
        let mut ready = false;
        // Dernier progrès vu : octets chargés, lignes de log, et quand.
        let mut mark = (0u64, 0u64);
        let mut moved = Instant::now();
        loop {
            tokio::time::sleep(if ready { POLL } else { LOAD_POLL }).await;
            if !self.current(generation) {
                return;
            }
            let exited = {
                let mut g = self.0.running.lock().await;
                match g.as_mut() {
                    Some(r) if r.pid == pid => r.child.try_wait().ok().flatten().is_some(),
                    _ => return,
                }
            };
            if exited {
                // Laisse le temps aux dernières lignes d'arriver.
                tokio::time::sleep(Duration::from_millis(200)).await;
                if !ready && spec.fallback_argv.is_some() {
                    let before = self.0.running.lock().await.as_ref().and_then(|r| r.vram.clone());
                    self.wait_vram_released(before).await;
                }
                if !self.current(generation) {
                    return;
                }
                let mut running = self.0.running.lock().await;
                if !self.current(generation) {
                    return;
                }
                let vram = running.take().and_then(|r| r.vram);
                // Une trace CUDA peut dépasser les 20 lignes affichées dans l’interface.
                let diagnostic = self.logs(200);
                let last_lines = diagnostic[diagnostic.len().saturating_sub(20)..].to_vec();
                // Repli « sans spéculatif » seulement si le moteur n'a jamais
                // été prêt : un plantage en service (CUDA, mémoire) n'accuse
                // pas le spéculatif et ne relance rien en silence.
                if !ready && let Some(fb) = spec.fallback_argv.take() {
                    let why = spec_failure(&diagnostic).unwrap_or_else(|| failure_cause(&diagnostic));
                    self.log_line(format!(
                        "[enginex] échec avec décodage spéculatif ({why}) : relance sans"
                    ));
                    retried = Some((Self::key(&spec), why.clone()));
                    spec.argv = fb;
                    *self.0.fell_back.lock().expect("repli") = Some((spec.preset_id, why));
                    match self.spawn_child(&spec) {
                        Ok(r) => {
                            pid = r.pid;
                            *running = Some(Running { vram, ..r });
                            started = Instant::now();
                            moved = started;
                            mark = (0, 0);
                            continue;
                        }
                        Err(e) => self.log_line(format!("[enginex] {e}")),
                    }
                }
                self.0.state.send_replace(EngineState::Failed {
                    preset_id: spec.preset_id,
                    cause: failure_cause(&diagnostic),
                    last_lines,
                });
                return;
            }
            if ready {
                continue;
            }
            let ok = self
                .0
                .http
                .get(&health)
                .send()
                .await
                .is_ok_and(|r| r.status().is_success());
            if !self.current(generation) {
                return;
            }
            if ok {
                let _guard = self.0.running.lock().await;
                if !self.current(generation) {
                    return;
                }
                ready = true;
                if let Some((k, why)) = retried.take() {
                    self.0.no_spec.lock().expect("repli").insert(k, why);
                }
                // llama-server peut aussi démarrer en ignorant un brouillon
                // refusé (vocabulaire différent…) : le signaler pareil.
                if spec.argv.iter().any(|x| x == "--spec-type")
                    && let Some(why) = spec_failure(&self.logs(LOG_LINES))
                {
                    *self.0.fell_back.lock().expect("repli") = Some((spec.preset_id, why));
                }
                self.log_line("[enginex] prêt".into());
                self.0.state.send_replace(EngineState::Ready {
                    preset_id: spec.preset_id,
                    pid,
                });
            } else {
                let bytes = load_bytes(pid);
                let now = (bytes, self.0.lines.load(Ordering::Relaxed));
                if now.0 > mark.0 || now.1 != mark.1 {
                    mark = (now.0.max(mark.0), now.1);
                    moved = Instant::now();
                }
                let stalled = moved.elapsed() > self.0.cfg.ready_timeout;
                if stalled || started.elapsed() > self.0.cfg.load_limit {
                    let gib = |b: u64| b as f64 / (1u64 << 30) as f64;
                    self.log_line(format!(
                        "[enginex] délai de chargement dépassé après {} s ({}) : {:.1} Gio chargés sur {:.1}",
                        started.elapsed().as_secs(),
                        if stalled {
                            format!("rien de neuf depuis {} s", moved.elapsed().as_secs())
                        } else {
                            "durée maximale".to_string()
                        },
                        gib(mark.0),
                        gib(spec.model_bytes),
                    ));
                    if !self.stop(false).await {
                        return;
                    }
                    self.0.state.send_replace(EngineState::Failed {
                        preset_id: spec.preset_id,
                        cause: "délai de chargement dépassé".into(),
                        last_lines: self.logs(20),
                    });
                    return;
                }
                let p = percent(mark.0, spec.model_bytes);
                self.0.state.send_if_modified(|s| match s {
                    EngineState::Starting { progress, .. } if *progress != p => {
                        *progress = p;
                        true
                    }
                    _ => false,
                });
            }
        }
    }

    fn log_line(&self, line: String) {
        let mut l = self.0.logs.lock().expect("logs");
        if l.len() == LOG_LINES {
            l.pop_front();
        }
        l.push_back(line);
        self.0.lines.fetch_add(1, Ordering::Relaxed);
    }

    /// Lit une sortie ligne à ligne vers la mémoire et le fichier de log.
    fn pump(&self, r: impl tokio::io::AsyncRead + Unpin + Send + 'static) {
        let me = self.clone();
        tokio::spawn(async move {
            let mut r = BufReader::new(r);
            let path = me.0.cfg.log_path.clone();
            let mut file = open_log(&path).await;
            // Lu en octets : une ligne non UTF-8 ne doit pas arrêter la
            // lecture (tube fermé = llama-server tué par SIGPIPE).
            let mut raw = Vec::new();
            loop {
                raw.clear();
                match r.read_until(b'\n', &mut raw).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                while raw.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
                    raw.pop();
                }
                let line = String::from_utf8_lossy(&raw).into_owned();
                if let Some(f) = file.as_mut() {
                    let _ = f.write_all(format!("{line}\n").as_bytes()).await;
                    if f.metadata().await.is_ok_and(|m| m.len() > LOG_MAX) {
                        let _ = tokio::fs::rename(&path, path.with_extension("log.1")).await;
                        file = open_log(&path).await;
                    }
                }
                me.log_line(line);
            }
        });
    }
}

async fn open_log(path: &Path) -> Option<tokio::fs::File> {
    if let Some(dir) = path.parent() {
        let _ = tokio::fs::create_dir_all(dir).await;
    }
    tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await
        .ok()
}

fn signal_group(pid: u32, sig: libc::c_int) {
    // SAFETY: kill sur un groupe que nous avons créé (process_group(0) : pgid = pid).
    unsafe {
        libc::kill(-(pid as libc::pid_t), sig);
    }
}

/// max(octets lus, mémoire résidente) / taille du modèle, plafonné à 99 %.
/// Octets du modèle déjà chargés : lus sur disque ou résidents (cache de pages).
fn load_bytes(pid: u32) -> u64 {
    let read = std::fs::read_to_string(format!("/proc/{pid}/io"))
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("read_bytes:"))
                .and_then(|v| v.trim().parse::<u64>().ok())
        })
        .unwrap_or(0);
    let rss = std::fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("VmRSS:"))
                .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
        })
        .map_or(0, |kb| kb * 1024);
    read.max(rss)
}

fn percent(bytes: u64, model_bytes: u64) -> u8 {
    if model_bytes == 0 {
        return 0;
    }
    (bytes * 100 / model_bytes).min(99) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn causes() {
        let l = |s: &str| vec![s.to_string()];
        assert_eq!(
            spec_failure(&l(
                "0.08.110.306 E srv    load_model: failed to initialize speculative decoding context: vocab"
            )),
            Some("failed to initialize speculative decoding context: vocab".into())
        );
        assert_eq!(spec_failure(&l("srv load_model: loaded")), None);
        assert_eq!(
            failure_cause(&l("x: cudaMalloc failed: out of memory")),
            "VRAM insuffisante"
        );
        assert!(
            failure_cause(&l(
                "llama_model_load: error loading model: unknown model architecture: 'foo'"
            ))
            .starts_with("architecture")
        );
        assert_eq!(failure_cause(&l("rien")), "llama-server s'est arrêté");
    }
}
