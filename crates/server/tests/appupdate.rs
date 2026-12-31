//! Mise à jour de l'appli depuis les releases GitHub `app-N` (faux GitHub local).

mod common;

use std::{os::unix::fs::PermissionsExt, path::Path, time::Duration};

use axum::{Json, Router, extract::Path as UrlPath, http::StatusCode, response::IntoResponse, routing::get};
use common::*;
use enginex_server::{
    appupdate,
    queue::{Ask, USER, Who},
};
use serde_json::{Value, json};

const ASSET: &str = "enginex-x86_64-linux-musl";

/// Une release du faux GitHub.
struct Rel {
    build: u64,
    min_image: u64,
    /// Somme publiée fausse.
    bad_sha: bool,
}

fn rel(build: u64) -> Rel {
    Rel {
        build,
        min_image: 1,
        bad_sha: false,
    }
}

/// Faux binaire : `--version` affiche `enginex <N> <sha>`.
fn script(build: u64) -> String {
    format!("#!/bin/sh\necho \"enginex {build} rev{build}\"\n")
}

/// Faux GitHub : `/repos/{owner}/{repo}/releases` et les assets.
async fn serve_github(rels: Vec<Rel>) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let list: Vec<Value> = rels
        .iter()
        .map(|r| {
            json!({
                "tag_name": format!("app-{}", r.build),
                "draft": false,
                "prerelease": false,
                "body": format!("revision: rev{}\nmin_image_build: {}\n", r.build, r.min_image),
                "assets": [
                    {"name": ASSET, "browser_download_url": format!("{base}/dl/{}/bin", r.build)},
                    {"name": format!("{ASSET}.sha256"), "browser_download_url": format!("{base}/dl/{}/sha", r.build)},
                ],
            })
        })
        .collect();
    let bad: Vec<u64> = rels.iter().filter(|r| r.bad_sha).map(|r| r.build).collect();
    let app = Router::new()
        .route(
            "/repos/{owner}/{repo}/releases",
            get(move || {
                let list = list.clone();
                async move { Json(Value::Array(list)) }
            }),
        )
        .route(
            "/dl/{build}/{what}",
            get(move |UrlPath((b, what)): UrlPath<(u64, String)>| {
                let bad = bad.contains(&b);
                async move {
                    let body = script(b);
                    match what.as_str() {
                        "bin" => body.into_response(),
                        "sha" if bad => format!("{}  {ASSET}\n", "0".repeat(64)).into_response(),
                        "sha" => format!("{}  {ASSET}\n", sha_hex(body.as_bytes())).into_response(),
                        _ => StatusCode::NOT_FOUND.into_response(),
                    }
                }
            }),
        );
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    base
}

/// EngineX au build 2 (image 2) branché sur le faux GitHub.
async fn env_gh(rels: Vec<Rel>) -> Env {
    env_build(rels, 2).await
}

async fn env_build(rels: Vec<Rel>, build: u64) -> Env {
    let gh = serve_github(rels).await;
    env_cfg("", move |c| {
        c.web.github_api = gh;
        c.app_repo = "R0m1k3/EngineX".into();
        c.build = build;
        c.image_build = build;
    })
    .await
}

fn app_dir(e: &Env) -> std::path::PathBuf {
    e.state.config().data_dir.join("app")
}

fn put(dir: &Path, name: &str, text: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(name), text).unwrap();
}

fn put_exe(dir: &Path, name: &str, text: &str) {
    put(dir, name, text);
    std::fs::set_permissions(dir.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn read(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name))
        .unwrap_or_default()
        .trim()
        .to_string()
}

async fn wait_restart(e: &Env) {
    for _ in 0..200 {
        if e.state.restart_requested() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("relance jamais demandée : {}", e.get("/api/app/version").await.text);
}

#[tokio::test]
async fn finds_newest_release() {
    let e = env_gh(vec![rel(3), rel(5), rel(4)]).await;
    let r = e.send("POST", "/api/app/check", json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let v = e.get("/api/app/version").await.body;
    assert_eq!(v["latest"]["build"], 5, "{v}");
    assert_eq!(v["latest"]["revision"], "rev5");
    assert_eq!(v["build"], 2);
    assert_eq!(v["image_build"], 2);
    assert_eq!(v["auto"], true);
    assert_eq!(v["last_check"]["ok"], true);
    assert!(v["pending"].is_null() && v["previous"].is_null(), "{v}");
}

#[tokio::test]
async fn skipped_release_ignored() {
    let e = env_gh(vec![rel(3), rel(5), rel(4)]).await;
    put(&app_dir(&e), "skipped", "5\n");
    e.send("POST", "/api/app/check", json!({})).await;
    let v = e.get("/api/app/version").await.body;
    assert_eq!(v["latest"]["build"], 4, "{v}");
    assert_eq!(v["skipped"], json!([5]));
}

#[tokio::test]
async fn local_build_never_offered() {
    let e = env_build(vec![rel(5)], 0).await;
    e.send("POST", "/api/app/check", json!({})).await;
    let v = e.get("/api/app/version").await.body;
    assert!(v["latest"].is_null(), "{v}");
    assert!(appupdate::latest(&e.state).await.unwrap().is_none());
}

#[tokio::test]
async fn bad_checksum_changes_nothing() {
    let e = env_gh(vec![Rel {
        bad_sha: true,
        ..rel(5)
    }])
    .await;
    let r = e.send("POST", "/api/app/update", json!({})).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let v = e.until("/api/app/version", |v| v["last_check"]["ok"] == false).await;
    assert!(v["last_check"]["message"].as_str().unwrap().contains("SHA-256"), "{v}");
    let d = app_dir(&e);
    for f in ["next", "next.part", "next.build", "current"] {
        assert!(!d.join(f).exists(), "{f} présent");
    }
    assert!(!e.state.restart_requested());
}

#[tokio::test]
async fn update_waits_for_idle_queue() {
    let e = env_gh(vec![rel(5)]).await;
    let lease = e
        .state
        .queue()
        .acquire(
            &e.state,
            Ask {
                who: Who::Session("tour".into()),
                priority: USER,
                preset: None,
                label: "tour".into(),
            },
            &|_| {},
            std::future::pending(),
        )
        .await
        .unwrap();
    assert!(!e.state.queue().is_idle());
    let r = e.send("POST", "/api/app/update", json!({})).await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    e.until("/api/app/version", |v| v["pending"] == 5).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!e.state.restart_requested(), "appliquée pendant un tour");
    assert!(app_dir(&e).join("next").exists());
    drop(lease);
    assert!(e.state.queue().is_idle());
    wait_restart(&e).await;
    assert_eq!(read(&app_dir(&e), "current.build"), "5");
}

#[tokio::test]
async fn apply_moves_files_and_requests_restart() {
    let e = env_gh(vec![rel(5)]).await;
    let d = app_dir(&e);
    put_exe(&d, "current", &script(3));
    put(&d, "current.build", "3\n");
    let r = e.send("POST", "/api/app/update", json!({})).await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    wait_restart(&e).await;
    assert_eq!(read(&d, "current.build"), "5");
    assert_eq!(read(&d, "trial"), "5");
    assert_eq!(read(&d, "current"), script(5).trim());
    assert_eq!(read(&d, "previous.build"), "3");
    assert_eq!(read(&d, "previous"), script(3).trim());
    for f in ["next", "next.part", "next.build"] {
        assert!(!d.join(f).exists(), "{f} présent");
    }
    assert!(d.join("db-before-5.sqlite").is_file(), "copie de la base");
    assert!(e.state.keeps_engine(), "le modèle doit rester chargé");
    let v = e.get("/api/app/version").await.body;
    assert_eq!(v["previous"], 3, "{v}");
    assert_eq!(v["last_check"]["ok"], true);
}

#[tokio::test]
async fn min_image_build_blocks() {
    let e = env_gh(vec![Rel {
        min_image: 99,
        ..rel(5)
    }])
    .await;
    e.send("POST", "/api/app/update", json!({})).await;
    let v = e.until("/api/app/version", |v| v["last_check"]["ok"] == false).await;
    let msg = v["last_check"]["message"].as_str().unwrap();
    assert!(msg.contains("mettez à jour le conteneur"), "{msg}");
    assert_eq!(v["latest"]["build"], 5, "proposée quand même : {v}");
    assert_eq!(v["latest"]["blocked"], true);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!e.state.restart_requested());
    assert!(!app_dir(&e).join("current").exists());
}

#[tokio::test]
async fn rollback_restores_previous() {
    let e = env_gh(vec![]).await;
    let d = app_dir(&e);
    put_exe(&d, "current", &script(5));
    put(&d, "current.build", "5\n");
    put_exe(&d, "previous", &script(3));
    put(&d, "previous.build", "3\n");
    put(&d, "trial", "5 started\n");
    let r = e.send("POST", "/api/app/rollback", json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(e.state.restart_requested());
    assert!(
        !e.state.keeps_engine(),
        "une version d'avant peut ne pas savoir le reprendre"
    );
    assert_eq!(read(&d, "current.build"), "3");
    assert_eq!(read(&d, "current"), script(3).trim());
    assert!(!d.join("previous").exists() && !d.join("previous.build").exists());
    assert!(!d.join("trial").exists());
    assert_eq!(read(&d, "skipped"), "5");
}

#[tokio::test]
async fn rollback_refused_during_turn() {
    let e = env_gh(vec![]).await;
    let d = app_dir(&e);
    put_exe(&d, "current", &script(5));
    put(&d, "current.build", "5\n");
    put_exe(&d, "previous", &script(3));
    put(&d, "previous.build", "3\n");
    let lease = e
        .state
        .queue()
        .acquire(
            &e.state,
            Ask {
                who: Who::Session("tour".into()),
                priority: USER,
                preset: None,
                label: "tour".into(),
            },
            &|_| {},
            std::future::pending(),
        )
        .await
        .unwrap();
    let r = e.send("POST", "/api/app/rollback", json!({})).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
    assert_eq!(r.body["error"], "turn_in_progress");
    assert!(!e.state.restart_requested());
    assert_eq!(read(&d, "current.build"), "5");
    // Session occupée sans bail : même refus.
    drop(lease);
    let hub = enginex_server::bridge::hub(&e.state, "occupée");
    assert!(hub.verify_begin("t1"));
    let r = e.send("POST", "/api/app/rollback", json!({})).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
    assert!(!e.state.restart_requested());
    hub.verify_end();
    let r = e.send("POST", "/api/app/rollback", json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(e.state.restart_requested());
}

#[tokio::test]
async fn rollback_without_previous_removes_current() {
    let e = env_gh(vec![]).await;
    let d = app_dir(&e);
    put_exe(&d, "current", &script(5));
    put(&d, "current.build", "5\n");
    let r = e.send("POST", "/api/app/rollback", json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(!d.join("current").exists() && !d.join("current.build").exists());
    assert_eq!(read(&d, "skipped"), "5");
}

#[tokio::test]
async fn rollback_without_anything_is_409() {
    let e = env_gh(vec![]).await;
    let r = e.send("POST", "/api/app/rollback", json!({})).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
    assert_eq!(r.body["error"], "nothing_to_roll_back");
    assert!(!e.state.restart_requested());
}

#[tokio::test]
async fn auto_off_does_not_download() {
    let e = env_gh(vec![rel(5)]).await;
    let r = e.send("PUT", "/api/app/auto", json!({"enabled": false})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(e.get("/api/app/version").await.body["auto"], false);
    appupdate::tick(&e.state).await;
    let d = app_dir(&e);
    assert!(!d.join("next").exists() && !d.join("current").exists());
    assert!(!e.state.restart_requested());
}

#[tokio::test]
async fn auto_tick_downloads_and_applies_when_calm() {
    let e = env_gh(vec![rel(4)]).await;
    appupdate::tick(&e.state).await;
    assert!(e.state.restart_requested());
    let d = app_dir(&e);
    assert_eq!(read(&d, "current.build"), "4");
    assert_eq!(read(&d, "trial"), "4");
}

/// Un cron et un agent dont l'heure est passée ; rend leurs routes `/runs`.
async fn due_starts(e: &Env) -> [String; 2] {
    let topic = inbox(e).await;
    let mut runs = Vec::new();
    for (kind, body) in [
        (
            "crons",
            json!({"name": "Tôt", "topic_id": topic, "kind": "prompt", "body": "x", "schedule": "every:60"}),
        ),
        (
            "agents",
            json!({"name": "Tôt", "topic_id": topic, "role": "x", "schedule": "every:60"}),
        ),
    ] {
        let r = e.send("POST", &format!("/api/{kind}"), body).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        runs.push(format!("/api/{kind}/{}/runs", r.body["id"]));
        sqlx::query(&format!("UPDATE {kind} SET next_run = 1"))
            .execute(e.state.db())
            .await
            .unwrap();
    }
    runs.try_into().unwrap()
}

async fn none_started(e: &Env, runs: &[String; 2]) {
    for path in runs {
        assert_eq!(e.get(path).await.body, json!([]), "{path}");
    }
}

async fn all_started(e: &Env, runs: &[String; 2]) {
    for path in runs {
        let v = e.until(path, |v| v[0]["ended_at"].is_i64()).await;
        assert_eq!(
            (v[0]["trigger"].as_str(), v[1].is_null()),
            (Some("schedule"), true),
            "{v}"
        );
    }
}

#[tokio::test]
async fn scheduled_starts_wait_for_a_pending_update() {
    let e = env_gh(vec![]).await;
    put_exe(&app_dir(&e), "next", &script(5));
    put(&app_dir(&e), "next.build", "5\n");
    let runs = due_starts(&e).await;
    let limit = e.state.config().timings.background_hold;
    tokio::time::sleep(limit / 2).await;
    none_started(&e, &runs).await;
    // La mise à jour ne trouve pas de moment calme : ils partent quand même.
    all_started(&e, &runs).await;
}

#[tokio::test]
async fn a_restart_leaves_scheduled_starts_to_the_next_version() {
    let e = env_gh(vec![]).await;
    e.state.request_restart(false);
    let runs = due_starts(&e).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    none_started(&e, &runs).await;
    let next = reopen(&e, e.state.config().clone()).await;
    all_started(&next, &runs).await;
}

#[tokio::test]
async fn no_model_is_loaded_once_a_restart_is_asked() {
    let (e, id, pid) = env_loaded().await;
    e.state.request_restart(true);
    let r = e.send("POST", &format!("/api/presets/{id}/activate"), json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let v = e.until("/api/engine/versions", |v| v["job"]["finished"] == true).await;
    assert!(v["job"]["error"].is_string(), "{v}");
    let v = e.get("/api/engine").await.body;
    assert_eq!(v["state"]["pid"], pid, "{v}");
}

#[tokio::test]
async fn update_waits_for_busy_session() {
    let e = env_gh(vec![rel(5)]).await;
    // Session occupée sans bail (comme un tour en attente d'un accord de Michael).
    let hub = enginex_server::bridge::hub(&e.state, "occupée");
    assert!(hub.verify_begin("t1"));
    assert!(e.state.queue().is_idle());
    let r = e.send("POST", "/api/app/update", json!({})).await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    e.until("/api/app/version", |v| v["pending"] == 5).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!e.state.restart_requested(), "appliquée pendant un tour");
    appupdate::tick(&e.state).await;
    assert!(!e.state.restart_requested(), "appliquée par le tick pendant un tour");
    hub.verify_end();
    wait_restart(&e).await;
    assert_eq!(read(&app_dir(&e), "current.build"), "5");
}

#[tokio::test]
async fn apply_without_meta_is_refused() {
    let e = env_gh(vec![]).await;
    let d = app_dir(&e);
    put_exe(&d, "next", &script(5));
    put(&d, "next.build", "5\n");
    assert!(appupdate::apply(&e.state).await.is_err());
    appupdate::tick(&e.state).await;
    assert!(!e.state.restart_requested());
    assert!(!d.join("current").exists() && !d.join("trial").exists());
    assert!(!d.join("next").exists(), "next sans méta gardé");
    let v = e.get("/api/app/version").await.body;
    assert_eq!(v["last_check"]["ok"], false, "{v}");
    assert!(
        v["last_check"]["message"].as_str().unwrap().contains("métadonnées"),
        "{v}"
    );
}

#[tokio::test]
async fn no_wait_when_auto_off_and_no_update_asked() {
    let e = env_gh(vec![]).await;
    put_exe(&app_dir(&e), "next", &script(5));
    put(&app_dir(&e), "next.build", "5\n");
    e.send("PUT", "/api/app/auto", json!({"enabled": false})).await;
    assert!(!appupdate::schedule_waits(&e.state).await);
    e.send("PUT", "/api/app/auto", json!({"enabled": true})).await;
    assert!(appupdate::schedule_waits(&e.state).await);
}

#[tokio::test]
async fn backup_publication_failure_keeps_working_build() {
    let e = env_gh(vec![rel(5)]).await;
    let d = app_dir(&e);
    put_exe(&d, "current", &script(3));
    put(&d, "current.build", "3\n");
    std::fs::create_dir(d.join("db-before-5.sqlite")).unwrap();
    let r = e.send("POST", "/api/app/update", json!({})).await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    let status = e.until("/api/app/version", |v| v["last_check"]["ok"] == false).await;
    assert!(
        status["last_check"]["message"].as_str().unwrap().contains("Sauvegarde"),
        "{status}"
    );
    assert_eq!(read(&d, "current"), script(3).trim());
    assert_eq!(read(&d, "current.build"), "3");
    assert!(!d.join("trial").exists());
    assert!(d.join("next").is_file());
}

// ---- Modèle gardé chargé pendant la mise à jour ----

/// Un moteur chargé, son preset, et 700 Mio pris par d'autres programmes avant lui.
async fn env_loaded() -> (Env, i64, u64) {
    let e = env_cfg("", |c| {
        c.nvidia_smi = c.launcher_bin.with_file_name("nvidia-smi");
        let used = "echo '0, NVIDIA GeForce RTX 5060 Ti, 16311, '$(cat \"$0.used\")', 40, 570.1'";
        put_exe(
            c.nvidia_smi.parent().unwrap(),
            "nvidia-smi",
            &format!("#!/bin/sh\n{used}\n"),
        );
        std::fs::write(c.nvidia_smi.with_file_name("nvidia-smi.used"), "700").unwrap();
    })
    .await;
    let id = make_active_preset(&e).await;
    std::fs::write(e.state.config().nvidia_smi.with_file_name("nvidia-smi.used"), "9700").unwrap();
    let pid = e.get("/api/engine").await.body["state"]["pid"].as_u64().unwrap();
    (e, id, pid)
}

fn alive(pid: u64) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/status")).is_ok_and(|s| !s.contains("zombie"))
}

#[tokio::test]
async fn the_model_stays_loaded_across_an_update() {
    let (e, id, pid) = env_loaded().await;
    let n = next_version(&e).await;
    let v = n
        .until("/api/engine", |v| {
            v["state"]["state"] == "ready" && !v["n_ctx"].is_null()
        })
        .await;
    assert_eq!((&v["state"]["pid"], &v["preset_id"]), (&json!(pid), &json!(id)), "{v}");
    assert_eq!(v["loaded"]["id"], id);
    assert_eq!(v["tools_ok"], true);
    assert_eq!(v["vram_others"], json!([700]), "le modèle n'est pas un autre programme");
    let job = n.until("/api/engine/versions", |v| v["job"]["finished"] == true).await;
    assert_eq!(job["job"]["error"], Value::Null, "{job}");
    n.state.supervisor().stop(false).await;
    assert!(!alive(pid));
}

#[tokio::test]
async fn a_kept_model_that_no_preset_wants_is_stopped() {
    let (e, _, pid) = env_loaded().await;
    sqlx::query("DELETE FROM settings WHERE key = 'preset.active'")
        .execute(e.state.db())
        .await
        .unwrap();
    let n = next_version(&e).await;
    let v = n.get("/api/engine").await.body;
    assert_eq!(v["state"]["state"], "stopped", "{v}");
    assert!(!alive(pid));
}

#[tokio::test]
async fn a_kept_model_whose_preset_cannot_start_is_stopped() {
    let (e, _, pid) = env_loaded().await;
    std::fs::remove_dir_all(&e.state.config().models_dir).unwrap();
    let n = next_version(&e).await;
    let job = n.until("/api/engine/versions", |v| v["job"]["finished"] == true).await;
    assert!(job["job"]["error"].is_string(), "{job}");
    assert!(!alive(pid));
}
