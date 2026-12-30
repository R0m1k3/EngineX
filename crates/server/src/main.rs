//! `enginex serve` (par défaut), `enginex reset-password` ou `enginex dockergate`
//! (relais filtrant devant le socket Docker, service à part de la stack).

use std::{net::SocketAddr, time::Duration};

use enginex_server::{AppState, Config, app, auth, db};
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
        "dockergate" => enginex_dockergate::serve(enginex_dockergate::Config::from_env()?).await,
        other => anyhow::bail!("commande inconnue : {other} (serve | reset-password | dockergate)"),
    }
}

/// Au démarrage : une version plus récente de `<data>/app` prend la place de ce binaire.
/// Retourne seulement si on continue avec ce binaire. Rend le build écarté, s'il y en a un.
fn launch_newer(config: &Config) -> Option<u64> {
    use enginex_server::{
        build_info,
        launcher::{self, Choice},
    };
    use std::os::unix::process::CommandExt;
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
                tracing::info!("démarrage de la version mise à jour {}", path.display());
                let err = std::process::Command::new(&path)
                    .arg("serve")
                    .env("ENGINEX_LAUNCHED", "1")
                    .env("ENGINEX_IMAGE_BUILD", build_info::BUILD.to_string())
                    .exec();
                tracing::error!("exec de {} impossible : {err}", path.display());
                break;
            }
        }
    }
    rolled
}

/// Relance après une mise à jour : le lanceur de l'image décide à nouveau de la version.
fn exec_launcher(config: &Config) -> anyhow::Error {
    use std::os::unix::process::CommandExt;
    let err = std::process::Command::new(&config.launcher_bin)
        .arg("serve")
        .env_remove("ENGINEX_LAUNCHED")
        .env_remove("ENGINEX_IMAGE_BUILD")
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
        return Err(exec_launcher(state.config()));
    }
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

/// SIGTERM ou SIGINT, ou relance demandée : sandboxes supprimées (8 s au plus), puis
/// llama-server arrêté (15 s au plus), puis les requêtes en cours finissent ; au bout de
/// 25 s (flux ouverts) : `exec` du lanceur si relance, sinon sortie forcée.
async fn shutdown_signal(state: AppState) {
    tokio::select! {
        _ = termination_signal() => {
            TERMINATED.store(true, std::sync::atomic::Ordering::SeqCst);
        },
        _ = state.restart_notified() => {
            // Un arrêt demandé pendant la relance (`docker stop`) l'emporte.
            tokio::spawn(async {
                termination_signal().await;
                TERMINATED.store(true, std::sync::atomic::Ordering::SeqCst);
            });
        }
    }
    tracing::info!("arrêt demandé");
    enginex_server::blackbox::close(&state);
    let forced = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(25)).await;
        if should_exec(&forced) {
            tracing::warn!("flux encore ouverts : relance forcée");
            tracing::error!("{}", exec_launcher(forced.config()));
            std::process::exit(1);
        }
        std::process::exit(0);
    });
    state.shutdown_sessions().await;
    let _ = tokio::time::timeout(Duration::from_secs(15), state.supervisor().stop(false)).await;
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
