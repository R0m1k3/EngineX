//! Sauvegarde quotidienne : ce qu'elle garde, où elle va, sa rotation et sa remise en place.

mod common;

use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use axum::http::StatusCode;
use common::*;
use enginex_server::{backup, vault};
use serde_json::{Value, json};

const SKILL: &str = "---\nname: demo\ndescription: Essai de sauvegarde.\n---\n\nCorps.\n";

/// Lance une sauvegarde et rend l'état affiché ensuite.
async fn make(e: &Env) -> Value {
    let r = e.send("POST", "/api/backups", json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    r.body
}

fn latest(v: &Value) -> PathBuf {
    Path::new(v["dir"].as_str().unwrap()).join(v["items"][0]["name"].as_str().unwrap())
}

fn names(dir: &Path) -> Vec<String> {
    let mut n: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|f| f.unwrap().file_name().into_string().unwrap())
        .collect();
    n.sort();
    n
}

/// EngineX avec un secret, une note de mémoire, une compétence et une tâche.
async fn filled() -> Env {
    let e = env().await;
    for (method, path, body) in [
        (
            "PUT",
            "/api/vault",
            json!({"scope":"global","name":"DEMO_TOKEN","value":"valeur-du-coffre"}),
        ),
        ("PUT", "/api/skills/demo", json!({ "content": SKILL })),
        ("POST", "/api/tasks", json!({"title":"Une tâche"})),
    ] {
        let r = e.send(method, path, body).await;
        assert!(r.status.is_success(), "{path} : {}", r.text);
    }
    let file = "/api/memory/file?path=general/inbox&file=memory";
    let known = e.get(file).await.body["sha"].clone();
    let r = e
        .send("PUT", file, json!({"content":"Une note.\n","base_sha":known}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    e
}

async fn check_filled(e: &Env) {
    assert!(!e.state.vault_locked());
    let secrets = vault::env_for(&e.state, 0).await.unwrap();
    assert_eq!(secrets, [("DEMO_TOKEN".into(), "valeur-du-coffre".into())]);
    let note = e.get("/api/memory/file?path=general/inbox&file=memory").await.body;
    assert_eq!(note["content"], "Une note.\n");
    assert_eq!(e.get("/api/skills/demo").await.body["content"], SKILL);
    let tasks = e.get("/api/tasks").await.text;
    assert!(tasks.contains("Une tâche"), "{tasks}");
}

#[tokio::test]
async fn a_backup_gives_everything_back_in_an_empty_folder() {
    let e = filled().await;
    let skill = e.state.config().data_dir.join("workspace/skills/demo");
    std::os::unix::fs::symlink("/etc/passwd", skill.join("lien")).unwrap();
    let made = make(&e).await;
    let archive = latest(&made);
    assert_eq!(made["items"][0]["bytes"], archive.metadata().unwrap().len());
    // Elle contient la clé du coffre : pour EngineX seul.
    assert_eq!(archive.metadata().unwrap().permissions().mode() & 0o777, 0o600);

    let empty = tempfile::tempdir().unwrap();
    let mut config = e.state.config().clone();
    config.data_dir = empty.path().join("data");
    assert_eq!(backup::restore(&config.data_dir, &archive).await.unwrap(), None);
    assert_eq!(names(&config.data_dir), ["enginex.db", "master.key", "workspace"]);
    assert_eq!(names(&config.data_dir.join("workspace/skills/demo")), ["SKILL.md"]);
    check_filled(&reopen(&e, config).await).await;
}

/// Sans la clé, quatorze sauvegardes de plus auraient chassé la dernière qui l'a.
#[tokio::test]
async fn a_lost_key_stops_the_backups() {
    let e = filled().await;
    let good = latest(&make(&e).await);
    let bytes = std::fs::read(&good).unwrap();
    std::fs::remove_file(e.state.config().data_dir.join("master.key")).unwrap();
    let e = reopen(&e, e.state.config().clone()).await;
    let r = e.send("POST", "/api/backups", json!({})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    assert!(
        r.body["detail"].as_str().unwrap().contains("clé du coffre"),
        "{}",
        r.text
    );
    assert_eq!(std::fs::read(&good).unwrap(), bytes);
}

#[tokio::test]
async fn the_command_lists_the_backups_then_restores_one() {
    let e = filled().await;
    let archive = latest(&make(&e).await);
    let config = e.state.config().clone();
    e.state.db().close().await;
    // Le cas où l'on en a besoin : clé perdue, base abîmée avec un journal à côté.
    std::fs::remove_file(config.data_dir.join("master.key")).unwrap();
    for f in ["enginex.db", "enginex.db-wal"] {
        std::fs::write(config.data_dir.join(f), "abîmé".repeat(2000)).unwrap();
    }
    let run = |arg: Option<&Path>| {
        let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_enginex"));
        c.arg("restore").args(arg).env("ENGINEX_DATA", &config.data_dir);
        let out = c.env("ENGINEX_BACKUPS", &config.backups_dir).output().unwrap();
        let text = [out.stdout, out.stderr].concat();
        (out.status.success(), String::from_utf8(text).unwrap())
    };
    let (ok, text) = run(None);
    assert!(!ok && text.contains(archive.to_str().unwrap()), "{text}");
    let (ok, text) = run(Some(&archive));
    assert!(ok && text.contains("Démarrez EngineX"), "{text}");
    check_filled(&reopen(&e, config).await).await;
}

/// Laissé à côté de la base remise en place, le journal de l'ancienne la corromprait.
#[tokio::test]
async fn a_database_that_does_not_open_goes_with_its_journal() {
    let e = filled().await;
    let archive = latest(&make(&e).await);
    let config = e.state.config().clone();
    e.state.db().close().await;
    let db = config.data_dir.join("enginex.db");
    std::fs::remove_file(&db).unwrap();
    std::fs::create_dir(&db).unwrap();
    std::fs::write(config.data_dir.join("enginex.db-wal"), "journal").unwrap();
    let aside = backup::restore(&config.data_dir, &archive).await.unwrap().unwrap();
    assert!(aside.join("enginex.db-wal").is_file());
    check_filled(&reopen(&e, config).await).await;
}

#[tokio::test]
async fn restoring_keeps_what_was_there() {
    let e = filled().await;
    let archive = latest(&make(&e).await);
    let data = e.state.config().data_dir.clone();
    let late = "/api/skills/tardive";
    let skill = SKILL.replace("demo", "tardive");
    assert!(
        e.send("PUT", late, json!({ "content": skill }))
            .await
            .status
            .is_success()
    );

    let err = backup::restore(&data, &archive).await.unwrap_err().to_string();
    assert!(err.contains("Arrêtez EngineX"), "{err}");
    assert_eq!(e.get(late).await.status, StatusCode::OK, "rien ne doit avoir bougé");

    let config = e.state.config().clone();
    e.state.db().close().await;
    let aside = backup::restore(&data, &archive)
        .await
        .unwrap()
        .expect("données mises de côté");
    assert_eq!(names(&aside), ["enginex.db", "master.key", "workspace"]);
    assert!(aside.join("workspace/skills/tardive/SKILL.md").is_file());
    let back = reopen(&e, config).await;
    check_filled(&back).await;
    assert_eq!(back.get(late).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_damaged_backup_changes_nothing() {
    let e = filled().await;
    let archive = latest(&make(&e).await);
    let bytes = std::fs::read(&archive).unwrap();
    let data = e.state.config().data_dir.clone();
    e.state.db().close().await;
    let before = names(&data);
    // Coupée en deux, puis entière avec une somme de contrôle fausse (à la fin du fichier).
    let mut altered = bytes.clone();
    altered[bytes.len() - 6] ^= 1;
    for bad in [&bytes[..bytes.len() / 2], &altered] {
        std::fs::write(&archive, bad).unwrap();
        assert!(backup::restore(&data, &archive).await.is_err());
        assert_eq!(names(&data), before);
    }
    let config = e.state.config().clone();
    check_filled(&reopen(&e, config).await).await;
}

#[tokio::test]
async fn one_backup_a_day_and_two_weeks_of_them() {
    let e = env().await;
    let dir = e.state.config().data_dir.join("backups");
    std::fs::create_dir_all(&dir).unwrap();
    for d in 1..=20 {
        std::fs::write(dir.join(format!("enginex-2020-01-{d:02}.tar.gz")), "ancienne").unwrap();
    }
    std::fs::write(dir.join("mes notes.txt"), "à moi").unwrap();
    assert!(backup::due(&e.state));
    let v = make(&e).await;
    assert!(!backup::due(&e.state), "une par jour");
    assert_eq!(v["items"].as_array().unwrap().len(), 14, "{v}");
    assert_eq!(v["items"][13]["name"], "enginex-2020-01-08.tar.gz", "{v}");
    let all = names(&dir);
    assert_eq!(all.len(), 15, "{all:?}");
    assert!(all.contains(&"mes notes.txt".to_string()));
    // Une de plus le même jour remplace celle du jour, pas une ancienne.
    assert_eq!(make(&e).await["items"].as_array().unwrap().len(), 14);
    assert_eq!(names(&dir), all);
}

#[tokio::test]
async fn a_mounted_folder_receives_the_backups() {
    let e = env().await;
    let v = e.get("/api/backups").await.body;
    assert_eq!((&v["outside"], &v["items"]), (&json!(false), &json!([])), "{v}");
    let mounted = e.state.config().backups_dir.clone();
    std::fs::create_dir_all(&mounted).unwrap();
    let v = make(&e).await;
    assert_eq!((&v["outside"], &v["problem"]), (&json!(true), &Value::Null), "{v}");
    assert_eq!(latest(&v).parent().unwrap(), mounted);
    assert_eq!(names(&mounted).len(), 1);
}

/// Un dossier monté que l'uid d'EngineX ne peut pas écrire : la sauvegarde se fait
/// quand même, dans les données, et l'écran dit pourquoi.
#[tokio::test]
async fn a_mounted_folder_that_refuses_writes_is_reported() {
    let e = env_cfg("", |c| c.backups_dir = "/proc".into()).await;
    let v = make(&e).await;
    assert_eq!(v["outside"], false, "{v}");
    assert!(v["problem"].as_str().unwrap().starts_with("/proc "), "{v}");
    assert!(latest(&v).starts_with(&e.state.config().data_dir));
}

#[tokio::test]
async fn a_failed_backup_is_told_once_a_day() {
    let e = env().await;
    // Un fichier à la place du dossier.
    std::fs::write(e.state.config().data_dir.join("backups"), "").unwrap();
    for _ in 0..3 {
        backup::tick(&e.state).await;
    }
    let v = e.get("/api/backups").await.body;
    assert!(v["last_error"].is_string(), "{v}");
    let feed = e
        .until("/api/feed", |v| v.to_string().contains("Sauvegarde impossible"))
        .await;
    assert_eq!(feed.to_string().matches("Sauvegarde impossible").count(), 1, "{feed}");
}
