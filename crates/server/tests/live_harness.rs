mod common;
use axum::http::StatusCode;
use base64::{Engine, engine::general_purpose::STANDARD};
use common::*;
use serde_json::{Value, json};

const SETTINGS: &str = "/api/settings/sessions";
async fn choose(e: &Env, name: &str) {
    let r = e.send("PUT", SETTINGS, json!({"harness":name})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["harness"], name);
}

fn output(bytes: &[u8]) -> Value {
    json!({"send":{"method":"command/exec/outputDelta","params":{
        "processId":"$processId","stream":"stdout","deltaBase64":STANDARD.encode(bytes)}}})
}

fn script() -> Vec<Value> {
    script_with("text", |s| {
        s.truncate(2);
        s.push(json!({"expect":"command/exec","defer":true}));
        s.push(output(b"{\"ready\":true}\n"));
        s.push(json!({"expect":"command/exec/write","result":{}}));
    })
}

fn finish(s: &mut Vec<Value>, answer: &str) {
    let lines = format!(
        "{}\n{}\n",
        json!({"command":"ls","exitCode":0,"output":"résultat"}),
        json!({"done":true,"ok":true,"answer":answer})
    );
    let cut = lines.find('é').unwrap() + 1;
    s.push(output(&lines.as_bytes()[..cut]));
    s.push(output(&lines.as_bytes()[cut..]));
    s.push(json!({"answer":"command/exec","result":{"exitCode":0}}));
}

#[tokio::test]
async fn settings_are_persistent_and_only_apply_to_new_interactive_sessions() {
    let (e, _) = env_sessions(&[]).await;
    let old = new_session(&e, "prudent").await;
    assert_eq!(e.get(SETTINGS).await.body["harness"], "codex");
    choose(&e, "openhands").await;
    assert!(
        e.send("PUT", SETTINGS, json!({"harness":"other"}))
            .await
            .status
            .is_client_error()
    );
    assert_eq!(
        e.send("PUT", SETTINGS, json!({"max":2})).await.body["harness"],
        "openhands"
    );
    let new = new_session(&e, "auto").await;
    let topic = inbox(&e).await;
    let custom = e
        .send(
            "POST",
            "/api/sessions",
            json!({"topic_id":topic,"harness":"mini-swe-agent"}),
        )
        .await;
    let explicit = custom.body["id"].as_str().unwrap();
    assert_eq!(
        e.get(&format!("/api/sessions/{explicit}")).await.body["session"]["harness"],
        "mini-swe-agent"
    );
    assert_eq!(e.get(SETTINGS).await.body["harness"], "openhands");
    assert!(
        e.send("POST", "/api/sessions", json!({"topic_id":topic,"harness":"invalid"}))
            .await
            .status
            .is_client_error()
    );
    assert!(
        e.send("POST", "/api/sessions", json!({"topic_id":topic,"approval":"prudent"}))
            .await
            .status
            .is_client_error()
    );
    choose(&e, "codex").await;
    assert_eq!(
        e.get(&format!("/api/sessions/{old}")).await.body["session"]["harness"],
        "codex"
    );
    let url = format!("/api/sessions/{new}");
    assert_eq!(e.get(&url).await.body["session"]["harness"], "openhands");
    assert!(
        e.send("PATCH", &url, json!({"approval":"prudent"}))
            .await
            .status
            .is_client_error()
    );
    assert!(
        e.send(
            "POST",
            &format!("{url}/turns"),
            json!({"text":"test","attachments":["image.png"]})
        )
        .await
        .status
        .is_client_error()
    );
}

#[tokio::test]
async fn live_turns_resume_from_sqlite_after_sandbox_restart() {
    let mut steps = script();
    finish(&mut steps, "réponse numéro un");
    steps.push(json!({"launch":true}));
    steps.extend(script());
    finish(&mut steps, "réponse numéro deux");
    let (e, fake) = env_sessions(&steps).await;
    make_active_preset(&e).await;
    choose(&e, "mini-swe-agent").await;
    let sid = new_session(&e, "auto").await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    for (i, prompt) in ["premier message", "deuxième message"].iter().enumerate() {
        if i == 1 {
            let hub = enginex_server::bridge::hub(&e.state, &sid);
            wait_for(|| !hub.busy_or_settling()).await;
            hub.stop_conn(&e.state, "essai de reprise").await;
            choose(&e, "openhands").await;
        }
        let r = turn(&e, &sid, prompt).await;
        assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
        let done = ev.until("turn_stored", |_| true).await;
        assert_eq!(done["turn"]["status"], "completed", "{done}");
    }
    let exec = fake.received("command/exec");
    assert_eq!(exec.len(), 2);
    assert_eq!(exec[1]["params"]["command"][3], "mini-swe-agent");
    assert!(!exec[1]["params"].to_string().contains("message"));
    let orders: Vec<Value> = fake
        .received("command/exec/write")
        .iter()
        .map(|w| STANDARD.decode(w["params"]["deltaBase64"].as_str().unwrap()).unwrap())
        .map(|b| serde_json::from_slice(&b).unwrap())
        .collect();
    let [first, second] = [0, 1].map(|i| orders[i]["task"].as_str().unwrap());
    // Les consignes de Codex sur le travail refait valent pour tous, en tête : le
    // moteur garde ainsi le début du texte d'un tour à l'autre.
    let rules = enginex_server::verify::WORK_RULES;
    assert!(enginex_server::verify::DEVELOPER_INSTRUCTIONS.contains(rules));
    assert!(first.starts_with(rules) && second.starts_with(rules), "{first}");
    // Même début mot pour mot : le moteur reprend ce qu'il a déjà lu.
    assert!(second.starts_with(first), "{first}\n---\n{second}");
    let added = &second[first.len()..];
    for part in ["ls (code 0)", "réponse numéro un", "deuxième message"] {
        assert!(added.contains(part), "« {part} » absent de : {added}");
    }
    assert_eq!(second.matches("deuxième message").count(), 1);
    // Le harnais résume au même seuil que Codex.
    let n_ctx = exec[1]["params"]["command"][5]
        .as_str()
        .unwrap()
        .parse::<u64>()
        .unwrap();
    let limit = orders[1]["compact"].as_u64().unwrap();
    assert!(limit >= n_ctx / 2 && limit <= n_ctx * 3 / 4, "{limit} sur {n_ctx}");
    let s = e.get(&format!("/api/sessions/{sid}")).await.body;
    assert_eq!(s["items"][1]["data"]["aggregatedOutput"], "résultat");
    assert_eq!(s["items"][5]["data"]["text"], "réponse numéro deux");
    assert!(!enginex_server::memory::should_close_with_turn(&e.state, &sid).await);
    assert!(fake.received("turn/start").is_empty() && fake.received("thread/start").is_empty());
    assert!(fake.unexpected().is_empty());
}

/// Ces outils ne lisent rien en plein travail : le message attend la fin.
#[tokio::test]
async fn a_message_written_while_the_sdk_works_becomes_the_next_turn() {
    let mut steps = script();
    steps.push(json!({"sleep_ms": 1000}));
    finish(&mut steps, "un");
    steps.extend(script().split_off(2));
    finish(&mut steps, "deux");
    let (e, fake) = env_sessions(&steps).await;
    make_active_preset(&e).await;
    choose(&e, "mini-swe-agent").await;
    let sid = new_session(&e, "auto").await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    turn(&e, &sid, "premier").await;
    wait_for(|| !fake.received("command/exec/write").is_empty()).await;
    let outbox = format!("/api/sessions/{sid}/outbox");
    let r = e.send("POST", &outbox, json!({"text": "second"})).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let list = ev.until("outbox", |v| v["items"][0]["text"] == "second").await;
    let now = format!("{outbox}/{}/send", list["items"][0]["id"]);
    let r = e.send("POST", &now, json!({})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    for _ in 0..2 {
        let done = ev.until("turn_stored", |_| true).await;
        assert_eq!(done["turn"]["status"], "completed", "{done}");
    }
    let s = e.get(&format!("/api/sessions/{sid}")).await.body;
    let items = s["items"].as_array().unwrap().iter();
    let texts: Vec<&str> = items.filter_map(|i| i["data"]["text"].as_str()).collect();
    assert_eq!(texts, ["premier", "un", "second", "deux"], "{s}");
    assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
}

#[tokio::test]
async fn live_stop_terminates_only_the_sdk_and_closes_the_turn() {
    let mut steps = script();
    steps.push(json!({"expect":"command/exec/terminate","result":{}}));
    steps.push(json!({"answer":"command/exec","result":{"exitCode":143}}));
    let (e, fake) = env_sessions(&steps).await;
    make_active_preset(&e).await;
    choose(&e, "openhands").await;
    let sid = new_session(&e, "auto").await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    turn(&e, &sid, "essai").await;
    wait_for(|| !fake.received("command/exec/write").is_empty()).await;
    use axum::{
        body::Body,
        http::{Request, header},
    };
    use tower::ServiceExt;
    // Clé temporaire de la sandbox factice. La portée expire à la fin du tour.
    sqlx::query("DELETE FROM api_keys WHERE internal=1 AND name=?")
        .bind(format!("sandbox:{sid}"))
        .execute(e.state.db())
        .await
        .unwrap();
    let key = sandbox_key(&e, &sid).await;
    let chat = || {
        let req = Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header(header::HOST, "enginex:8090")
            .header(header::AUTHORIZATION, format!("Bearer {key}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({"model":"enginex","messages":[{"role":"user","content":"test"}]}).to_string(),
            ))
            .unwrap();
        e.router.clone().oneshot(req)
    };
    assert_eq!(chat().await.unwrap().status(), StatusCode::OK);
    let req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::HOST, "enginex:8090")
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}).to_string(),
        ))
        .unwrap();
    assert_eq!(
        e.router.clone().oneshot(req).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    assert!(
        e.send("POST", &format!("/api/sessions/{sid}/interrupt"), json!({}))
            .await
            .status
            .is_success()
    );
    let done = ev.until("turn_stored", |_| true).await;
    assert_eq!(done["turn"]["status"], "interrupted");
    assert_eq!(
        fake.received("command/exec/terminate")[0]["params"]["processId"],
        done["turn"]["id"]
    );
    assert!(fake.received("turn/interrupt").is_empty());
    assert_eq!(chat().await.unwrap().status(), StatusCode::FORBIDDEN);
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
async fn missing_live_sdk_never_falls_back_to_codex() {
    let steps = script_with("text", |s| {
        s.truncate(2);
        s.push(json!({"expect":"command/exec","result":{"exitCode":127}}));
    });
    let (e, fake) = env_sessions(&steps).await;
    make_active_preset(&e).await;
    choose(&e, "openhands").await;
    let sid = new_session(&e, "auto").await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    turn(&e, &sid, "essai").await;
    let end = ev.until("turn_stored", |_| true).await;
    assert_eq!(end["turn"]["status"], "failed");
    assert!(end["turn"]["error"].as_str().unwrap().contains("devbox"), "{end}");
    assert!(fake.received("turn/start").is_empty());
    assert!(fake.received("command/exec/write").is_empty());
}

#[tokio::test]
async fn session_settings_matrix_and_rejected_updates_are_atomic() {
    let e = env().await;
    let tid = inbox(&e).await;
    let preset = make_active_preset(&e).await;
    for h in ["codex", "mini-swe-agent", "openhands"] {
        for mode in ["auto", "prudent"] {
            let r = e
                .send(
                    "POST",
                    "/api/sessions",
                    json!({"topic_id":tid,"harness":h,"approval":mode,"preset_id":preset}),
                )
                .await;
            if mode == "prudent" && h != "codex" {
                assert_eq!(r.status, 400);
                continue;
            }
            assert_eq!(r.status, 200);
            let path = format!("/api/sessions/{}", r.body["id"].as_str().unwrap());
            for effort in ["none", "low", "medium", "high"] {
                assert_eq!(e.send("PATCH", &path, json!({"effort":effort})).await.status, 200);
                let d = e.get(&path).await.body;
                assert_eq!(d["session"]["effort"], effort);
                assert_eq!(d["session"]["preset_id"], preset);
            }
            let before = e.get(&path).await.body["session"].clone();
            for body in [
                json!({"title":"invalide","effort":"autre"}),
                json!({"title":"invalide","approval":"auto","preset_id":-1}),
            ] {
                assert_eq!(e.send("PATCH", &path, body).await.status, 400);
                assert_eq!(e.get(&path).await.body["session"], before);
            }
            assert_eq!(
                e.send("PATCH", &path, json!({"preset_id":null,"effort":null}))
                    .await
                    .status,
                200
            );
            let d = e.get(&path).await.body;
            assert!(d["session"]["preset_id"].is_null() && d["session"]["effort"].is_null());
        }
    }
}

/// mini-SWE-agent et OpenHands passent par l'API Chat : la même relance leur
/// évite de finir le tour sur une action annoncée.
#[tokio::test]
async fn an_announced_action_is_followed_up_for_the_other_harnesses() {
    let tmp = tempfile::tempdir().unwrap();
    let (script_file, log) = (tmp.path().join("script.json"), tmp.path().join("chat.log"));
    let said = "Je l'ajoute à config.js.";
    let call = json!({"tool_calls": [{"name": "bash", "arguments": "{\"command\":\"ls\"}", "id": "call_1"}]});
    std::fs::write(
        &script_file,
        json!([{"content": said}, call, {"content": said}, {"content": "DONE"}, {"content": said}, {"error": "coupé"}])
            .to_string(),
    )
    .unwrap();
    let fake_env = format!(
        "FAKE_CHAT_SCRIPT={} FAKE_CHAT_LOG={}",
        script_file.display(),
        log.display()
    );
    let (e, fake) = env_sessions_cfg(&script(), &fake_env, |_| {}).await;
    make_active_preset(&e).await;
    choose(&e, "mini-swe-agent").await;
    let sid = new_session(&e, "auto").await;
    turn(&e, &sid, "exporte MOONS").await;
    wait_for(|| !fake.received("command/exec/write").is_empty()).await;
    sqlx::query("DELETE FROM api_keys WHERE internal=1 AND name=?")
        .bind(format!("sandbox:{sid}"))
        .execute(e.state.db())
        .await
        .unwrap();
    let internal = sandbox_key(&e, &sid).await;
    let ask = async || -> Value {
        use tower::ServiceExt;
        let body = json!({"model":"enginex","messages":[{"role":"user","content":"exporte MOONS"}],
            "tools":[{"type":"function","function":{"name":"bash","parameters":{"type":"object"}}}]});
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("host", "enginex:8090")
            .header("authorization", format!("Bearer {internal}"))
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        let res = e.router.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        serde_json::from_slice::<Value>(&bytes).unwrap()["choices"][0]["message"].clone()
    };
    let sent = || std::fs::read_to_string(&log).unwrap().lines().count();

    let m = ask().await;
    assert_eq!(m["tool_calls"][0]["function"]["name"], "bash", "{m}");
    assert_eq!(m["content"], said, "le message déjà écrit reste dans l'historique");
    assert_eq!(sent(), 2);
    // Rien ne restait à faire, puis relance en échec : la première réponse.
    for n in [4, 6] {
        let m = ask().await;
        assert_eq!(m["content"], said, "{m}");
        assert!(m["tool_calls"].as_array().is_none_or(Vec::is_empty));
        assert_eq!(sent(), n);
    }
}
