//! Emplacements des modèles : téléchargement vers un autre disque, lancement
//! depuis ce disque, déplacement, disque absent sans perte.

mod common;

use axum::http::StatusCode;
use common::{Env, REPO, env};
use enginex_server::stores;
use serde_json::{Value, json};

fn ssd(e: &Env) -> std::path::PathBuf {
    e.dir.path().join("stores/ssd")
}

async fn model(e: &Env) -> Value {
    e.get("/api/models").await.body[0].clone()
}

async fn download(e: &Env, body: Value) {
    let r = e.send("POST", "/api/downloads", body).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    e.until("/api/downloads", |v| v[0]["state"] == "done").await;
}

#[tokio::test]
async fn download_to_store_launch_and_move() {
    let e = env().await;
    std::fs::create_dir_all(ssd(&e)).unwrap();
    let ssd_id = ssd(&e).to_string_lossy().into_owned();
    let main_id = e.state.config().models_dir.to_string_lossy().into_owned();

    let v = e.get("/api/stores").await.body;
    let ids: Vec<&str> = v["stores"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [main_id.as_str(), ssd_id.as_str()]);
    assert_eq!(v["stores"][0]["default"], true);

    // Emplacement inconnu refusé, puis SSD par défaut.
    let r = e.send("PUT", "/api/stores/default", json!({"store": "/etc"})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    let r = e.send("PUT", "/api/stores/default", json!({"store": ssd_id})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(e.get("/api/stores").await.body["stores"][1]["default"], true);
    // Poids de QEngine : sur ce disque, sauf s'ils n'y tiennent pas.
    assert_eq!(stores::roomy(&e.state, 1).await, ssd(&e));
    assert_eq!(stores::roomy(&e.state, u64::MAX / 4).await, e.state.config().models_dir);

    download(&e, json!({"repo": REPO, "quant": "Q8_0"})).await;
    let m = model(&e).await;
    assert_eq!(m["store"], ssd_id.as_str());
    assert_eq!(m["available"], true);
    let file = m["file"].as_str().unwrap().to_string();
    assert!(ssd(&e).join(REPO).join(&file).is_file());
    assert!(!e.state.config().models_dir.join(REPO).join(&file).exists());
    let v = e.get("/api/stores").await.body;
    assert_eq!(v["stores"][1]["models"], 1);

    // Lancement depuis le SSD.
    let pid = e.until("/api/presets", |v| v[0]["id"].is_i64()).await[0]["id"]
        .as_i64()
        .unwrap();
    let r = e.send("POST", &format!("/api/presets/{pid}/activate"), json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    e.until("/api/engine", |v| v["state"]["state"] == "ready").await;

    // Modèle chargé : pas de déplacement.
    let id = m["id"].as_i64().unwrap();
    let r = e
        .send("POST", &format!("/api/models/{id}/move"), json!({"store": main_id}))
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
    assert!(e.get("/api/stores").await.body["job"].is_null());

    let r = e.send("POST", "/api/engine/stop", json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    e.until("/api/engine", |v| v["state"]["state"] == "stopped").await;
    e.until("/api/engine/versions", |v| v["job"]["finished"] == true).await;

    // Même emplacement refusé ; vers /models accepté.
    let r = e
        .send("POST", &format!("/api/models/{id}/move"), json!({"store": ssd_id}))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    let r = e
        .send("POST", &format!("/api/models/{id}/move"), json!({"store": main_id}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let main = main_id.clone();
    e.until("/api/models", move |v| {
        v[0]["store"] == main.as_str() && v[0]["moving"] == false
    })
    .await;
    assert!(e.state.config().models_dir.join(REPO).join(&file).is_file());
    assert!(!ssd(&e).join(REPO).join(&file).exists());
    assert!(!ssd(&e).join(REPO).exists(), "dossiers vides retirés");
    assert_eq!(model(&e).await["available"], true);

    // Relancé depuis /models.
    let r = e.send("POST", &format!("/api/presets/{pid}/activate"), json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    e.until("/api/engine", |v| v["state"]["state"] == "ready").await;
}

#[tokio::test]
async fn missing_store_keeps_everything() {
    let e = env().await;
    std::fs::create_dir_all(ssd(&e)).unwrap();
    let ssd_id = ssd(&e).to_string_lossy().into_owned();
    download(&e, json!({"repo": REPO, "quant": "Q8_0", "store": ssd_id})).await;
    let m = model(&e).await;
    assert_eq!(m["store"], ssd_id.as_str());
    let file = m["file"].as_str().unwrap().to_string();
    let r = e.send("PUT", "/api/stores/default", json!({"store": ssd_id})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);

    // Disque « démonté ».
    let off = e.dir.path().join("off");
    std::fs::rename(ssd(&e), &off).unwrap();
    let m = model(&e).await;
    assert_eq!(m["available"], false);
    let v = e.get("/api/stores").await.body;
    assert_eq!(v["missing_default"], ssd_id.as_str());
    assert_eq!(v["stores"].as_array().unwrap().len(), 1);

    let id = m["id"].as_i64().unwrap();
    let r = e.send("DELETE", &format!("/api/models/{id}"), json!({})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    let r = e
        .send(
            "POST",
            "/api/downloads",
            json!({"repo": "test/vision", "quant": "Q8_0"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    assert!(r.text.contains("Emplacement absent"), "{}", r.text);

    // Redémarrage : le ménage des `.part` ne touche pas un disque absent.
    enginex_server::models::boot(&e.state).await.unwrap();
    std::fs::rename(&off, ssd(&e)).unwrap();
    assert!(ssd(&e).join(REPO).join(&file).is_file());
    assert_eq!(model(&e).await["available"], true);
}

#[tokio::test]
async fn audit_projecteur_partage() {
    let e = env().await;
    for q in ["Q8_0", "Q4_0"] {
        download(&e, json!({"repo":common::VISION,"quant":q,"mmproj":"mmproj-test.gguf"})).await;
    }
    let models = e.get("/api/models").await.body;
    assert_eq!(models.as_array().unwrap().len(), 2);
    let p = e
        .state
        .config()
        .models_dir
        .join(common::VISION)
        .join("mmproj-test.gguf");
    assert!(p.is_file());
    let id = models[0]["id"].as_i64().unwrap();
    let r = e.send("DELETE", &format!("/api/models/{id}"), json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(e.get("/api/models").await.body.as_array().unwrap().len(), 1);
    assert!(p.is_file(), "le projecteur du modèle restant a disparu");
    let last = models[1]["id"].as_i64().unwrap();
    assert_eq!(
        e.send("DELETE", &format!("/api/models/{last}"), json!({})).await.status,
        StatusCode::OK
    );
    assert!(!p.exists());
}

#[tokio::test]
async fn audit_reservation_moteur() {
    let e = env().await;
    download(&e, json!({"repo":REPO,"quant":"Q8_0"})).await;
    let id = e.until("/api/presets", |v| v[0]["id"].is_i64()).await[0]["id"]
        .as_i64()
        .unwrap();
    sqlx::query("CREATE TRIGGER refus BEFORE INSERT ON settings WHEN NEW.key = 'preset.default' BEGIN SELECT RAISE(FAIL,'simulation'); END").execute(e.state.db()).await.unwrap();
    let r = e.send("POST", &format!("/api/presets/{id}/activate"), json!({})).await;
    assert!(r.status.is_server_error(), "{}", r.status);
    sqlx::query("DROP TRIGGER refus").execute(e.state.db()).await.unwrap();
    let r = e.send("POST", "/api/engine/stop", json!({})).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "arrêt refusé après rétablissement SQL {}",
        r.text
    );
}

#[tokio::test]
async fn audit_creation_tester() {
    let e = env().await;
    common::make_active_preset(&e).await;
    sqlx::query("CREATE TRIGGER refus BEFORE INSERT ON bench_cases BEGIN SELECT RAISE(FAIL,'simulation'); END")
        .execute(e.state.db())
        .await
        .unwrap();
    let r = e.send("POST", "/api/bench/runs", json!({"cases":["bugfix"]})).await;
    assert!(r.status.is_server_error(), "{}", r.status);
    sqlx::query("DROP TRIGGER refus").execute(e.state.db()).await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM bench_runs WHERE status='running'")
        .fetch_one(e.state.db())
        .await
        .unwrap();
    assert_eq!(n, 0, "série déclarée active sans tâche");
}
#[tokio::test]
async fn audit_charge_historique() {
    let e = env().await;
    for n in [200, 10000] {
        let sid = common::new_session(&e, "auto").await;
        sqlx::query("WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<?) INSERT INTO chat_turns (session_id,id,status,started_at) SELECT ?,cast(i as text),'completed',i FROM seq").bind(n).bind(&sid).execute(e.state.db()).await.unwrap();
        sqlx::query("INSERT INTO chat_items (session_id,turn_id,item_id,seq,kind,data) SELECT session_id,id,id,started_at,'agentMessage','{}' FROM chat_turns WHERE session_id=?").bind(&sid).execute(e.state.db()).await.unwrap();
        let mut times = vec![];
        for i in 0..6 {
            let start = std::time::Instant::now();
            let r = e.get(&format!("/api/sessions/{sid}")).await;
            let ms = start.elapsed().as_millis();
            assert_eq!(r.status, StatusCode::OK);
            assert_eq!(r.body["turns"].as_array().unwrap().len(), 200);
            assert!(r.text.len() < 100_000);
            if i == 0 {
                println!(
                    "tours={n} octets={} tours_retournes={} elements={}",
                    r.text.len(),
                    r.body["turns"].as_array().unwrap().len(),
                    r.body["items"].as_array().unwrap().len()
                );
            } else {
                times.push(ms);
            }
        }
        times.sort();
        println!("tours={n} temps_ms={times:?} mediane_ms={}", times[2]);
    }
}
