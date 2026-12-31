//! Réseau local coupé : une sandbox qui le demande n'est annoncée démarrée
//! qu'une fois la coupure faite, et ne reste jamais ouverte après un échec.

mod common;

use common::{Seen, fake_docker, gate};
use serde_json::{Value, json};

const START: &str = "/v1.47/containers/enginex-sbx-01234567/start";
/// Dossier de données : lu dans les montages du conteneur d'EngineX.
const APP: &str = r#"{"Id":"a","Config":{"Hostname":"a"},"Mounts":[{"Destination":"/data","Source":"/d"}]}"#;

/// Une sandbox en marche qui demande la coupure ; le conteneur qui coupe finit avec `code`.
fn docker(path: &str, code: i64, running: bool) -> (u16, Value) {
    match path.trim_start_matches("/v1.47") {
        "/containers/enginex/json" => (200, serde_json::from_str(APP).unwrap()),
        "/containers/enginex-sbx-01234567/json" => {
            let labels = json!({"enginex.lan": "cut", "enginex.lan-allow": "192.168.1.20:5432,nas.lan"});
            let state = json!({"Running": running});
            (200, json!({"Id": "f00d", "Config": {"Labels": labels}, "State": state}))
        }
        "/containers/enginex-cut-01234567/wait" => (200, json!({"StatusCode": code})),
        "/containers/enginex-cut-01234567/logs" => (200, json!("Internet ne passe plus")),
        p if p == format!("/containers/{}/json", hostname()) => (200, json!({"Image": "sha256:relais"})),
        p if p.ends_with("/json") => (404, json!({"message": "No such container"})),
        _ => (200, json!({})),
    }
}

fn hostname() -> String {
    std::fs::read_to_string("/etc/hostname").unwrap().trim().to_string()
}

async fn start(base: &str) -> (u16, String) {
    let r = reqwest::Client::new()
        .post(format!("{base}{START}"))
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

/// Ce que Docker a reçu, sans les lectures.
fn calls(seen: &Seen) -> Vec<String> {
    let all = seen.lock().unwrap().clone();
    all.into_iter().filter(|l| !l.starts_with("GET ")).collect()
}

#[tokio::test]
async fn a_sandbox_is_started_once_its_network_is_cut() {
    let dir = tempfile::tempdir().unwrap();
    let seen: Seen = Default::default();
    let sock = fake_docker(dir.path(), seen.clone(), |_, p, _| docker(p, 0, true));
    let base = gate(sock, None).await;
    assert_eq!(start(&base).await.0, 200);

    let calls = calls(&seen);
    let short: Vec<&str> = calls.iter().map(|l| l.split(" {").next().unwrap().trim()).collect();
    assert_eq!(
        short,
        [
            "POST /v1.47/containers/enginex-sbx-01234567/start",
            "DELETE /containers/enginex-cut-01234567?force=true",
            "POST /containers/create?name=enginex-cut-01234567",
            "POST /containers/enginex-cut-01234567/start",
            "POST /containers/enginex-cut-01234567/wait",
            "DELETE /containers/enginex-cut-01234567?force=true",
        ]
    );
    // Seule capacité : NET_ADMIN, dans le réseau de la sandbox. Aucun montage.
    let spec: Value = serde_json::from_str(calls[2].splitn(3, ' ').nth(2).unwrap()).unwrap();
    assert_eq!(
        spec,
        json!({
            "Image": "sha256:relais",
            "User": "0:0",
            "Entrypoint": ["/usr/local/bin/enginex", "lan-cut"],
            "Cmd": ["192.168.1.20:5432", "nas.lan"],
            "Env": ["NVIDIA_VISIBLE_DEVICES=void"],
            "Tty": true,
            "HostConfig": {
                "NetworkMode": "container:f00d",
                "CapDrop": ["ALL"],
                "CapAdd": ["NET_ADMIN"],
                "SecurityOpt": ["no-new-privileges:true"],
                "ReadonlyRootfs": true,
                "PidsLimit": 256,
                "Memory": 268_435_456,
                "MemorySwap": 268_435_456,
            },
        })
    );
}

#[tokio::test]
async fn a_sandbox_is_killed_when_the_cut_fails() {
    let dir = tempfile::tempdir().unwrap();
    let seen: Seen = Default::default();
    let sock = fake_docker(dir.path(), seen.clone(), |_, p, _| docker(p, 137, true));
    let (status, text) = start(&gate(sock, None).await).await;
    assert_eq!(status, 500);
    // La raison, le code (un conteneur tué n'a pas de journal) et le réglage à changer.
    for said in [
        "Paramètres → Sessions → Réseau local",
        "code 137",
        "Internet ne passe plus",
    ] {
        assert!(text.contains(said), "{text}");
    }
    let last = calls(&seen).pop().unwrap();
    assert!(last.starts_with("POST /containers/enginex-sbx-01234567/kill"), "{last}");

    // Image du relais inconnue : rien ne démarre.
    let dir = tempfile::tempdir().unwrap();
    let seen: Seen = Default::default();
    let sock = fake_docker(dir.path(), seen.clone(), |_, p, _| match p {
        p if p.contains("enginex-sbx") || p.contains("/enginex/") => docker(p, 0, true),
        _ => (404, json!({"message": "No such container"})),
    });
    let base = gate(sock, None).await;
    let (status, text) = start(&base).await;
    assert_eq!(status, 500);
    assert!(text.contains("ENGINEX_GATE_IMAGE"), "{text}");
    assert_eq!(calls(&seen), Vec::<String>::new());
    let r = reqwest::get(format!("{base}/enginex/lan")).await.unwrap();
    assert_eq!(r.status(), 500);
}

/// Une sandbox qui s'est arrêtée d'elle-même : EngineX lit son journal, comme d'habitude.
#[tokio::test]
async fn a_sandbox_that_stopped_by_itself_keeps_its_own_error() {
    let dir = tempfile::tempdir().unwrap();
    let seen: Seen = Default::default();
    let sock = fake_docker(dir.path(), seen.clone(), |_, p, _| docker(p, 1, false));
    assert_eq!(start(&gate(sock, None).await).await.0, 200);
    assert!(!calls(&seen).iter().any(|l| l.contains("/kill")));
}

#[tokio::test]
async fn enginex_can_ask_whether_the_relay_cuts() {
    let dir = tempfile::tempdir().unwrap();
    let sock = fake_docker(dir.path(), Default::default(), |_, p, _| docker(p, 0, true));
    let base = gate(sock, Some("enginex-gate:ci")).await;
    let r = reqwest::get(format!("{base}/enginex/lan")).await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"cut": true}));
}

/// Sans l'étiquette (réseau local ouvert, conteneurs d'aide, EngineX plus ancien) : rien de plus.
#[tokio::test]
async fn an_open_sandbox_is_only_started() {
    let dir = tempfile::tempdir().unwrap();
    let seen: Seen = Default::default();
    let sock = fake_docker(dir.path(), seen.clone(), |_, p, _| match p {
        "/containers/enginex/json" => docker(p, 0, true),
        _ => (
            200,
            json!({"Id": "f00d", "Config": {"Labels": {"enginex.session": "s"}}}),
        ),
    });
    assert_eq!(start(&gate(sock, None).await).await.0, 200);
    assert_eq!(calls(&seen), [format!("POST {START} ")]);
}
