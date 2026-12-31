//! Cycle de vie des sandboxes : backend (Docker ou local), démarrage dans
//! l'ordre du plan (ancien conteneur supprimé, ancienne clé révoquée, nouvelle
//! clé, jeton, `config.toml`, conteneur), arrêt, nettoyage au démarrage,
//! inactivité, tirage de la devbox en fond, masker.

use std::{
    collections::HashMap,
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::Instant,
};

use axum::{Json, extract::State};
use enginex_sandbox::{Backend, Handle, Mounts, Progress, Spec, docker, local::Local, spec::DockerOpts};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    api_keys, auth,
    config::SandboxBackend,
    error::{ApiError, ApiJson},
    mask::Masker,
    state::AppState,
    system::{set_setting, setting},
    v1::Active,
    vault,
    workspace::TopicInfo,
};
use enginex_engine::supervisor::EngineState;

/// Sandbox vivante : ce qu'elle a reçu (masquage), son preset, et si son
/// réseau local est coupé.
pub struct Live {
    pub injected: Vec<String>,
    pub preset: String,
    pub lan_cut: bool,
}

#[derive(Default)]
pub struct Sandboxes {
    /// Remplacé si Docker n'était pas joignable au démarrage (`retry_backend`).
    backend: std::sync::RwLock<Option<Result<Arc<Backend>, String>>>,
    host_data: std::sync::RwLock<Option<Result<PathBuf, String>>>,
    instance: OnceLock<String>,
    /// Contrôle du dossier de l'hôte (`None` : pas encore fait).
    host_check: tokio::sync::Mutex<Option<Result<(), String>>>,
    pub live: Mutex<HashMap<String, Live>>,
}

impl Sandboxes {
    pub fn backend(&self) -> Result<Arc<Backend>, ApiError> {
        match self.backend.read().expect("verrou").as_ref() {
            Some(Ok(b)) => Ok(b.clone()),
            _ => Err(ApiError::SandboxUnavailable),
        }
    }

    fn backend_state(&self) -> Option<Result<Arc<Backend>, String>> {
        self.backend.read().expect("verrou").clone()
    }

    fn host_data(&self) -> Option<Result<PathBuf, String>> {
        self.host_data.read().expect("verrou").clone()
    }

    pub fn instance(&self) -> &str {
        self.instance.get().map(String::as_str).unwrap_or("")
    }
}

/// Clé d'API d'une sandbox.
pub fn key_name(session_id: &str) -> String {
    format!("sandbox:{session_id}")
}

pub fn session_dir(state: &AppState, session_id: &str) -> PathBuf {
    state.config().data_dir.join("sessions").join(session_id)
}

/// Label `enginex.preset` : id, date de modification et empreinte des
/// réglages (deux modifications dans la même seconde comptent), réseau local
/// compris. Différent au message suivant : la sandbox redémarre.
pub(crate) async fn preset_label(state: &AppState, a: &Active) -> String {
    let s = serde_json::to_string(&a.settings).unwrap_or_default();
    let lan = (crate::lan::wanted(state).await, crate::lan::allowed(state).await);
    let h = Sha256::digest(format!("{}\0{s}\0{lan:?}", a.name).as_bytes());
    let short: String = h.iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("{}:{}:{short}", a.id, a.updated_at)
}

/// Choisit le backend, découvre les chemins de l'hôte, nettoie ce qu'un
/// arrêt brutal a laissé. Appelé une fois au démarrage.
pub async fn boot(state: &AppState) -> anyhow::Result<()> {
    let sb = &state.0.sandboxes;
    let instance = match setting(state, "instance.id").await? {
        Some(i) => i,
        None => {
            let i = uuid::Uuid::new_v4().to_string();
            set_setting(state, "instance.id", Some(&i)).await?;
            i
        }
    };
    let _ = sb.instance.set(instance.clone());
    let backend = prepare_backend(state).await;
    if let Err(e) = &backend {
        tracing::error!("sessions désactivées : {e}");
        // Docker pas encore là (EngineX démarré avant le relais, au
        // redémarrage de la machine) : réessayé jusqu'à ce qu'il réponde.
        if state.config().sandbox.backend == SandboxBackend::Docker {
            let st = state.clone();
            tokio::spawn(async move { retry_backend(st).await });
        }
    }
    *sb.backend.write().expect("verrou") = Some(backend);
    // Nettoyage : sandboxes de cette instance, clés internes, tours en cours.
    sqlx::query("DELETE FROM api_keys WHERE internal = 1")
        .execute(state.db())
        .await?;
    sqlx::query("UPDATE chat_turns SET status = 'interrupted', completed_at = ? WHERE status = 'inProgress'")
        .bind(crate::state::now())
        .execute(state.db())
        .await?;
    sqlx::query(
        "UPDATE verifications SET status = 'error', completed_at = ?, \
         steps = json_insert(steps, '$[#]', json_object('error', 'arrêt d''EngineX')) WHERE status = 'running'",
    )
    .bind(crate::state::now())
    .execute(state.db())
    .await?;
    rebuild_masker(state).await;
    let st = state.clone();
    tokio::spawn(async move { idle_loop(st).await });
    if let Some(every) = state.config().timings.sandbox.pull_every
        && state.config().sandbox.backend == SandboxBackend::Docker
    {
        let st = state.clone();
        tokio::spawn(async move { pull_loop(st, every).await });
    }
    Ok(())
}

/// Attente entre deux essais du backend Docker absent au démarrage.
const BACKEND_RETRY: std::time::Duration = std::time::Duration::from_secs(15);

/// Construit le backend et découvre le dossier de l'hôte.
async fn make_backend(state: &AppState) -> Result<Arc<Backend>, String> {
    let sb = &state.0.sandboxes;
    let cfg = &state.config().sandbox;
    match cfg.backend {
        SandboxBackend::Local => {
            tracing::warn!(
                "sandboxes en processus local ({}) : AUCUNE isolation, réservé au développement",
                cfg.codex_bin.display()
            );
            *sb.host_data.write().expect("verrou") = Some(Ok(state.config().data_dir.clone()));
            Ok(Arc::new(Backend::Local(Local::new(
                cfg.codex_bin.clone(),
                state.config().data_dir.join("sandboxes-local"),
            ))))
        }
        SandboxBackend::Docker => match docker::client(&cfg.docker_host) {
            Err(e) => Err(format!("Docker injoignable ({}) : {e}", cfg.docker_host)),
            Ok(client) => {
                let data_dir = state.config().data_dir.clone();
                let host = match &cfg.host_data {
                    Some(p) => Ok(p.clone()),
                    None => docker::discover_host_data(&client, &data_dir)
                        .await
                        .map_err(|e| e.to_string()),
                };
                *sb.host_data.write().expect("verrou") = Some(host.clone());
                match host {
                    Ok(host_data) => Ok(Arc::new(Backend::Docker(docker::Docker::new(
                        client,
                        DockerOpts {
                            image: cfg.devbox_image.clone(),
                            network: cfg.network.clone(),
                            host_gateway: cfg.host_gateway,
                            memory: cfg.memory,
                            cpus: cfg.cpus,
                            data_dir,
                            host_data,
                        },
                    )))),
                    Err(e) => Err(format!("Docker injoignable ou dossier /data introuvable : {e}")),
                }
            }
        },
    }
}

// Docker peut mettre plusieurs minutes à répondre sous charge. Ne pas
// bloquer le démarrage du moteur. Aucune nouvelle session avant le nettoyage.
async fn prepare_backend(state: &AppState) -> Result<Arc<Backend>, String> {
    let prepare = async {
        let backend = make_backend(state).await?;
        clean_leftovers(state, &backend).await;
        Ok(backend)
    };
    tokio::time::timeout(std::time::Duration::from_secs(15), prepare)
        .await
        .unwrap_or_else(|_| {
            Err("Initialisation des sandboxes trop longue. Nouvelle tentative dans 15 secondes.".into())
        })
}

/// Réessaie le backend Docker jusqu'à ce qu'il réponde, puis nettoie ce
/// qu'un arrêt brutal a laissé (comme au démarrage).
async fn retry_backend(state: AppState) {
    loop {
        tokio::time::sleep(BACKEND_RETRY).await;
        match prepare_backend(&state).await {
            Ok(b) => {
                tracing::info!("Docker joignable : sessions activées");
                *state.0.sandboxes.backend.write().expect("verrou") = Some(Ok(b));
                return;
            }
            Err(e) => {
                tracing::debug!("Docker toujours injoignable : {e}");
                *state.0.sandboxes.backend.write().expect("verrou") = Some(Err(e));
            }
        }
    }
}

/// Sandboxes et conteneurs d'aide de cette instance laissés par un arrêt brutal.
async fn clean_leftovers(state: &AppState, b: &Backend) {
    let sb = &state.0.sandboxes;
    let instance = sb.instance().to_string();
    match b.list_owned(&instance).await {
        Ok(list) => {
            for o in list {
                tracing::info!("sandbox {} laissée par un arrêt brutal : supprimée", o.session_id);
                if let Err(e) = b.stop(&o.session_id).await {
                    tracing::warn!("suppression de la sandbox {} : {e}", o.session_id);
                }
            }
        }
        Err(e) => tracing::warn!("liste des sandboxes : {e}"),
    }
    if let Err(e) = b.remove_helpers(&instance).await {
        tracing::warn!("conteneurs d'aide restants : {e}");
    }
}

/// Reconstruit le masker : valeurs du coffre + valeurs injectées dans les
/// sandboxes vivantes.
pub async fn rebuild_masker(state: &AppState) {
    let mut values = match vault::all_values(state).await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("masquage : lecture du coffre impossible : {e}");
            Vec::new()
        }
    };
    for l in state.0.sandboxes.live.lock().expect("verrou").values() {
        values.extend(l.injected.iter().cloned());
    }
    *state.0.masker.write().expect("verrou") = Arc::new(Masker::new(values));
}

pub(crate) fn write_private(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(data)?;
    std::fs::rename(tmp, path)
}

/// Fichier témoin du contrôle du dossier de l'hôte, à la racine du workspace.
const HOST_MARKER: &str = ".enginex-host-check";

/// Le dossier de l'hôte que Docker monte dans les sandboxes est-il bien le
/// `<data>` d'EngineX ? Sinon (ENGINEX_HOST_DATA faux, `/data/workspace` monté
/// à part) la sandbox écrit ailleurs : l'historique voit les fichiers, le
/// panneau Fichiers, l'aperçu et l'audit du Tester non. Fait une fois ; un
/// conteneur d'aide qui ne démarre pas ne bloque rien.
async fn check_host_data(state: &AppState, backend: &Backend) -> anyhow::Result<()> {
    if !matches!(backend, Backend::Docker(_)) {
        return Ok(());
    }
    let mut done = state.0.sandboxes.host_check.lock().await;
    if let Some(r) = done.clone() {
        return r.map_err(anyhow::Error::msg);
    }
    let ws = state.config().data_dir.join("workspace");
    std::fs::create_dir_all(&ws)?;
    let marker = ws.join(HOST_MARKER);
    let token = auth::random_token();
    let _ = std::fs::remove_file(&marker);
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&marker)?;
        f.write_all(token.as_bytes())?;
    }
    let spec = enginex_sandbox::HelperSpec {
        session_id: "host-check".into(),
        owner: state.0.sandboxes.instance().to_string(),
        binds: vec![(ws.clone(), "WS", false)],
        script: r#"cat "$WS/.enginex-host-check" 2>/dev/null; exit 0"#,
        env: Vec::new(),
        network: false,
    };
    let res = backend.run_helper(&spec, std::time::Duration::from_secs(60)).await;
    let _ = std::fs::remove_file(&marker);
    let out = match res {
        Ok(o) => o,
        Err(e) => {
            tracing::warn!("contrôle du dossier de l'hôte impossible : {e}");
            return Ok(());
        }
    };
    let r = if String::from_utf8_lossy(&out.stdout).trim() == token {
        Ok(())
    } else {
        let host = match state.0.sandboxes.host_data() {
            Some(Ok(p)) => p.display().to_string(),
            _ => "?".into(),
        };
        let e = format!(
            "le dossier de l'hôte monté dans les sandboxes ({host}) n'est pas le /data d'EngineX : \
             EX écrirait ailleurs que dans le dossier de la session. Corrigez ou retirez \
             ENGINEX_HOST_DATA dans la stack (et ne montez pas /data/workspace à part), puis redémarrez EngineX."
        );
        tracing::error!("{e}");
        Err(e)
    };
    *done = Some(r.clone());
    r.map_err(anyhow::Error::msg)
}

/// Contexte réellement chargé et seuil du résumé automatique, en jetons.
pub(crate) fn window(state: &AppState, active: &Active) -> (u64, u64) {
    let ctx = crate::engine_api::effective_ctx(state, active.id, active.settings.ctx);
    let reserve = crate::codex_config::reserve_for(&active.settings);
    (ctx, crate::codex_config::compact_limit(ctx, reserve))
}

/// Le réseau local de cette sandbox est-il coupé ?
pub fn lan_cut(state: &AppState, session_id: &str) -> bool {
    let live = state.0.sandboxes.live.lock().expect("verrou");
    live.get(session_id).is_some_and(|l| l.lan_cut)
}

/// URL du serveur MCP vue de la sandbox : `api_url` sans `/v1`, plus `/mcp`.
pub fn mcp_url(api_url: &str) -> String {
    let base = api_url.trim_end_matches('/');
    format!("{}/mcp", base.strip_suffix("/v1").unwrap_or(base))
}

/// Démarre la sandbox d'une session ; rend la poignée et le jeton.
pub(crate) async fn start(
    state: &AppState,
    session_id: &str,
    topic: &TopicInfo,
    active: &Active,
    progress: &(dyn Fn(Progress) + Send + Sync),
) -> Result<(Handle, String), anyhow::Error> {
    let backend = state
        .0
        .sandboxes
        .backend()
        .map_err(|_| anyhow::anyhow!("sandboxes indisponibles"))?;
    check_host_data(state, &backend).await?;
    // 1. ancien conteneur supprimé, puis sa clé révoquée.
    backend.stop(session_id).await?;
    api_keys::revoke_internal(state, &key_name(session_id)).await?;
    // 2. nouvelle clé interne.
    let key = api_keys::create_internal(state, &key_name(session_id)).await?;
    let dir = session_dir(state, session_id);
    // `/workspace` = dossier de la session (dossier propre, copie séparée)
    // ou, pour les anciennes sessions et les topics git, celui du topic.
    let row = crate::sessions::row(state, session_id).await?;
    anyhow::ensure!(row.topic_id == topic.id, "dossier de session incohérent");
    let work = crate::snapshots::folder(state, &row).await?.work;
    let policy = crate::bench::policy(state, session_id).await?;
    let mounts = Mounts {
        work,
        codex_home: dir.join("codex"),
        run: dir.join("run"),
        attachments: dir.join("attachments"),
        cache: state.config().data_dir.join("cache").join(&topic.project_slug),
    };
    for d in [
        &mounts.work,
        &mounts.codex_home,
        &mounts.run,
        &mounts.attachments,
        &mounts.cache,
    ] {
        std::fs::create_dir_all(d)?;
    }
    // 3. jeton de l'app-server.
    let token = auth::random_token();
    write_private(&mounts.run.join("token"), token.as_bytes())?;
    // 4. config.toml du preset actif.
    //    Écrit sans suivre un lien laissé dans CODEX_HOME (monté en écriture).
    let api_url = &state.config().sandbox.api_url;
    let mcp_url = mcp_url(api_url);
    //    Contexte réellement chargé : si le moteur charge ce preset, on
    //    attend sa sonde (`--fit` peut avoir réduit le contexte).
    let loading =
        matches!(state.supervisor().state(), EngineState::Starting { preset_id, .. } if preset_id == active.id);
    if loading && crate::engine_api::wait_loaded(state).await {
        // La sonde suit `ready` de quelques millisecondes.
        for _ in 0..30 {
            let probed = state.0.probe.lock().expect("sonde").as_ref().map(|p| p.preset_id);
            if probed == Some(active.id) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }
    let (ctx, _) = window(state, active);
    let bench = policy.is_some();
    let live_sdk = row.harness != "codex";
    let mut toml = crate::codex_config::render(
        &active.name,
        ctx,
        crate::codex_config::reserve_for(&active.settings),
        api_url,
        (!live_sdk).then_some(mcp_url.as_str()),
        crate::sessions::attended(state, session_id).await?,
    );
    //    Serveurs MCP de Paramètres → MCP (pas pour le Tester : mêmes
    //    conditions d'une série à l'autre).
    let servers = match bench || live_sdk {
        true => Vec::new(),
        false => crate::mcp_servers::enabled(state).await?,
    };
    toml.push_str(&crate::mcp_servers::render(&servers));
    write_private(&mounts.codex_home.join("config.toml"), toml.as_bytes())?;
    //    Skills actives, copiées sans suivre de lien.
    if let Err(e) = crate::skills::install_into(state, &mounts.codex_home, policy.unwrap_or(!live_sdk)).await {
        if bench {
            anyhow::bail!("isolation des compétences impossible : {e}")
        }
        tracing::warn!("session {session_id} : skills non installées : {e}");
    }
    // 5. environnement, puis conteneur.
    // Ordre : identité git, secrets (un secret GIT_* l'emporte), variables d'EngineX.
    // Les sessions de la page Tester n'ont aucun secret du coffre.
    let secrets = if bench || live_sdk {
        Vec::new()
    } else {
        vault::env_for(state, topic.project_id).await?
    };
    let mut lan = crate::lan::plan(state, &secrets, &servers).await;
    if lan.is_some() && !crate::lan::relay_cuts(state).await {
        lan = None;
    }
    let injected: Vec<String> = secrets.iter().map(|(_, v)| v.clone()).collect();
    let mut env = git_env(state).await;
    env.extend(secrets);
    env.push((crate::codex_config::ENV_KEY.into(), key));
    env.extend(state.config().sandbox.extra_env.iter().cloned());
    let preset = preset_label(state, active).await;
    state.0.sandboxes.live.lock().expect("verrou").insert(
        session_id.to_string(),
        Live {
            injected,
            preset: preset.clone(),
            lan_cut: lan.is_some(),
        },
    );
    rebuild_masker(state).await;
    let spec = Spec {
        session_id: session_id.to_string(),
        owner: state.0.sandboxes.instance().to_string(),
        preset,
        mounts,
        env,
        lan,
    };
    match backend.start(&spec, progress).await {
        Ok(h) => Ok((h, token)),
        Err(e) => {
            stop(state, session_id).await;
            Err(e)
        }
    }
}

/// Supprime la sandbox et révoque sa clé ; ferme l'onglet du navigateur de
/// la session, sauf si Michael l'utilise.
pub async fn stop(state: &AppState, session_id: &str) {
    if !state.0.browser.taken(session_id) {
        state.0.browser.close(session_id).await;
    }
    state.0.gates.close_session(session_id);
    if let Ok(b) = state.0.sandboxes.backend()
        && let Err(e) = b.stop(session_id).await
    {
        tracing::warn!("arrêt de la sandbox {session_id} : {e}");
    }
    if let Err(e) = api_keys::revoke_internal(state, &key_name(session_id)).await {
        tracing::warn!("révocation de la clé de {session_id} : {e}");
    }
    let removed = state.0.sandboxes.live.lock().expect("verrou").remove(session_id);
    if removed.is_some() {
        rebuild_masker(state).await;
    }
}

pub async fn logs(state: &AppState, session_id: &str) -> String {
    match state.0.sandboxes.backend() {
        Ok(b) => b.logs(session_id).await,
        Err(_) => String::new(),
    }
}

pub(crate) async fn setting_num(state: &AppState, key: &str, d: i64, lo: i64, hi: i64) -> i64 {
    setting(state, key)
        .await
        .ok()
        .flatten()
        .and_then(|v| v.parse().ok())
        .unwrap_or(d)
        .clamp(lo, hi)
}

pub async fn idle_minutes(state: &AppState) -> i64 {
    setting_num(state, "sandbox.idle_minutes", 10, 5, 1440).await
}

pub async fn max_live(state: &AppState) -> i64 {
    setting_num(state, "sandbox.max", 3, 1, 10).await
}

async fn idle_loop(state: AppState) {
    let t = state.config().timings.sandbox.clone();
    loop {
        tokio::time::sleep(t.idle_tick).await;
        let idle = match t.idle_override {
            Some(d) => d,
            None => std::time::Duration::from_secs(idle_minutes(&state).await as u64 * 60),
        };
        for hub in crate::bridge::hubs(&state) {
            // Tour de mémoire trop long : interrompu, sa fin rend l'inactivité.
            if hub.memory_turn_age().is_some_and(|d| d >= t.memory_turn_timeout) {
                tracing::info!("session {} : tour de mémoire trop long, interrompu", hub.id);
                if let Err(e) = hub.interrupt().await {
                    tracing::warn!("session {} : turn/interrupt : {e}", hub.id);
                }
                continue;
            }
            if !hub.idle_for().is_some_and(|d| d >= idle) {
                continue;
            }
            // Tour de mémoire seulement si le modèle est chargé (sinon il échouerait).
            let engine_ready = crate::v1::not_ready(&state.supervisor().state()).is_none();
            if engine_ready
                && crate::memory::should_close_with_turn(&state, &hub.id).await
                && hub.start_memory_turn(&state)
            {
                tracing::info!("sandbox {} inactive : mise à jour de la mémoire avant l'arrêt", hub.id);
            } else if hub.stop_if_idle(&state, idle, "inactivité").await {
                tracing::info!("sandbox {} inactive : arrêtée", hub.id);
            }
        }
    }
}

async fn pull_loop(state: AppState, every: std::time::Duration) {
    loop {
        pull_now(&state).await;
        tokio::time::sleep(every).await;
    }
}

/// Tirage de l'image devbox ; résultat gardé dans les réglages.
pub async fn pull_now(state: &AppState) {
    let Ok(b) = state.0.sandboxes.backend() else { return };
    let Backend::Docker(d) = &*b else { return };
    crate::codex_version::look(state).await;
    let before = d.codex_version().await;
    let started = Instant::now();
    let res = d.pull(&|_| {}).await;
    let t = crate::state::now().to_string();
    let _ = set_setting(state, "devbox.last_pull_at", Some(&t)).await;
    match res {
        Ok(()) => {
            tracing::info!("image devbox à jour ({} s)", started.elapsed().as_secs());
            let _ = set_setting(state, "devbox.last_pull_error", None).await;
            let after = d.codex_version().await;
            if let Some(n) = crate::codex_version::note(before.as_deref(), after.as_deref()) {
                crate::feed::emit(state, n);
            }
        }
        Err(e) => {
            tracing::warn!("tirage de la devbox : {e}");
            let _ = set_setting(state, "devbox.last_pull_error", Some(&e.to_string())).await;
        }
    }
}

// ---- Routes ----

/// Mise à jour immédiate de la devbox (nouvelles sandboxes seulement).
pub async fn pull(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    if !matches!(state.0.sandboxes.backend().as_deref(), Ok(Backend::Docker(_))) {
        return Err(ApiError::Invalid("pas de Docker : rien à mettre à jour".into()));
    }
    pull_now(&state).await;
    status(State(state)).await
}

pub async fn status(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let sb = &state.0.sandboxes;
    let cfg = &state.config().sandbox;
    let (host_path, mut host_error) = match sb.host_data() {
        Some(Ok(p)) => (Some(p.display().to_string()), None),
        Some(Err(e)) => (None, Some(e)),
        None => (None, None),
    };
    if let Some(Some(Err(e))) = sb.host_check.try_lock().ok().map(|g| g.clone()) {
        host_error = Some(e);
    }
    let backend = sb.backend_state();
    let docker = async {
        match &backend {
            Some(Ok(b)) => match &**b {
                Backend::Docker(d) => {
                    // Le nombre de sandboxes vivantes vient du serveur, même
                    // lorsque Docker tarde à répondre pendant un transfert.
                    let check = async {
                        let s = d.status().await;
                        let codex = if s.image_present { d.codex_version().await } else { None };
                        (json!({"reachable":s.reachable,"error":s.error}), s.image_present, codex)
                    };
                    tokio::time::timeout(std::time::Duration::from_secs(8),check).await.unwrap_or_else(|_|(
                    json!({"reachable":false,"error":"Docker ne répond pas après 8 secondes. Présence de la devbox non vérifiée."}),false,None
                ))
                }
                Backend::Local(_) => (json!({"reachable": false, "error": null}), false, None),
            },
            Some(Err(e)) => (json!({"reachable": false, "error": e}), false, None),
            None => (json!({"reachable": false, "error": null}), false, None),
        }
    };
    let ((docker, image_present, codex), lan) = tokio::join!(docker, crate::lan::status(&state));
    let last_at: Option<i64> = setting(&state, "devbox.last_pull_at")
        .await?
        .and_then(|v| v.parse().ok());
    let last_err = setting(&state, "devbox.last_pull_error").await?;
    let latest = setting(&state, crate::codex_version::LATEST).await?;
    Ok(Json(json!({
        "backend": cfg.backend,
        "available": sb.backend().is_ok(),
        "docker": docker,
        "host_data": {"path": host_path, "error": host_error},
        "image": {"name": cfg.devbox_image, "present": image_present, "codex": codex, "latest": latest,
                  "last_pull_at": last_at, "last_pull_error": last_err},
        "live": sb.live.lock().expect("verrou").len(),
        "lan": lan,
    })))
}

/// Identité git de la copie séparée (défaut : EngineX).
pub async fn git_identity(state: &AppState) -> (String, String) {
    let name = setting(state, "git.name")
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| "EngineX".into());
    let email = setting(state, "git.email")
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| "enginex@localhost".into());
    (name, email)
}

/// `GIT_AUTHOR_*` et `GIT_COMMITTER_*` du réglage Paramètres → Sessions.
pub(crate) async fn git_env(state: &AppState) -> Vec<(String, String)> {
    let (name, email) = git_identity(state).await;
    ["AUTHOR", "COMMITTER"]
        .iter()
        .flat_map(|w| {
            [
                (format!("GIT_{w}_NAME"), name.clone()),
                (format!("GIT_{w}_EMAIL"), email.clone()),
            ]
        })
        .collect()
}

pub async fn default_harness(state: &AppState) -> Result<String, ApiError> {
    let name = crate::system::setting(state, "sessions.harness")
        .await?
        .unwrap_or_else(|| "codex".into());
    crate::bench::check_harness(&name)?;
    Ok(name)
}

pub async fn get_settings(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let (git_name, git_email) = git_identity(&state).await;
    Ok(Json(json!({
        "harness": default_harness(&state).await?,
        "idle_minutes": idle_minutes(&state).await,
        "max": max_live(&state).await,
        "verify_enabled": crate::verify::enabled(&state).await,
        "verify_max_fixes": crate::verify::max_fixes(&state).await,
        "verify_app_check": crate::verify::app_check_enabled(&state).await,
        "memory_auto": crate::memory::auto_enabled(&state).await,
        "git_name": git_name,
        "git_email": git_email,
        "disk_alert_pct": crate::wsfiles::alert_pct(&state).await,
        "lan_cut": crate::lan::wanted(&state).await,
        "lan_allow": crate::lan::allowed(&state).await,
    })))
}

/// Champ absent = inchangé.
#[derive(Deserialize)]
pub struct SettingsBody {
    harness: Option<String>,
    idle_minutes: Option<i64>,
    max: Option<i64>,
    verify_enabled: Option<bool>,
    verify_max_fixes: Option<i64>,
    verify_app_check: Option<bool>,
    memory_auto: Option<bool>,
    git_name: Option<String>,
    git_email: Option<String>,
    disk_alert_pct: Option<i64>,
    lan_cut: Option<bool>,
    lan_allow: Option<Vec<String>>,
}

pub async fn put_settings(
    State(state): State<AppState>,
    ApiJson(b): ApiJson<SettingsBody>,
) -> Result<Json<Value>, ApiError> {
    let ok = b.idle_minutes.is_none_or(|v| (5..=1440).contains(&v))
        && b.max.is_none_or(|v| (1..=10).contains(&v))
        && b.verify_max_fixes.is_none_or(|v| (0..=10).contains(&v))
        && b.disk_alert_pct.is_none_or(|v| (50..=99).contains(&v))
        && b.git_name.as_deref().is_none_or(|v| {
            let n = v.trim().chars().count();
            (1..=100).contains(&n) && !v.contains(['\n', '\r', '\0'])
        })
        && b.git_email.as_deref().is_none_or(|v| {
            let n = v.trim().chars().count();
            (1..=200).contains(&n) && v.contains('@') && !v.contains(['\n', '\r', '\0', '<', '>'])
        });
    if !ok {
        return Err(ApiError::BadRequest);
    }
    let lan_allow = b.lan_allow.as_deref().map(crate::lan::parse).transpose()?;
    if let Some(h) = b.harness {
        crate::bench::check_harness(&h)?;
        set_setting(&state, "sessions.harness", Some(&h)).await?;
    }
    if let Some(v) = b.idle_minutes {
        set_setting(&state, "sandbox.idle_minutes", Some(&v.to_string())).await?;
    }
    if let Some(v) = b.max {
        set_setting(&state, "sandbox.max", Some(&v.to_string())).await?;
    }
    if let Some(v) = b.verify_enabled {
        set_setting(&state, "verify.enabled", Some(if v { "1" } else { "0" })).await?;
    }
    if let Some(v) = b.verify_app_check {
        set_setting(&state, crate::verify::APP_CHECK_KEY, Some(if v { "1" } else { "0" })).await?;
    }
    if let Some(v) = b.verify_max_fixes {
        set_setting(&state, "verify.max_fixes", Some(&v.to_string())).await?;
    }
    if let Some(v) = b.memory_auto {
        set_setting(&state, crate::memory::AUTO_KEY, Some(if v { "1" } else { "0" })).await?;
    }
    if let Some(v) = &b.git_name {
        set_setting(&state, "git.name", Some(v.trim())).await?;
    }
    if let Some(v) = &b.git_email {
        set_setting(&state, "git.email", Some(v.trim())).await?;
    }
    if let Some(v) = b.disk_alert_pct {
        crate::wsfiles::set_alert_pct(&state, v).await?;
    }
    crate::lan::save(&state, b.lan_cut, lan_allow.as_deref()).await?;
    get_settings(State(state)).await
}
