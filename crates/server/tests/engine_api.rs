//! Parcours complet de l'étape 2 avec le faux llama-server, un faux Hugging
//! Face et un faux registre : téléchargement, preset auto, activation,
//! installation d'une version, bascule, retour arrière et retour automatique.

mod common;

use axum::http::StatusCode;
use common::{REPO, VISION, env, env_with, publish};
use serde_json::{Value, json};

fn engine_state(v: &Value) -> &str {
    v["state"]["state"].as_str().unwrap_or("")
}

#[tokio::test]
async fn models_presets_engine_and_versions() {
    let e = env().await;

    // Recherche et fiche du dépôt.
    let r = e.get("/api/hf/search?q=qwen").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body[0]["repo"], REPO);
    let r = e.get(&format!("/api/hf/repo?repo={REPO}")).await;
    assert_eq!(r.body["groups"][0]["quant"], "Q8_0", "{}", r.text);
    assert_eq!(e.get("/api/hf/repo?repo=../x").await.status, StatusCode::BAD_REQUEST);
    let r = e
        .get(&format!("/api/hf/fit?repo={REPO}&file=Qwen3-0.6B-Q8_0.gguf&ctx=32768"))
        .await;
    assert_eq!(r.body["report"]["verdict"], "unknown", "{}", r.text);
    assert_eq!(r.body["meta"]["block_count"], 28);

    // Téléchargement jusqu'au bout, puis doublon refusé.
    let r = e
        .send("POST", "/api/downloads", json!({"repo": REPO, "quant": "Q8_0"}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    e.until("/api/downloads", |v| v[0]["state"] == "done").await;
    assert!(
        e.dir
            .path()
            .join("models")
            .join(REPO)
            .join("Qwen3-0.6B-Q8_0.gguf")
            .is_file()
    );
    let r = e
        .send("POST", "/api/downloads", json!({"repo": REPO, "quant": "Q8_0"}))
        .await;
    assert_eq!(
        (r.status, r.body["error"].as_str()),
        (StatusCode::CONFLICT, Some("already_downloaded"))
    );

    // Modèle local et preset auto avec ses sources.
    let models = e.get("/api/models").await.body;
    let model_id = models[0]["id"].as_i64().unwrap();
    assert_eq!(models[0]["meta"]["arch"], "qwen3");
    let presets = e.get("/api/presets").await.body;
    let p = &presets[0];
    let id = p["id"].as_i64().unwrap();
    assert_eq!(p["settings"]["ctx"], 40960, "contexte borné par le GGUF");
    assert!(p["settings"]["sampling"]["temperature"].is_number(), "{p}");
    let src = p["sources"]["origins"]["temperature"]["source"].as_str().unwrap();
    assert_ne!(src, "defaut", "{p}");

    // Activation → prêt, sondes faites.
    let r = e.send("POST", &format!("/api/presets/{id}/activate"), json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["started"], true, "{}", r.text);
    assert!(r.body["fit"].is_object(), "{}", r.text);
    let v = e
        .until("/api/engine/versions", |v| {
            v["job"]["kind"] == "activate" && v["job"]["finished"] == true
        })
        .await;
    assert_eq!(v["job"]["step"], "done", "{v}");
    let v = e
        .until("/api/engine", |v| engine_state(v) == "ready" && v["tools_ok"] == true)
        .await;
    assert_eq!(v["n_ctx"], 40960);
    assert_eq!(v["origin"], "image");
    assert_eq!(v["preset_id"], id);

    // Modifier l'échantillonnage seul ne recharge pas ; le contexte, si.
    let mut s = p["settings"].clone();
    s["sampling"]["temperature"] = json!(0.3);
    let r = e
        .send(
            "PUT",
            &format!("/api/presets/{id}"),
            json!({"name": "Qwen", "settings": s}),
        )
        .await;
    assert_eq!(r.body, json!({"reload_needed": false}), "{}", r.text);
    s["ctx"] = json!(8192);
    let r = e
        .send(
            "PUT",
            &format!("/api/presets/{id}"),
            json!({"name": "Qwen", "settings": s}),
        )
        .await;
    assert_eq!(r.body, json!({"reload_needed": true}));

    // Le modèle du preset actif ne se supprime pas.
    let r = e.send("DELETE", &format!("/api/models/{model_id}"), json!({})).await;
    assert_eq!(
        (r.status, r.body["error"].as_str()),
        (StatusCode::CONFLICT, Some("model_in_use"))
    );

    // Installation d'une version publiée → bascule et relance.
    publish(&e.reg, "b12500", "");
    let r = e.send("POST", "/api/engine/versions/check", json!({})).await;
    assert_eq!(r.body["tag"], "server-cuda-b12500", "{}", r.text);
    let r = e.send("POST", "/api/engine/versions/install", json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let v = e.until("/api/engine/versions", |v| v["job"]["finished"] == true).await;
    assert_eq!(v["job"]["step"], "done", "{v}");
    assert_eq!(v["active"], "server-cuda-b12500");
    assert_eq!(v["previous"], "image");
    let v = e.until("/api/engine", |v| engine_state(v) == "ready").await;
    assert_eq!(v["origin"], "active");
    assert_eq!(v["n_ctx"], 8192);
    let r = e
        .send("DELETE", "/api/engine/versions/server-cuda-b12500", json!({}))
        .await;
    assert_eq!(r.body["error"], "engine_in_use");

    // Retour à la précédente : les deux s'échangent.
    let r = e.send("POST", "/api/engine/versions/rollback", json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let v = e
        .until("/api/engine/versions", |v| {
            v["job"]["kind"] == "rollback" && v["job"]["finished"] == true
        })
        .await;
    assert_eq!(v["job"]["step"], "done", "{v}");
    assert_eq!(
        (v["active"].as_str(), v["previous"].as_str()),
        (Some("image"), Some("server-cuda-b12500"))
    );

    // Nouvelle version qui ne charge pas : retour automatique à l'ancienne.
    publish(&e.reg, "b12600", "FAKE_OOM=1");
    e.send("POST", "/api/engine/versions/check", json!({})).await;
    let r = e.send("POST", "/api/engine/versions/install", json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let v = e
        .until("/api/engine/versions", |v| {
            v["job"]["tag"] == "server-cuda-b12600" && v["job"]["finished"] == true
        })
        .await;
    assert_eq!(v["job"]["step"], "failed", "{v}");
    let err = v["job"]["error"].as_str().unwrap();
    assert!(err.starts_with("load_failed") && err.contains("VRAM"), "{err}");
    assert_eq!(
        (v["active"].as_str(), v["previous"].as_str()),
        (Some("image"), Some("server-cuda-b12500"))
    );
    let v = e.until("/api/engine", |v| engine_state(v) == "ready").await;
    assert_eq!(v["origin"], "image");

    // Arrêt (tâche en fond), puis suppression du preset avec son modèle.
    let r = e.send("POST", "/api/engine/stop", json!({})).await;
    assert_eq!(r.body["started"], true, "{}", r.text);
    let v = e
        .until("/api/engine/versions", |v| {
            v["job"]["kind"] == "stop" && v["job"]["finished"] == true
        })
        .await;
    assert_eq!(v["job"]["step"], "done", "{v}");
    let r = e
        .send("DELETE", &format!("/api/presets/{id}?model=true"), json!({}))
        .await;
    assert_eq!(
        (r.status, &r.body["model_kept"]),
        (StatusCode::OK, &json!(false)),
        "{}",
        r.text
    );
    assert_eq!(e.get("/api/presets").await.body, json!([]));
    assert_eq!(e.get("/api/models").await.body, json!([]));
    let r = e.send("DELETE", &format!("/api/models/{model_id}"), json!({})).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.text);
    assert!(!e.dir.path().join("models/unsloth").exists());
}

#[tokio::test]
async fn download_pause_cancel_and_tags() {
    let e = env().await;
    let r = e
        .send("POST", "/api/downloads", json!({"repo": REPO, "quant": "Q4_K_M"}))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "quant absent du dépôt");
    let r = e.send("POST", "/api/engine/versions/nimporte/use", json!({})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = e
        .send("POST", "/api/engine/versions/server-cuda-b1/use", json!({}))
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = e.send("DELETE", "/api/engine/versions/image", json!({})).await;
    assert_eq!(r.body["error"], "engine_in_use");
    let r = e.send("POST", "/api/presets/99/activate", json!({})).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    // Sans session : refusé.
    let r = common::call(&e.router, "GET", "/api/engine", None, None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn speedtest_reports_timings() {
    let e = env().await;
    let id = common::make_active_preset(&e).await;
    let r = e.send("POST", "/api/engine/speedtest", json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["gen"]["per_second"], 50.0, "{}", r.text);
    assert_eq!(r.body["prompt"]["per_second"], 500.0, "{}", r.text);
    assert_eq!(r.body["preset"]["id"], id);
    assert!(r.body["fit"].is_object(), "{}", r.text);
    assert!(r.body["log"].is_array(), "{}", r.text);
    // Bornes refusées.
    let r = e.send("POST", "/api/engine/speedtest", json!({"gen_tokens": 5})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
}

#[tokio::test]
async fn speedtest_refused_when_engine_not_ready() {
    let e = env().await;
    common::make_active_preset(&e).await;
    let r = e.send("POST", "/api/engine/stop", json!({})).await;
    assert_eq!(r.body["started"], true, "{}", r.text);
    e.until("/api/engine/versions", |v| {
        v["job"]["kind"] == "stop" && v["job"]["finished"] == true
    })
    .await;
    let r = e.send("POST", "/api/engine/speedtest", json!({})).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
    assert_eq!(r.body["error"], "engine_not_ready", "{}", r.text);
}

#[tokio::test]
async fn drivers_revision_and_trial() {
    let e = env().await;
    let a = common::make_active_preset(&e).await;
    let b = e
        .send("POST", "/api/presets", json!({"from":a,"name":"copie"}))
        .await
        .body["id"]
        .as_i64()
        .unwrap();
    let p = e.get("/api/presets").await.body;
    let settings = &p[0]["settings"];
    let path = format!("/api/presets/{b}");
    let mut edit = json!({"name":"copie","settings":settings,"revision":1,"engine":"strata","driver_options":{"strata":{"primary":0,"peer":1,"peer_pool":true}}});
    assert_eq!(e.send("PUT", &path, edit.clone()).await.status, 200);
    assert_eq!(e.send("PUT", &path, edit.clone()).await.status, 409);
    for action in ["load", "try", "default"] {
        assert_eq!(e.send("POST", &format!("{path}/{action}"), json!({})).await.status, 400)
    }
    assert_eq!(e.get("/api/engine").await.body["loaded"]["id"], a);
    edit["revision"] = json!(2);
    edit["engine"] = json!("llama.cpp");
    edit.as_object_mut().unwrap().remove("driver_options");
    assert_eq!(e.send("PUT", &path, edit).await.status, 200);
    let list = e.get("/api/presets").await.body;
    let copy = list.as_array().unwrap().iter().find(|p| p["id"] == b).unwrap();
    assert_eq!(copy["driver_options"]["strata"]["peer"], 1);
    assert_eq!(copy["revision"], 3);
    assert_eq!(e.send("POST", &format!("{path}/default"), json!({})).await.status, 200);
    assert_eq!(e.get("/api/engine").await.body["loaded"]["id"], a);
    assert_eq!(e.send("POST", &format!("{path}/try"), json!({})).await.status, 200);
    let trials = e.until("/api/engine/trials", |v| v[0]["status"] != "running").await;
    assert_eq!(trials[0]["status"], "done", "{trials}");
    assert_eq!(trials[0]["result"]["n_ctx"], settings["ctx"]);
    assert_eq!(trials[0]["result"]["tools_ok"], true);
    assert_eq!(e.get("/api/engine").await.body["loaded"]["id"], a);
    assert_eq!(enginex_server::presets::default_id(&e.state).await.unwrap(), Some(b));
}

#[tokio::test]
async fn explicit_stop_during_trial_prevents_restoration() {
    let e = env().await;
    let a = common::make_active_preset(&e).await;
    let m = e.get("/api/presets").await.body[0]["model_id"].clone();
    let added = e
        .send("POST", "/api/presets", json!({"model_id":m,"name":"nouveau"}))
        .await;
    assert_eq!(added.status, 200, "{}", added.text);
    let b = added.body["id"].as_i64().unwrap();
    assert_ne!(a, b);
    let gate = e.state.serve_gate().read().await;
    let start = e.send("POST", &format!("/api/presets/{b}/try"), json!({})).await;
    assert_eq!(start.status, 200, "{}", start.text);
    assert_eq!(e.send("POST", "/api/engine/stop", json!({})).await.status, 200);
    drop(gate);
    e.until("/api/engine/versions", |v| {
        v["job"]["kind"] == "stop" && v["job"]["finished"] == true
    })
    .await;
    assert_eq!(e.get("/api/engine").await.body["state"]["state"], "stopped");
    assert_eq!(e.get("/api/engine/trials").await.body[0]["status"], "failed");
    assert_eq!(enginex_server::presets::active_id(&e.state).await.unwrap(), None);
}

/// Démarrage avec un preset déjà enregistré, sans passer par la route /activate.
async fn boot_preset(fake_env: &str, missing: bool) -> (common::Env, i64) {
    let mut e = common::env_with(fake_env).await;
    let r = e
        .send("POST", "/api/downloads", json!({"repo": REPO, "quant": "Q8_0"}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    e.until("/api/downloads", |v| v[0]["state"] == "done").await;
    let id = e.until("/api/presets", |v| v[0]["id"].is_i64()).await[0]["id"]
        .as_i64()
        .unwrap();
    enginex_server::system::set_setting(&e.state, "preset.active", Some(&id.to_string()))
        .await
        .unwrap();
    if missing {
        std::fs::remove_file(e.state.config().models_dir.join(REPO).join("Qwen3-0.6B-Q8_0.gguf")).unwrap();
    }
    e.state = enginex_server::AppState::new(e.state.config().clone(), e.state.db().clone());
    e.router = enginex_server::app(e.state.clone()).layer(axum::extract::connect_info::MockConnectInfo(
        std::net::SocketAddr::from(([10, 0, 0, 1], 1234)),
    ));
    enginex_server::engine_api::boot(&e.state).await.unwrap();
    (e, id)
}

#[tokio::test]
async fn boot_reports_loaded_preset_as_done() {
    let (e, id) = boot_preset("FAKE_LOAD_MS=500", false).await;
    let v = e.until("/api/engine/versions", |v| v["job"]["finished"] == true).await;
    let engine = e.get("/api/engine").await.body;
    assert_eq!(engine_state(&engine), "ready");
    assert_eq!(engine["preset_id"], id);
    assert_eq!(v["job"]["tag"], id.to_string());
    assert_eq!(v["job"]["step"], "done", "{v}");
    assert!(v["job"]["error"].is_null());
    e.state.supervisor().stop(false).await;
}

#[tokio::test]
async fn boot_keeps_actual_load_failure() {
    let (e, _) = boot_preset("FAKE_OOM=1", false).await;
    let v = e.until("/api/engine/versions", |v| v["job"]["finished"] == true).await;
    assert_eq!(v["job"]["step"], "failed");
    assert_eq!(v["job"]["error"], "VRAM insuffisante");
}

#[tokio::test]
async fn boot_reports_missing_model_before_launch() {
    let (e, _) = boot_preset("", true).await;
    let v = e.until("/api/engine/versions", |v| v["job"]["finished"] == true).await;
    assert_eq!(v["job"]["step"], "failed");
    assert!(v["job"]["error"].as_str().unwrap().contains("absent"), "{v}");
}

#[tokio::test]
async fn unusable_drivers_cannot_replace_the_loaded_or_default_preset() {
    let e = env().await;
    let a = common::make_active_preset(&e).await;
    let b = e
        .send("POST", "/api/presets", json!({"from":a,"name":"défaut"}))
        .await
        .body["id"]
        .as_i64()
        .unwrap();
    assert_eq!(
        e.send("POST", &format!("/api/presets/{b}/default"), json!({}))
            .await
            .status,
        200
    );
    let list = e.get("/api/presets").await.body;
    for p in list.as_array().unwrap() {
        let path = format!("/api/presets/{}", p["id"]);
        for engine in ["strata", "ik_llama.cpp", "maxwell", "qengine"] {
            let edit = json!({"name":p["name"],"settings":p["settings"],"engine":engine,"revision":p["revision"]});
            assert_eq!(e.send("PUT", &path, edit).await.status, 400, "{engine} {path}");
        }
    }
    assert_eq!(e.get("/api/presets").await.body, list);
}

#[tokio::test]
async fn trial_retries_one_transient_oom_while_restoring() {
    let dir = tempfile::tempdir().unwrap();
    let count = dir.path().join("starts");
    let script = format!(
        r#"case " $* " in
 *" --port "*) echo start >> '{0}'
 if [ "$(wc -l < '{0}')" = 3 ]; then
   echo "CUDA error: out of memory" >&2
   i=0
   while [ "$i" -lt 40 ]; do echo "libggml-cuda.so frame $i" >&2; i=$((i+1)); done
   exit 1
 fi ;;
 esac;
 "#,
        count.display()
    );
    let e = common::env_with(&script).await;
    let id = common::make_active_preset(&e).await;
    let copy = e
        .send("POST", "/api/presets", json!({"from":id,"name":"copie"}))
        .await
        .body["id"]
        .as_i64()
        .unwrap();
    assert_eq!(
        e.send("POST", &format!("/api/presets/{copy}/try"), json!({}))
            .await
            .status,
        200
    );
    let trials = e.until("/api/engine/trials", |v| v[0]["status"] != "running").await;
    assert_eq!(trials[0]["status"], "done", "{trials}");
    assert_eq!(std::fs::read_to_string(count).unwrap().lines().count(), 4);
    assert_eq!(e.get("/api/engine").await.body["loaded"]["id"], id);
}

#[tokio::test]
async fn failed_restoration_keeps_candidate_measurements_without_qualifying() {
    let dir = tempfile::tempdir().unwrap();
    let count = dir.path().join("starts");
    let script = format!(
        r#"case " $* " in
 *" --port "*) echo start >> '{0}'
 if [ "$(wc -l < '{0}')" = 3 ]; then echo "failed to load model" >&2; exit 1; fi ;;
 esac;
 "#,
        count.display()
    );
    let e = common::env_with(&script).await;
    let id = common::make_active_preset(&e).await;
    let copy = e
        .send("POST", "/api/presets", json!({"from":id,"name":"copie"}))
        .await
        .body["id"]
        .as_i64()
        .unwrap();
    assert_eq!(
        e.send("POST", &format!("/api/presets/{copy}/try"), json!({}))
            .await
            .status,
        200
    );
    let trials = e.until("/api/engine/trials", |v| v[0]["status"] != "running").await;
    assert_eq!(trials[0]["status"], "failed", "{trials}");
    assert!(trials[0]["error"].as_str().unwrap().contains("Impossible de rétablir"));
    assert!(trials[0]["result"]["load_ms"].is_number());
}

/// Installe le petit modèle de test et lance son chargement.
async fn start_loading(e: &common::Env) {
    let model = json!({"repo": REPO, "quant": "Q8_0"});
    assert_eq!(e.send("POST", "/api/downloads", model).await.status, StatusCode::OK);
    let id = e.until("/api/presets", |v| v[0]["id"].is_i64()).await[0]["id"].clone();
    let load = e.send("POST", &format!("/api/presets/{id}/activate"), json!({})).await;
    assert_eq!(load.status, StatusCode::OK, "{}", load.text);
    e.until("/api/engine", |v| v["state"]["state"] == "starting").await;
}

/// Installer Agent-Venus prépare d'abord QEngine : pendant le chargement d'un
/// modèle, l'installation attend le moteur au lieu d'échouer.
#[tokio::test]
async fn venus_install_waits_for_a_loading_model() {
    let e = env_with("FAKE_LOAD_MS=4000").await;
    // Ligne posée en base : l'API exigerait 46 Go libres sur la machine de test.
    let repo = "Stableapy/Agent-Venus-35BA3B-KF4-QEngine";
    let info = e.get(&format!("/api/hf/repo?repo={repo}")).await.body;
    let row: i64 = sqlx::query_scalar(
        "INSERT INTO downloads(repo,files,total_bytes,state,created_at,updated_at) VALUES(?,?,1,'paused',1,1) RETURNING id",
    )
    .bind(repo)
    .bind(info["groups"][0]["files"].to_string())
    .fetch_one(e.state.db())
    .await
    .unwrap();
    start_loading(&e).await;
    let path = format!("/api/downloads/{row}");
    let go = e.send("POST", &format!("{path}/resume"), json!({})).await;
    assert_eq!(go.status, StatusCode::OK, "{}", go.text);
    let mine = |v: &serde_json::Value| v.as_array().unwrap().iter().find(|d| d["id"] == row).unwrap().clone();
    e.until("/api/downloads", |v| mine(v)["state"] != "queued").await;
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    let d = mine(&e.get("/api/downloads").await.body);
    assert_eq!(d["state"], "running", "{d}");
    // La pause reste possible pendant l'attente, sans gêner le chargement.
    assert_eq!(
        e.send("POST", &format!("{path}/pause"), json!({})).await.status,
        StatusCode::OK
    );
    e.until("/api/engine", |v| v["state"]["state"] == "ready").await;
    let d = mine(&e.get("/api/downloads").await.body);
    assert_eq!(
        (&d["state"], &d["error"]),
        (&json!("paused"), &serde_json::Value::Null),
        "{d}"
    );
}

/// Un modèle qui se charge lit son disque en continu : un téléchargement vers
/// ce disque attend la fin du chargement, puis reprend seul.
#[tokio::test]
async fn download_yields_the_disk_to_a_loading_model() {
    let e = env_with("FAKE_LOAD_MS=3000").await;
    start_loading(&e).await;

    let second = json!({"repo": VISION, "quant": "Q8_0", "mmproj": "mmproj-test.gguf"});
    assert_eq!(e.send("POST", "/api/downloads", second).await.status, StatusCode::OK);
    let d = e.until("/api/downloads", |v| v[0]["held"] == true).await;
    assert_eq!(d[0]["state"], "running");
    assert_eq!(d[0]["received_bytes"], 0);
    assert_eq!(e.get("/api/engine").await.body["state"]["state"], "starting");

    let d = e.until("/api/downloads", |v| v[0]["state"] == "done").await;
    assert_eq!(d[0]["held"], false);
    assert_eq!(e.get("/api/engine").await.body["state"]["state"], "ready");
}
