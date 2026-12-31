//! Faux Docker (socket Unix) et relais devant lui.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{Router, extract::Request, http::StatusCode, response::IntoResponse};
use enginex_dockergate::{Config, router};
use serde_json::Value;

/// Requêtes reçues : `METHODE adresse corps`.
pub type Seen = Arc<Mutex<Vec<String>>>;

/// `answer` : méthode, chemin et corps reçus → code et JSON rendus.
pub fn fake_docker(dir: &Path, seen: Seen, answer: fn(&str, &str, &[u8]) -> (u16, Value)) -> PathBuf {
    let sock = dir.join("docker.sock");
    let l = tokio::net::UnixListener::bind(&sock).unwrap();
    let app = Router::new().fallback(move |req: Request| {
        let seen = seen.clone();
        async move {
            let (method, uri) = (req.method().to_string(), req.uri().clone());
            let body = axum::body::to_bytes(req.into_body(), 1 << 20).await.unwrap();
            let line = format!("{method} {uri} {}", String::from_utf8_lossy(&body));
            seen.lock().unwrap().push(line);
            let (status, v) = answer(&method, uri.path(), &body);
            (StatusCode::from_u16(status).unwrap(), axum::Json(v)).into_response()
        }
    });
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    sock
}

/// Relais devant `sock` ; `image` : la sienne, sinon cherchée.
#[allow(dead_code)]
pub async fn gate(sock: PathBuf, image: Option<&str>) -> String {
    gate_with(sock, |c| c.image = image.map(String::from)).await
}

pub async fn gate_with(sock: PathBuf, edit: impl FnOnce(&mut Config)) -> String {
    let mut cfg = Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        socket: sock,
        host_data: None,
        app: "enginex".into(),
        data_dest: "/data".into(),
        images: vec!["ghcr.io/r0m1k3/enginex-devbox:latest".into()],
        networks: vec!["enginex-sandbox".into()],
        image: None,
        cut_limit: Duration::from_secs(30),
    };
    edit(&mut cfg);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, router(cfg)).await.unwrap() });
    format!("http://{addr}")
}
