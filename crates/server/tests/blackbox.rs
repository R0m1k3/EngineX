//! Boîte noire : ce que faisait la machine juste avant un arrêt brutal.
mod common;
use serde_json::{Value, json};

const NOTE: &str = "s'est arrêté";

/// nvidia-smi factice : la requête du relevé, sinon celle de la page Système.
fn smi(dir: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join("nvidia-smi");
    let script = r#"#!/bin/sh
case "$1" in
  *power.draw*)
    echo "0, NVIDIA GeForce RTX 5060 Ti, 14974, 68, 171.52, 180.00, 99, 4, 8"
    echo "1, NVIDIA GeForce RTX 3060, 11085, 74, [N/A], 170.00, 100, 3, 4" ;;
  *) echo "0, NVIDIA GeForce RTX 5060 Ti, 16311, 300, 38, 620.70" ;;
esac
"#;
    std::fs::write(&p, script).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

/// Fichier laissé par l'exécution précédente.
fn left_by_previous_run(cfg: &enginex_server::config::Config, boot: &str, closed: bool) {
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    let r = json!({"boot": boot, "closed": closed, "readings": [{
        "at": enginex_server::state::now() - 1800, "doing": "turn", "preset": "NemoChonk 65k", "ram_mib": 10035,
        "cards": [{"index": 1, "name": "NVIDIA GeForce RTX 3060", "used_mib": 11085, "temp_c": 74,
            "watts": 168.4, "limit_watts": 170.0, "busy_percent": 100, "link": "3.0 x4"}]
    }]});
    std::fs::write(cfg.data_dir.join("blackbox.json"), r.to_string()).unwrap();
}

async fn notes(e: &common::Env) -> Vec<Value> {
    let items = e.get("/api/feed").await.body["items"].clone();
    let all = items.as_array().cloned().unwrap_or_default();
    all.into_iter()
        .filter(|i| i["title"].as_str().is_some_and(|t| t.contains(NOTE)))
        .collect()
}

#[tokio::test]
async fn a_machine_that_died_says_what_it_was_doing() {
    let e = common::env_cfg("", |c| left_by_previous_run(c, "un-autre-demarrage", false)).await;
    let n = notes(&e).await;
    assert_eq!(n.len(), 1, "{n:?}");
    assert_eq!(n[0]["title"], "La machine s'est arrêtée sans prévenir");
    assert_eq!(n[0]["level"], "error");
    let body = n[0]["body"].as_str().unwrap();
    for part in [
        "il y a 30 min",
        "NemoChonk 65k",
        "9,8 Go",
        "RTX 3060",
        "74 °C",
        "168 W sur 170",
        "PCIe 3.0 x4",
    ] {
        assert!(body.contains(part), "« {part} » absent de : {body}");
    }
    let last = &e.get("/api/system").await.body["last_stop"];
    assert_eq!(last["host"], true);
    assert_eq!(last["readings"][0]["preset"], "NemoChonk 65k");
}

#[tokio::test]
async fn an_app_killed_on_a_live_machine_is_told_apart() {
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    let e = common::env_cfg("", |c| left_by_previous_run(c, boot.trim(), false)).await;
    let n = notes(&e).await;
    assert_eq!(n.len(), 1, "{n:?}");
    assert_eq!(n[0]["title"], "EngineX s'est arrêté sans prévenir");
    assert_eq!(e.get("/api/system").await.body["last_stop"]["host"], false);
}

#[tokio::test]
async fn an_ordinary_stop_or_a_damaged_file_says_nothing() {
    let e = common::env_cfg("", |c| left_by_previous_run(c, "un-autre-demarrage", true)).await;
    assert!(notes(&e).await.is_empty());
    assert!(e.get("/api/system").await.body["last_stop"].is_null());
    let e = common::env_cfg("", |c| {
        std::fs::create_dir_all(&c.data_dir).unwrap();
        std::fs::write(c.data_dir.join("blackbox.json"), "{\"boot\":").unwrap();
    })
    .await;
    assert!(notes(&e).await.is_empty());
}

#[tokio::test]
async fn readings_are_on_disk_while_it_runs_and_closed_by_a_stop() {
    let dir = tempfile::tempdir().unwrap();
    let bin = smi(dir.path());
    let e = common::env_cfg("", |c| c.nvidia_smi = bin).await;
    common::make_active_preset(&e).await;
    let file = e.dir.path().join("data/blackbox.json");
    let read = || serde_json::from_slice::<Value>(&std::fs::read(&file).unwrap()).unwrap();
    let body = e
        .until("/api/system", |b| {
            b["readings"]
                .as_array()
                .is_some_and(|r| r.iter().any(|x| x["preset"].is_string()))
        })
        .await;
    let last = body["readings"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["cards"][0]["watts"], 171.52);
    assert_eq!(last["cards"][0]["link"], "4.0 x8");
    assert!(last["cards"][1]["watts"].is_null());
    let disk = read();
    assert_eq!(disk["closed"], false);
    assert!(!disk["readings"].as_array().unwrap().is_empty());
    enginex_server::blackbox::close(&e.state);
    assert_eq!(read()["closed"], true);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(read()["closed"], true, "un relevé a rouvert le fichier");
}
