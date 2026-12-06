//! Skills : livrées au démarrage, API, copie dans `CODEX_HOME` sans suivre de
//! lien, `config.toml` écrit sans suivre de lien.

mod common;

use axum::http::StatusCode;
use common::{env, env_sessions_cfg, is_send, make_active_preset, new_session, script_with, sse, step_pos, turn};
use serde_json::{Value, json};

const DEMO: &str = "---\nname: demo\ndescription: Une skill de test\n---\n# Demo\n";

#[tokio::test]
async fn shipped_skills_and_api() {
    let e = env().await;
    let root = e.dir.path().join("data/workspace/skills");
    assert!(root.join("memory/SKILL.md").is_file());
    assert!(root.join("memory-compaction/SKILL.md").is_file());
    let l = e.get("/api/skills").await.body;
    let names: Vec<&str> = l["skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["memory", "memory-compaction"]);
    assert_eq!(l["skills"][0]["shipped"], true);
    assert_eq!(l["skills"][0]["enabled"], true);

    // Une skill livrée modifiée n'est pas écrasée au redémarrage.
    let mine = "---\nname: memory\ndescription: à ma façon\n---\nperso\n";
    let r = e.send("PUT", "/api/skills/memory", json!({"content": mine})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    enginex_server::skills::boot(&e.state).unwrap();
    assert_eq!(e.get("/api/skills/memory").await.body["content"], mine);

    // Création, modification, frontmatter invalide.
    let r = e.send("PUT", "/api/skills/demo", json!({"content": DEMO})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(e.get("/api/skills/demo").await.body["content"], DEMO);
    let r = e
        .send(
            "PUT",
            "/api/skills/demo",
            json!({"content": DEMO.replace("# Demo", "# Demo v2")}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    let r = e
        .send(
            "PUT",
            "/api/skills/demo",
            json!({"content": DEMO.replace("name: demo", "name: autre")}),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.body["error"], "invalid_skill");
    let r = e
        .send("PUT", "/api/skills/demo", json!({"content": "# sans frontmatter"}))
        .await;
    assert_eq!(r.body["error"], "invalid_skill");
    let r = e.send("PUT", "/api/skills/Pas%20Bon", json!({"content": DEMO})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let big = format!("{DEMO}{}", "x".repeat(70 * 1024));
    let r = e.send("PUT", "/api/skills/demo", json!({"content": big})).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(e.get("/api/skills/absente").await.status, StatusCode::NOT_FOUND);

    // Désactivation.
    let r = e
        .send("PUT", "/api/skills/demo/enabled", json!({"enabled": false}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let l = e.get("/api/skills").await.body;
    let demo = l["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "demo")
        .unwrap();
    assert_eq!(demo["enabled"], false);
    let r = e
        .send("PUT", "/api/skills/absente/enabled", json!({"enabled": false}))
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn install_into_copies_without_following_links() {
    let e = env().await;
    let root = e.dir.path().join("data/workspace/skills");
    let r = e.send("PUT", "/api/skills/demo", json!({"content": DEMO})).await;
    assert_eq!(r.status, StatusCode::OK);
    std::fs::create_dir_all(root.join("demo/scripts")).unwrap();
    std::fs::write(root.join("demo/scripts/run.sh"), "echo ok").unwrap();
    let outside = e.dir.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), "garde-moi").unwrap();
    std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("demo/lien.txt")).unwrap();
    e.send(
        "PUT",
        "/api/skills/memory-compaction/enabled",
        json!({"enabled": false}),
    )
    .await;

    let home = e.dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    // `skills` est un lien vers un dossier extérieur : retiré, l'extérieur intact.
    std::os::unix::fs::symlink(&outside, home.join("skills")).unwrap();
    enginex_server::skills::install_into(&e.state, &home, true)
        .await
        .unwrap();
    let s = home.join("skills");
    assert!(!std::fs::symlink_metadata(&s).unwrap().file_type().is_symlink());
    assert!(s.join("memory/SKILL.md").is_file());
    assert_eq!(std::fs::read_to_string(s.join("demo/SKILL.md")).unwrap(), DEMO);
    assert_eq!(
        std::fs::read_to_string(s.join("demo/scripts/run.sh")).unwrap(),
        "echo ok"
    );
    assert!(
        std::fs::symlink_metadata(s.join("demo/lien.txt")).is_err(),
        "lien sauté"
    );
    assert!(!s.join("memory-compaction").exists(), "désactivée");
    assert_eq!(
        std::fs::read_to_string(outside.join("secret.txt")).unwrap(),
        "garde-moi"
    );
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);
    // Deuxième passage : remplacé proprement.
    enginex_server::skills::install_into(&e.state, &home, true)
        .await
        .unwrap();
    assert!(s.join("demo/SKILL.md").is_file());
}

#[tokio::test]
async fn sandbox_start_replaces_a_config_toml_link() {
    let steps = script_with("text", |_| {});
    let end = step_pos(&steps, 0, is_send("turn/completed"));
    let script: Vec<Value> = steps[..=end].to_vec();
    let (e, fake) = env_sessions_cfg(&script, "", |_| {}).await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    let home = e.dir.path().join(format!("data/sessions/{sid}/codex"));
    std::fs::create_dir_all(&home).unwrap();
    let outside = e.dir.path().join("victime.toml");
    std::fs::write(&outside, "intact").unwrap();
    std::os::unix::fs::symlink(&outside, home.join("config.toml")).unwrap();
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    turn(&e, &sid, "un").await;
    ev.until("turn_stored", |_| true).await;
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "intact");
    let cfg = home.join("config.toml");
    assert!(std::fs::symlink_metadata(&cfg).unwrap().is_file());
    let toml = std::fs::read_to_string(&cfg).unwrap();
    assert!(toml.contains("[mcp_servers.enginex]"), "{toml}");
    assert!(toml.contains("bearer_token_env_var = \"ENGINEX_API_KEY\""));
    assert!(toml.contains("default_tools_approval_mode = \"approve\""));
    assert!(toml.contains("/mcp\""), "{toml}");
    assert!(home.join("skills/memory/SKILL.md").is_file());
    assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
}

#[tokio::test]
async fn versions_and_restore() {
    let e = env().await;
    let root = e.dir.path().join("data/workspace/skills");
    e.send("PUT", "/api/skills/demo", json!({"content": DEMO})).await;
    std::fs::write(root.join("demo/notes.md"), "garde").unwrap();
    let v2 = DEMO.replace("# Demo", "# Demo v2");
    assert_eq!(
        e.send("PUT", "/api/skills/demo", json!({"content": v2})).await.status,
        StatusCode::OK
    );
    let vs = e.get("/api/skills/demo/versions").await.body["versions"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(vs.len(), 2);
    assert_eq!(vs[0]["author"], "michael");
    assert_eq!(std::fs::read_to_string(root.join("demo/notes.md")).unwrap(), "garde");
    let old = vs[1]["id"].as_i64().unwrap();
    let f = e.get(&format!("/api/skills/demo/versions/{old}")).await.body;
    assert_eq!(f["files"]["SKILL.md"], DEMO);
    let r = e
        .send("POST", &format!("/api/skills/demo/versions/{old}/restore"), json!({}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(e.get("/api/skills/demo").await.body["content"], DEMO);
    assert_eq!(
        e.get("/api/skills/demo/versions").await.body["versions"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    // `.versions` n'est ni listé ni copié dans les sandboxes.
    let names: Vec<String> = e.get("/api/skills").await.body["skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap().to_string())
        .collect();
    assert!(!names.iter().any(|n| n.starts_with('.')));
    let home = e.dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    enginex_server::skills::install_into(&e.state, &home, true)
        .await
        .unwrap();
    assert!(!home.join("skills/.versions").exists());
    assert_eq!(e.get("/api/skills/demo/versions/1").await.status, StatusCode::NOT_FOUND);
    let r = e.send("POST", "/api/skills/demo/versions/1/restore", json!({})).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn existing_skill_gets_a_before_history_version() {
    let e = env().await;
    let root = e.dir.path().join("data/workspace/skills");
    std::fs::create_dir_all(root.join("demo")).unwrap();
    std::fs::write(root.join("demo/SKILL.md"), DEMO).unwrap();
    let v2 = DEMO.replace("# Demo", "# Demo v2");
    e.send("PUT", "/api/skills/demo", json!({"content": v2})).await;
    let vs = e.get("/api/skills/demo/versions").await.body["versions"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(vs.len(), 2);
    assert_eq!(vs[1]["author"], "avant historique");
}

#[tokio::test]
async fn only_twenty_versions_are_kept() {
    let e = env().await;
    for i in 0..23 {
        let c = DEMO.replace("# Demo", &format!("# Demo {i}"));
        e.send("PUT", "/api/skills/demo", json!({"content": c})).await;
    }
    let vs = e.get("/api/skills/demo/versions").await.body["versions"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(vs.len(), 20);
}

#[tokio::test]
async fn install_into_disabled_makes_an_empty_skills_dir() {
    let e = env().await;
    let home = e.dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    enginex_server::skills::install_into(&e.state, &home, false)
        .await
        .unwrap();
    assert_eq!(std::fs::read_dir(home.join("skills")).unwrap().count(), 0);
}

#[tokio::test]
async fn always_cap_and_api() {
    let e = env().await;
    for n in ["aa", "bb", "cc"] {
        let head = format!("---\nname: {n}\ndescription: d\n---\n");
        let body = "x".repeat(3 * 1024 - head.len());
        let r = e
            .send(
                "PUT",
                &format!("/api/skills/{n}"),
                json!({"content": format!("{head}{body}")}),
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        let r = e
            .send("PUT", &format!("/api/skills/{n}/always"), json!({"always": true}))
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    }
    let l = e.get("/api/skills").await.body;
    let get = |n: &str, k: &str| l["skills"].as_array().unwrap().iter().find(|s| s["name"] == n).unwrap()[k].clone();
    assert_eq!(get("aa", "always_included"), true);
    assert_eq!(get("bb", "always_included"), true);
    assert_eq!(get("cc", "always_included"), false);
    assert_eq!(get("cc", "always"), true);
    assert_eq!(get("memory", "always"), false);
    assert_eq!(l["always_bytes"], 6144);
    assert_eq!(l["always_max"], 8192);
    let r = e
        .send("PUT", "/api/skills/absente/always", json!({"always": true}))
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    // Retrait.
    e.send("PUT", "/api/skills/aa/always", json!({"always": false})).await;
    let l = e.get("/api/skills").await.body;
    assert_eq!(l["always_bytes"], 6144);
    assert!(
        enginex_server::skills::always_block(&e.state)
            .await
            .starts_with("### Compétences toujours actives\nApplique-les à chaque tâche.\n\n#### bb\n")
    );
}

#[tokio::test]
async fn put_on_a_hand_made_skill_skips_dot_entries_and_refuses_binaries() {
    let e = env().await;
    let root = e.dir.path().join("data/workspace/skills");
    let v2 = DEMO.replace("# Demo", "# Demo v2");

    // Dépôt cloné à la main avec une image : refus clair, rien ne change.
    std::fs::create_dir_all(root.join("demo/.git")).unwrap();
    std::fs::write(root.join("demo/SKILL.md"), DEMO).unwrap();
    std::fs::write(root.join("demo/.git/x"), [0xff, 0xfe, 0]).unwrap();
    std::fs::write(root.join("demo/img.png"), [0x89, b'P', b'N', b'G', 0xff, 0]).unwrap();
    let r = e.send("PUT", "/api/skills/demo", json!({"content": v2})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    assert_eq!(r.body["error"], "invalid");
    let detail = r.body["detail"].as_str().unwrap();
    assert!(detail.contains("img.png") && detail.contains("binaire"), "{detail}");
    assert_eq!(std::fs::read_to_string(root.join("demo/SKILL.md")).unwrap(), DEMO);
    assert!(root.join("demo/img.png").is_file());
    let vs = e.get("/api/skills/demo/versions").await.body["versions"].clone();
    assert_eq!(vs.as_array().unwrap().len(), 0, "{vs}");

    // Seulement `.git` (texte) : accepté, `.git` ni relu ni gardé dans les versions.
    std::fs::remove_file(root.join("demo/img.png")).unwrap();
    std::fs::write(root.join("demo/.git/x"), "ref").unwrap();
    let r = e.send("PUT", "/api/skills/demo", json!({"content": v2})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(e.get("/api/skills/demo").await.body["content"], v2);
    let vs = e.get("/api/skills/demo/versions").await.body["versions"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(vs.len(), 2);
    for v in &vs {
        let f = e.get(&format!("/api/skills/demo/versions/{}", v["id"])).await.body;
        let paths: Vec<&String> = f["files"].as_object().unwrap().keys().collect();
        assert_eq!(paths, ["SKILL.md"], "{f}");
    }
}

#[tokio::test]
async fn unreadable_before_history_version_is_skipped() {
    let e = env().await;
    let root = e.dir.path().join("data/workspace/skills");
    std::fs::create_dir_all(root.join("demo")).unwrap();
    std::fs::write(root.join("demo/SKILL.md"), DEMO).unwrap();
    std::fs::write(root.join("demo/img.png"), [0xff, 0xfe, 0]).unwrap();
    let files = enginex_server::skills::store::Files([("SKILL.md".to_string(), DEMO.replace("# Demo", "# v2"))].into());
    enginex_server::skills::store::save(&e.state, "demo", &files, "michael")
        .await
        .unwrap();
    let vs = enginex_server::skills::store::versions(&e.state, "demo");
    assert_eq!(vs.len(), 1);
    assert_eq!(vs[0].author, "michael");
    assert!(!root.join("demo/img.png").exists());
}

#[tokio::test]
async fn put_keeps_top_level_dot_entries_out_of_versions() {
    let e = env().await;
    let root = e.dir.path().join("data/workspace/skills");
    std::fs::create_dir_all(root.join("demo/.git/refs")).unwrap();
    std::fs::write(root.join("demo/SKILL.md"), DEMO).unwrap();
    std::fs::write(root.join("demo/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(root.join("demo/.git/refs/x"), [0xff, 0]).unwrap();
    std::fs::write(root.join("demo/.env"), "A=1").unwrap();
    let v2 = DEMO.replace("# Demo", "# Demo v2");
    for content in [&v2, &DEMO.to_string()] {
        let r = e.send("PUT", "/api/skills/demo", json!({"content": content})).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!(
            std::fs::read_to_string(root.join("demo/.git/HEAD")).unwrap(),
            "ref: refs/heads/main\n"
        );
        assert_eq!(std::fs::read(root.join("demo/.git/refs/x")).unwrap(), [0xff, 0]);
        assert_eq!(std::fs::read_to_string(root.join("demo/.env")).unwrap(), "A=1");
    }
    assert_eq!(e.get("/api/skills/demo").await.body["content"], DEMO);
    let vs = enginex_server::skills::store::versions(&e.state, "demo");
    assert_eq!(vs.len(), 3);
    for v in vs {
        let d = root.join(format!(".versions/demo/{}/tree", v.id));
        assert!(!d.join(".git").exists() && !d.join(".env").exists(), "{d:?}");
    }
    // Rien ne traîne à la racine (corbeille, dossier temporaire).
    let stray: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .filter_map(|e| e.unwrap().file_name().into_string().ok())
        .filter(|n| n.starts_with(".tmp-") || n.starts_with(".trash-"))
        .collect();
    assert!(stray.is_empty(), "{stray:?}");
}
