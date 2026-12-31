//! `enginex serve` (par défaut), `enginex reset-password`, `enginex restore <archive>` ou
//! `enginex dockergate` (relais filtrant devant le socket Docker, service à part de la stack).

use std::{net::SocketAddr, os::unix::process::CommandExt, path::Path, time::Duration};

use enginex_server::{AppState, Config, app, auth, backup, config::KEPT_ENGINE, db};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!(
            "enginex {} {}",
            enginex_server::build_info::BUILD,
            enginex_server::build_info::REVISION
        );
        return Ok(());
    }
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        // Pas de codes couleur dans `docker logs`.
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .init();
    let cmd = std::env::args().nth(1).unwrap_or_else(|| "serve".into());
    match cmd.as_str() {
        "serve" => serve().await,
        "reset-password" => reset_password().await,
        "restore" => restore(std::env::args().nth(2)).await,
        "dockergate" => enginex_dockergate::serve(enginex_dockergate::Config::from_env()?).await,
        "lan-cut" => enginex_dockergate::netcut::run(std::env::args().skip(2)),
        other => anyhow::bail!("commande inconnue : {other} (serve | reset-password | restore | dockergate)"),
    }
}

/// Au démarrage : une version plus récente de `<data>/app` prend la place de ce binaire.
/// Retourne seulement si on continue avec ce binaire. Rend le build écarté, s'il y en a un.
fn launch_newer(config: &Config) -> Option<u64> {
    use enginex_server::{
        build_info,
        launcher::{self, Choice},
    };
    if build_info::running_from_update() {
        return None;
    }
    let app_dir = config.data_dir.join("app");
    let mut rolled = None;
    for _ in 0..2 {
        match launcher::choose(&app_dir, build_info::BUILD) {
            Choice::RunSelf => break,
            Choice::RolledBack { build } => {
                tracing::warn!("version {build} écartée : elle n'a pas démarré");
                rolled = Some(build);
            }
            Choice::Exec(path) => {
                exec_version(&path, build_info::BUILD, None);
                break;
            }
        }
    }
    rolled
}

/// Remplace ce processus par une version de `<data>/app`, avec le moteur resté chargé s'il y
/// en a un. Ne revient qu'en cas d'échec.
fn exec_version(path: &Path, image_build: u64, engine: Option<String>) {
    tracing::info!("démarrage de la version mise à jour {}", path.display());
    let err = std::process::Command::new(path)
        .arg("serve")
        .env("ENGINEX_LAUNCHED", "1")
        .env("ENGINEX_IMAGE_BUILD", image_build.to_string())
        .env_remove(KEPT_ENGINE)
        .envs(engine.map(|e| (KEPT_ENGINE, e)))
        .exec();
    tracing::error!("exec de {} impossible : {err}", path.display());
}

/// Relance demandée. Modèle resté chargé : la version suivante le reprend, lancée d'ici, car
/// le binaire de l'image peut être plus ancien et ne pas savoir le faire. Sinon, ou si elle ne
/// démarre pas, le moteur est arrêté et ce binaire décide à nouveau de la version.
async fn relaunch(state: &AppState) -> anyhow::Error {
    use enginex_server::launcher::{self, Choice};
    // La fin normale et la fin forcée peuvent tomber ensemble : une seule transmet le moteur.
    static ONCE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _once = ONCE.lock().await;
    let config = state.config();
    if let Some(engine) = state.supervisor().handoff().await
        && let Choice::Exec(path) = launcher::choose(&config.data_dir.join("app"), config.image_build)
    {
        exec_version(&path, config.image_build, Some(engine));
    }
    // Un moteur encore là (modèle en chargement) survivrait à l'`exec`, inconnu de la suite.
    stop_engine(state).await;
    exec_launcher(config)
}

fn exec_launcher(config: &Config) -> anyhow::Error {
    let err = std::process::Command::new(&config.launcher_bin)
        .arg("serve")
        .env_remove("ENGINEX_LAUNCHED")
        .env_remove("ENGINEX_IMAGE_BUILD")
        .env_remove(KEPT_ENGINE)
        .exec();
    anyhow::anyhow!("relance par {} impossible : {err}", config.launcher_bin.display())
}

async fn serve() -> anyhow::Result<()> {
    let config = Config::from_env()?;
    let rolled_back = launch_newer(&config);
    config.check_data_dir()?;
    let pool = db::open(&config.data_dir).await?;
    let bind = config.bind;
    let state = AppState::new(config, pool);
    auth::ensure_setup_code(&state)
        .await
        .map_err(|e| anyhow::anyhow!("lecture de la base : {e}"))?;
    state.start_background().await?;
    // Pas de rolled-back lu deux fois : le fichier est supprimé à la lecture.
    let app_dir = state.config().data_dir.join("app");
    for build in rolled_back
        .into_iter()
        .chain(enginex_server::launcher::take_rolled_back(&app_dir))
        .take(1)
    {
        enginex_server::feed::emit(
            &state,
            enginex_server::feed::Note::new(
                "app",
                "error",
                format!("Version {build} écartée : elle n'a pas démarré"),
            ),
        );
    }
    if let Some(pb) = state.config().web.preview_bind {
        let l = tokio::net::TcpListener::bind(pb).await?;
        tracing::info!("aperçu des apps sur {pb}");
        let router = enginex_server::preview::router(state.clone());
        tokio::spawn(async move {
            if let Err(e) = axum::serve(l, router).await {
                tracing::warn!("port d'aperçu arrêté : {e}");
            }
        });
    }
    let listener = tokio::net::TcpListener::bind(bind).await?;
    tracing::info!("EngineX {} écoute sur {bind}", env!("CARGO_PKG_VERSION"));
    {
        let state = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(state.config().timings.app_trial).await;
            let build = enginex_server::build_info::BUILD;
            if enginex_server::launcher::mark_healthy(&state.config().data_dir.join("app"), build) {
                enginex_server::feed::emit(
                    &state,
                    enginex_server::feed::Note::new("app", "info", format!("Mise à jour appliquée : build {build}")),
                );
            }
        });
    }
    axum::serve(
        listener,
        app(state.clone()).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(state.clone()))
    .await?;
    if should_exec(&state) {
        return Err(relaunch(&state).await);
    }
    // Encore là si l'arrêt a été demandé pendant une mise à jour.
    stop_engine(&state).await;
    Ok(())
}

/// Un SIGTERM / SIGINT a été reçu : une relance demandée ne doit alors plus faire `exec`.
static TERMINATED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

async fn termination_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
}

/// Faut-il relancer par `exec` (relance demandée, aucun signal d'arrêt reçu) ?
fn should_exec(state: &AppState) -> bool {
    state.restart_requested() && !TERMINATED.load(std::sync::atomic::Ordering::SeqCst)
}

async fn stop_engine(state: &AppState) {
    let _ = tokio::time::timeout(Duration::from_secs(15), state.supervisor().stop(false)).await;
}

/// SIGTERM ou SIGINT, ou relance demandée : sandboxes supprimées (8 s au plus), puis
/// llama-server arrêté (15 s au plus) sauf si la version suivante le reprend, puis les
/// requêtes en cours ont 3 s pour finir (l'interface garde des flux toujours ouverts).
async fn shutdown_signal(state: AppState) {
    tokio::select! {
        _ = termination_signal() => {
            TERMINATED.store(true, std::sync::atomic::Ordering::SeqCst);
        },
        _ = state.restart_notified() => {
            // Un arrêt demandé pendant la relance (`docker stop`) l'emporte.
            let state = state.clone();
            tokio::spawn(async move {
                termination_signal().await;
                TERMINATED.store(true, std::sync::atomic::Ordering::SeqCst);
                stop_engine(&state).await;
            });
        }
    }
    tracing::info!("arrêt demandé");
    state.supervisor().close();
    enginex_server::blackbox::close(&state);
    force_end(&state, Duration::from_secs(25));
    state.shutdown_sessions().await;
    if !(should_exec(&state) && state.keeps_engine()) {
        stop_engine(&state).await;
    }
    force_end(&state, Duration::from_secs(3));
}

/// Passé `delay`, la relance (ou la sortie) n'attend plus rien.
fn force_end(state: &AppState, delay: Duration) {
    let state = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        if should_exec(&state) {
            tracing::info!("flux encore ouverts : relance forcée");
            tracing::error!("{}", relaunch(&state).await);
            std::process::exit(1);
        }
        stop_engine(&state).await;
        std::process::exit(0);
    });
}

async fn reset_password() -> anyhow::Result<()> {
    let config = Config::from_env()?;
    let pool = db::open(&config.data_dir).await?;
    sqlx::query("DELETE FROM settings WHERE key = 'password_hash'")
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM sessions").execute(&pool).await?;
    println!(
        "Mot de passe effacé. Ouvrez EngineX : un nouveau code de configuration est écrit dans les logs (docker logs enginex)."
    );
    Ok(())
}

/// Remet une sauvegarde en place, EngineX arrêté ; sans nom, montre celles qu'il y a.
async fn restore(archive: Option<String>) -> anyhow::Result<()> {
    let config = Config::from_env()?;
    let Some(archive) = archive else {
        for a in backup::found(&config) {
            println!("{}", a.display());
        }
        anyhow::bail!("indiquez une sauvegarde : enginex restore <fichier>");
    };
    let aside = backup::restore(&config.data_dir, Path::new(&archive)).await?;
    println!("Sauvegarde remise en place. Démarrez EngineX.");
    if let Some(dir) = aside {
        println!("Les données d'avant sont dans {}.", dir.display());
    }
    Ok(())
}
