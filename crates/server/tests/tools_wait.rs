//! Serveurs MCP lents ou muets, avec le faux app-server.
//! `cargo build -p enginex-fake-llama` d'abord.

mod common;

use std::time::{Duration, Instant};

use common::*;
use serde_json::{Value, json};

const LIMIT: Duration = Duration::from_secs(3);

/// État d'un serveur MCP, comme Codex 0.180 l'annonce.
fn status(name: &str, status: &str, error: Option<&str>) -> Value {
    json!({"send": {"method": "mcpServer/startupStatus/updated", "params": {
        "threadId": "$thread", "name": name, "status": status, "error": error, "failureReason": null}}})
}

/// Un tour dont le fil s'ouvre avec ces annonces.
fn opening(steps: Vec<Value>) -> Vec<Value> {
    script_with("text", |s| {
        let i = step_pos(s, 0, is_expect("thread/start"));
        s.splice(i + 1..i + 1, steps);
    })
}

/// Deux sandboxes de suite reçoivent les mêmes annonces.
async fn env_with_servers(steps: Vec<Value>, names: &[&str]) -> Env {
    let mut script = opening(steps.clone());
    script.push(json!({"launch": 2}));
    script.extend(opening(steps));
    let (e, _) = env_sessions_cfg(&script, "", |c| c.timings.sandbox.tools_wait = LIMIT).await;
    make_active_preset(&e).await;
    for name in names {
        let body = json!({"name": name, "command": "npx", "args": ["-y", name]});
        assert_eq!(e.send("POST", "/api/mcp-servers", body).await.status, 200);
    }
    e
}

/// Durée d'un premier tour dans une nouvelle session.
async fn timed(e: &Env) -> Duration {
    let sid = new_session(e, "auto").await;
    let mut ev = sse(e, &format!("/api/sessions/{sid}/events")).await;
    let begun = Instant::now();
    turn(e, &sid, "Dis bonjour").await;
    let t = ev.until("turn_stored", |_| true).await;
    assert_eq!(t["turn"]["status"], "completed", "{t}");
    begun.elapsed()
}

async fn last(e: &Env, name: &str) -> Value {
    let all = e.get("/api/mcp-servers").await.body;
    let mut found = all["servers"].as_array().unwrap().iter().filter(|s| s["name"] == name);
    found.next().unwrap()["last"].clone()
}

/// Un paquet introuvable ou un serveur bloqué : le premier tour part quand même,
/// les suivants ne l'attendent plus.
#[tokio::test]
async fn a_silent_server_delays_a_single_turn() {
    let e = env_with_servers(vec![status("muet", "starting", None)], &["muet"]).await;
    assert!(last(&e, "muet").await.is_null());
    let first = timed(&e).await;
    assert!(first >= LIMIT, "parti sans attendre : {first:?}");
    assert_eq!(last(&e, "muet").await["status"], "starting");
    let second = timed(&e).await;
    assert!(second < LIMIT, "attendu une seconde fois : {second:?}");
    // Réglages changés : il a de nouveau sa chance.
    let id = e.get("/api/mcp-servers").await.body["servers"][0]["id"].clone();
    let body = json!({"name": "muet", "command": "npx", "args": ["-y", "autre"]});
    assert_eq!(e.send("PUT", &format!("/api/mcp-servers/{id}"), body).await.status, 200);
    assert!(last(&e, "muet").await.is_null());
}

/// Prêt ou refusé, un serveur qui a répondu ne retient plus le tour.
#[tokio::test]
async fn the_turn_starts_once_every_server_has_answered() {
    let steps = vec![
        status("lent", "starting", None),
        status("casse", "starting", None),
        status(
            "casse",
            "failed",
            Some("MCP client for `casse` failed to start: MCP startup failed: commande introuvable"),
        ),
        json!({"sleep_ms": 300}),
        status("lent", "ready", None),
    ];
    let e = env_with_servers(steps, &["lent", "casse"]).await;
    let took = timed(&e).await;
    assert!(took >= Duration::from_millis(300) && took < LIMIT, "{took:?}");
    let ok = last(&e, "lent").await;
    assert_eq!(ok["status"], "ready", "{ok}");
    assert!(ok["ms"].as_u64().is_some_and(|ms| ms >= 200), "{ok}");
    let ko = last(&e, "casse").await;
    assert_eq!(
        (&ko["status"], &ko["error"]),
        (&json!("failed"), &json!("commande introuvable"))
    );
}

/// « Arrêter » pendant l'attente : le tour s'arrête tout de suite.
#[tokio::test]
async fn stopping_the_turn_cuts_the_wait() {
    let e = env_with_servers(vec![status("muet", "starting", None)], &["muet"]).await;
    let sid = new_session(&e, "auto").await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    turn(&e, &sid, "Dis bonjour").await;
    ev.until("sandbox", |v| v["state"] == "ready").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let begun = Instant::now();
    e.send("POST", &format!("/api/sessions/{sid}/interrupt"), json!({}))
        .await;
    ev.until("turn_stored", |_| true).await;
    assert!(begun.elapsed() < LIMIT / 2, "{:?}", begun.elapsed());
}
