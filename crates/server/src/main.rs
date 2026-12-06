//! `enginex serve` (par défaut), `enginex reset-password` ou `enginex dockergate`
//! (relais filtrant devant le socket Docker, service à part de la stack).

use std::{net::SocketAddr, time::Duration};

use enginex_server::{AppState, Config, app, auth, db};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("enginex {} {}", enginex_server::build_info::BUILD, enginex_server::build_info::REVISION);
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

async fn serve() -> anyhow::Result<()> {
    let config = Config::from_env()?;
    config.check_data_dir()?;
    let pool = db::open(&config.data_dir).await?;
    let bind = config.bind;
    let state = AppState::new(config, pool);
    auth::ensure_setup_code(&state)
        .await
        .map_err(|e| anyhow::anyhow!("lecture de la base : {e}"))?;
    state.start_background().await?;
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
    axum::serve(
        listener,
        app(state.clone()).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(state))
    .await?;
    Ok(())
}

/// SIGTERM ou SIGINT : sandboxes supprimées (8 s au plus), puis llama-server
/// arrêté (15 s au plus), puis les requêtes en cours finissent ; sortie
/// forcée au bout de 25 s.
async fn shutdown_signal(state: AppState) {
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
    tracing::info!("arrêt demandé");
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(25)).await;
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
