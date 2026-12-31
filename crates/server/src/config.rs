//! Configuration lue une fois au démarrage, dans l'environnement.
//! Les tests construisent `Config` directement.

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};

use crate::state::LOAD_LIMIT;

/// Délais de l'API `/v1` et des mises à jour (les tests les raccourcissent ; pas de variable d'environnement).
#[derive(Clone, Debug)]
pub struct Timings {
    /// Événement de maintien envoyé à Codex quand rien n'arrive.
    pub keepalive: Duration,
    /// Attente maximale de la porte de service par une requête.
    pub wait_limit: Duration,
    /// Attente du premier octet d'un flux de `/v1/chat/completions`.
    pub first_byte: Duration,
    /// Attente du résultat de la sonde « outils » après une bascule.
    pub probe_wait: Duration,
    /// Lance la boucle de mise à jour automatique (les tests appellent `tick`).
    pub auto_loop: bool,
    pub auto: AutoUpdateTimings,
    pub sandbox: SandboxTimings,
    /// Période du planificateur des crons.
    pub cron_tick: Duration,
    /// Fenêtre d'essai d'une version mise à jour, après l'écoute du serveur HTTP.
    pub app_trial: Duration,
    /// Vérification des releases `app-N` (mise à jour de l'appli).
    pub app_check: Duration,
    /// Attente maximale des départs horaires quand une mise à jour attend.
    pub background_hold: Duration,
    /// Période de la boîte noire pendant un calcul.
    pub blackbox: Duration,
}

#[derive(Clone, Debug)]
pub struct SandboxTimings {
    /// Attente de `/readyz` après le démarrage d'une sandbox.
    pub ready_wait: Duration,
    /// Délai d'une requête à l'app-server.
    pub rpc_timeout: Duration,
    /// Attente des serveurs MCP avant le premier appel au modèle.
    pub tools_wait: Duration,
    /// Période du contrôle d'inactivité.
    pub idle_tick: Duration,
    /// Remplace `sandbox.idle_minutes` (tests).
    pub idle_override: Option<Duration>,
    /// Tirage de l'image devbox en fond (`None` : jamais).
    pub pull_every: Option<Duration>,
    /// Durée maximale du tour de mémoire de fin de session.
    pub memory_turn_timeout: Duration,
    /// Attente de l'accord de Michael par un outil MCP avant de rendre la
    /// main au modèle (sous le délai d'outil de Codex).
    pub consent_wait: Duration,
}

impl Default for SandboxTimings {
    fn default() -> Self {
        Self {
            ready_wait: Duration::from_secs(60),
            rpc_timeout: Duration::from_secs(30),
            tools_wait: Duration::from_secs(15),
            idle_tick: Duration::from_secs(30),
            idle_override: None,
            pull_every: Some(Duration::from_secs(3600)),
            memory_turn_timeout: Duration::from_secs(600),
            consent_wait: Duration::from_secs(45),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxBackend {
    Docker,
    Local,
}

/// Sandboxes de session (variables `ENGINEX_SANDBOX*`, `ENGINEX_DOCKER_HOST`,
/// `ENGINEX_DEVBOX_IMAGE`, `ENGINEX_HOST_DATA`, `ENGINEX_CODEX_BIN`).
#[derive(Clone, Debug)]
pub struct SandboxConfig {
    pub backend: SandboxBackend,
    /// Binaire `codex` du backend local.
    pub codex_bin: PathBuf,
    pub docker_host: String,
    pub devbox_image: String,
    /// Dossier de données vu par l'hôte Docker (sinon découvert).
    pub host_data: Option<PathBuf>,
    pub network: String,
    /// URL de `/v1` vue depuis une sandbox.
    pub api_url: String,
    pub host_gateway: bool,
    /// Mémoire d'une sandbox (octets).
    pub memory: i64,
    /// Cœurs d'une sandbox (`ENGINEX_SANDBOX_CPUS`, `0` : pas de limite).
    /// Défaut : les cœurs de la machine moins 2, gardés pour llama-server.
    pub cpus: f64,
    /// Tours dont les instantanés (avant / après) sont gardés par session
    /// (`ENGINEX_SNAPSHOT_TURNS`, `0` : tous). L'instantané « tests verts »
    /// est toujours gardé.
    pub snapshot_turns: u32,
    /// Jours après lesquels une session d'agent archivée est supprimée
    /// (`ENGINEX_AGENT_SESSION_DAYS`, `0` : jamais).
    pub agent_session_days: u32,
    /// Variables ajoutées à chaque sandbox (tests ; vide en production).
    pub extra_env: Vec<(String, String)>,
    /// `ENGINEX_RECORD_DIR` : enregistre les échanges du pont (contrat).
    pub record_dir: Option<PathBuf>,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            backend: SandboxBackend::Local,
            codex_bin: "codex".into(),
            docker_host: "tcp://docker-proxy:2375".into(),
            devbox_image: "ghcr.io/r0m1k3/enginex-devbox:latest".into(),
            host_data: None,
            network: "enginex-sandbox".into(),
            api_url: "http://enginex:8090/v1".into(),
            host_gateway: false,
            memory: 8 << 30,
            cpus: default_sandbox_cpus(),
            snapshot_turns: 30,
            agent_session_days: 30,
            extra_env: Vec::new(),
            record_dir: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct AutoUpdateTimings {
    pub first_check: Duration,
    pub check_every: Duration,
    /// Durée sans requête `/v1` avant une mise en service.
    pub idle_for: Duration,
    pub tick: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            keepalive: Duration::from_secs(15),
            wait_limit: LOAD_LIMIT + Duration::from_secs(60),
            first_byte: Duration::from_secs(600),
            probe_wait: Duration::from_secs(30),
            auto_loop: true,
            auto: AutoUpdateTimings {
                first_check: Duration::from_secs(5 * 60),
                check_every: Duration::from_secs(6 * 3600),
                idle_for: Duration::from_secs(10 * 60),
                tick: Duration::from_secs(60),
            },
            sandbox: SandboxTimings::default(),
            cron_tick: Duration::from_secs(20),
            app_trial: Duration::from_secs(60),
            app_check: Duration::from_secs(6 * 3600),
            background_hold: Duration::from_secs(30 * 60),
            blackbox: crate::blackbox::PERIOD,
        }
    }
}

/// Variable qu'une version d'EngineX passe à la suivante avec le moteur chargé.
pub const KEPT_ENGINE: &str = "ENGINEX_KEPT_ENGINE";

#[derive(Clone, Debug)]
pub struct Config {
    pub bind: SocketAddr,
    pub data_dir: PathBuf,
    /// `ENGINEX_LLAMA_BIN` : impose le binaire (tests, dépannage). Absent : le
    /// moteur choisi dans Paramètres → Moteur, sinon celui de l'image.
    pub llama_bin: Option<PathBuf>,
    /// Binaire llama-server de l'image.
    pub image_bin: PathBuf,
    /// Binaire de l'image, lanceur des versions de `<data>/app` (`ENGINEX_LAUNCHER`).
    pub launcher_bin: PathBuf,
    /// llama-server patché pour l'architecture `maxwell-moe` (Maxwell-V1-Flash),
    /// que llama.cpp officiel ne charge pas : pris d'office pour ces modèles.
    pub maxwell_bin: PathBuf,
    pub nvidia_smi: PathBuf,
    /// En-têtes `X-Forwarded-*` lus (`ENGINEX_TRUSTED_PROXIES`, ou l'ancien
    /// `ENGINEX_TRUST_PROXY`).
    pub trust_proxy: bool,
    /// Adresses du reverse proxy (`ENGINEX_TRUSTED_PROXIES`). Vide avec
    /// `trust_proxy` : toute adresse privée, comme avant (moins sûr : une
    /// sandbox peut alors forger `X-Forwarded-For`).
    pub trusted_proxies: Vec<crate::client_ip::Cidr>,
    pub models_dir: PathBuf,
    /// Dossier dont chaque sous-dossier est un emplacement de modèles de plus
    /// (`ENGINEX_STORES`, ex. `/stores/ssd` monté depuis un SSD).
    pub stores_dir: PathBuf,
    /// Dossier des sauvegardes s'il est monté (`ENGINEX_BACKUPS`), sinon `<data>/backups`.
    pub backups_dir: PathBuf,
    /// Port local de llama-server (127.0.0.1 seulement).
    pub llama_port: u16,
    pub registry: String,
    pub hf_base: String,
    /// Dépôt GitHub des releases `app-N` (`ENGINEX_APP_REPO`).
    pub app_repo: String,
    /// Build de ce binaire et de l'image (`build_info` ; les tests les posent).
    pub build: u64,
    pub image_build: u64,
    /// Moteur laissé chargé par la version précédente ([`KEPT_ENGINE`], posé par elle).
    pub engine: Option<String>,
    pub timings: Timings,
    pub sandbox: SandboxConfig,
    pub web: WebConfig,
}

/// Outils web de Codex (`ENGINEX_SEARXNG_URL`).
#[derive(Clone, Debug)]
pub struct WebConfig {
    /// SearXNG de la stack, format JSON activé.
    pub searxng_url: String,
    /// `web_read` vers des adresses privées ou locales : tests seulement
    /// (le modèle atteindrait sinon docker-socket-proxy ou le réseau local).
    pub allow_private: bool,
    /// API GitHub (`ENGINEX_GITHUB_API`, tests : faux serveur).
    pub github_api: String,
    /// Registre npm (`ENGINEX_NPM_REGISTRY`) : dernière version de Codex.
    pub npm_registry: String,
    /// Port d'aperçu des apps (`ENGINEX_PREVIEW_BIND`, `off` : désactivé).
    pub preview_bind: Option<SocketAddr>,
    /// Adresse publique de l'aperçu (`ENGINEX_PREVIEW_URL`, derrière un proxy).
    pub preview_url: Option<String>,
    /// Port d'aperçu publié sur l'hôte (`ENGINEX_PREVIEW_PUBLIC_PORT`).
    pub preview_public_port: u16,
    /// Chromium de la stack en CDP (`ENGINEX_BROWSER_URL`, vide : pas de navigateur).
    pub browser_url: Option<String>,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            searxng_url: "http://searxng:8080".into(),
            allow_private: false,
            github_api: "https://api.github.com".into(),
            npm_registry: "https://registry.npmjs.org".into(),
            preview_bind: None,
            preview_url: None,
            preview_public_port: 8091,
            browser_url: None,
        }
    }
}

impl Config {
    /// `ip` est-elle un reverse proxy dont on croit les `X-Forwarded-*` ?
    pub fn proxy_trusted(&self, ip: std::net::IpAddr) -> bool {
        if !self.trust_proxy {
            return false;
        }
        if self.trusted_proxies.is_empty() {
            return crate::client_ip::private(ip);
        }
        self.trusted_proxies.iter().any(|c| c.contains(ip))
    }

    pub fn from_env() -> anyhow::Result<Self> {
        let var = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
        let bind = var("ENGINEX_BIND", "0.0.0.0:8090");
        let trust = var("ENGINEX_TRUST_PROXY", "false").to_ascii_lowercase();
        let trusted_proxies = crate::client_ip::parse_list(&var("ENGINEX_TRUSTED_PROXIES", ""))
            .map_err(|e| anyhow::anyhow!("ENGINEX_TRUSTED_PROXIES invalide : {e}"))?;
        let legacy = trust == "1" || trust == "true";
        if legacy && trusted_proxies.is_empty() {
            eprintln!(
                "ENGINEX_TRUST_PROXY=true sans ENGINEX_TRUSTED_PROXIES : toute adresse privée est crue. \
                 Indiquez l'adresse du reverse proxy dans ENGINEX_TRUSTED_PROXIES."
            );
        }
        let port = var("ENGINEX_LLAMA_PORT", "8081");
        Ok(Self {
            bind: bind
                .parse()
                .map_err(|e| anyhow::anyhow!("ENGINEX_BIND invalide ({bind}) : {e}"))?,
            data_dir: var("ENGINEX_DATA", "/data").into(),
            llama_bin: std::env::var_os("ENGINEX_LLAMA_BIN")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            image_bin: var("ENGINEX_IMAGE_LLAMA_BIN", "/app/llama-server").into(),
            launcher_bin: var("ENGINEX_LAUNCHER", "/usr/local/bin/enginex").into(),
            maxwell_bin: var("ENGINEX_MAXWELL_LLAMA_BIN", "/opt/llama-maxwell/llama-server").into(),
            nvidia_smi: var("ENGINEX_NVIDIA_SMI", "nvidia-smi").into(),
            trust_proxy: legacy || !trusted_proxies.is_empty(),
            trusted_proxies,
            models_dir: var("ENGINEX_MODELS", "/models").into(),
            stores_dir: var("ENGINEX_STORES", "/stores").into(),
            backups_dir: var("ENGINEX_BACKUPS", "/backups").into(),
            llama_port: port
                .parse()
                .map_err(|e| anyhow::anyhow!("ENGINEX_LLAMA_PORT invalide ({port}) : {e}"))?,
            registry: var("ENGINEX_OCI_REGISTRY", "https://ghcr.io"),
            hf_base: var("ENGINEX_HF_BASE", "https://huggingface.co"),
            app_repo: var("ENGINEX_APP_REPO", "R0m1k3/EngineX"),
            build: crate::build_info::BUILD,
            image_build: crate::build_info::image_build(),
            engine: std::env::var(KEPT_ENGINE).ok(),
            timings: Timings::default(),
            sandbox: sandbox_from_env()?,
            web: WebConfig {
                searxng_url: var("ENGINEX_SEARXNG_URL", "http://searxng:8080"),
                allow_private: false,
                github_api: var("ENGINEX_GITHUB_API", "https://api.github.com"),
                npm_registry: var("ENGINEX_NPM_REGISTRY", "https://registry.npmjs.org"),
                preview_bind: match var("ENGINEX_PREVIEW_BIND", "0.0.0.0:8091").as_str() {
                    "" | "off" => None,
                    v => Some(
                        v.parse()
                            .map_err(|e| anyhow::anyhow!("ENGINEX_PREVIEW_BIND invalide ({v}) : {e}"))?,
                    ),
                },
                preview_url: std::env::var("ENGINEX_PREVIEW_URL").ok().filter(|v| !v.is_empty()),
                preview_public_port: {
                    let v = var("ENGINEX_PREVIEW_PUBLIC_PORT", "8091");
                    v.parse()
                        .map_err(|e| anyhow::anyhow!("ENGINEX_PREVIEW_PUBLIC_PORT invalide ({v}) : {e}"))?
                },
                browser_url: std::env::var("ENGINEX_BROWSER_URL").ok().filter(|v| !v.is_empty()),
            },
        })
    }

    /// Dossier des moteurs llama.cpp installés.
    pub fn engines_dir(&self) -> PathBuf {
        self.data_dir.join("engines")
    }

    /// Vérifie que les dossiers de données et de modèles sont inscriptibles
    /// (bind mount mal possédé : message qui donne l'uid réel).
    pub fn check_data_dir(&self) -> anyhow::Result<()> {
        check_writable(&self.data_dir)?;
        check_writable(&self.models_dir)
    }
}

fn sandbox_from_env() -> anyhow::Result<SandboxConfig> {
    let d = SandboxConfig::default();
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let backend = match var("ENGINEX_SANDBOX").as_deref().unwrap_or("docker") {
        "docker" => SandboxBackend::Docker,
        "local" => SandboxBackend::Local,
        other => anyhow::bail!("ENGINEX_SANDBOX invalide ({other}) : docker ou local"),
    };
    let memory = match var("ENGINEX_SANDBOX_MEMORY") {
        Some(v) => parse_size(&v).ok_or_else(|| anyhow::anyhow!("ENGINEX_SANDBOX_MEMORY invalide ({v})"))?,
        None => d.memory,
    };
    Ok(SandboxConfig {
        backend,
        codex_bin: var("ENGINEX_CODEX_BIN").map(PathBuf::from).unwrap_or(d.codex_bin),
        docker_host: var("ENGINEX_DOCKER_HOST").unwrap_or(d.docker_host),
        devbox_image: var("ENGINEX_DEVBOX_IMAGE").unwrap_or(d.devbox_image),
        host_data: var("ENGINEX_HOST_DATA").map(PathBuf::from),
        network: var("ENGINEX_SANDBOX_NETWORK").unwrap_or(d.network),
        api_url: var("ENGINEX_SANDBOX_API_URL").unwrap_or(d.api_url),
        host_gateway: matches!(var("ENGINEX_SANDBOX_HOST_GATEWAY").as_deref(), Some("1" | "true")),
        memory,
        cpus: match var("ENGINEX_SANDBOX_CPUS") {
            Some(v) => v
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|c| c.is_finite() && *c >= 0.0)
                .ok_or_else(|| {
                    anyhow::anyhow!("ENGINEX_SANDBOX_CPUS invalide ({v}) : nombre de cœurs, 0 = sans limite")
                })?,
            None => d.cpus,
        },
        snapshot_turns: count("ENGINEX_SNAPSHOT_TURNS", d.snapshot_turns)?,
        agent_session_days: count("ENGINEX_AGENT_SESSION_DAYS", d.agent_session_days)?,
        extra_env: Vec::new(),
        record_dir: var("ENGINEX_RECORD_DIR").map(PathBuf::from),
    })
}

/// Cœurs de la machine moins 2 (au moins 1).
fn default_sandbox_cpus() -> f64 {
    let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    n.saturating_sub(2).max(1) as f64
}

/// `8g`, `512m`, `1073741824`.
fn parse_size(v: &str) -> Option<i64> {
    let v = v.trim().to_ascii_lowercase();
    let (n, mul) = match v.chars().last()? {
        'g' => (&v[..v.len() - 1], 1i64 << 30),
        'm' => (&v[..v.len() - 1], 1 << 20),
        'k' => (&v[..v.len() - 1], 1 << 10),
        _ => (&v[..], 1),
    };
    n.trim_end_matches('i').parse::<i64>().ok().map(|n| n * mul)
}

fn check_writable(dir: &Path) -> anyhow::Result<()> {
    let probe = dir.join(".write-test");
    let res = std::fs::create_dir_all(dir)
        .and_then(|_| std::fs::write(&probe, b"ok"))
        .and_then(|_| std::fs::remove_file(&probe));
    if let Err(e) = res {
        // SAFETY: getuid/getgid n'ont aucune précondition.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        anyhow::bail!(
            "{} n'est pas inscriptible par l'uid {uid} : chown {uid}:{gid} sur le dossier monté, ou user: dans la stack ({e})",
            dir.display()
        );
    }
    Ok(())
}

/// Variable entière positive (`0` permis) ; absente : `default`.
fn count(name: &str, default: u32) -> anyhow::Result<u32> {
    match std::env::var(name).ok().filter(|v| !v.is_empty()) {
        Some(v) => v
            .trim()
            .parse::<u32>()
            .map_err(|_| anyhow::anyhow!("{name} invalide ({v}) : nombre entier, 0 = sans limite")),
        None => Ok(default),
    }
}
