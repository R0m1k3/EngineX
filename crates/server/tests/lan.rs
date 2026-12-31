//! Réseau local coupé aux sandboxes : réglage, adresses gardées ouvertes,
//! relais Docker trop ancien pour couper.

mod common;

use std::sync::{
    Arc,
    atomic::{AtomicU16, Ordering},
};

use axum::{Router, extract::Request, http::StatusCode, response::IntoResponse};
use common::*;
use enginex_server::{config::SandboxBackend, lan, mcp_servers::Server};
use serde_json::{Value, json};

const SETTINGS: &str = "/api/settings/sessions";

#[tokio::test]
async fn the_local_network_is_cut_by_default_and_addresses_are_checked() {
    let e = env().await;
    let s = e.get(SETTINGS).await.body;
    assert_eq!((&s["lan_cut"], &s["lan_allow"]), (&json!(true), &json!([])));

    let list = json!([" 192.168.1.20:5432 ", "", "nas.lan", "nas.lan", "192.168.2.0/24"]);
    let r = e.send("PUT", SETTINGS, json!({"lan_allow": list})).await;
    let kept = json!(["192.168.1.20:5432", "nas.lan", "192.168.2.0/24"]);
    assert_eq!(r.body["lan_allow"], kept, "{}", r.text);

    for bad in ["http://nas.lan", "nas lan", "300.1.1.1", "nas,lan", "0.0.0.0/0"] {
        let body = json!({"lan_cut": false, "lan_allow": ["nas.lan", bad]});
        let r = e.send("PUT", SETTINGS, body).await;
        assert!(r.status.is_client_error(), "« {bad} » : {}", r.text);
        assert!(r.text.contains(bad), "{}", r.text);
    }
    let many: Vec<String> = (0..65).map(|i| format!("nas{i}.lan")).collect();
    let r = e.send("PUT", SETTINGS, json!({"lan_allow": many})).await;
    assert!(r.status.is_client_error(), "{}", r.text);
    // Un refus ne change rien, un autre réglage non plus.
    e.send("PUT", SETTINGS, json!({"max": 2})).await;
    let s = e.get(SETTINGS).await.body;
    assert_eq!((&s["lan_cut"], &s["lan_allow"]), (&json!(true), &kept));

    e.send("PUT", SETTINGS, json!({"lan_cut": false, "lan_allow": []}))
        .await;
    let s = e.get(SETTINGS).await.body;
    assert_eq!((&s["lan_cut"], &s["lan_allow"]), (&json!(false), &json!([])));
    assert_eq!(lan::plan(&e.state, &[], &[]).await, None, "ouvert : rien à demander");
}

/// Une adresse déjà donnée à EngineX pour ses sessions reste joignable, sans la redonner.
#[tokio::test]
async fn addresses_already_set_elsewhere_stay_open() {
    let e = env_cfg("", |c| c.sandbox.api_url = "http://enginex:8090/v1".into()).await;
    let r = e.send("PUT", SETTINGS, json!({"lan_allow": ["192.168.1.20"]})).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let mcp = |url: Option<&str>, args: &[&str]| Server {
        name: "maison".into(),
        url: url.map(String::from),
        command: None,
        args: args.iter().map(|a| a.to_string()).collect(),
        token_env: None,
        env_vars: Vec::new(),
    };
    let servers = [
        mcp(Some("http://homeassistant.lan:8123/api/mcp"), &[]),
        mcp(None, &["-y", "mcp-remote", "https://192.168.1.30/sse"]),
    ];
    let secrets = [
        ("GITEA_URL", "https://git.lan"),
        ("DATABASE_URL", "postgres://moi:motdepasse@192.168.1.40/base"),
        ("REDIS_URL", "redis://192.168.1.40:6380/0"),
        ("DB_HOST", "192.168.1.50"),
        ("DB_ADDR", "192.168.1.60:3306"),
        // Ni un mot de passe, ni un jeton, ni une adresse sans port connu.
        ("DB_PASSWORD", "motdepasse"),
        ("TOKEN", "ghp_abcdef"),
        ("AUTRE", "secret://jeton"),
    ]
    .map(|(k, v)| (k.to_string(), v.to_string()));
    assert_eq!(
        lan::plan(&e.state, &secrets, &servers).await.unwrap(),
        [
            "192.168.1.20",
            "enginex:8090",
            "homeassistant.lan:8123",
            "192.168.1.30:443",
            "git.lan:443",
            "192.168.1.40:5432",
            "192.168.1.40:6380",
            "192.168.1.50",
            "192.168.1.60:3306",
        ]
    );
}

/// Changer le réglage n'attend pas une nouvelle session : la sandbox repart au message suivant.
#[tokio::test]
async fn a_change_applies_to_the_next_message() {
    let (e, fake) = env_sessions(&script_with("resume", |_| {})).await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    turn(&e, &sid, "Premier").await;
    ev.until("turn_stored", |_| true).await;
    // Ici rien ne coupe (pas de Docker) : dire au modèle le contraire l'égarerait.
    let start = &fake.received("thread/start")[0]["params"];
    let told = start["developerInstructions"].as_str().unwrap();
    assert!(!told.contains("Adresses permises"), "{told}");
    let r = e.send("PUT", SETTINGS, json!({"lan_allow": ["nas.lan"]})).await;
    assert_eq!(r.status, 200, "{}", r.text);
    turn(&e, &sid, "Deuxième").await;
    ev.until("sandbox", |v| v["state"] == "restarting").await;
    let t = ev.until("turn_stored", |_| true).await;
    assert_eq!(t["turn"]["status"], "completed", "{t}");
}

/// Relais Docker : `code` à la question « sais-tu couper le réseau local ? ».
async fn relay(code: Arc<AtomicU16>) -> String {
    let app = Router::new().fallback(move |req: Request| {
        let code = StatusCode::from_u16(code.load(Ordering::SeqCst)).unwrap();
        async move {
            match req.uri().path() {
                "/enginex/cut" => (code, axum::Json(json!({"message": "dockergate : image inconnue"}))),
                _ => (StatusCode::OK, axum::Json(json!([]))),
            }
            .into_response()
        }
    });
    serve_tcp(app).await.replacen("http://", "tcp://", 1)
}

#[tokio::test]
async fn a_relay_that_cannot_cut_is_told_once() {
    let code = Arc::new(AtomicU16::new(403));
    let docker_host = relay(code.clone()).await;
    let e = env_cfg("", |c| {
        c.sandbox.backend = SandboxBackend::Docker;
        c.sandbox.docker_host = docker_host;
        c.sandbox.host_data = Some(c.data_dir.clone());
    })
    .await;
    let lan_state = async || e.get("/api/sandbox/status").await.body["lan"].clone();
    let notes = async || {
        let f = e.get("/api/feed").await.body;
        let all = f["items"].as_array().unwrap().clone();
        let lan = |n: &&Value| n["title"].as_str().unwrap().contains("Réseau local");
        all.iter().filter(lan).count()
    };

    // Relais d'avant : il refuse la question.
    assert!(!lan::relay_cuts(&e.state).await);
    assert!(!lan::relay_cuts(&e.state).await);
    let v = lan_state().await;
    assert_eq!(v["cut"], false);
    assert!(v["error"].as_str().unwrap().contains("docker-proxy"), "{v}");
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(notes().await, 1, "une seule note");

    // Mis à jour : il coupe.
    code.store(200, Ordering::SeqCst);
    assert!(lan::relay_cuts(&e.state).await);
    assert_eq!(lan_state().await, json!({"cut": true, "error": null}));

    // À jour, mais il ne peut pas (image inconnue, noyau sans XFRM) : sa raison est donnée.
    code.store(500, Ordering::SeqCst);
    assert!(!lan::relay_cuts(&e.state).await);
    assert_eq!(lan_state().await, json!({"cut": false, "error": "image inconnue"}));
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(notes().await, 2);

    // Réseau local ouvert par choix : rien à dire.
    e.send("PUT", SETTINGS, json!({"lan_cut": false})).await;
    assert_eq!(lan_state().await, json!({"cut": false, "error": null}));
}
