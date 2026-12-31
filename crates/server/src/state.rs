//! État partagé du serveur.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, Ordering},
    },
    time::{Duration, Instant},
};

use enginex_engine::{
    oci::{Registry, Release},
    supervisor::{Supervisor, SupervisorConfig},
};
use enginex_hub::hf::Hf;
use sqlx::SqlitePool;
use tokio::sync::{RwLock, Semaphore};

use crate::{config::Config, engine_api::JobState, limiter::Limiter, models::DownloadQueue, system::SysCache};

/// Calculs argon2 simultanés au maximum (environ 19 Mio chacun).
pub const HASH_PERMITS: usize = 2;
/// Échecs de clé d'API permis par IP en 15 min sur `/v1`.
pub const V1_MAX_FAILURES: u32 = 20;
/// Chargement d'un modèle abandonné après ce délai sans progrès.
pub const READY_TIMEOUT: Duration = Duration::from_secs(600);
/// Durée maximale d'un chargement qui progresse (un 27B sur disque lent).
pub const LOAD_LIMIT: Duration = Duration::from_secs(40 * 60);

/// Résultat des sondes faites quand le moteur devient prêt.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct EngineProbe {
    pub preset_id: i64,
    pub n_ctx: Option<u64>,
    pub tools_ok: Option<bool>,
    pub build: Option<String>,
    /// Niveaux d'effort du gabarit (`chat_template_caps.reasoning_effort_levels`).
    #[serde(default)]
    pub effort_levels: Vec<String>,
    /// Ce que le gabarit écrit avant la conversation (llama.cpp seulement).
    #[serde(default)]
    pub head: enginex_engine::probe::Head,
}

#[derive(Clone)]
pub struct AppState(pub(crate) Arc<Inner>);

pub(crate) struct Inner {
    pub config: Config,
    pub db: SqlitePool,
    pub limiter: Mutex<Limiter>,
    pub setup_code: Mutex<Option<String>>,
    pub hash_permits: Arc<Semaphore>,
    pub probe_lock: Arc<tokio::sync::Mutex<()>>,
    pub sys_cache: tokio::sync::Mutex<SysCache>,
    pub started: Instant,
    pub http: reqwest::Client,
    pub hf: Hf,
    pub registry: Registry,
    pub supervisor: Supervisor,
    pub downloads: DownloadQueue,
    /// Mesure ou déplacement de modèle en cours (emplacements).
    pub stores: crate::stores::StoreJobs,
    /// VRAM prise par d'autres programmes (Mio par carte), avec l'heure de mesure.
    pub vram_others: Mutex<Option<(i64, Vec<u64>)>>,
    /// Dernière génération servie par /v1 : débit et brouillon accepté
    /// (`timings` de llama-server), pour la page Modèles.
    pub last_gen: Mutex<Option<serde_json::Value>>,
    /// Outils des conversations récentes, pour leurs demandes de résumé.
    pub heads: Mutex<crate::heads::Heads>,
    /// Outils annoncés par leur nom dans chaque session, pour `tool_help`.
    pub announced: Mutex<crate::toolhelp::Announced>,
    /// Installation ou bascule de moteur en cours (ou la dernière terminée).
    pub loaded: Mutex<Option<crate::presets::PresetRow>>,
    /// Disque (`st_dev`) des poids du dernier lancement.
    pub weights_disk: Mutex<Option<u64>>,
    pub reload: AtomicBool,
    pub cancel_trial: tokio::sync::watch::Sender<u64>,
    pub trial: AtomicBool,
    pub stop_epoch: tokio::sync::watch::Sender<u64>,
    pub stop_pending: AtomicBool,
    pub command: tokio::sync::Mutex<()>,
    pub admissions: tokio::sync::Mutex<()>,
    pub engine_job: Mutex<Option<JobState>>,
    pub(crate) lab: tokio::sync::Mutex<crate::lab::Lab>,
    /// Moteur de secours : le moteur actif a échoué au lancement d'EngineX.
    pub fallback: AtomicBool,
    pub latest: Mutex<Option<Release>>,
    pub probe: Mutex<Option<EngineProbe>>,
    /// Porte de service : chaque requête `/v1` la prend en lecture jusqu'à la
    /// fin de son flux ; tout chargement ou arrêt de llama-server la prend en
    /// écriture jusqu'à `Ready`/`Failed`/`Stopped`. Toujours après `begin_job`.
    pub serve_gate: Arc<RwLock<()>>,
    /// Interruption des requêtes `/v1` en cours (bouton « Forcer » pendant
    /// l'attente de la porte) : chaque requête servie surveille ce compteur.
    pub v1_abort: tokio::sync::watch::Sender<u64>,
    /// File d'attente commune des tours.
    pub queue: crate::queue::Queue,
    /// Fil de notifications, push web, webhooks.
    pub feed: crate::feed::Feed,
    /// Relevés de la machine, pour expliquer un arrêt brutal.
    pub blackbox: crate::blackbox::BlackBox,
    /// Fin de la dernière requête `/v1` (ms Unix ; 0 = jamais).
    pub last_done_ms: AtomicI64,
    pub auto: crate::autoupdate::AutoState,
    /// Mise à jour de l'appli (releases `app-N`).
    pub app: crate::appupdate::AppUpdate,
    /// Échecs de clé d'API par IP, séparé de celui de la connexion.
    pub v1_limiter: Mutex<Limiter>,
    /// Dernière note au fil par (clé d'administration, méthode, route).
    pub admin_traces: Mutex<crate::admin_key::TraceMap>,
    /// Réponses de Hugging Face gardées un moment (clé → date, valeur).
    pub hf_cache: Mutex<HashMap<String, (Instant, serde_json::Value)>>,
    pub vault: crate::vault::Vault,
    pub masker: std::sync::RwLock<Arc<crate::mask::Masker>>,
    pub sandboxes: crate::sandboxes::Sandboxes,
    /// Dernier démarrage de chaque serveur MCP.
    pub mcp_starts: crate::mcp_servers::Starts,
    /// Hubs des sessions ouvertes depuis le démarrage.
    pub hubs: Mutex<HashMap<String, Arc<crate::bridge::Hub>>>,
    pub(crate) deletions: Mutex<HashMap<String, crate::deletions::Deletion>>,
    pub(crate) backups: crate::backup::Backups,
    /// Un verrou par dossier de travail (instantanés, retours arrière).
    pub folder_locks: crate::snapshots::FolderLocks,
    /// Toute écriture de la mémoire passe par ce verrou (`memory::update`).
    pub memory_lock: tokio::sync::Mutex<()>,
    /// Lecture-écriture de `workspace/tasks.json` (`board::update`).
    pub board_lock: tokio::sync::Mutex<()>,
    /// Crons en cours d'exécution.
    pub crons: crate::crons::Running,
    pub agents: crate::agents::Agents,
    /// Laissez-passer de l'aperçu des apps.
    pub previews: crate::preview::Grants,
    /// Sas vers les apps des sandboxes pour le navigateur piloté.
    pub gates: crate::appgate::Gates,
    /// Onglets des sessions sur le navigateur de la stack.
    pub browser: enginex_browser::Browser,
    /// Relance demandée (mise à jour téléchargée) : `main` arrête proprement puis `exec`.
    pub restart: AtomicBool,
    /// Relance vers une version plus récente : elle reprend le modèle chargé.
    pub keep_engine: AtomicBool,
    pub restart_notify: tokio::sync::Notify,
}

impl AppState {
    pub fn new(config: Config, db: SqlitePool) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .user_agent(concat!("EngineX/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("client HTTP");
        let supervisor = Supervisor::new(SupervisorConfig {
            port: config.llama_port,
            log_path: config.data_dir.join("logs/llama-server.log"),
            nvidia_smi: config.nvidia_smi.clone(),
            ready_timeout: READY_TIMEOUT,
            load_limit: LOAD_LIMIT,
        });
        if let Some(engine) = &config.engine {
            supervisor.adopt(engine);
        }
        let browser =
            enginex_browser::Browser::new(config.web.browser_url.clone()).allow_private(config.web.allow_private);
        Self(Arc::new(Inner {
            hf: Hf::new(http.clone(), &config.hf_base),
            registry: Registry::new(http.clone(), &config.registry),
            http,
            supervisor,
            config,
            db,
            limiter: Mutex::new(Limiter::default()),
            setup_code: Mutex::new(None),
            hash_permits: Arc::new(Semaphore::new(HASH_PERMITS)),
            probe_lock: Default::default(),
            sys_cache: tokio::sync::Mutex::new(SysCache::default()),
            started: Instant::now(),
            downloads: DownloadQueue::default(),
            stores: Default::default(),
            vram_others: Mutex::new(None),
            last_gen: Mutex::new(None),
            heads: Mutex::default(),
            announced: Mutex::default(),
            loaded: Mutex::new(None),
            weights_disk: Mutex::new(None),
            reload: AtomicBool::new(false),
            cancel_trial: tokio::sync::watch::channel(0).0,
            trial: AtomicBool::new(false),
            stop_epoch: tokio::sync::watch::channel(0).0,
            stop_pending: AtomicBool::new(false),
            command: tokio::sync::Mutex::new(()),
            admissions: tokio::sync::Mutex::new(()),
            engine_job: Mutex::new(None),
            lab: Default::default(),
            fallback: AtomicBool::new(false),
            latest: Mutex::new(None),
            probe: Mutex::new(None),
            hf_cache: Mutex::new(HashMap::new()),
            serve_gate: Arc::new(RwLock::new(())),
            v1_abort: tokio::sync::watch::channel(0).0,
            queue: Default::default(),
            feed: Default::default(),
            blackbox: Default::default(),
            last_done_ms: AtomicI64::new(0),
            auto: Default::default(),
            app: Default::default(),
            v1_limiter: Mutex::new(Limiter::new(V1_MAX_FAILURES, crate::limiter::WINDOW)),
            admin_traces: Default::default(),
            vault: Default::default(),
            masker: Default::default(),
            sandboxes: Default::default(),
            mcp_starts: Default::default(),
            hubs: Mutex::new(HashMap::new()),
            deletions: Default::default(),
            backups: Default::default(),
            folder_locks: Default::default(),
            memory_lock: tokio::sync::Mutex::new(()),
            board_lock: tokio::sync::Mutex::new(()),
            crons: Default::default(),
            agents: Default::default(),
            previews: Default::default(),
            gates: Default::default(),
            browser,
            restart: AtomicBool::new(false),
            keep_engine: AtomicBool::new(false),
            restart_notify: tokio::sync::Notify::new(),
        }))
    }

    /// Navigateur de la stack (onglets des sessions).
    pub fn browser(&self) -> &enginex_browser::Browser {
        &self.0.browser
    }

    /// Le code de configuration en cours, s'il y en a un (sert aussi aux tests).
    pub fn setup_code(&self) -> Option<String> {
        self.0.setup_code.lock().expect("verrou").clone()
    }

    pub fn db(&self) -> &SqlitePool {
        &self.0.db
    }

    /// Les sas d'app ouverts au navigateur (voir `appgate`).
    pub fn gates(&self) -> &crate::appgate::Gates {
        &self.0.gates
    }

    /// Demande l'arrêt propre puis la relance du processus. `keep_engine` : le modèle reste
    /// chargé pour la suite, qui doit donc savoir le reprendre (version plus récente).
    pub fn request_restart(&self, keep_engine: bool) {
        self.0.supervisor.close();
        self.0.keep_engine.store(keep_engine, Ordering::SeqCst);
        self.0.restart.store(true, Ordering::SeqCst);
        self.0.restart_notify.notify_one();
    }

    pub fn keeps_engine(&self) -> bool {
        self.0.keep_engine.load(Ordering::SeqCst)
    }

    pub fn restart_requested(&self) -> bool {
        self.0.restart.load(Ordering::SeqCst)
    }

    /// Résolu quand une relance est demandée (même avant l'appel).
    pub async fn restart_notified(&self) {
        let n = self.0.restart_notify.notified();
        if !self.restart_requested() {
            n.await;
        }
    }

    pub fn config(&self) -> &Config {
        &self.0.config
    }

    /// Identifiant de cette instance (label `enginex.owner` de ses conteneurs).
    pub fn sandbox_owner(&self) -> &str {
        self.0.sandboxes.instance()
    }

    pub fn supervisor(&self) -> &Supervisor {
        &self.0.supervisor
    }

    pub fn queue(&self) -> &crate::queue::Queue {
        &self.0.queue
    }

    pub fn serve_gate(&self) -> &Arc<RwLock<()>> {
        &self.0.serve_gate
    }

    /// À prendre au moment où la requête obtient la porte.
    pub fn v1_abort_rx(&self) -> tokio::sync::watch::Receiver<u64> {
        self.0.v1_abort.subscribe()
    }

    /// Interrompt les requêtes `/v1` qui tiennent la porte.
    pub fn abort_v1(&self) {
        self.0.v1_abort.send_modify(|n| *n += 1);
    }

    pub fn last_done_ms(&self) -> i64 {
        self.0.last_done_ms.load(Ordering::SeqCst)
    }

    /// Masker courant (coffre + sandboxes vivantes).
    pub fn masker(&self) -> Arc<crate::mask::Masker> {
        self.0.masker.read().expect("verrou").clone()
    }

    pub fn vault_locked(&self) -> bool {
        self.0.vault.locked()
    }

    pub(crate) fn mark_done(&self) {
        self.0.last_done_ms.store(now_ms(), Ordering::SeqCst);
    }

    /// Tâches de fond : mesure de la VRAM, test du moteur, relance du preset
    /// actif, reprise des téléchargements. Appelée une fois par `main.rs`.
    /// Arrêt : ponts fermés et sandboxes supprimées (8 s au plus).
    pub async fn shutdown_sessions(&self) {
        let _ = tokio::time::timeout(Duration::from_secs(8), crate::bridge::shutdown(self)).await;
    }

    pub async fn start_background(&self) -> anyhow::Result<()> {
        crate::vault::Vault::open(self).await?;
        crate::workspace::boot(self).await?;
        crate::skills::boot(self)?;
        crate::sandboxes::boot(self).await?;
        crate::engine_api::measure_vram_others(self).await;
        crate::blackbox::open(self).await;
        crate::models::adopt(self).await;
        crate::engine_api::boot(self).await?;
        crate::models::boot(self).await?;
        crate::crons::spawn(self);
        crate::agents::spawn(self);
        crate::feed::spawn(self);
        if self.config().timings.auto_loop {
            tokio::spawn(crate::autoupdate::run(self.clone()));
            tokio::spawn(crate::appupdate::run(self.clone()));
            tokio::spawn(crate::backup::watch(self.clone()));
        }
        Ok(())
    }
}

/// Secondes Unix.
pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Millisecondes Unix.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
