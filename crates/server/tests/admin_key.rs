//! Clé d'administration `exa_` : accès à `/api` sans cookie, routes sensibles
//! refusées, actions tracées au fil.

mod common;

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use common::*;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn new_admin_key(e: &Env, name: &str) -> String {
    let r = e
        .send("POST", "/api/api-keys", json!({"name": name, "admin": true}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    r.body["key"].as_str().unwrap().to_string()
}

/// Requête avec `Authorization: Bearer`, sans cookie.
async fn with_key(e: &Env, key: &str, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let b = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "enginex:8090")
        .header(header::AUTHORIZATION, format!("Bearer {key}"));
    let req = match body {
        Some(v) => b
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(v.to_string())),
        None => b.body(Body::empty()),
    }
    .unwrap();
    let res = e.router.clone().oneshot(req).await.unwrap();
    let st = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (st, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn admin_notes(e: &Env) -> Vec<String> {
    // La note est postée par une tâche : on laisse le temps de l'écrire.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    e.get("/api/feed").await.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["source"] == "admin")
        .map(|i| i["title"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn admin_key_opens_api() {
    let e = env().await;
    let key = new_admin_key(&e, "agent").await;
    assert!(key.starts_with("exa_"));
    let (st, _) = with_key(&e, &key, "GET", "/api/system", None).await;
    assert_eq!(st, StatusCode::OK);
    let l = e.get("/api/api-keys").await.body;
    assert_eq!(l[0]["scope"], "admin");
}

#[tokio::test]
async fn admin_key_denied_routes() {
    let e = env().await;
    let key = new_admin_key(&e, "agent").await;
    for (m, p) in [
        ("POST", "/api/api-keys"),
        ("PUT", "/api/vault"),
        ("POST", "/api/auth/password"),
        ("DELETE", "/api/vault/1"),
        ("POST", "/api/push/test"),
    ] {
        let (st, body) = with_key(&e, &key, m, p, Some(json!({}))).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{m} {p}");
        assert_eq!(body["error"], "forbidden_for_key");
    }
    let (st, _) = with_key(&e, &key, "GET", "/api/auth/state", None).await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn keys_do_not_cross() {
    let e = env().await;
    let admin = new_admin_key(&e, "agent").await;
    let v1 = new_key(&e, "client").await;
    let (st, _) = with_key(&e, &admin, "GET", "/v1/models", None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let (st, _) = with_key(&e, &v1, "GET", "/api/system", None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn admin_write_is_traced() {
    let e = env().await;
    let id = make_active_preset(&e).await;
    let key = new_admin_key(&e, "agent").await;
    let path = format!("/api/presets/{id}/activate");
    let (st, _) = with_key(&e, &key, "POST", &path, Some(json!({}))).await;
    assert_ne!(st, StatusCode::UNAUTHORIZED);
    let notes = admin_notes(&e).await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("/api/presets/{id}/activate"), "{notes:?}");
    assert!(notes[0].contains("agent") && notes[0].contains("POST"), "{notes:?}");
}

#[tokio::test]
async fn admin_trace_is_throttled() {
    let e = env().await;
    let id = make_active_preset(&e).await;
    let key = new_admin_key(&e, "agent").await;
    let path = format!("/api/presets/{id}/activate");
    for _ in 0..3 {
        with_key(&e, &key, "POST", &path, Some(json!({}))).await;
    }
    assert_eq!(admin_notes(&e).await.len(), 1);
    // Les lectures ne sont pas tracées.
    with_key(&e, &key, "GET", "/api/system", None).await;
    assert_eq!(admin_notes(&e).await.len(), 1);
}

#[tokio::test]
async fn revoked_admin_key_refused() {
    let e = env().await;
    let key = new_admin_key(&e, "agent").await;
    let id = e.get("/api/api-keys").await.body[0]["id"].as_i64().unwrap();
    let r = e.send("DELETE", &format!("/api/api-keys/{id}"), json!({})).await;
    assert_eq!(r.status, StatusCode::OK);
    let (st, _) = with_key(&e, &key, "GET", "/api/system", None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn admin_websocket_upgrade_is_traced() {
    let e = env().await;
    let key = new_admin_key(&e, "agent").await;
    let path = "/api/sessions/abc/terminal";
    // Lecture simple : pas de trace.
    with_key(&e, &key, "GET", path, None).await;
    assert!(admin_notes(&e).await.is_empty());
    let req = Request::builder()
        .method("GET")
        .uri(path)
        .header(header::HOST, "enginex:8090")
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
        .body(Body::empty())
        .unwrap();
    e.router.clone().oneshot(req).await.unwrap();
    let notes = admin_notes(&e).await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("GET /api/sessions/{id}/terminal"), "{notes:?}");
}

#[tokio::test]
async fn wrong_admin_key_counts_in_limiter() {
    let e = env().await;
    let mut limited = false;
    // Seuil du limiteur partagé avec `/v1` : 20 échecs depuis la même adresse.
    for _ in 0..25 {
        let (st, _) = with_key(&e, "exa_faux", "GET", "/api/system", None).await;
        if st == StatusCode::TOO_MANY_REQUESTS {
            limited = true;
            break;
        }
        assert_eq!(st, StatusCode::UNAUTHORIZED);
    }
    assert!(limited, "jamais limité");
}
