//! Le relais devant un faux Docker (socket Unix) : ce qui passe arrive tel
//! quel, ce qui est refusé n'arrive jamais.

use std::sync::{Arc, Mutex};

use axum::{Router, extract::Request, response::IntoResponse};
use enginex_dockergate::{Config, router};
use serde_json::{Value, json};

type Seen = Arc<Mutex<Vec<String>>>;

async fn fake_docker(dir: &std::path::Path, seen: Seen) -> std::path::PathBuf {
    let sock = dir.join("docker.sock");
    let l = tokio::net::UnixListener::bind(&sock).unwrap();
    let app = Router::new().fallback(move |req: Request| {
        let seen = seen.clone();
        async move {
            let line = format!("{} {}", req.method(), req.uri());
            seen.lock().unwrap().push(line);
            let path = req.uri().path().to_string();
            if path.ends_with("/containers/enginex/json") || path.ends_with("/containers/abcdef012345/json") {
                return axum::Json(json!({
                    "Id": format!("abcdef012345{}", "0".repeat(52)),
                    "Config": {"Hostname": "abcdef012345"},
                    "Mounts": [{"Destination": "/data", "Source": "/mnt/user/appdata/enginex"}],
                }))
                .into_response();
            }
            if path.ends_with("/containers/create") {
                let b = axum::body::to_bytes(req.into_body(), 1 << 20).await.unwrap();
                let v: Value = serde_json::from_slice(&b).unwrap();
                return (
                    axum::http::StatusCode::CREATED,
                    axum::Json(json!({"Id": "c1", "image": v["Image"]})),
                )
                    .into_response();
            }
            axum::Json(json!({"ok": true})).into_response()
        }
    });
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    sock
}

async fn gate(sock: std::path::PathBuf) -> String {
    let cfg = Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        socket: sock,
        host_data: None,
        app: "enginex".into(),
        data_dest: "/data".into(),
        images: vec!["ghcr.io/r0m1k3/enginex-devbox:latest".into()],
        networks: vec!["enginex-sandbox".into()],
    };
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, router(cfg)).await.unwrap() });
    format!("http://{addr}")
}

fn spec() -> Value {
    let p = format!(
        "{}/../sandbox/tests/fixtures/container-spec.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

#[tokio::test]
async fn sandboxes_pass_and_the_rest_never_reaches_docker() {
    let dir = tempfile::tempdir().unwrap();
    let seen: Seen = Default::default();
    let base = gate(fake_docker(dir.path(), seen.clone()).await).await;
    let http = reqwest::Client::new();
    let create = |name: &'static str, body: Value| {
        let (http, base) = (http.clone(), base.clone());
        async move {
            http.post(format!("{base}/v1.47/containers/create?name={name}"))
                .json(&body)
                .send()
                .await
                .unwrap()
        }
    };

    // La spec réelle d'une sandbox : créée (dossier de données découvert
    // dans les montages du conteneur d'EngineX).
    let r = create("enginex-sbx-01234567", spec()).await;
    assert_eq!(r.status(), 201);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["image"], "ghcr.io/r0m1k3/enginex-devbox:latest");

    // Un conteneur privilégié, ou qui monte la racine : refusé avec la raison.
    let mut bad = spec();
    bad["HostConfig"]["Privileged"] = json!(true);
    let r = create("enginex-sbx-01234567", bad).await;
    assert_eq!(r.status(), 403);
    let v: Value = r.json().await.unwrap();
    assert!(v["message"].as_str().unwrap().contains("privilégié"), "{v}");
    let mut bad = spec();
    bad["HostConfig"]["Binds"] = json!(["/:/host:rw"]);
    assert_eq!(create("enginex-sbx-01234567", bad).await.status(), 403);

    // EngineX s'inspecte par son hostname ; un autre conteneur de l'hôte non.
    let get = |path: &'static str| {
        let (http, base) = (http.clone(), base.clone());
        async move {
            http.get(format!("{base}{path}"))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        }
    };
    assert_eq!(get("/v1.47/containers/abcdef012345/json").await, 200);
    assert_eq!(get("/v1.47/containers/enginex-sbx-01234567/json").await, 200);
    assert_eq!(get("/v1.47/containers/unraid-vm/json").await, 403);
    assert_eq!(get("/v1.47/containers/json?all=true").await, 403);
    assert_eq!(get("/v1.47/info").await, 403);
    let r = http
        .post(format!("{base}/v1.47/containers/enginex-sbx-01234567/exec"))
        .json(&json!({"Cmd": ["id"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let r = http
        .delete(format!("{base}/v1.47/containers/unraid-vm?force=true"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);

    let seen = seen.lock().unwrap().clone();
    let all = seen.join("\n");
    assert!(
        all.contains("POST /v1.47/containers/create?name=enginex-sbx-01234567"),
        "{all}"
    );
    assert_eq!(
        seen.iter().filter(|l| l.contains("containers/create")).count(),
        1,
        "{all}"
    );
    for never in ["unraid-vm", "/info", "/exec", "all=true"] {
        assert!(!all.contains(never), "{never} est arrivé à Docker :\n{all}");
    }
}
