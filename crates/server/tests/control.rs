mod common;
use common::*;
use serde_json::{Value, json};
const LAB: &str = "/api/engine/lab/jobs";
const POLL: &str = "/api/engine/lab/poll";

#[tokio::test]
async fn inventory_and_checks_never_switch_the_serving_engine() {
    let e = env().await;
    let id = make_active_preset(&e).await;
    let before = e.get("/api/engine").await.body;
    let inventory = e.get("/api/engines").await.body;
    assert_eq!(inventory["loaded_preset"], id);
    assert_eq!(inventory["engines"].as_array().unwrap().len(), 5);
    assert_eq!(inventory["engines"][0]["status"], "ready");
    assert_eq!(inventory["engines"][2]["status"], "lab_offline");
    let path = "/api/engines/llama.cpp/check";
    let r = e.send("POST", path, json!({})).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.body["ok"], true, "{}", r.text);
    for input in [
        json!({"tag":"../../tmp"}),
        json!({"command":"ls"}),
        json!({"url":"https://example.test"}),
    ] {
        assert_eq!(e.send("POST", path, input).await.status, 400);
    }
    assert_eq!(e.send("POST", "/api/engines/strata/check", json!({})).await.status, 400);
    assert_eq!(e.get("/api/engine").await.body["state"], before["state"]);
}

async fn candidate(e: &Env) -> i64 {
    let id = make_active_preset(e).await;
    let b = e
        .send("POST", "/api/presets", json!({"from":id,"name":"isolé"}))
        .await
        .body["id"]
        .as_i64()
        .unwrap();
    let settings = e.get("/api/presets").await.body[0]["settings"].clone();
    let r = e
        .send(
            "PUT",
            &format!("/api/presets/{b}"),
            json!({"name":"isolé","revision":1,"engine":"strata","settings":settings}),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text);
    b
}
fn hello(id: i64) -> Value {
    json!({"worker":uuid::Uuid::new_v4().to_string(),"profiles":[{"preset_id":id,"revision":2,"engine":"strata","installed":true,"can_install":false}]})
}

#[tokio::test]
async fn isolated_lab_serializes_jobs_and_requires_stop_confirmation() {
    let e = env().await;
    let id = candidate(&e).await;
    let original = e.get("/api/engine").await.body["state"].clone();
    let ask = json!({"preset_id":id,"revision":2,"action":"test"});
    assert_eq!(e.send("POST", LAB, ask.clone()).await.status, 400);
    let worker = hello(id);
    assert_eq!(e.send("POST", POLL, worker.clone()).await.status, 200);
    assert_eq!(e.send("POST", POLL, hello(id)).await.status, 503);
    assert_eq!(
        e.get("/api/engines").await.body["engines"][2]["status"],
        "lab_connected"
    );
    for action in ["install", "exec", "remove"] {
        assert_eq!(
            e.send("POST", LAB, json!({"preset_id":id,"revision":2,"action":action}))
                .await
                .status,
            400
        );
    }
    assert_eq!(
        e.send("POST", LAB, json!({"preset_id":id,"revision":1,"action":"test"}))
            .await
            .status,
        409
    );
    let r = e.send("POST", LAB, ask.clone()).await;
    assert_eq!(r.status, 202, "{}", r.text);
    let job = r.body["id"].as_i64().unwrap();
    assert_eq!(e.send("POST", LAB, ask.clone()).await.status, 409);
    assert_eq!(e.send("POST", POLL, worker.clone()).await.body["job"]["id"], job);
    assert_eq!(e.send("POST", POLL, worker.clone()).await.body["unconfirmed"], job);
    let cancel = format!("{LAB}/{job}/cancel");
    assert_eq!(e.send("POST", &cancel, json!({})).await.body["status"], "cancelling");
    let mut pulse = worker.clone();
    pulse["running"] = json!(job);
    assert_eq!(e.send("POST", POLL, pulse).await.body["cancel"], true);
    let mut finish = worker.clone();
    finish["result"] = json!({"id":job,"ok":false,"stopped":false,"elapsed_ms":40,"code":125});
    assert_eq!(e.send("POST", POLL, finish.clone()).await.status, 200);
    assert_eq!(e.get(LAB).await.body[0]["status"], "unknown");
    assert_eq!(e.send("POST", LAB, ask.clone()).await.status, 409);
    finish["result"]["stopped"] = json!(true);
    for _ in 0..2 {
        assert_eq!(e.send("POST", POLL, finish.clone()).await.status, 200);
    }
    assert_eq!(e.get(LAB).await.body[0]["status"], "failed");
    let id2 = e.send("POST", LAB, ask).await.body["id"].as_i64().unwrap();
    assert_eq!(
        e.send("POST", &format!("{LAB}/{id2}/cancel"), json!({})).await.body["status"],
        "cancelled"
    );
    assert_eq!(e.send("POST", POLL, worker).await.body["job"], Value::Null);
    assert_eq!(e.get("/api/engine").await.body["state"], original);
}

#[tokio::test]
async fn obsolete_revision_never_leaves_the_queue() {
    let e = env().await;
    let id = candidate(&e).await;
    let worker = hello(id);
    e.send("POST", POLL, worker.clone()).await;
    let r = e
        .send("POST", LAB, json!({"preset_id":id,"revision":2,"action":"check"}))
        .await;
    assert_eq!(r.status, 202);
    sqlx::query("UPDATE presets SET revision=revision+1 WHERE id=?")
        .bind(id)
        .execute(e.state.db())
        .await
        .unwrap();
    assert_eq!(e.send("POST", POLL, worker).await.body["job"], Value::Null);
    assert_eq!(e.get(LAB).await.body[0]["status"], "cancelled");
}

#[tokio::test]
async fn track_deletion_while_folder_locked() {
    let (e, _fake) = env_sessions(&[]).await;
    let id = new_session(&e, "auto").await;
    let row = enginex_server::sessions::row(&e.state, &id).await.unwrap();
    let f = enginex_server::snapshots::folder(&e.state, &row).await.unwrap();
    let lock = enginex_server::snapshots::lock(&e.state, &f).await;
    let url = format!("/api/sessions/{id}/deletion");
    assert_eq!(e.get(&url).await.status, 404);
    assert_eq!(e.send("POST", &url, json!({})).await.status, 202);
    e.until(&url, |v| v["status"] == "cleaning").await;
    assert_eq!(e.send("POST", &url, json!({})).await.body["status"], "cleaning");
    assert!(!enginex_server::appupdate::calm(&e.state));
    drop(lock);
    e.until(&url, |v| v["status"] == "done").await;
    assert_eq!(e.get(&format!("/api/sessions/{id}")).await.status, 404);
}

#[tokio::test]
async fn installing_without_activation_keeps_active_binary_and_default() {
    let e = env().await;
    let id = make_active_preset(&e).await;
    let state = e.get("/api/engine").await.body["state"].clone();
    publish(&e.reg, "b12600", "");
    let url = "/api/engine/versions/install";
    let r = e.send("POST", url, json!({"activate":false})).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let versions = e.until("/api/engine/versions", |v| v["job"]["finished"] == true).await;
    assert_eq!(versions["job"]["step"], "done", "{versions}");
    assert_eq!(versions["active"], "image");
    assert_eq!(e.get("/api/engine").await.body["state"], state);
    assert_eq!(e.get("/api/engines").await.body["default_preset"], id);
    let r = e
        .send(
            "POST",
            "/api/engines/llama.cpp/check",
            json!({"tag":"server-cuda-b12600"}),
        )
        .await;
    assert_eq!(r.body["ok"], true, "{}", r.text);
    assert_eq!(e.send("POST", url, json!({"activate":false})).await.status, 400);
}

#[tokio::test]
async fn native_install_rejects_untrusted_inputs_and_unconfirmed_weights() {
    let e = env().await;
    for (name, body) in [
        ("qengine", json!({})),
        ("qengine", json!({"model":"qwen38-27b"})),
        ("qengine", json!({"weights":true,"model":"../test"})),
        ("qengine-qwen38", json!({"weights":true})),
        ("strata", json!({"model":"qwen38-27b"})),
        ("strata", json!({"weights":true})),
        ("llama.cpp", json!({})),
        ("ik_llama.cpp", json!({"path":"/tmp/test"})),
        ("qengine", json!({"weights":true,"url":"https://example.test"})),
    ] {
        assert_eq!(
            e.send("POST", &format!("/api/engines/{name}/install"), body)
                .await
                .status,
            400
        );
    }
    assert!(e.get("/api/engine/versions").await.body["job"].is_null());
}

#[tokio::test]
async fn native_session_needs_both_checks_for_these_exact_settings() {
    let e = env().await;
    let id = candidate(&e).await;
    sqlx::query("UPDATE models SET meta=json_set(meta,'$.arch','nemochonk')")
        .execute(e.state.db())
        .await
        .unwrap();
    let dir = e.state.config().engines_dir().join("native/strata-0.2.46-ncx-0.1.97");
    for file in ["complete", "terminal/python/bin/python3.12", "ncx/strata-nemochonk"] {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"").unwrap();
    }
    let path = format!("/api/presets/{id}/try");
    assert_eq!(e.send("POST", &path, json!({})).await.status, 200);
    e.until("/api/engine/trials", |v| v[0]["status"] == "failed").await;
    let target = format!("/api/presets/{id}/default");
    let check = || e.send("POST", &target, json!({}));
    assert_eq!(check().await.status, 400);
    sqlx::query("UPDATE engine_trials SET status='done',result=json_object('text_ok',1,'tools_ok',0)")
        .execute(e.state.db())
        .await
        .unwrap();
    assert_eq!(check().await.status, 400);
    sqlx::query("UPDATE engine_trials SET result=json_set(result,'$.tools_ok',1)")
        .execute(e.state.db())
        .await
        .unwrap();
    assert_eq!(check().await.status, 200);
    // Un nouveau nom change la révision, pas ce que le moteur charge.
    for (change, status) in [
        ("name='Autre',revision=revision+1", 200),
        ("settings=json_set(settings,'$.ctx',8192)", 400),
    ] {
        sqlx::query(&format!("UPDATE presets SET {change} WHERE id=?"))
            .bind(id)
            .execute(e.state.db())
            .await
            .unwrap();
        assert_eq!(check().await.status, status, "{change}");
    }
}

#[tokio::test]
async fn qengine_qwen_weights_have_a_separate_identity_and_require_the_correct_model() {
    let e = env().await;
    let id = candidate(&e).await;
    sqlx::query("UPDATE models SET meta=json_set(meta,'$.arch','qwen35'),repo='unsloth/Qwen3.8-27B-GGUF'")
        .execute(e.state.db())
        .await
        .unwrap();
    let settings = e.get("/api/presets").await.body[0]["settings"].clone();
    let r = e
        .send(
            "PUT",
            &format!("/api/presets/{id}"),
            json!({"name":"Qwen","revision":2,"engine":"qengine","settings":settings}),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text);
    let trial = format!("/api/presets/{id}/try");
    assert_eq!(e.send("POST", &trial, json!({})).await.status, 400);
    let dir = e
        .state
        .config()
        .engines_dir()
        .join("native/qengine-qwen38-27b-23af0959");
    for path in [
        dir.join("complete"),
        dir.join("terminal/python/bin/python3.12"),
        dir.join("build/libqengine.so"),
        e.state
            .config()
            .models_dir
            .join(".enginex-Qwen3.8-27B-INT4-23af0959/complete"),
    ] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"").unwrap();
    }
    let inventory = e.get("/api/engines").await.body;
    let qe = &inventory["engines"][4];
    assert_eq!(qe["installed"], true);
    assert_eq!(qe["qengine_weights"], json!({"nemochonk":false,"qwen38_27b":true}));
    assert_eq!(qe["sessions"], false);
    assert_eq!(
        e.send(
            "POST",
            "/api/engines/qengine/install",
            json!({"weights":true,"model":"qwen38-27b"})
        )
        .await
        .body["installed"],
        true
    );
    let ready = |v: Value| {
        v.as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == id && p["trial_ready"] == true)
    };
    assert!(ready(e.get("/api/presets").await.body));
    sqlx::query("UPDATE models SET repo='autre/qwen35'")
        .execute(e.state.db())
        .await
        .unwrap();
    assert!(!ready(e.get("/api/presets").await.body));
    assert_eq!(e.send("POST", &trial, json!({})).await.status, 400);
}
