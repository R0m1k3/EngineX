//! Serveur MCP intégré : clés, protocole, outils mémoire et recall.

mod common;

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use common::{
    Env, env, env_sessions, is_send, make_active_preset, new_key, new_session, script_with, sse, step_pos, turn,
};
use enginex_server::state::now;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

/// Clé interne de la sandbox d'une session (comme `sandboxes::start`).
async fn sandbox_key(e: &Env, sid: &str) -> String {
    let key = format!("ex_test{}", uuid::Uuid::new_v4().simple());
    sqlx::query("INSERT INTO api_keys (name, hash, created_at, internal) VALUES (?, ?, ?, 1)")
        .bind(format!("sandbox:{sid}"))
        .bind(Sha256::digest(key.as_bytes()).to_vec())
        .bind(now())
        .execute(e.state.db())
        .await
        .unwrap();
    key
}

struct Out {
    status: StatusCode,
    body: Value,
    headers: axum::http::HeaderMap,
}

async fn raw(e: &Env, method: &str, key: Option<&str>, body: Option<Value>) -> Out {
    let mut b = Request::builder()
        .method(method)
        .uri("/mcp")
        .header(header::HOST, "enginex:8090")
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(k) = key {
        b = b.header(header::AUTHORIZATION, format!("Bearer {k}"));
    }
    let req = b
        .body(body.map_or_else(Body::empty, |v| Body::from(v.to_string())))
        .unwrap();
    let res = e.router.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    Out {
        status,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        headers,
    }
}

async fn rpc(e: &Env, key: &str, method: &str, params: Value) -> Value {
    let o = raw(
        e,
        "POST",
        Some(key),
        Some(json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params})),
    )
    .await;
    assert_eq!(o.status, StatusCode::OK, "{}", o.body);
    assert_eq!(o.body["id"], 7);
    o.body
}

/// Appel d'outil : `(texte, isError)`.
async fn tool(e: &Env, key: &str, name: &str, args: Value) -> (String, bool) {
    let v = rpc(e, key, "tools/call", json!({"name": name, "arguments": args})).await;
    assert!(v.get("error").is_none(), "{v}");
    (
        v["result"]["content"][0]["text"].as_str().unwrap().to_string(),
        v["result"]["isError"].as_bool().unwrap(),
    )
}

fn topic_memory(e: &Env) -> String {
    std::fs::read_to_string(e.dir.path().join("data/workspace/memory/general/inbox/memory.md")).unwrap_or_default()
}

async fn memory_seen(e: &Env, sid: &str) -> Option<String> {
    sqlx::query_scalar("SELECT memory_seen FROM chat_sessions WHERE id = ?")
        .bind(sid)
        .fetch_one(e.state.db())
        .await
        .unwrap()
}

#[tokio::test]
async fn keys_and_protocol() {
    let e = env().await;
    let sid = new_session(&e, "auto").await;
    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                      "params": {"protocolVersion": "2025-03-26", "capabilities": {}}});
    assert_eq!(
        raw(&e, "POST", None, Some(init.clone())).await.status,
        StatusCode::UNAUTHORIZED
    );
    let o = raw(&e, "POST", Some("ex_inconnue"), Some(init.clone())).await;
    assert_eq!(o.status, StatusCode::UNAUTHORIZED);
    assert_eq!(o.body["error"]["code"], "invalid_api_key");
    let user = new_key(&e, "portable").await;
    assert_eq!(
        raw(&e, "POST", Some(&user), Some(init.clone())).await.status,
        StatusCode::FORBIDDEN
    );

    let key = sandbox_key(&e, &sid).await;
    let o = raw(&e, "POST", Some(&key), Some(init)).await;
    assert_eq!(o.status, StatusCode::OK);
    assert_eq!(o.body["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(o.body["result"]["serverInfo"]["name"], "enginex");
    assert!(o.headers.contains_key("mcp-session-id"));
    let v = rpc(&e, &key, "initialize", json!({"protocolVersion": "2099-01-01"})).await;
    assert_eq!(v["result"]["protocolVersion"], "2025-06-18");

    let o = raw(
        &e,
        "POST",
        Some(&key),
        Some(json!({"jsonrpc": "2.0", "method": "notifications/initialized"})),
    )
    .await;
    assert_eq!(o.status, StatusCode::ACCEPTED);
    assert_eq!(
        raw(&e, "GET", Some(&key), None).await.status,
        StatusCode::METHOD_NOT_ALLOWED
    );
    assert_eq!(raw(&e, "DELETE", Some(&key), None).await.status, StatusCode::OK);

    let v = rpc(&e, &key, "tools/list", json!({})).await;
    let names: Vec<&str> = v["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "mem_read",
            "mem_add",
            "mem_replace",
            "mem_write",
            "recall",
            "session_read",
            "web_search",
            "web_read",
            "tasks_list",
            "tasks_add",
            "tasks_update",
            "agent_list",
            "agent_send",
            "tool_help",
            "skill_save"
        ]
    );
    assert_eq!(rpc(&e, &key, "ping", json!({})).await["result"], json!({}));
    assert_eq!(
        rpc(&e, &key, "resources/list", json!({})).await["error"]["code"],
        -32601
    );
    let v = rpc(&e, &key, "tools/call", json!({"name": "rm_rf", "arguments": {}})).await;
    assert_eq!(v["error"]["code"], -32602);
}

#[tokio::test]
async fn mem_add_replace_and_limits() {
    let e = env().await;
    let sid = new_session(&e, "auto").await;
    let key = sandbox_key(&e, &sid).await;

    let (t, err) = tool(
        &e,
        &key,
        "mem_add",
        json!({"level": "topic", "text": "port de prod 8095"}),
    )
    .await;
    assert!(!err, "{t}");
    let mem = topic_memory(&e);
    let line = mem.lines().next().unwrap().to_string();
    assert!(
        line.starts_with("- 20") && line.ends_with(" : port de prod 8095"),
        "{mem}"
    );
    let (author,): (String,) =
        sqlx::query_as("SELECT author FROM memory_revisions WHERE path = 'general/inbox/memory.md' ORDER BY id DESC")
            .fetch_one(e.state.db())
            .await
            .unwrap();
    assert_eq!(author, format!("session:{sid}"));
    let (t, err) = tool(
        &e,
        &key,
        "mem_add",
        json!({"level": "topic", "text": "port de prod 8095"}),
    )
    .await;
    assert_eq!((t.as_str(), err), ("déjà noté", false));
    let (t, err) = tool(&e, &key, "mem_add", json!({"level": "topic", "text": "a\nb"})).await;
    assert!(err && t.contains("une ligne"), "{t}");

    // mem_replace : unique, absent, en double.
    let (t, err) = tool(
        &e,
        &key,
        "mem_replace",
        json!({"level": "topic", "old": "8095", "new": "8096"}),
    )
    .await;
    assert!(!err, "{t}");
    assert!(topic_memory(&e).contains("port de prod 8096"));
    let (t, err) = tool(
        &e,
        &key,
        "mem_replace",
        json!({"level": "topic", "old": "licorne", "new": "x"}),
    )
    .await;
    assert!(err && t.contains("introuvable"), "{t}");
    tool(
        &e,
        &key,
        "mem_add",
        json!({"level": "topic", "text": "port de test 8096"}),
    )
    .await;
    let (t, err) = tool(
        &e,
        &key,
        "mem_replace",
        json!({"level": "topic", "old": "8096", "new": "x"}),
    )
    .await;
    assert!(err && t.starts_with("2 occurrences"), "{t}");
    let (_, err) = tool(
        &e,
        &key,
        "mem_replace",
        json!({"level": "topic", "old": "port de test 8096", "new": ""}),
    )
    .await;
    assert!(!err);
    assert_eq!(topic_memory(&e).lines().count(), 1);

    // Au-delà de 12 Kio : avertissement ; au-delà de 16 Kio : refus.
    let filler: String = (0..130)
        .map(|i| format!("- 2026-01-01 : remplissage {i} {}\n", "x".repeat(80)))
        .collect();
    std::fs::write(
        e.dir.path().join("data/workspace/memory/general/inbox/memory.md"),
        &filler,
    )
    .unwrap();
    let (t, err) = tool(&e, &key, "mem_add", json!({"level": "topic", "text": "encore un"})).await;
    assert!(!err && t.contains("Kio sur 16 ; compacte-le bientôt"), "{t}");
    let big: String = (0..60)
        .map(|i| format!("- 2026-01-01 : bourrage {i} {}\n", "y".repeat(80)))
        .collect();
    std::fs::write(
        e.dir.path().join("data/workspace/memory/general/inbox/memory.md"),
        format!("{filler}{big}"),
    )
    .unwrap();
    let (t, err) = tool(&e, &key, "mem_add", json!({"level": "topic", "text": "de trop"})).await;
    assert!(err && t.contains("dépasse 16 Kio"), "{t}");

    // Les instructions se lisent, aucun outil ne les écrit.
    std::fs::write(e.dir.path().join("data/workspace/memory/instructions.md"), "Sois bref.").unwrap();
    let (t, _) = tool(&e, &key, "mem_read", json!({"level": "global", "file": "instructions"})).await;
    assert_eq!(t, "Sois bref.");
    let (t, _) = tool(&e, &key, "mem_read", json!({"level": "project"})).await;
    assert_eq!(t, "(vide)");
    let v = rpc(
        &e,
        &key,
        "tools/call",
        json!({"name": "mem_write", "arguments": {"level": "global", "file": "instructions", "content": "x"}}),
    )
    .await;
    assert_eq!(v["error"]["code"], -32602);
}

#[tokio::test]
async fn mem_write_requires_a_fresh_read() {
    let e = env().await;
    let a = new_session(&e, "auto").await;
    let b = new_session(&e, "auto").await;
    let ka = sandbox_key(&e, &a).await;
    let kb = sandbox_key(&e, &b).await;
    let w = |c: &str| json!({"level": "topic", "content": c});

    let (t, err) = tool(&e, &ka, "mem_write", w("- tout\n")).await;
    assert!(err && t.contains("lis d'abord"), "{t}");
    tool(&e, &ka, "mem_read", json!({"level": "topic"})).await;
    let (t, err) = tool(&e, &ka, "mem_write", w("- un\n")).await;
    assert!(!err, "{t}");
    assert_eq!(topic_memory(&e), "- un\n");
    // Une autre session écrit : la lecture de A est périmée.
    tool(&e, &kb, "mem_add", json!({"level": "topic", "text": "fait de B"})).await;
    let (t, err) = tool(&e, &ka, "mem_write", w("- deux\n")).await;
    assert!(err && t.contains("a changé depuis ta lecture"), "{t}");
    assert!(topic_memory(&e).contains("fait de B"));
    // Relecture, puis ajout de A lui-même : l'écriture complète reste permise.
    tool(&e, &ka, "mem_read", json!({"level": "topic"})).await;
    tool(&e, &ka, "mem_add", json!({"level": "topic", "text": "fait de A"})).await;
    let (t, err) = tool(&e, &ka, "mem_write", w("- compacté\n")).await;
    assert!(!err, "{t}");
    assert_eq!(topic_memory(&e), "- compacté\n");
}

#[tokio::test]
async fn memory_seen_follows_own_writes() {
    let e = env().await;
    let a = new_session(&e, "auto").await;
    let b = new_session(&e, "auto").await;
    let ka = sandbox_key(&e, &a).await;
    let kb = sandbox_key(&e, &b).await;
    // A a reçu le bloc vide (thread/start).
    let (_, empty) = enginex_server::memory::block(&e.state, "general", "inbox");
    sqlx::query("UPDATE chat_sessions SET memory_seen = ? WHERE id = ?")
        .bind(&empty)
        .bind(&a)
        .execute(e.state.db())
        .await
        .unwrap();
    tool(&e, &ka, "mem_add", json!({"level": "topic", "text": "fait un"})).await;
    let (_, now_sha) = enginex_server::memory::block(&e.state, "general", "inbox");
    assert_eq!(memory_seen(&e, &a).await.as_deref(), Some(now_sha.as_str()));
    // Une autre session écrit : A n'est plus à jour, et ne le redevient pas
    // par sa propre écriture suivante.
    tool(&e, &kb, "mem_add", json!({"level": "project", "text": "fait de B"})).await;
    tool(&e, &ka, "mem_add", json!({"level": "topic", "text": "fait deux"})).await;
    assert_eq!(memory_seen(&e, &a).await.as_deref(), Some(now_sha.as_str()));
    let (_, latest) = enginex_server::memory::block(&e.state, "general", "inbox");
    assert_ne!(latest, now_sha);
}

#[tokio::test]
async fn recall_and_session_read() {
    let e = env().await;
    let a = new_session(&e, "auto").await;
    let ka = sandbox_key(&e, &a).await;
    sqlx::query(
        "INSERT INTO chat_turns (id, session_id, status, started_at, origin) VALUES ('t1', ?, 'completed', ?, 'user')",
    )
    .bind(&a)
    .bind(now())
    .execute(e.state.db())
    .await
    .unwrap();
    for (i, (kind, text)) in [
        ("userMessage", "Où tourne le proxy Caddy ?"),
        ("agentMessage", "Le proxy Caddy tourne sur l'Unraid."),
        ("userMessage", "Et le port ?"),
    ]
    .iter()
    .enumerate()
    {
        sqlx::query(
            "INSERT INTO chat_items (session_id, turn_id, item_id, seq, kind, data) VALUES (?, 't1', ?, ?, ?, ?)",
        )
        .bind(&a)
        .bind(format!("i{i}"))
        .bind(i as i64 + 1)
        .bind(kind)
        .bind(json!({"type": kind, "text": text}).to_string())
        .execute(e.state.db())
        .await
        .unwrap();
    }
    let (t, err) = tool(&e, &ka, "recall", json!({"query": "caddy", "scope": "topic"})).await;
    assert!(!err, "{t}");
    let lines: Vec<&str> = t.lines().collect();
    assert_eq!(lines.len(), 2, "{t}");
    let date = enginex_server::memory::ymd(now());
    assert!(
        t.contains(&format!(
            "[{date}] general/inbox · « Nouvelle session » (session {a}, n° 1) Michael : "
        )),
        "{t}"
    );
    assert!(t.contains(&format!("(session {a}, n° 2) agent : ")), "{t}");
    let (t, _) = tool(&e, &ka, "recall", json!({"query": "licorne"})).await;
    assert_eq!(t, "aucun résultat");

    let (t, err) = tool(&e, &ka, "session_read", json!({"session_id": a, "limit": 2})).await;
    assert!(!err, "{t}");
    assert!(t.contains("n° 1 Michael : Où tourne le proxy Caddy ?"), "{t}");
    assert!(t.contains("n° 2 agent : "), "{t}");
    assert!(t.ends_with("(suite : from_seq = 3)"), "{t}");
    let (t, _) = tool(&e, &ka, "session_read", json!({"session_id": a, "from_seq": 3})).await;
    assert!(t.contains("n° 3 Michael : Et le port ?") && !t.contains("suite"), "{t}");
    let (t, err) = tool(&e, &ka, "session_read", json!({"session_id": "nope"})).await;
    assert!(err && t.contains("inconnue"), "{t}");
}

#[tokio::test]
async fn a_bench_session_has_no_memory_tools() {
    let e = env().await;
    let sid = new_session(&e, "auto").await;
    let key = sandbox_key(&e, &sid).await;
    let names = |v: &Value| -> Vec<String> {
        v["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    };
    let normal = names(&rpc(&e, &key, "tools/list", json!({})).await);
    assert!(normal.contains(&"mem_read".to_string()));
    assert!(normal.contains(&"skill_save".to_string()), "{normal:?}");
    // La même session rattachée à un cas Tester perd mémoire et historique.
    sqlx::query("INSERT INTO bench_runs (id, preset_id, status, started_at) VALUES (1, 1, 'running', 1)")
        .execute(e.state.db())
        .await
        .unwrap();
    sqlx::query("INSERT INTO bench_cases (run_id, case_key, session_id, status) VALUES (1, 'counter', ?, 'running')")
        .bind(&sid)
        .execute(e.state.db())
        .await
        .unwrap();
    let list = names(&rpc(&e, &key, "tools/list", json!({})).await);
    for t in enginex_server::memory::BENCH_OFF_TOOLS {
        assert!(!list.contains(&t.to_string()), "{t} offert à une session Tester");
    }
    for t in enginex_server::memory::MEMORY_TOOLS {
        assert!(!list.contains(&t.to_string()), "{t} : {list:?}");
    }
    assert!(list.contains(&"web_search".to_string()), "{list:?}");
    let v = rpc(
        &e,
        &key,
        "tools/call",
        json!({"name": "mem_read", "arguments": {"level": "global"}}),
    )
    .await;
    assert!(v["error"]["message"].as_str().unwrap().contains("outil inconnu"), "{v}");
    let v = rpc(
        &e,
        &key,
        "tools/call",
        json!({"name": "recall", "arguments": {"query": "x"}}),
    )
    .await;
    assert!(v.get("error").is_some(), "{v}");
}

/// La mémoire globale est lue par tous les projets : une session n'y écrit
/// qu'avec l'accord de Michael (carte d'approbation), demandé à chaque fois
/// sauf « pour la session ».
#[tokio::test]
async fn global_memory_needs_consent() {
    let e = env().await;
    let sid = new_session(&e, "auto").await;
    let key = sandbox_key(&e, &sid).await;
    let hub = enginex_server::bridge::hub(&e.state, &sid);
    let pending = || {
        let snap = hub.snapshot(json!({}));
        snap["requests"].as_array().cloned().unwrap_or_default()
    };
    let add = |text: &'static str| tool(&e, &key, "mem_add", json!({"level": "global", "text": text}));
    let global = || async { tool(&e, &key, "mem_read", json!({"level": "global"})).await.0 };

    // Sans réponse : rien n'est écrit, la carte reste.
    let (t, err) = add("préférence un").await;
    assert!(err && t.starts_with("[attente]"), "{t}");
    assert!(!global().await.contains("préférence un"));
    let reqs = pending();
    assert_eq!(reqs.len(), 1, "{reqs:?}");
    assert_eq!(reqs[0]["method"], "enginex/consent");
    assert!(reqs[0]["params"]["command"].as_str().unwrap().contains("préférence un"));
    let rid = reqs[0]["rid"].as_str().unwrap().to_string();

    // Refus : l'appel suivant le dit, et rien n'est écrit.
    let r = e
        .send(
            "POST",
            &format!("/api/sessions/{sid}/requests/{rid}"),
            json!({"decision": "decline"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let (t, err) = add("préférence un").await;
    assert!(err && t.contains("refusé par Michael"), "{t}");
    assert!(pending().is_empty());

    // Accord donné pendant l'attente de l'outil : l'écriture passe, une fois.
    let (st, sid2) = (e.state.clone(), sid.clone());
    let accept = tokio::spawn(async move {
        let hub = enginex_server::bridge::hub(&st, &sid2);
        for _ in 0..100 {
            let snap = hub.snapshot(json!({}));
            if let Some(rid) = snap["requests"][0]["rid"].as_str() {
                hub.answer(&st, rid, json!({"decision": "accept"})).unwrap();
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("pas de demande d'accord");
    });
    let (t, err) = add("préférence deux").await;
    accept.await.unwrap();
    assert!(!err && t.starts_with("noté"), "{t}");
    assert!(global().await.contains("préférence deux"));
    let (t, err) = add("préférence trois").await;
    assert!(err && t.starts_with("[attente]"), "{t}");

    // « Pour la session » : plus de question ensuite.
    let rid = pending()[0]["rid"].as_str().unwrap().to_string();
    hub.answer(&e.state, &rid, json!({"decision": "acceptForSession"}))
        .unwrap();
    let (t, err) = add("préférence trois").await;
    assert!(!err, "{t}");
    let (t, err) = add("préférence quatre").await;
    assert!(!err, "{t}");
    // Le projet et le topic de la session ne demandent rien.
    let (t, err) = tool(
        &e,
        &key,
        "mem_add",
        json!({"level": "project", "text": "fait du projet"}),
    )
    .await;
    assert!(!err, "{t}");
}

// ---- skill_save ----

/// Dossier de travail (`/workspace`) d'une session, côté hôte.
async fn workspace_of(e: &Env, sid: &str) -> std::path::PathBuf {
    let row = enginex_server::sessions::row(&e.state, sid).await.unwrap();
    enginex_server::snapshots::folder(&e.state, &row).await.unwrap().work
}

/// Prépare `/workspace/.skills/<name>/SKILL.md` comme le ferait le modèle.
fn stage_skill(work: &std::path::Path, name: &str, body: &str) {
    let d = work.join(".skills").join(name);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(
        d.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: essai\n---\n{body}\n"),
    )
    .unwrap();
}

/// Session neuve avec un tour de l'origine donnée en cours : `(sid, clé, dossier)`.
async fn session_in_turn(e: &Env, origin: &'static str) -> (String, String, std::path::PathBuf) {
    let sid = new_session(e, "auto").await;
    let key = sandbox_key(e, &sid).await;
    enginex_server::bridge::hub(&e.state, &sid)
        .begin(json!({"type": "userMessage", "id": "u1", "content": []}), origin)
        .unwrap();
    let work = workspace_of(e, &sid).await;
    (sid, key, work)
}

fn pending(e: &Env, sid: &str) -> Vec<Value> {
    let snap = enginex_server::bridge::hub(&e.state, sid).snapshot(json!({}));
    snap["requests"].as_array().cloned().unwrap_or_default()
}

/// Accepte la prochaine carte attendue par un appel d'outil ; rend ses paramètres.
fn accept_next(e: &Env, sid: &str) -> tokio::task::JoinHandle<Value> {
    let (st, sid) = (e.state.clone(), sid.to_string());
    tokio::spawn(async move {
        let hub = enginex_server::bridge::hub(&st, &sid);
        for _ in 0..100 {
            let snap = hub.snapshot(json!({}));
            if let Some(rid) = snap["requests"][0]["rid"].as_str()
                && hub.waiting_on_user()
            {
                hub.answer(&st, rid, json!({"decision": "accept"})).unwrap();
                return snap["requests"][0]["params"].clone();
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("pas de demande d'accord");
    })
}

fn saved_skill(e: &Env, name: &str) -> Option<String> {
    std::fs::read_to_string(e.dir.path().join(format!("data/workspace/skills/{name}/SKILL.md"))).ok()
}

/// Une compétence proposée par EX n'est enregistrée qu'après l'accord de
/// Michael, telle qu'il l'a vue (masquée), une fois.
#[tokio::test]
async fn skill_save_needs_consent_and_saves() {
    let e = env().await;
    let r = e
        .send(
            "PUT",
            "/api/vault",
            json!({"scope": "global", "name": "MY_TOKEN", "value": "secret-de-michael-42"}),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text);
    let (sid, key, work) = session_in_turn(&e, "user").await;
    stage_skill(&work, "demo", "Toujours relire. Jeton : secret-de-michael-42");
    let save = || tool(&e, &key, "skill_save", json!({"names": ["demo"]}));

    // Sans réponse : une carte, rien d'enregistré.
    let (t, err) = save().await;
    assert!(err && t.starts_with("[attente]"), "{t}");
    let reqs = pending(&e, &sid);
    assert_eq!(reqs.len(), 1, "{reqs:?}");
    let p = &reqs[0]["params"];
    assert_eq!(reqs[0]["method"], "enginex/consent");
    assert_eq!(p["kind"], "skills");
    assert_eq!(p["skills"][0]["status"], "new");
    assert_eq!(p["skills"][0]["name"], "demo");
    let text = p["skills"][0]["files"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("Toujours relire") && !text.contains("secret-de-michael-42"),
        "{text}"
    );
    assert!(p["command"].as_str().unwrap().contains("demo"), "{p}");
    assert_eq!(p["always_max"], 8192);
    assert!(saved_skill(&e, "demo").is_none());

    // Accord : enregistré, masqué, version de la session.
    let accept = accept_next(&e, &sid);
    let (t, err) = save().await;
    accept.await.unwrap();
    assert!(!err && t.starts_with("Enregistré : demo (nouvelle)"), "{t}");
    assert!(t.contains("/workspace/.skills/demo/SKILL.md"), "{t}");
    let saved = saved_skill(&e, "demo").unwrap();
    assert!(
        saved.contains("Toujours relire") && !saved.contains("secret-de-michael-42"),
        "{saved}"
    );
    let vs = e.get("/api/skills/demo/versions").await.body["versions"]
        .as_array()
        .cloned()
        .unwrap();
    assert_eq!(vs.len(), 1, "{vs:?}");
    assert_eq!(vs[0]["author"], format!("session:{sid}"));
    assert!(pending(&e, &sid).is_empty());

    // Même contenu : rien à enregistrer, aucune carte.
    let (t, err) = save().await;
    assert!(!err && t.contains("rien à enregistrer"), "{t}");
    assert!(pending(&e, &sid).is_empty());
    assert_eq!(
        e.get("/api/skills/demo/versions").await.body["versions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

/// Le modèle change ses fichiers pendant que la carte est affichée : la
/// nouvelle carte remplace l'ancienne, et un accord ne couvre jamais un autre
/// contenu que celui montré.
#[tokio::test]
async fn skill_save_new_content_replaces_the_card() {
    let e = env().await;
    let (sid, key, work) = session_in_turn(&e, "user").await;
    let save = || tool(&e, &key, "skill_save", json!({"names": ["demo"]}));
    let card_text = |r: &Value| {
        r["params"]["skills"][0]["files"][0]["text"]
            .as_str()
            .unwrap()
            .to_string()
    };

    stage_skill(&work, "demo", "version A");
    let (t, err) = save().await;
    assert!(err && t.starts_with("[attente]"), "{t}");
    let a = pending(&e, &sid);
    assert_eq!(a.len(), 1);
    let rid_a = a[0]["rid"].as_str().unwrap().to_string();

    stage_skill(&work, "demo", "version B");
    let (t, err) = save().await;
    assert!(err && t.starts_with("[attente]"), "{t}");
    let b = pending(&e, &sid);
    assert_eq!(b.len(), 1, "{b:?}");
    let rid_b = b[0]["rid"].as_str().unwrap().to_string();
    assert_ne!(rid_a, rid_b);
    assert!(card_text(&b[0]).contains("version B"));
    let r = e
        .send(
            "POST",
            &format!("/api/sessions/{sid}/requests/{rid_a}"),
            json!({"decision": "accept"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.text);

    // B accepté alors qu'aucun appel n'attend : EngineX l'enregistre lui-même.
    let answer = |rid: String, decision: &'static str| {
        let (e, sid) = (&e, sid.clone());
        async move {
            let r = e
                .send(
                    "POST",
                    &format!("/api/sessions/{sid}/requests/{rid}"),
                    json!({"decision": decision}),
                )
                .await;
            assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        }
    };
    answer(rid_b, "accept").await;
    wait_saved(&e, "demo", "version B").await;
    assert!(pending(&e, &sid).is_empty());

    // Changé ensuite : nouvelle carte ; « pour la session » ne vaut que pour
    // cet accord-là.
    stage_skill(&work, "demo", "version C");
    let (t, err) = save().await;
    assert!(err && t.starts_with("[attente]"), "{t}");
    let c = pending(&e, &sid);
    assert_eq!(c.len(), 1);
    assert_eq!(c[0]["params"]["skills"][0]["status"], "modified");
    let diff = c[0]["params"]["skills"][0]["files"][0]["diff"].as_str().unwrap();
    assert!(diff.contains("+version C"), "{diff}");
    answer(c[0]["rid"].as_str().unwrap().to_string(), "acceptForSession").await;
    wait_saved(&e, "demo", "version C").await;
    stage_skill(&work, "demo", "version D");
    let (t, err) = save().await;
    assert!(err && t.starts_with("[attente]"), "{t}");
    assert!(saved_skill(&e, "demo").unwrap().contains("version C"));
    assert_eq!(pending(&e, &sid)[0]["params"]["skills"][0]["status"], "modified");
    assert_eq!(versions_of(&e, "demo").await.len(), 2);
}

/// Attend qu'une compétence enregistrée contienne `text` (enregistrement lancé en tâche).
async fn wait_saved(e: &Env, name: &str, text: &str) {
    for _ in 0..100 {
        if saved_skill(e, name).is_some_and(|s| s.contains(text)) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("{name} : « {text} » jamais enregistré ({:?})", saved_skill(e, name));
}

async fn versions_of(e: &Env, name: &str) -> Vec<Value> {
    e.get(&format!("/api/skills/{name}/versions")).await.body["versions"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// Vrai tour (faux app-server, 2,5 s avant `turn/completed`) pendant lequel
/// EX appelle `skill_save` sur `demo` (« règle de la session ») : la carte est affichée.
async fn turn_with_skill_card(args: Value) -> (Env, common::FakeAs, String, common::Sse) {
    let steps = script_with("text", |_| {});
    let end = step_pos(&steps, 0, is_send("turn/completed"));
    let mut script: Vec<Value> = steps[..=end].to_vec();
    script.insert(end, json!({"sleep_ms": 2500}));
    let (e, fake) = env_sessions(&script).await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    let ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    let r = turn(&e, &sid, "installe la compétence demo").await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    for _ in 0..200 {
        if !fake.received("turn/start").is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    // La sandbox a sa clé : on la remplace par une clé connue du test.
    let key = format!("ex_test{}", uuid::Uuid::new_v4().simple());
    let n = sqlx::query("UPDATE api_keys SET hash = ? WHERE name = ?")
        .bind(Sha256::digest(key.as_bytes()).to_vec())
        .bind(format!("sandbox:{sid}"))
        .execute(e.state.db())
        .await
        .unwrap()
        .rows_affected();
    assert_eq!(n, 1);
    let work = workspace_of(&e, &sid).await;
    stage_skill(&work, "demo", "règle de la session");
    let (t, err) = tool(&e, &key, "skill_save", args).await;
    assert!(err && t.starts_with("[attente] Michael relit la carte"), "{t}");
    assert!(t.contains("n'as pas besoin de rappeler"), "{t}");
    (e, fake, sid, ev)
}

/// La carte d'une compétence survit à la fin du tour (Codex : `turn/completed`),
/// ne bloque pas l'arrêt pour inactivité ; l'accord donné ensuite enregistre
/// la compétence une fois, sans rappel de l'outil.
#[tokio::test]
async fn skill_card_survives_the_turn_and_accept_saves() {
    let (e, fake, sid, mut ev) = turn_with_skill_card(json!({"names": ["demo"], "always": ["demo"]})).await;
    let stored = ev.until("turn_stored", |_| true).await;
    assert_eq!(stored["turn"]["status"], "completed", "{stored}");

    let hub = enginex_server::bridge::hub(&e.state, &sid);
    let reqs = pending(&e, &sid);
    assert_eq!(reqs.len(), 1, "{reqs:?}");
    assert_eq!(reqs[0]["params"]["kind"], "skills");
    assert!(!hub.waiting_on_user());
    assert!(hub.idle_for().is_some());
    assert!(saved_skill(&e, "demo").is_none());

    let rid = reqs[0]["rid"].as_str().unwrap();
    let r = e
        .send(
            "POST",
            &format!("/api/sessions/{sid}/requests/{rid}"),
            json!({"decision": "accept"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    wait_saved(&e, "demo", "règle de la session").await;
    assert!(pending(&e, &sid).is_empty());
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let vs = versions_of(&e, "demo").await;
    assert_eq!(vs.len(), 1, "{vs:?}");
    assert_eq!(vs[0]["author"], format!("session:{sid}"));
    assert_eq!(enginex_server::skills::always(&e.state).await, ["demo"]);
    assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
}

/// Tour terminé en échec (sandbox arrêtée) : la carte reste ; refusée
/// ensuite, rien n'est enregistré.
#[tokio::test]
async fn skill_card_survives_a_failed_turn_and_decline_drops_it() {
    let e = env().await;
    let (sid, key, work) = session_in_turn(&e, "user").await;
    stage_skill(&work, "demo", "x");
    let (t, err) = tool(&e, &key, "skill_save", json!({"names": ["demo"]})).await;
    assert!(err && t.starts_with("[attente] Michael relit la carte"), "{t}");
    let hub = enginex_server::bridge::hub(&e.state, &sid);
    hub.stop_conn(&e.state, "test").await;
    assert!(!hub.running());
    let reqs = pending(&e, &sid);
    assert_eq!(reqs.len(), 1, "{reqs:?}");
    let rid = reqs[0]["rid"].as_str().unwrap();
    let r = e
        .send(
            "POST",
            &format!("/api/sessions/{sid}/requests/{rid}"),
            json!({"decision": "decline"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(pending(&e, &sid).is_empty());
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(saved_skill(&e, "demo").is_none());
    assert!(versions_of(&e, "demo").await.is_empty());
}

/// Accord donné pendant que l'outil attend : enregistré par l'outil, une
/// seule version (pas d'enregistrement en double par une tâche lancée).
#[tokio::test]
async fn skill_accept_while_the_tool_waits_saves_once() {
    let e = env().await;
    let (sid, key, work) = session_in_turn(&e, "user").await;
    stage_skill(&work, "demo", "une fois");
    let accept = accept_next(&e, &sid);
    let (t, err) = tool(&e, &key, "skill_save", json!({"names": ["demo"]})).await;
    accept.await.unwrap();
    assert!(!err && t.starts_with("Enregistré : demo (nouvelle)"), "{t}");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(versions_of(&e, "demo").await.len(), 1);
    assert!(pending(&e, &sid).is_empty());
}

#[tokio::test]
async fn skill_save_with_always() {
    let e = env().await;
    let (sid, key, work) = session_in_turn(&e, "user").await;
    stage_skill(&work, "demo", "règle de style");

    // `always` hors de `names`, doublon, nom invalide : erreur sans carte.
    for args in [
        json!({"names": ["demo"], "always": ["autre"]}),
        json!({"names": ["demo", "demo"]}),
        json!({"names": ["Pas Bon"]}),
        json!({"names": ["absente"]}),
    ] {
        let (t, err) = tool(&e, &key, "skill_save", args.clone()).await;
        assert!(err, "{args} : {t}");
        assert!(pending(&e, &sid).is_empty(), "{args}");
    }

    let accept = accept_next(&e, &sid);
    let (t, err) = tool(&e, &key, "skill_save", json!({"names": ["demo"], "always": ["demo"]})).await;
    let card = accept.await.unwrap();
    assert!(!err && t.starts_with("Enregistré : demo (nouvelle)"), "{t}");
    assert!(t.contains("Toujours actives : demo"), "{t}");
    assert_eq!(card["always"][0]["name"], "demo");
    assert_eq!(card["always"][0]["included"], true);
    assert!(card["always_total"].as_u64().unwrap() > 0, "{card}");
    let list = e.get("/api/skills").await.body;
    let demo = list["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "demo")
        .cloned()
        .unwrap();
    assert_eq!(demo["always"], true, "{demo}");

    // Déjà enregistrée et déjà toujours active : rien à faire.
    let (t, err) = tool(&e, &key, "skill_save", json!({"names": ["demo"], "always": ["demo"]})).await;
    assert!(!err && t.contains("rien à enregistrer"), "{t}");
}

/// Un tour sans Michael devant l'écran (cron, agent, mémoire, hors tour) :
/// refus immédiat, aucune carte.
#[tokio::test]
async fn skill_save_refused_without_michael() {
    let e = env().await;
    let sid = new_session(&e, "auto").await;
    let key = sandbox_key(&e, &sid).await;
    let work = workspace_of(&e, &sid).await;
    stage_skill(&work, "demo", "x");
    let (t, err) = tool(&e, &key, "skill_save", json!({"names": ["demo"]})).await;
    assert!(err && t.contains("devant l'écran"), "{t}");
    assert!(pending(&e, &sid).is_empty());
    for origin in ["cron", "agent", "memory"] {
        let (sid, key, work) = session_in_turn(&e, origin).await;
        stage_skill(&work, "demo", "x");
        let (t, err) = tool(&e, &key, "skill_save", json!({"names": ["demo"]})).await;
        assert!(err && t.contains("devant l'écran"), "{origin} : {t}");
        assert!(pending(&e, &sid).is_empty(), "{origin}");
    }
    assert!(saved_skill(&e, "demo").is_none());
}

/// Une compétence toujours active trop grosse pour le plafond : la carte et
/// la réponse le disent.
#[tokio::test]
async fn skill_save_always_over_the_cap() {
    let e = env().await;
    let (sid, key, work) = session_in_turn(&e, "user").await;
    stage_skill(&work, "grosse", &"x".repeat(9 * 1024));
    let accept = accept_next(&e, &sid);
    let (t, err) = tool(
        &e,
        &key,
        "skill_save",
        json!({"names": ["grosse"], "always": ["grosse"]}),
    )
    .await;
    let card = accept.await.unwrap();
    assert!(!err && t.contains("plafond de 8 Kio"), "{t}");
    assert_eq!(card["always"][0]["included"], false, "{card}");
    assert_eq!(card["always_total"], 0);
}

/// La consigne de l'outil est dans les instructions des sessions, jamais dans
/// celles du Tester.
#[tokio::test]
async fn skill_save_is_explained_outside_the_bench() {
    let e = env().await;
    let (all, _) = enginex_server::memory::instructions(&e.state, "general", "inbox").await;
    assert!(all.contains("mcp__enginex__skill_save"));
    for skills in [false, true] {
        let b = enginex_server::memory::bench_instructions(&e.state, skills).await;
        assert!(!b.contains("skill_save"), "{b}");
    }
}

/// Un secret ajouté au coffre entre la carte et l'accord change le contenu
/// masqué : nouvelle carte, l'ancienne ne vaut plus.
#[tokio::test]
async fn skill_card_follows_the_mask() {
    let e = env().await;
    let (sid, key, work) = session_in_turn(&e, "user").await;
    stage_skill(&work, "demo", "jeton secret-tardif-77");
    let (t, err) = tool(&e, &key, "skill_save", json!({"names": ["demo"]})).await;
    assert!(err && t.starts_with("[attente]"), "{t}");
    let first = pending(&e, &sid);
    assert!(
        first[0]["params"]["skills"][0]["files"][0]["text"]
            .as_str()
            .unwrap()
            .contains("secret-tardif-77")
    );
    let r = e
        .send(
            "PUT",
            "/api/vault",
            json!({"scope": "global", "name": "LATE", "value": "secret-tardif-77"}),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text);
    let (t, err) = tool(&e, &key, "skill_save", json!({"names": ["demo"]})).await;
    assert!(err && t.starts_with("[attente]"), "{t}");
    let second = pending(&e, &sid);
    assert_eq!(second.len(), 1, "{second:?}");
    assert_ne!(second[0]["rid"], first[0]["rid"]);
    let text = second[0]["params"]["skills"][0]["files"][0]["text"].as_str().unwrap();
    assert!(!text.contains("secret-tardif-77"), "{text}");
}

/// De bout en bout : compétence acceptée « toujours active », puis nouvelle
/// session : copiée dans `CODEX_HOME/skills` et jointe aux instructions.
#[tokio::test]
async fn accepted_always_skill_reaches_the_next_session() {
    let steps = script_with("text", |_| {});
    let end = step_pos(&steps, 0, is_send("turn/completed"));
    let (e, fake) = env_sessions(&steps[..=end]).await;
    make_active_preset(&e).await;
    let (sid, key, work) = session_in_turn(&e, "user").await;
    stage_skill(&work, "demo", "Toujours écrire les dates en ISO.");
    let accept = accept_next(&e, &sid);
    let (t, err) = tool(&e, &key, "skill_save", json!({"names": ["demo"], "always": ["demo"]})).await;
    accept.await.unwrap();
    assert!(!err, "{t}");

    let sid2 = new_session(&e, "auto").await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid2}/events")).await;
    turn(&e, &sid2, "bonjour").await;
    ev.until("turn_stored", |_| true).await;
    let copied = e
        .dir
        .path()
        .join(format!("data/sessions/{sid2}/codex/skills/demo/SKILL.md"));
    assert!(
        std::fs::read_to_string(&copied).unwrap().contains("dates en ISO"),
        "{copied:?}"
    );
    let instr = fake.received("thread/start")[0]["params"]["developerInstructions"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(instr.contains("Compétences toujours actives"), "{instr}");
    assert!(instr.contains("dates en ISO"), "{instr}");
    assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
}

/// `skill_save` dans une tâche, comme le futur de la requête HTTP que Codex
/// peut abandonner (`abort` = connexion fermée).
fn spawn_skill_save(e: &Env, key: &str, args: Value) -> tokio::task::JoinHandle<Value> {
    let (router, key) = (e.router.clone(), key.to_string());
    tokio::spawn(async move {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": "skill_save", "arguments": args}});
        let req = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header(header::HOST, "enginex:8090")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {key}"))
            .body(Body::from(body.to_string()))
            .unwrap();
        let res = router.oneshot(req).await.unwrap();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    })
}

async fn wait_for_waiter(hub: &enginex_server::bridge::Hub) {
    for _ in 0..100 {
        if hub.waiting_on_user() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("aucun appel en attente");
}

/// L'appel est abandonné pendant l'attente : il ne compte plus comme en
/// attente, et l'accord donné ensuite enregistre la compétence une fois.
#[tokio::test]
async fn skill_call_dropped_while_waiting_then_accept_saves() {
    let e = env().await;
    let (sid, key, work) = session_in_turn(&e, "user").await;
    stage_skill(&work, "demo", "appel abandonné");
    let hub = enginex_server::bridge::hub(&e.state, &sid);
    let call = spawn_skill_save(&e, &key, json!({"names": ["demo"]}));
    wait_for_waiter(&hub).await;
    call.abort();
    let _ = call.await;
    assert!(!hub.waiting_on_user());
    let reqs = pending(&e, &sid);
    assert_eq!(reqs.len(), 1, "{reqs:?}");
    hub.answer(
        &e.state,
        reqs[0]["rid"].as_str().unwrap(),
        json!({"decision": "accept"}),
    )
    .unwrap();
    wait_saved(&e, "demo", "appel abandonné").await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(versions_of(&e, "demo").await.len(), 1);
    assert!(pending(&e, &sid).is_empty());
    assert!(!hub.waiting_on_user());
}

/// Accord rangé pour l'appel en attente, puis appel abandonné avant de l'avoir
/// vu : la compétence est enregistrée une fois quand même.
#[tokio::test]
async fn skill_accept_then_call_dropped_saves_once() {
    let e = env().await;
    let (sid, key, work) = session_in_turn(&e, "user").await;
    stage_skill(&work, "demo", "accord puis abandon");
    let hub = enginex_server::bridge::hub(&e.state, &sid);
    let call = spawn_skill_save(&e, &key, json!({"names": ["demo"]}));
    wait_for_waiter(&hub).await;
    let rid = pending(&e, &sid)[0]["rid"].as_str().unwrap().to_string();
    hub.answer(&e.state, &rid, json!({"decision": "accept"})).unwrap();
    call.abort();
    let _ = call.await;
    wait_saved(&e, "demo", "accord puis abandon").await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(versions_of(&e, "demo").await.len(), 1);
    assert!(pending(&e, &sid).is_empty());
    assert!(!hub.waiting_on_user());
}

/// « Arrêter le tour » (`cancel`) sur une carte de compétences : vaut un
/// refus, sans interrompre le tour en cours.
#[tokio::test]
async fn skill_card_cancel_is_a_decline_without_interrupt() {
    let (e, fake, sid, mut ev) = turn_with_skill_card(json!({"names": ["demo"]})).await;
    let rid = pending(&e, &sid)[0]["rid"].as_str().unwrap().to_string();
    let r = e
        .send(
            "POST",
            &format!("/api/sessions/{sid}/requests/{rid}"),
            json!({"decision": "cancel"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(pending(&e, &sid).is_empty());
    let stored = ev.until("turn_stored", |_| true).await;
    assert_eq!(stored["turn"]["status"], "completed", "{stored}");
    assert!(fake.received("turn/interrupt").is_empty());
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(saved_skill(&e, "demo").is_none());
    assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
}
