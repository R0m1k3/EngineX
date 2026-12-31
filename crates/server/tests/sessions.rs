//! Sessions avec le faux app-server : scripts tirés des échanges enregistrés
//! (`tests/contract/appserver-*.jsonl`) avec des étapes de contrôle insérées
//! (`script_with`). `cargo build -p enginex-fake-llama` d'abord.

mod common;

use std::time::Duration;

use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};

fn text_script() -> Vec<Value> {
    script_with("text", |_| {})
}

/// Le tour du script `name` (de `turn/start` à `turn/completed`), ids
/// décalés pour en faire un second tour.
fn second_turn(name: &str) -> Vec<Value> {
    let steps = script_with(name, |_| {});
    let start = step_pos(&steps, 0, is_expect("turn/start"));
    let end = step_pos(&steps, 0, is_send("turn/completed"));
    steps[start..=end]
        .iter()
        .map(|s| {
            let t = s
                .to_string()
                .replace("$turn:1", "$turn:2")
                .replace("$item:1\"", "$item:11\"")
                .replace("$item:2\"", "$item:12\"")
                .replace("$item:3\"", "$item:13\"")
                .replace("$item:4\"", "$item:14\"");
            serde_json::from_str(&t).unwrap()
        })
        .collect()
}

async fn items(e: &Env, sid: &str) -> Vec<Value> {
    e.get(&format!("/api/sessions/{sid}")).await.body["items"]
        .as_array()
        .unwrap()
        .clone()
}

async fn internal_keys(e: &Env) -> Vec<(Vec<u8>, String)> {
    sqlx::query_as("SELECT hash, name FROM api_keys WHERE internal = 1")
        .fetch_all(e.state.db())
        .await
        .unwrap()
}

#[tokio::test]
async fn turn_stores_items_in_order_with_one_user_message() {
    let (e, fake) = env_sessions(&text_script()).await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    let snap = ev.until("snapshot", |_| true).await;
    assert_eq!(snap["sandbox"]["state"], "stopped");
    let r = turn(&e, &sid, "Dis bonjour").await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let t = ev.until("turn_stored", |_| true).await;
    assert_eq!(t["turn"]["status"], "completed", "{t}");
    // Aucun userMessage de Codex dans le flux.
    for (name, v) in &ev.seen {
        if name == "codex" {
            assert_ne!(v["params"]["item"]["type"], "userMessage", "{v}");
        }
    }
    assert_eq!(
        ev.seen.iter().filter(|(n, _)| n == "user_message").count(),
        1,
        "{:?}",
        ev.names()
    );
    let it = items(&e, &sid).await;
    let kinds: Vec<&str> = it.iter().map(|i| i["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["userMessage", "agentMessage"], "{it:?}");
    assert!(it[0]["item_id"].as_str().unwrap().starts_with("ex-"));
    assert_eq!(it[0]["turn_id"], "turn-1");
    let seqs: Vec<i64> = it.iter().map(|i| i["seq"].as_i64().unwrap()).collect();
    assert_eq!(seqs, [1, 2]);
    // Titre = début du premier message, envoyé aussi à Codex.
    let s = e.get(&format!("/api/sessions/{sid}")).await.body;
    assert_eq!(s["session"]["title"], "Dis bonjour");
    assert_eq!(fake.received("thread/name/set").len(), 1);
    assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
}

#[tokio::test]
async fn approval_policy_follows_the_mode_on_each_turn() {
    let mut script = text_script();
    script.extend(second_turn("text"));
    let (e, fake) = env_sessions(&script).await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "prudent").await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    turn(&e, &sid, "un").await;
    ev.until("turn_stored", |_| true).await;
    let r = e
        .send("PATCH", &format!("/api/sessions/{sid}"), json!({"approval": "auto"}))
        .await;
    assert_eq!(r.status, 200);
    turn(&e, &sid, "deux").await;
    ev.until("turn_stored", |v| v["turn"]["id"] == "turn-2").await;
    let starts = fake.received("turn/start");
    let policies: Vec<&Value> = starts.iter().map(|s| &s["params"]["approvalPolicy"]).collect();
    assert_eq!(policies, [&json!("untrusted"), &json!("never")]);
    assert_eq!(
        fake.received("thread/start")[0]["params"]["approvalPolicy"],
        "untrusted"
    );
    assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
}

/// Bouton « Résumer » : un tour à part, sans instantané, et la note en attente
/// part avec le message suivant.
#[tokio::test]
async fn the_summary_button_compacts_between_two_messages() {
    let (e, fake) = env_sessions(&script_with("compact", |_| {})).await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    let compact = format!("/api/sessions/{sid}/compact");
    // Rien à résumer avant le premier message.
    let r = e.send("POST", &compact, json!({})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    turn(&e, &sid, "Dis bonjour").await;
    let t = ev.until("turn_stored", |_| true).await;
    // La jauge de l'écran : contexte du modèle et seuil du résumé automatique.
    let usage = &t["turn"]["usage"];
    assert_eq!(usage["last"]["totalTokens"], 120, "{usage}");
    assert_eq!(
        (&usage["contextWindow"], &usage["compactAt"]),
        (&json!(40960), &json!(20480))
    );
    sqlx::query("UPDATE chat_sessions SET pending_note = 'fichiers remis en arrière' WHERE id = ?")
        .bind(&sid)
        .execute(e.state.db())
        .await
        .unwrap();

    let r = e.send("POST", &compact, json!({})).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let again = e.send("POST", &compact, json!({})).await;
    assert_eq!(again.status, StatusCode::CONFLICT, "{}", again.text);
    let t = ev.until("turn_stored", |_| true).await;
    let (id, done) = (t["turn"]["id"].as_str().unwrap(), &t["turn"]);
    assert_eq!(
        (&done["status"], &done["origin"]),
        (&json!("completed"), &json!("compact"))
    );
    assert_eq!(done["usage"]["last"]["totalTokens"], 6524, "la jauge redescend");
    let asked = &fake.received("thread/compact/start")[0]["params"];
    let thread = &fake.received("turn/start")[0]["params"]["threadId"];
    assert_eq!(asked["threadId"], *thread);
    let s = e.get(&format!("/api/sessions/{sid}")).await.body;
    let row = s["turns"].as_array().unwrap().iter().find(|t| t["id"] == id).unwrap();
    assert_eq!(row["has_snapshot"], false, "{row}");
    assert!(
        s["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["kind"] == "contextCompaction")
    );

    turn(&e, &sid, "Continue").await;
    ev.until("turn_stored", |_| true).await;
    let next = &fake.received("turn/start")[1]["params"]["input"];
    assert_eq!(next[0]["text"], "fichiers remis en arrière", "{next}");
    assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
}

#[tokio::test]
async fn opening_a_session_starts_no_sandbox() {
    let (e, fake) = env_sessions(&text_script()).await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    let r = e.get(&format!("/api/sessions/{sid}")).await;
    assert_eq!(r.status, 200);
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    let snap = ev.until("snapshot", |_| true).await;
    assert_eq!(snap["sandbox"]["state"], "stopped");
    assert!(snap["turn"].is_null());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!fake.state.exists(), "un app-server a été lancé");
    assert!(internal_keys(&e).await.is_empty());
}

#[tokio::test]
async fn snapshot_mid_turn_has_partial_text() {
    let script = script_with("text", |s| {
        let i = step_pos(s, 2, is_send("item/agentMessage/delta"));
        s.insert(i + 1, json!({"sleep_ms": 1500}));
    });
    let (e, _fake) = env_sessions(&script).await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    turn(&e, &sid, "Dis bonjour").await;
    ev.until("codex", |v| v["params"]["delta"] == " je ").await;
    let mut late = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    let snap = late.until("snapshot", |_| true).await;
    assert_eq!(snap["sandbox"]["state"], "ready");
    let tr = &snap["turn"];
    assert_eq!(tr["id"], "turn-1");
    assert_eq!(tr["items"][0]["type"], "userMessage");
    let partial = tr["partial"].as_object().unwrap();
    let text = partial.values().next().unwrap()["text"].as_str().unwrap();
    assert_eq!(text, "Bonjour, je ");
    let r = e.send("DELETE", &format!("/api/sessions/{sid}"), json!({})).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(r.body["error"], "turn_in_progress");
    // turn_in_progress pendant le tour.
    let r = turn(&e, &sid, "encore").await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(r.body["error"], "turn_in_progress");
    ev.until("turn_stored", |_| true).await;
}

#[tokio::test]
async fn approval_is_relayed_answered_and_resolved() {
    let (e, fake) = env_sessions(&script_with("approval", |_| {})).await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "prudent").await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    turn(&e, &sid, "Crée made.txt").await;
    let req = ev.until("request", |_| true).await;
    assert_eq!(req["method"], "item/commandExecution/requestApproval");
    let rid = req["rid"].as_str().unwrap().to_string();
    // Une requête en attente figure dans le snapshot.
    let mut late = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    let snap = late.until("snapshot", |_| true).await;
    assert_eq!(snap["requests"][0]["rid"], rid.as_str());
    let r = e
        .send(
            "POST",
            &format!("/api/sessions/{sid}/requests/nope"),
            json!({"decision": "accept"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = e
        .send(
            "POST",
            &format!("/api/sessions/{sid}/requests/{rid}"),
            json!({"decision": "accept"}),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text);
    ev.until("request_resolved", |v| v["rid"] == rid.as_str()).await;
    ev.until("turn_stored", |_| true).await;
    let reply = fake
        .log()
        .into_iter()
        .find_map(|l| l.get("reply").cloned())
        .expect("réponse transmise");
    assert_eq!(reply["result"]["decision"], "accept");
    assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
}

#[tokio::test]
async fn interrupt_ends_the_turn_interrupted() {
    let (e, fake) = env_sessions(&script_with("interrupt", |_| {})).await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    turn(&e, &sid, "Parle longtemps").await;
    ev.until("codex", |v| v["method"] == "item/agentMessage/delta").await;
    let r = e
        .send("POST", &format!("/api/sessions/{sid}/interrupt"), json!({}))
        .await;
    assert_eq!(r.status, 200, "{}", r.text);
    let t = ev.until("turn_stored", |_| true).await;
    assert_eq!(t["turn"]["status"], "interrupted");
    assert_eq!(fake.received("turn/interrupt").len(), 1);
    assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
}

#[tokio::test]
async fn lost_bridge_fails_the_turn_and_next_turn_resumes_without_duplicates() {
    let script = script_with("resume", |s| {
        let i = step_pos(s, 0, is_send("turn/completed"));
        s[i] = json!({"close": true});
    });
    let (e, fake) = env_sessions(&script).await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    turn(&e, &sid, "Premier").await;
    let t = ev.until("turn_stored", |_| true).await;
    assert_eq!(t["turn"]["status"], "failed");
    assert_eq!(t["turn"]["error"], "sandbox perdue");
    ev.until("sandbox", |v| v["state"] == "stopped").await;
    assert!(internal_keys(&e).await.is_empty(), "clé de la sandbox perdue gardée");
    turn(&e, &sid, "Deuxième").await;
    let t = ev.until("turn_stored", |_| true).await;
    assert_eq!(t["turn"]["status"], "completed", "{t}");
    assert_eq!(fake.received("thread/resume").len(), 1);
    assert_eq!(fake.received("thread/turns/list").len(), 1);
    let it = items(&e, &sid).await;
    let mut ids: Vec<&str> = it.iter().map(|i| i["item_id"].as_str().unwrap()).collect();
    let n = ids.len();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), n, "doublons : {it:?}");
    assert_eq!(it.iter().filter(|i| i["kind"] == "agentMessage").count(), 2, "{it:?}");
    assert_eq!(it.iter().filter(|i| i["kind"] == "userMessage").count(), 2);
    let turns = e.get(&format!("/api/sessions/{sid}")).await.body["turns"].clone();
    assert_eq!(turns[0]["status"], "failed");
    assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
}

#[tokio::test]
async fn refusals_before_a_turn() {
    let (e, _fake) = env_sessions(&text_script()).await;
    let sid = new_session(&e, "auto").await;
    let r = turn(&e, &sid, "x").await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(r.body["error"], "no_active_preset");
    make_active_preset(&e).await;
    let up = upload(&e, &format!("/api/sessions/{sid}/attachments"), "image/png", png(8, 8)).await;
    assert_eq!(up.status, 200, "{}", up.text);
    let r = e
        .send(
            "POST",
            &format!("/api/sessions/{sid}/turns"),
            json!({"text": "x", "attachments": [up.body["id"]]}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(r.body["error"], "no_vision");
}

#[tokio::test]
async fn engine_not_ready_is_refused() {
    let (e, _fake) = env_sessions_cfg(&text_script(), "FAKE_LOAD_MS=30000", |_| {}).await;
    let r = e
        .send("POST", "/api/downloads", json!({"repo": REPO, "quant": "Q8_0"}))
        .await;
    assert_eq!(r.status, 200);
    e.until("/api/downloads", |v| v[0]["state"] == "done").await;
    let id = e.until("/api/presets", |v| v[0]["id"].is_i64()).await[0]["id"]
        .as_i64()
        .unwrap();
    let a = e.send("POST", &format!("/api/presets/{id}/activate"), json!({})).await;
    assert_eq!(a.status, 200, "{}", a.text);
    // L'activation tourne en tâche de fond : attendre que le preset soit
    // marqué actif (le chargement, lui, dure FAKE_LOAD_MS).
    e.until("/api/presets", |v| v[0]["active"] == true).await;
    e.until("/api/engine", |v| {
        v["state"]["state"] == "starting" && v["state"]["preset_id"] == id
    })
    .await;
    let sid = new_session(&e, "auto").await;
    let r = turn(&e, &sid, "x").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text);
    assert_eq!(r.body["error"], "engine_not_ready");
}

#[tokio::test]
async fn restart_revokes_the_old_key_and_a_new_preset_restarts_the_sandbox() {
    let (e, fake) = env_sessions(&script_with("resume", |_| {})).await;
    let pid = make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    turn(&e, &sid, "Premier").await;
    ev.until("turn_stored", |_| true).await;
    let k1 = internal_keys(&e).await;
    assert_eq!(k1.len(), 1);
    assert_eq!(k1[0].1, format!("sandbox:{sid}"));
    // Même preset, autre contexte : la sandbox redémarre au tour suivant.
    let p = e.get("/api/presets").await.body[0].clone();
    let mut settings = p["settings"].clone();
    settings["ctx"] = json!(settings["ctx"].as_u64().unwrap() / 2);
    let r = e
        .send(
            "PUT",
            &format!("/api/presets/{pid}"),
            json!({"name": p["name"], "settings": settings}),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text);
    e.until("/api/engine", |v| v["state"]["state"] == "ready").await;
    turn(&e, &sid, "Deuxième").await;
    ev.until("sandbox", |v| v["state"] == "restarting").await;
    let t = ev.until("turn_stored", |_| true).await;
    assert_eq!(t["turn"]["status"], "completed", "{t}");
    let k2 = internal_keys(&e).await;
    assert_eq!(k2.len(), 1, "ancienne clé non révoquée : {k2:?}");
    assert_ne!(k1[0].0, k2[0].0);
    assert_eq!(std::fs::read_to_string(&fake.state).unwrap().trim(), "2");
    assert!(common::may_ask(&e, &fake, &sid));
    // Le config.toml suit le nouveau contexte.
    let toml = std::fs::read_to_string(e.dir.path().join(format!("data/sessions/{sid}/codex/config.toml"))).unwrap();
    assert!(
        toml.contains(&format!("model_context_window = {}", settings["ctx"])),
        "{toml}"
    );
}

#[tokio::test]
async fn idle_sandbox_is_stopped() {
    let (e, _fake) = env_sessions_cfg(&text_script(), "", |c| {
        c.timings.sandbox.idle_override = Some(Duration::from_millis(500));
    })
    .await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    turn(&e, &sid, "x").await;
    ev.until("turn_stored", |_| true).await;
    let s = ev.until("sandbox", |v| v["state"] == "stopped").await;
    assert_eq!(s["detail"], "inactivité");
    assert!(internal_keys(&e).await.is_empty());
}

#[tokio::test]
async fn startup_cleanup_only_touches_this_instance() {
    let (e, _fake) = env_sessions(&text_script()).await;
    let instance: String = sqlx::query_scalar("SELECT value FROM settings WHERE key = 'instance.id'")
        .fetch_one(e.state.db())
        .await
        .unwrap();
    let dir = e.dir.path().join("data/sandboxes-local");
    std::fs::create_dir_all(&dir).unwrap();
    use std::os::unix::process::CommandExt;
    let mut ours = std::process::Command::new("sleep")
        .arg("60")
        .process_group(0)
        .spawn()
        .unwrap();
    let mut theirs = std::process::Command::new("sleep").arg("60").spawn().unwrap();
    std::fs::write(
        dir.join("ours.json"),
        json!({"pid": ours.id(), "owner": instance, "preset": "1:0"}).to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.join("theirs.json"),
        json!({"pid": theirs.id(), "owner": "autre-instance", "preset": "1:0"}).to_string(),
    )
    .unwrap();
    let sid = new_session(&e, "auto").await;
    sqlx::query("INSERT INTO api_keys (name, hash, created_at, internal) VALUES ('sandbox:x', x'00', 0, 1)")
        .execute(e.state.db())
        .await
        .unwrap();
    sqlx::query("INSERT INTO chat_turns (id, session_id, status, started_at) VALUES ('t1', ?, 'inProgress', 0)")
        .bind(&sid)
        .execute(e.state.db())
        .await
        .unwrap();
    enginex_server::sandboxes::boot(&e.state).await.unwrap();
    // Le signal est parti : on attend la fin du processus, sans pause fixe.
    let end = std::time::Instant::now() + Duration::from_secs(5);
    while ours.try_wait().unwrap().is_none() && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(ours.try_wait().unwrap().is_some(), "sandbox de l'instance gardée");
    assert!(
        theirs.try_wait().unwrap().is_none(),
        "sandbox d'une autre instance tuée"
    );
    let _ = theirs.kill();
    assert!(dir.join("theirs.json").exists());
    assert!(internal_keys(&e).await.is_empty());
    let turns = e.get(&format!("/api/sessions/{sid}")).await.body["turns"].clone();
    assert_eq!(turns[0]["status"], "interrupted");
}

#[tokio::test]
async fn replaced_secret_stays_masked_while_its_sandbox_lives() {
    let (e, _fake) = env_sessions(&text_script()).await;
    make_active_preset(&e).await;
    let old = "ancien-secret-42";
    let r = e
        .send(
            "PUT",
            "/api/vault",
            json!({"scope": "global", "name": "MY_TOKEN", "value": old}),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text);
    let sid = new_session(&e, "auto").await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    turn(&e, &sid, "x").await;
    ev.until("turn_stored", |_| true).await;
    e.send(
        "PUT",
        "/api/vault",
        json!({"scope": "global", "name": "MY_TOKEN", "value": "nouveau-secret-43"}),
    )
    .await;
    assert_eq!(e.state.masker().mask(&format!("a {old} b")), "a *** b");
    assert_eq!(e.state.masker().mask("a nouveau-secret-43 b"), "a *** b");
    e.send("PATCH", &format!("/api/sessions/{sid}"), json!({"archived": true}))
        .await;
    ev.until("sandbox", |v| v["state"] == "stopped").await;
    assert_eq!(e.state.masker().mask(&format!("a {old} b")), format!("a {old} b"));
}

#[tokio::test]
async fn secrets_are_masked_in_the_stream_and_in_storage() {
    // Secret coupé sur trois deltas : « Bonj|our,| je |suis… ».
    let secret = "jour, je s";
    let (e, _fake) = env_sessions(&text_script()).await;
    make_active_preset(&e).await;
    let r = e
        .send(
            "PUT",
            "/api/vault",
            json!({"scope": "global", "name": "SPLIT", "value": secret}),
        )
        .await;
    assert_eq!(r.status, 200);
    let sid = new_session(&e, "auto").await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    turn(&e, &sid, &format!("voici {secret}")).await;
    ev.until("turn_stored", |_| true).await;
    let streamed: String = ev
        .seen
        .iter()
        .filter(|(n, v)| n == "codex" && v["method"] == "item/agentMessage/delta")
        .map(|(_, v)| v["params"]["delta"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(streamed, "Bon***uis prêt.");
    for (_, v) in &ev.seen {
        assert!(!v.to_string().contains(secret), "{v}");
    }
    let stored = e.get(&format!("/api/sessions/{sid}")).await.text;
    assert!(!stored.contains(secret), "{stored}");
    assert!(stored.contains("Bon***uis prêt."));
    assert!(stored.contains("voici ***"));
}

#[tokio::test]
async fn delete_removes_sandbox_key_rows_and_files_but_not_the_topic() {
    let (e, _fake) = env_sessions(&text_script()).await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    turn(&e, &sid, "x").await;
    ev.until("turn_stored", |_| true).await;
    let topic = e.dir.path().join("data/workspace/projects/general/topics/inbox");
    std::fs::write(topic.join("code.rs"), "fn main() {}").unwrap();
    let sdir = e.dir.path().join(format!("data/sessions/{sid}"));
    assert!(sdir.exists());
    assert_eq!(internal_keys(&e).await.len(), 1);
    let r = e.send("DELETE", &format!("/api/sessions/{sid}"), json!({})).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert!(!sdir.exists());
    assert!(internal_keys(&e).await.is_empty());
    assert!(topic.join("code.rs").exists());
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_items WHERE session_id = ?")
        .bind(&sid)
        .fetch_one(e.state.db())
        .await
        .unwrap();
    assert_eq!(n, 0);
    assert_eq!(
        e.get(&format!("/api/sessions/{sid}")).await.status,
        StatusCode::NOT_FOUND
    );
    assert!(
        std::fs::read_dir(e.dir.path().join("data/sandboxes-local"))
            .unwrap()
            .all(|f| { !f.unwrap().file_name().to_string_lossy().ends_with(".json") })
    );
}

#[tokio::test]
async fn a_session_works_in_its_own_folder_removed_with_it() {
    let (e, _fake) = env_sessions(&text_script()).await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    let name = session_body(&e, &sid).await["session"]["work_dir"]
        .as_str()
        .expect("dossier propre")
        .to_string();
    let own = topic_dir(&e).join("sessions").join(&name);
    assert!(own.is_dir(), "{}", own.display());
    let other = new_session(&e, "auto").await;
    assert_ne!(
        session_body(&e, &other).await["session"]["work_dir"].as_str(),
        Some(name.as_str())
    );
    // La page Fichiers ne supprime pas ces dossiers (ils suivent la session).
    let rel = format!("projects/general/topics/inbox/sessions/{name}");
    assert!(enginex_server::wsfiles::managed(&rel));
    std::fs::write(own.join("app.py"), "print(1)").unwrap();
    let r = e.send("DELETE", &format!("/api/sessions/{sid}"), json!({})).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert!(!own.exists());
    assert!(topic_dir(&e).join("sessions").is_dir());
}

#[tokio::test]
async fn files_panel_deletes_files_and_folders_of_the_session_only() {
    let (e, _fake) = env_sessions(&text_script()).await;
    let sid = new_session(&e, "auto").await;
    let w = work_dir(&e, &sid).await;
    std::fs::create_dir_all(w.join("src/deep")).unwrap();
    std::fs::write(w.join("src/deep/a.rs"), "x").unwrap();
    std::fs::write(w.join("gros.py"), "x").unwrap();
    std::fs::write(w.join("garde.txt"), "x").unwrap();
    std::fs::write(e.dir.path().join("dehors.txt"), "x").unwrap();
    let url = format!("/api/sessions/{sid}/files/delete");
    let r = e
        .send("POST", &url, json!({"paths": ["src", "gros.py", "absent.txt"]}))
        .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["deleted"], 2);
    assert!(!w.join("src").exists() && !w.join("gros.py").exists());
    assert!(w.join("garde.txt").exists());
    for bad in [
        json!({"paths": []}),
        json!({"paths": [".git"]}),
        json!({"paths": ["../../../../../dehors.txt"]}),
    ] {
        let r = e.send("POST", &url, bad.clone()).await;
        assert!(r.status.is_client_error(), "{bad} : {}", r.status);
    }
    assert!(e.dir.path().join("dehors.txt").exists());
}

#[tokio::test]
async fn files_panel_zips_a_folder_or_the_whole_session_folder() {
    let (e, _fake) = env_sessions(&text_script()).await;
    let sid = new_session(&e, "auto").await;
    let w = work_dir(&e, &sid).await;
    std::fs::create_dir_all(w.join("app/src")).unwrap();
    std::fs::create_dir_all(w.join(".git")).unwrap();
    std::fs::write(w.join("app/src/main.py"), "print(1)").unwrap();
    std::fs::write(w.join("notes.md"), "x").unwrap();
    std::fs::write(w.join(".git/config"), "x").unwrap();
    let url = format!("/api/sessions/{sid}/files/zip");
    let z = e.get(&format!("{url}?paths=app")).await;
    assert_eq!(z.status, StatusCode::OK);
    assert_eq!(&z.text.as_bytes()[..2], b"PK");
    assert!(z.text.contains("app/src/main.py"));
    assert!(!z.text.contains("notes.md"));
    let cd = z.headers["content-disposition"].to_str().unwrap();
    assert!(cd.contains("app.zip"), "{cd}");
    let z = e.get(&url).await;
    assert_eq!(z.status, StatusCode::OK);
    assert!(z.text.contains("app/src/main.py") && z.text.contains("notes.md"));
    assert!(!z.text.contains(".git/config"));
    for bad in [".git", "../../../../etc"] {
        let r = e.get(&format!("{url}?paths={bad}")).await;
        assert!(r.status.is_client_error(), "{bad} : {}", r.status);
    }
}

#[tokio::test]
async fn file_route_refuses_escapes_symlinks_and_svg() {
    let (e, _fake) = env_sessions(&text_script()).await;
    let sid = new_session(&e, "auto").await;
    let topic = work_dir(&e, &sid).await;
    std::fs::write(topic.join("ok.png"), png(4, 4)).unwrap();
    std::fs::write(topic.join("x.svg"), "<svg onload=alert(1)/>").unwrap();
    std::fs::write(e.dir.path().join("outside.png"), png(4, 4)).unwrap();
    std::os::unix::fs::symlink(e.dir.path().join("outside.png"), topic.join("link.png")).unwrap();
    for (p, want) in [
        ("ok.png", StatusCode::OK),
        ("/workspace/ok.png", StatusCode::OK),
        ("../../../../outside.png", StatusCode::NOT_FOUND),
        ("link.png", StatusCode::NOT_FOUND),
        ("x.svg", StatusCode::OK),
        ("/etc/passwd", StatusCode::NOT_FOUND),
    ] {
        let r = e.get(&format!("/api/sessions/{sid}/file?path={p}")).await;
        assert_eq!(r.status, want, "{p}");
    }
    // Le svg est servi isolé : CSP `sandbox`, aucun script.
    let r = e.get(&format!("/api/sessions/{sid}/file?path=x.svg")).await;
    let csp = r.headers["content-security-policy"].to_str().unwrap();
    assert!(csp.contains("sandbox"), "{csp}");
    assert_eq!(r.headers["x-content-type-options"], "nosniff");
}

#[tokio::test]
async fn attachment_limits() {
    let (e, _fake) = env_sessions(&text_script()).await;
    let sid = new_session(&e, "auto").await;
    let path = format!("/api/sessions/{sid}/attachments");
    let big = vec![0u8; 20 * 1024 * 1024 + 512 * 1024];
    let r = upload(&e, &path, "image/png", big).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(r.body["error"], "attachment_invalid");
    let r = upload(&e, &path, "text/plain", b"hello".to_vec()).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.body["error"], "attachment_invalid");
    // Grande image réduite à 1568 px, JPEG sans transparence.
    let r = upload(&e, &path, "image/png", png(3000, 1000)).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["width"], 1568);
    assert!(r.body["id"].as_str().unwrap().ends_with(".jpg"));
    let got = e.get(r.body["url"].as_str().unwrap()).await;
    assert_eq!(got.status, 200);
}

// ---- Étape 4b : instantanés, retours arrière, vérification ----

fn topic_dir(e: &Env) -> std::path::PathBuf {
    e.dir.path().join("data/workspace/projects/general/topics/inbox")
}

/// Le script `name` avec une pause avant `turn/completed` (le test écrit des
/// fichiers pendant le tour).
fn slow(steps: Vec<Value>) -> Vec<Value> {
    let mut steps = steps;
    let i = step_pos(&steps, 0, is_send("turn/completed"));
    steps.insert(i, json!({"sleep_ms": 700}));
    steps
}

async fn session_body(e: &Env, sid: &str) -> Value {
    e.get(&format!("/api/sessions/{sid}")).await.body
}

/// Lance un tour et écrit `files` pendant qu'il tourne ; rend l'id du tour
/// une fois ses modifications stockées.
async fn turn_writing(e: &Env, ev: &mut Sse, sid: &str, text: &str, files: &[(&str, &str)]) -> String {
    let r = turn(e, sid, text).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    ev.until("codex", |v| v["method"] == "turn/started").await;
    for (p, c) in files {
        std::fs::write(work_dir(e, sid).await.join(p), c).unwrap();
    }
    let ch = ev.until("changes", |_| true).await;
    ch["turn_id"].as_str().unwrap().to_string()
}

async fn wait_for(f: impl Fn() -> bool) {
    for _ in 0..100 {
        if f() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("condition jamais vraie");
}

#[tokio::test]
async fn files_only_revert_adds_a_note_and_redo_works() {
    let mut script = slow(text_script());
    script.extend(slow(second_turn("text")));
    let (e, fake) = env_sessions(&script).await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    let tid = turn_writing(&e, &mut ev, &sid, "Écris a.txt", &[("a.txt", "v1")]).await;
    let s = session_body(&e, &sid).await;
    let n_items = s["items"].as_array().unwrap().len();
    let t = &s["turns"][0];
    assert_eq!(t["has_snapshot"], true);
    assert_eq!(t["changes"]["files"][0]["path"], "a.txt");
    assert_eq!(t["changes"]["files"][0]["status"], "A");
    let d = e.get(&format!("/api/sessions/{sid}/turns/{tid}/diff?path=a.txt")).await;
    assert_eq!(d.status, 200, "{}", d.text);
    assert!(d.body["diff"].as_str().unwrap().contains("+v1"), "{}", d.text);
    let r = e
        .send(
            "POST",
            &format!("/api/sessions/{sid}/turns/{tid}/revert"),
            json!({"conversation": false}),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert!(!work_dir(&e, &sid).await.join("a.txt").exists());
    let s = session_body(&e, &sid).await;
    assert_eq!(s["session"]["undo"], true);
    assert!(s["session"]["pending_note"].as_str().unwrap().contains("Écris a.txt"));
    assert_eq!(s["items"].as_array().unwrap().len(), n_items, "la conversation reste");
    // « Rétablir ».
    let r = e
        .send("POST", &format!("/api/sessions/{sid}/restore-undo"), json!({}))
        .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(
        std::fs::read_to_string(work_dir(&e, &sid).await.join("a.txt")).unwrap(),
        "v1"
    );
    // La note part en tête du tour suivant, puis est vidée ; le bandeau aussi.
    turn(&e, &sid, "Suite").await;
    ev.until("turn_stored", |_| true).await;
    let starts = fake.received("turn/start");
    let first = starts[1]["params"]["input"][0]["text"].as_str().unwrap();
    assert!(first.starts_with("Note d'EngineX"), "{first}");
    let s = session_body(&e, &sid).await;
    assert!(s["session"]["pending_note"].is_null());
    assert_eq!(s["session"]["undo"], false);
    assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
}

#[tokio::test]
async fn conversation_revert_with_a_live_sandbox() {
    let mut script = slow(text_script());
    script.push(json!({"expect": "thread/revert", "result": {}}));
    // Conversation vidée : le message suivant redonne son titre à la session.
    let mut next = second_turn("text");
    let i = step_pos(&next, 0, is_expect("turn/start"));
    next.insert(i, json!({"expect": "thread/name/set", "result": {}}));
    script.extend(next);
    let (e, fake) = env_sessions(&script).await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    let tid = turn_writing(&e, &mut ev, &sid, "Premier", &[("b.txt", "x")]).await;
    let r = e
        .send(
            "POST",
            &format!("/api/sessions/{sid}/turns/{tid}/revert"),
            json!({"conversation": true}),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["user"]["text"], "Premier");
    assert!(!work_dir(&e, &sid).await.join("b.txt").exists());
    let s = session_body(&e, &sid).await;
    assert!(s["items"].as_array().unwrap().is_empty(), "{}", s["items"]);
    assert!(s["turns"].as_array().unwrap().is_empty());
    wait_for(|| fake.received("thread/revert").len() == 1).await;
    assert_eq!(
        fake.received("thread/revert")[0]["params"]["beforeTurnId"],
        tid.as_str()
    );
    e.until(&format!("/api/sessions/{sid}"), |v| {
        v["session"]["pending_revert"] == false
    })
    .await;
    // L'UI l'apprend aussi : le bandeau « en attente » disparaît.
    let mut applied = false;
    for _ in 0..50 {
        if ev.last("session").is_some_and(|s| s["pending_revert"] == false) {
            applied = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(applied, "{:?}", ev.last("session"));
    turn(&e, &sid, "Deuxième").await;
    let t = ev.until("turn_stored", |_| true).await;
    assert_eq!(t["turn"]["status"], "completed", "{t}");
    assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
}

#[tokio::test]
async fn refused_revert_is_shown_and_the_turn_goes_on() {
    let mut script = slow(text_script());
    script.push(json!({"expect": "thread/revert", "error": {"code": -32602, "message": "tour inconnu"}}));
    script.extend(second_turn("text"));
    let (e, fake) = env_sessions(&script).await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    let tid = turn_writing(&e, &mut ev, &sid, "Premier", &[("c.txt", "x")]).await;
    e.send(
        "POST",
        &format!("/api/sessions/{sid}/turns/{tid}/revert"),
        json!({"conversation": true}),
    )
    .await;
    let n = ev.until("notice", |_| true).await;
    assert!(n["item"]["text"].as_str().unwrap().contains("tour inconnu"), "{n}");
    let s = session_body(&e, &sid).await;
    assert_eq!(s["session"]["pending_revert"], false);
    assert_eq!(s["items"][0]["kind"], "notice");
    turn(&e, &sid, "Deuxième").await;
    let t = ev.until("turn_stored", |_| true).await;
    assert_eq!(t["turn"]["status"], "completed", "{t}");
    assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
}

/// Script `resume` : segment 1 (premier lancement), segment 2 (relance).
fn resume_segments() -> (Vec<Value>, Vec<Value>) {
    let steps = script_with("resume", |_| {});
    let i = steps.iter().position(|s| s.get("launch").is_some()).unwrap();
    (steps[..i].to_vec(), steps[i + 1..].to_vec())
}

fn with_revert_after_resume(mut seg: Vec<Value>) -> Vec<Value> {
    let i = step_pos(&seg, 0, is_expect("thread/resume"));
    seg.insert(i + 1, json!({"expect": "thread/revert", "result": {}}));
    seg
}

#[tokio::test]
async fn conversation_revert_while_stopped_is_sent_before_catch_up() {
    let (seg1, seg2) = resume_segments();
    let mut script = slow(seg1);
    script.push(json!({"launch": true}));
    script.extend(with_revert_after_resume(seg2));
    let (e, fake) = env_sessions(&script).await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    let tid = turn_writing(&e, &mut ev, &sid, "Premier", &[("d.txt", "x")]).await;
    enginex_server::bridge::hub(&e.state, &sid)
        .stop_conn(&e.state, "test")
        .await;
    let r = e
        .send(
            "POST",
            &format!("/api/sessions/{sid}/turns/{tid}/revert"),
            json!({"conversation": true}),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        std::fs::read_to_string(&fake.state).unwrap().trim(),
        "1",
        "aucune sandbox démarrée"
    );
    assert_eq!(session_body(&e, &sid).await["session"]["pending_revert"], true);
    turn(&e, &sid, "Deuxième").await;
    let t = ev.until("turn_stored", |_| true).await;
    assert_eq!(t["turn"]["status"], "completed", "{t}");
    let methods: Vec<String> = fake
        .log()
        .iter()
        .filter_map(|l| l["received"]["method"].as_str().map(str::to_string))
        .collect();
    let rv = methods.iter().position(|m| m == "thread/revert").unwrap();
    let tl = methods.iter().position(|m| m == "thread/turns/list").unwrap();
    assert!(rv < tl, "{methods:?}");
    // `thread/turns/list` rend encore le tour retiré : il ne revient pas.
    let s = session_body(&e, &sid).await;
    assert!(
        s["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["turn_id"] != tid.as_str()),
        "{}",
        s["items"]
    );
    assert!(s["turns"].as_array().unwrap().iter().all(|t| t["id"] != tid.as_str()));
    assert_eq!(s["session"]["pending_revert"], false);
}

#[tokio::test]
async fn revert_lost_with_the_connection_is_kept_and_retried() {
    let (seg1, seg2) = resume_segments();
    let mut script = slow(seg1);
    script.push(json!({"launch": true}));
    script.extend(seg2[..=step_pos(&seg2, 0, is_expect("thread/resume"))].to_vec());
    script.push(json!({"close": true}));
    script.push(json!({"launch": true}));
    script.extend(with_revert_after_resume(seg2));
    let (e, fake) = env_sessions(&script).await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    let tid = turn_writing(&e, &mut ev, &sid, "Premier", &[("e.txt", "x")]).await;
    enginex_server::bridge::hub(&e.state, &sid)
        .stop_conn(&e.state, "test")
        .await;
    e.send(
        "POST",
        &format!("/api/sessions/{sid}/turns/{tid}/revert"),
        json!({"conversation": true}),
    )
    .await;
    turn(&e, &sid, "Deuxième").await;
    let t = ev.until("turn_stored", |_| true).await;
    assert_eq!(t["turn"]["status"], "failed");
    assert!(
        t["turn"]["error"]
            .as_str()
            .unwrap()
            .contains("retour de conversation non appliqué"),
        "{t}"
    );
    assert_eq!(session_body(&e, &sid).await["session"]["pending_revert"], true);
    turn(&e, &sid, "Troisième").await;
    let t = ev.until("turn_stored", |_| true).await;
    assert_eq!(t["turn"]["status"], "completed", "{t}");
    assert_eq!(session_body(&e, &sid).await["session"]["pending_revert"], false);
    // Le faux app-server peut avoir lu le premier envoi juste avant de couper.
    let n = fake.received("thread/revert").len();
    assert!((1..=2).contains(&n), "{n}");
}

#[tokio::test]
async fn revert_timed_out_while_connected_is_resent_before_the_next_turn() {
    let mut script = slow(text_script());
    script.push(json!({"expect": "thread/revert", "defer": true}));
    script.push(json!({"expect": "thread/revert", "result": {}}));
    script.extend(second_turn("text"));
    let (e, fake) = env_sessions(&script).await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    let tid = turn_writing(&e, &mut ev, &sid, "Premier", &[("f.txt", "x")]).await;
    e.send(
        "POST",
        &format!("/api/sessions/{sid}/turns/{tid}/revert"),
        json!({"conversation": true}),
    )
    .await;
    wait_for(|| fake.received("thread/revert").len() == 1).await;
    // Délai du client (5 s en test) : le retour reste en attente.
    tokio::time::sleep(std::time::Duration::from_millis(5500)).await;
    assert_eq!(session_body(&e, &sid).await["session"]["pending_revert"], true);
    turn(&e, &sid, "Deuxième").await;
    let t = ev.until("turn_stored", |_| true).await;
    assert_eq!(t["turn"]["status"], "completed", "{t}");
    assert_eq!(fake.received("thread/revert").len(), 2);
    assert_eq!(session_body(&e, &sid).await["session"]["pending_revert"], false);
}

#[tokio::test]
async fn folder_busy_and_no_snapshot() {
    let mut script = slow(text_script());
    script.push(json!({"launch": true}));
    script.extend(slow(text_script()));
    let (e, _fake) = env_sessions(&script).await;
    make_active_preset(&e).await;
    let a = new_session(&e, "auto").await;
    let b = new_session(&e, "auto").await;
    // Anciennes sessions (sans dossier propre) : elles partagent le topic.
    sqlx::query("UPDATE chat_sessions SET work_dir = NULL")
        .execute(e.state.db())
        .await
        .unwrap();
    let mut ev_a = sse(&e, &format!("/api/sessions/{a}/events")).await;
    let mut ev_b = sse(&e, &format!("/api/sessions/{b}/events")).await;
    let tid = turn_writing(&e, &mut ev_a, &a, "Premier", &[("g.txt", "x")]).await;
    // Un tour d'une autre session du même dossier : refus.
    turn(&e, &b, "Autre").await;
    ev_b.until("codex", |v| v["method"] == "turn/started").await;
    let r = e
        .send(
            "POST",
            &format!("/api/sessions/{a}/turns/{tid}/revert"),
            json!({"conversation": false}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(r.body["error"], "folder_busy");
    let r = e
        .send(
            "POST",
            &format!("/api/sessions/{a}/turns/{tid}/undo-file"),
            json!({"path": "g.txt"}),
        )
        .await;
    assert_eq!(r.body["error"], "folder_busy");
    ev_b.until("turn_stored", |_| true).await;
    ev_b.until("changes", |_| true).await;
    // Plus d'état vert, plus d'instantané.
    let r = e
        .send("POST", &format!("/api/sessions/{a}/restore-green"), json!({}))
        .await;
    assert_eq!(r.body["error"], "no_snapshot");
    let r = e
        .send("POST", &format!("/api/sessions/{a}/restore-undo"), json!({}))
        .await;
    assert_eq!(r.body["error"], "no_snapshot");
    sqlx::query("UPDATE chat_turns SET snap_pre = NULL WHERE id = ?")
        .bind(&tid)
        .execute(e.state.db())
        .await
        .unwrap();
    let r = e
        .send(
            "POST",
            &format!("/api/sessions/{a}/turns/{tid}/revert"),
            json!({"conversation": false}),
        )
        .await;
    assert_eq!(r.body["error"], "no_snapshot");
    let r = e
        .send("POST", &format!("/api/sessions/{a}/verify/run"), json!({}))
        .await;
    assert_eq!(r.body["error"], "no_recipe");
}

#[tokio::test]
async fn a_turn_waits_for_a_restore_on_the_same_folder() {
    let (e, fake) = env_sessions(&text_script()).await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    let row = enginex_server::sessions::row(&e.state, &sid).await.unwrap();
    let f = enginex_server::snapshots::folder(&e.state, &row).await.unwrap();
    let guard = enginex_server::snapshots::lock(&e.state, &f).await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    turn(&e, &sid, "Premier").await;
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    assert!(
        fake.received("turn/start").is_empty(),
        "le tour est parti pendant le retour arrière"
    );
    drop(guard);
    let t = ev.until("turn_stored", |_| true).await;
    assert_eq!(t["turn"]["status"], "completed", "{t}");
}

fn exec_result(code: i64, out: &str) -> Value {
    json!({"exitCode": code, "stdout": out, "stderr": ""})
}

#[tokio::test]
async fn failed_verification_starts_a_fix_turn_then_goes_green() {
    let mut script = slow(text_script());
    script.push(json!({"expect": "command/exec", "result": exec_result(1, "ok.txt absent")}));
    script.extend(second_turn("text"));
    script.push(json!({"expect": "command/exec", "result": exec_result(0, "")}));
    let (e, fake) = env_sessions(&script).await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    std::fs::create_dir_all(work_dir(&e, &sid).await.join(".enginex")).unwrap();
    std::fs::write(
        work_dir(&e, &sid).await.join(".enginex/verify.toml"),
        "[[step]]\nname = \"fichier\"\nrun = \"test -f ok.txt\"\n",
    )
    .unwrap();
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    let t1 = turn_writing(&e, &mut ev, &sid, "Fais-le", &[("h.txt", "x")]).await;
    let v = ev.until("verify", |v| v["status"] == "failed").await;
    assert_eq!(v["attempt"], 1);
    assert_eq!(v["steps"][0]["exit_code"], 1);
    let v = ev.until("verify", |v| v["status"] == "passed").await;
    assert_eq!(v["attempt"], 2);
    let exec = &fake.received("command/exec")[0]["params"];
    assert_eq!(exec["command"], json!(["bash", "-lc", "test -f ok.txt"]));
    assert_eq!(exec["timeoutMs"], 600_000);
    let starts = fake.received("turn/start");
    let fix = starts[1]["params"]["input"][0]["text"].as_str().unwrap();
    assert!(
        fix.starts_with("La vérification automatique d'EngineX a échoué (essai 1, correction 1/3)"),
        "{fix}"
    );
    assert!(fix.contains("ok.txt absent"));
    let s = session_body(&e, &sid).await;
    let turns = s["turns"].as_array().unwrap();
    assert_eq!(turns[0]["id"], t1.as_str());
    assert_eq!(turns[0]["verifications"][0]["status"], "failed");
    assert_eq!(turns[1]["origin"], "verify");
    assert_eq!(turns[1]["verifications"][0]["status"], "passed");
    assert_eq!(s["green_turn"], turns[1]["id"]);
    assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
}

#[tokio::test]
async fn a_message_cancels_a_running_verification() {
    let mut script = slow(text_script());
    script.push(json!({"expect": "command/exec", "defer": true}));
    script.push(json!({"expect": "command/exec/terminate"}));
    script.push(json!({"answer": "command/exec", "result": exec_result(-1, "")}));
    script.extend(second_turn("text"));
    let (e, fake) = env_sessions(&script).await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    std::fs::create_dir_all(work_dir(&e, &sid).await.join(".enginex")).unwrap();
    std::fs::write(
        work_dir(&e, &sid).await.join(".enginex/verify.toml"),
        "[[step]]\nname = \"long\"\nrun = \"sleep 100\"\n",
    )
    .unwrap();
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    turn_writing(&e, &mut ev, &sid, "Premier", &[("i.txt", "x")]).await;
    ev.until("verify", |v| v["status"] == "running").await;
    wait_for(|| fake.received("command/exec").len() == 1).await;
    let r = turn(&e, &sid, "Deuxième").await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let v = ev.until("verify", |v| v["status"] == "cancelled").await;
    assert_eq!(v["attempt"], 1);
    let t = ev.until("turn_stored", |_| true).await;
    assert_eq!(t["turn"]["status"], "completed", "{t}");
    assert_eq!(t["turn"]["origin"], "user");
    assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
}

#[tokio::test]
async fn interrupt_cancels_a_verification_and_boot_marks_running_ones_as_errors() {
    let mut script = slow(text_script());
    script.push(json!({"expect": "command/exec", "defer": true}));
    script.push(json!({"expect": "command/exec/terminate"}));
    script.push(json!({"answer": "command/exec", "result": exec_result(-1, "")}));
    let (e, fake) = env_sessions(&script).await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    std::fs::create_dir_all(work_dir(&e, &sid).await.join(".enginex")).unwrap();
    std::fs::write(
        work_dir(&e, &sid).await.join(".enginex/verify.toml"),
        "[[step]]\nname = \"long\"\nrun = \"sleep 100\"\n",
    )
    .unwrap();
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    turn_writing(&e, &mut ev, &sid, "Premier", &[("j.txt", "x")]).await;
    wait_for(|| fake.received("command/exec").len() == 1).await;
    let r = e
        .send("POST", &format!("/api/sessions/{sid}/interrupt"), json!({}))
        .await;
    assert_eq!(r.status, 200, "{}", r.text);
    ev.until("verify", |v| v["status"] == "cancelled").await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(fake.received("turn/start").len(), 1, "aucun tour de correction");
    // Une vérification restée `running` passe en `error` au démarrage.
    sqlx::query(
        "INSERT INTO verifications (session_id, turn_id, attempt, status, steps, started_at) \
         VALUES (?, 'x', 1, 'running', '[]', 0)",
    )
    .bind(&sid)
    .execute(e.state.db())
    .await
    .unwrap();
    enginex_server::sandboxes::boot(&e.state).await.unwrap();
    let st: String = sqlx::query_scalar("SELECT status FROM verifications WHERE turn_id = 'x'")
        .fetch_one(e.state.db())
        .await
        .unwrap();
    assert_eq!(st, "error");
}

#[tokio::test]
async fn terminal_requires_the_same_origin() {
    let (e, _fake) = env_sessions(&text_script()).await;
    let sid = new_session(&e, "auto").await;
    let base = serve_tcp(e.router.clone()).await;
    let path = format!("/api/sessions/{sid}/terminal");
    assert_eq!(ws_connect(&base, &e.cookie, &path, None).await.err(), Some(403));
    assert_eq!(
        ws_connect(&base, &e.cookie, &path, Some("http://evil.example"))
            .await
            .err(),
        Some(403)
    );
    assert_eq!(
        ws_connect(&base, "enginex_session=x", &path, Some(&base)).await.err(),
        Some(401)
    );
}

/// Tours `turn/start` reçus par le faux app-server.
fn starts(fake: &FakeAs) -> Vec<String> {
    fake.received("turn/start")
        .iter()
        .map(|s| s["params"]["input"][0]["text"].as_str().unwrap_or("").to_string())
        .collect()
}

#[tokio::test]
async fn ui_change_without_opening_the_app_starts_one_app_check_turn() {
    let mut script = slow(text_script());
    script.extend(second_turn("text"));
    let (e, fake) = env_sessions_cfg(&script, "", |c| {
        c.web.browser_url = Some("http://127.0.0.1:9".into());
    })
    .await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    turn_writing(&e, &mut ev, &sid, "Fais la page", &[("index.html", "<h1>Bonjour</h1>")]).await;
    e.until(&format!("/api/sessions/{sid}"), |v| {
        v["turns"].as_array().is_some_and(|t| t.len() == 2) && v["busy"] != true
    })
    .await;
    let st = starts(&fake);
    assert_eq!(st.len(), 2, "{st:?}");
    assert!(st[1].starts_with("Essai de l'app (demandé par EngineX)"), "{}", st[1]);
    assert!(st[1].contains("http://localhost:<port>"), "{}", st[1]);
    let s = session_body(&e, &sid).await;
    assert_eq!(s["turns"][1]["origin"], "verify");
    // Le tour d'essai n'a rien modifié : ni vérification ni autre tour.
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    assert_eq!(starts(&fake).len(), 2);
    assert!(fake.received("command/exec").is_empty());
    assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
}

#[tokio::test]
async fn no_app_check_without_browser_or_when_switched_off() {
    for browser in [false, true] {
        let (e, fake) = env_sessions_cfg(&slow(text_script()), "", |c| {
            if browser {
                c.web.browser_url = Some("http://127.0.0.1:9".into());
            }
        })
        .await;
        make_active_preset(&e).await;
        let st = e.get("/api/settings/sessions").await.body;
        assert_eq!(st["verify_app_check"], true, "{st}");
        if browser {
            let r = e
                .send("PUT", "/api/settings/sessions", json!({"verify_app_check": false}))
                .await;
            assert_eq!(r.status, StatusCode::OK, "{}", r.text);
            assert_eq!(e.get("/api/settings/sessions").await.body["verify_app_check"], false);
        }
        let sid = new_session(&e, "auto").await;
        let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
        turn_writing(&e, &mut ev, &sid, "Fais la page", &[("index.html", "<h1>Bonjour</h1>")]).await;
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        assert_eq!(starts(&fake).len(), 1, "navigateur : {browser}");
        assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
    }
}

#[tokio::test]
async fn devbox_update_without_docker_is_refused_with_a_reason() {
    let (e, _as) = env_sessions(&[]).await;
    let r = e.send("POST", "/api/sandbox/pull", json!({})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    assert!(r.text.contains("Docker"), "{}", r.text);
    assert!(e.get("/api/sandbox/status").await.body["image"]["codex"].is_null());
}

#[tokio::test]
async fn retry_after_lost_ack_starts_one_turn() {
    let (e, fake) = env_sessions(&text_script()).await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    let path = format!("/api/sessions/{sid}/turns");
    let body = json!({"text":"Dis bonjour","client_id":"request-1"});
    let first = e.send("POST", &path, body.clone()).await;
    assert_eq!(first.status, 202, "{}", first.text);
    assert_eq!(items(&e, &sid).await[0]["item_id"], first.body["item_id"]);
    assert_eq!(e.send("POST", &path, body).await.body, first.body);
    assert_eq!(
        e.send("POST", &path, json!({"text":"Autre","client_id":"request-1"}))
            .await
            .status,
        409
    );
    e.until(&format!("/api/sessions/{sid}"), |v| {
        v["turns"][0]["status"] == "completed"
    })
    .await;
    assert_eq!(fake.received("turn/start").len(), 1);
}

#[tokio::test]
async fn delete_refuses_replaced_parent_and_can_be_retried() {
    let (e, _fake) = env_sessions(&text_script()).await;
    let sid = new_session(&e, "auto").await;
    let url = format!("/api/sessions/{sid}");
    let name = session_body(&e, &sid).await["session"]["work_dir"]
        .as_str()
        .unwrap()
        .to_owned();
    let parent = topic_dir(&e).join("sessions");
    let moved = e.dir.path().join("moved");
    std::fs::rename(&parent, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &parent).unwrap();
    let file = moved.join(name).join("essai.txt");
    std::fs::write(&file, "conserver").unwrap();
    assert!(e.send("DELETE", &url, json!({})).await.status.is_client_error());
    assert_eq!(e.get(&url).await.status, 200);
    assert_eq!(std::fs::read_to_string(file).unwrap(), "conserver");
    std::fs::remove_file(&parent).unwrap();
    std::fs::rename(&moved, &parent).unwrap();
    assert_eq!(e.send("DELETE", &url, json!({})).await.status, 200);
    assert_eq!(e.get(&url).await.status, 404);
}

#[tokio::test]
async fn simultaneous_deletes_have_only_one_winner() {
    let (e, _fake) = env_sessions(&text_script()).await;
    let sid = new_session(&e, "auto").await;
    let url = format!("/api/sessions/{sid}");
    let (a, b) = tokio::join!(e.send("DELETE", &url, json!({})), e.send("DELETE", &url, json!({})));
    let mut statuses = [a.status.as_u16(), b.status.as_u16()];
    statuses.sort();
    assert_eq!(statuses, [200, 404]);
    assert_eq!(e.get(&url).await.status, 404);
}

#[tokio::test]
async fn delete_survives_disconnect_while_waiting_for_folder() {
    let (e, _fake) = env_sessions(&text_script()).await;
    let sid = new_session(&e, "auto").await;
    let url = format!("/api/sessions/{sid}");
    let row = enginex_server::sessions::row(&e.state, &sid).await.unwrap();
    let f = enginex_server::snapshots::folder(&e.state, &row).await.unwrap();
    let guard = enginex_server::snapshots::lock(&e.state, &f).await;
    {
        let request = e.send("DELETE", &url, json!({}));
        assert!(tokio::time::timeout(Duration::from_millis(150), request).await.is_err());
    }
    drop(guard);
    e.until(&url, |r| r["error"] == "not_found").await;
    assert!(!f.work.exists());
}
