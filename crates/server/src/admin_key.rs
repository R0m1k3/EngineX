//! Clé d'administration `exa_` : ouvre `/api` (sans cookie) à un agent
//! externe, sauf les routes qui donneraient la main sur l'accès lui-même.
//! Les écritures acceptées laissent une note au fil (source `admin`).

use std::time::{Duration, Instant};

use axum::http::Method;

use crate::{
    auth::sha256,
    feed::{self, Note},
    state::{AppState, now},
};

pub const PREFIX: &str = "exa_";
/// Une note au plus par (clé, méthode, route) et par cette durée.
const TRACE_EVERY: Duration = Duration::from_secs(60);

/// Clé d'administration qui a ouvert la requête (extension de requête).
#[derive(Clone, Debug)]
pub struct AdminKey {
    pub id: i64,
    pub name: String,
}

/// Mémoire du filtre de traces : (clé, méthode, route) → dernière note.
pub type TraceMap = std::collections::HashMap<(i64, String, String), Instant>;

/// `(id, nom)` de la clé d'administration, si elle existe ; pose
/// `last_used_at`. Les clés `/v1` n'ouvrent pas ici.
pub async fn find(state: &AppState, key: &str) -> Result<Option<(i64, String)>, sqlx::Error> {
    if !key.starts_with(PREFIX) {
        return Ok(None);
    }
    sqlx::query_as("UPDATE api_keys SET last_used_at = ? WHERE hash = ? AND scope = 'admin' RETURNING id, name")
        .bind(now())
        .bind(sha256(key.as_bytes()))
        .fetch_optional(state.db())
        .await
}

/// Routes refusées à une clé d'administration : sessions et mots de passe,
/// clés d'API, abonnements push, écriture et suppression du coffre.
pub fn denied(method: &Method, matched_path: &str) -> bool {
    let p = matched_path;
    if p == "/api/auth" || p.starts_with("/api/auth/") {
        return !(method == Method::GET && p == "/api/auth/state");
    }
    if p == "/api/api-keys" || p.starts_with("/api/api-keys/") || p == "/api/push" || p.starts_with("/api/push/") {
        return true;
    }
    (method == Method::PUT && p == "/api/vault") || (method == Method::DELETE && p == "/api/vault/{id}")
}

/// Note au fil pour une écriture faite par la clé (au plus une par minute et
/// par clé, méthode et route).
/// Une ouverture de WebSocket (terminal, navigateur en direct) est tracée
/// comme une écriture, bien que ce soit un GET.
pub fn trace(state: &AppState, key: &AdminKey, method: &Method, matched_path: &str, upgrade: bool) {
    if (method == Method::GET || method == Method::HEAD) && !upgrade {
        return;
    }
    let at = Instant::now();
    {
        let mut m = state.0.admin_traces.lock().expect("verrou");
        m.retain(|_, t| at.duration_since(*t) < TRACE_EVERY);
        let k = (key.id, method.to_string(), matched_path.to_string());
        if m.contains_key(&k) {
            return;
        }
        m.insert(k, at);
    }
    feed::emit(
        state,
        Note::new(
            "admin",
            "info",
            format!("Clé « {} » : {method} {matched_path}", key.name),
        ),
    );
}

/// La requête demande une montée en WebSocket.
pub fn is_websocket(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get(axum::http::header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
}
