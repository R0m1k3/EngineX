//! Codex toujours à jour : version sortie sur npm affichée à côté de celle de
//! la devbox, et annonce au fil quand elle change.

mod common;

use std::sync::{Arc, Mutex};

use axum::{Json, Router, http::StatusCode, routing::get};
use common::{env_cfg, serve_tcp};
use enginex_server::codex_version;
use serde_json::{Value, json};

#[tokio::test]
async fn the_last_published_codex_is_known_and_survives_a_silent_registry() {
    let answer: Arc<Mutex<Option<&str>>> = Arc::new(Mutex::new(Some("0.181.0")));
    let said = answer.clone();
    let npm = serve_tcp(Router::new().route(
        "/@openai/codex/latest",
        get(move || async move {
            let v = *said.lock().unwrap();
            v.map(|v| Json(json!({"name": "@openai/codex", "version": v})))
                .ok_or(StatusCode::SERVICE_UNAVAILABLE)
        }),
    ))
    .await;
    let e = env_cfg("", |c| c.web.npm_registry = npm).await;
    let latest = async || -> Value { e.get("/api/sandbox/status").await.body["image"]["latest"].clone() };
    assert_eq!(latest().await, Value::Null);

    codex_version::look(&e.state).await;
    assert_eq!(latest().await, "0.181.0");
    // Registre muet, puis réponse qui n'est pas une version : la dernière connue reste.
    for odd in [None, Some("bientôt")] {
        *answer.lock().unwrap() = odd;
        codex_version::look(&e.state).await;
        assert_eq!(latest().await, "0.181.0", "{odd:?}");
    }
}

#[test]
fn a_new_codex_is_announced_and_nothing_else() {
    let note = |a: Option<&str>, b: Option<&str>| codex_version::note(a, b);
    assert!(note(None, Some("0.180.0")).is_none(), "première image");
    assert!(note(Some("0.180.0"), Some("0.180.0")).is_none(), "même version");
    assert!(note(Some("0.180.0"), None).is_none(), "étiquette illisible");
    let n = note(Some("0.180.0"), Some("0.181.0")).unwrap();
    assert_eq!(n.title, "Codex mis à jour : 0.181.0");
    assert!(n.body.contains("0.180.0"), "{}", n.body);
    assert!(!n.important, "pas de notification poussée sur le téléphone");
}
