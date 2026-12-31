//! Page Tester : un test lancé avec le faux app-server, contrôles à points,
//! verdict, note visuelle, comparaison, suppression. `cargo build -p enginex-fake-llama` d'abord.

mod common;

use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};

fn exec(code: i64, out: &str) -> Value {
    json!({"expect": "command/exec", "result": {"exitCode": code, "stdout": out, "stderr": ""}})
}

/// Tour « text » puis les réponses aux `command/exec` de l'audit (dans l'ordre).
fn script(execs: &[(i64, &str)]) -> Vec<Value> {
    script_with("text", |s| {
        for (c, o) in execs {
            s.push(exec(*c, o));
        }
    })
}

async fn run_done(e: &Env, id: i64) -> Value {
    e.until(&format!("/api/bench/runs/{id}"), |v| v["status"] != "running")
        .await
}

#[tokio::test]
async fn the_fifteen_tests_are_listed() {
    let e = env().await;
    let r = e.get("/api/bench/cases").await;
    assert_eq!(r.status, StatusCode::OK);
    let list = r.body.as_array().unwrap();
    assert_eq!(list.len(), 15);
    let fam = |f: &str| list.iter().filter(|c| c["family"] == f).count();
    assert_eq!((fam("visual"), fam("code"), fam("tools")), (7, 5, 3));
    assert!(list.iter().all(|c| c["points_max"] == 20), "barème sur 20 partout");
    assert!(
        list.iter()
            .all(|c| c["checks"].as_array().unwrap().iter().any(|k| k["essential"] == true))
    );
}

#[tokio::test]
async fn start_is_refused_for_bad_input_or_a_running_run() {
    let (e, _fake) = env_sessions(&script(&[])).await;
    // Cas inconnu.
    let r = e.send("POST", "/api/bench/runs", json!({"cases": ["nope"]})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    // Aucun preset actif.
    let r = e
        .send("POST", "/api/bench/runs", json!({"cases": ["calculator"]}))
        .await;
    assert!(
        r.status.is_client_error() || r.status == StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        r.text
    );
    make_active_preset(&e).await;
    // Un run déjà actif : 409.
    sqlx::query("INSERT INTO bench_runs (preset_id, status, started_at) VALUES (1, 'running', 1)")
        .execute(e.state.db())
        .await
        .unwrap();
    let r = e
        .send("POST", "/api/bench/runs", json!({"cases": ["calculator"]}))
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
}

/// Sans navigateur joignable, un test visuel n'est pas lancé : le modèle ne
/// travaille pas des minutes pour des contrôles de page tous KO.
#[tokio::test]
async fn a_visual_test_is_refused_without_a_working_browser() {
    let (e, _fake) = env_sessions_cfg(&script(&[]), "", |c| {
        c.web.browser_url = Some("http://127.0.0.1:9".into())
    })
    .await;
    make_active_preset(&e).await;
    let r = e.send("POST", "/api/bench/runs", json!({"cases": ["landing"]})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    assert!(r.text.contains("navigateur de l'audit"), "{}", r.text);
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM bench_runs")
        .fetch_one(e.state.db())
        .await
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn stop_marks_a_running_run_stopped() {
    let e = env().await;
    sqlx::query("INSERT INTO bench_runs (preset_id, status, started_at) VALUES (1, 'running', 1)")
        .execute(e.state.db())
        .await
        .unwrap();
    sqlx::query("INSERT INTO bench_cases (run_id, case_key, status) VALUES (1, 'calculator', 'pending')")
        .execute(e.state.db())
        .await
        .unwrap();
    let r = e.send("POST", "/api/bench/runs/1/stop", json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let run = e.get("/api/bench/runs/1").await.body;
    assert_eq!(run["status"], "stopped");
    // Le cas jamais lancé ne reste pas « en attente ».
    assert_eq!(run["cases"][0]["status"], "failed");
    let again = e.send("POST", "/api/bench/runs/1/stop", json!({})).await;
    assert_eq!(again.status, StatusCode::NOT_FOUND);
    // Un run arrêté se supprime ; un run actif non.
    assert_eq!(
        e.send("DELETE", "/api/bench/runs/1", json!({})).await.status,
        StatusCode::OK
    );
    assert_eq!(e.get("/api/bench/runs/1").await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_test_runs_and_is_checked_with_points() {
    // bugfix : rm des tests cachés, tests fournis OK, tests cachés 7/10, rm final.
    let (e, fake) = env_sessions(&script(&[
        (0, ""),
        (0, "OK"),
        (1, "KO arrondi\nBENCH_SCORE 7/10\n"),
        (0, ""),
    ]))
    .await;
    make_active_preset(&e).await;
    // Une mémoire globale existe : le test ne doit pas la recevoir.
    let mem = e.dir.path().join("data/workspace/memory/memory.md");
    std::fs::create_dir_all(mem.parent().unwrap()).unwrap();
    std::fs::write(&mem, "- SOLUTION-SECRETE\n").unwrap();
    let r = e.send("POST", "/api/bench/runs", json!({"cases": ["bugfix"]})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let id = r.body["id"].as_i64().unwrap();
    let run = run_done(&e, id).await;
    assert_eq!(run["status"], "done", "{run}");
    let c = &run["cases"][0];
    assert_eq!(c["status"], "done", "{c}");
    assert_eq!(c["family"], "code");
    let (st, fi) = (c["started_at"].as_i64().unwrap(), c["finished_at"].as_i64().unwrap());
    assert!(fi >= st, "{c}");
    // 6 (tests fournis) + 7 (prorata 7/10) + 2 (tests intacts) + 0 (jamais lancé les tests).
    assert_eq!(c["points"].as_f64(), Some(15.0), "{c}");
    assert_eq!(c["points_max"], 20);
    assert_eq!(c["verdict"], "partial", "{c}");
    let checks = c["audit"]["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 4);
    assert_eq!(checks[1]["earned"].as_f64(), Some(7.0));
    assert!(checks[1]["proof"].as_str().unwrap().contains("KO arrondi"));
    assert_eq!(checks[2]["ok"], true, "tests fournis intacts : {}", checks[2]);
    assert_eq!(checks[3]["ok"], false, "{}", checks[3]);
    assert!(c["audit"]["metrics"]["turns"].as_i64().unwrap() >= 1, "{c}");
    // Les tests cachés sont écrits seulement pour l'audit, puis retirés par la sandbox.
    let execs = fake.received("command/exec");
    assert_eq!(execs.len(), 4, "{execs:?}");
    let cmd = |i: usize| execs[i]["params"]["command"].to_string();
    assert!(cmd(0).contains("rm -rf .bench-hidden") && cmd(3).contains("rm -rf .bench-hidden"));
    assert!(cmd(2).contains("h_cart.py"));
    // Session : origine bench, un seul tour (ni correction ni essai d'app), sans secrets.
    let sid = c["session_id"].as_str().unwrap();
    let s = e.get(&format!("/api/sessions/{sid}")).await.body;
    assert_eq!(s["turns"].as_array().unwrap().len(), 1, "{s}");
    assert_eq!(s["turns"][0]["origin"], "bench", "{s}");
    assert!(enginex_server::bench::is_bench_session(&e.state, sid).await.unwrap());
    assert!(!may_ask(&e, &fake, sid), "personne ne lit l'écran d'un test");
    let other = new_session(&e, "auto").await;
    assert!(!enginex_server::bench::is_bench_session(&e.state, &other).await.unwrap());
    let text = fake.received("turn/start")[0]["params"]["input"][0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(text.contains("cart.py"), "{text}");
    let instr = fake.received("thread/start")[0]["params"]["developerInstructions"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        !instr.contains("SOLUTION-SECRETE") && !instr.contains("EngineX garde des notes"),
        "{instr}"
    );
    assert!(instr.contains("Session de test"), "{instr}");
    assert!(
        !text.contains("SOLUTION-SECRETE") && !text.contains("<memoire_enginex>"),
        "{text}"
    );
    // Test de code : pas de note visuelle, commentaire accepté.
    let cid = c["id"].as_i64().unwrap();
    let url = format!("/api/bench/runs/{id}/cases/{cid}/rate");
    assert_eq!(
        e.send("POST", &url, json!({"visual": 4})).await.status,
        StatusCode::BAD_REQUEST
    );
    let ok = e.send("POST", &url, json!({"comment": "propre"})).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.text);
    assert_eq!(
        e.get(&format!("/api/bench/runs/{id}")).await.body["cases"][0]["comment"],
        "propre"
    );
    // Résumé du run et comparaison.
    let runs = e.get("/api/bench/runs").await.body;
    let sum = &runs[0]["summary"];
    assert_eq!(
        (sum["passed"].as_i64(), sum["partial"].as_i64()),
        (Some(0), Some(1)),
        "{sum}"
    );
    assert_eq!(sum["result"].as_f64(), Some(75.0), "{sum}");
    let cmp = e.get("/api/bench/compare").await.body;
    assert_eq!(cmp[0]["runs"], 1);
    assert_eq!(cmp[0]["cases"][0]["key"], "bugfix");
    assert_eq!(cmp[0]["cases"][0]["result"].as_f64(), Some(75.0));
    // Supprimer le run supprime sa session.
    assert_eq!(
        e.send("DELETE", &format!("/api/bench/runs/{id}"), json!({}))
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        e.get(&format!("/api/sessions/{sid}")).await.status,
        StatusCode::NOT_FOUND
    );
}

/// Un message écrit pendant un test part quand ses contrôles sont finis.
#[tokio::test]
async fn a_message_written_during_a_test_leaves_after_its_checks() {
    let mut script = script(&[(0, ""), (0, "OK"), (0, "OK\nBENCH_SCORE 10/10\n"), (0, "")]);
    let answer = step_pos(&script, 0, is_send("item/agentMessage/delta"));
    script.insert(answer, json!({"sleep_ms": 900}));
    script.extend(turn_steps("text", 2));
    let (e, fake) = env_sessions(&script).await;
    make_active_preset(&e).await;
    let r = e.send("POST", "/api/bench/runs", json!({"cases": ["bugfix"]})).await;
    let id = r.body["id"].as_i64().unwrap();
    let url = format!("/api/bench/runs/{id}");
    let run = e.until(&url, |v| v["cases"][0]["session_id"].is_string()).await;
    let sid = run["cases"][0]["session_id"].as_str().unwrap();
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    ev.until("codex", |v| v["method"] == "turn/started").await;
    let r = e
        .send(
            "POST",
            &format!("/api/sessions/{sid}/outbox"),
            json!({"text": "Pourquoi ce choix ?"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let run = run_done(&e, id).await;
    assert_eq!(run["cases"][0]["points"].as_f64(), Some(18.0), "{run}");
    ev.until("turn_stored", |v| v["turn"]["id"] == "turn-2").await;
    let last = &fake.received("turn/start")[1]["params"]["input"][0]["text"];
    assert_eq!(last, "Pourquoi ce choix ?");
    assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
}

/// Un run `bugfix` complet, avec la compétence `regle` toujours active.
/// Rend l'environnement, le faux app-server, la série et la session du cas.
async fn run_with_rule(body: Value) -> (Env, FakeAs, Value, String) {
    let (e, fake) = env_sessions(&script(&[(0, ""), (0, "OK"), (0, "OK\nBENCH_SCORE 10/10\n"), (0, "")])).await;
    make_active_preset(&e).await;
    let r = e
        .send(
            "PUT",
            "/api/skills/regle",
            json!({"content": "---\nname: regle\ndescription: d\n---\nToujours dire bonjour.\n"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let r = e.send("PUT", "/api/skills/regle/always", json!({"always": true})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let mut body = body;
    body["cases"] = json!(["bugfix"]);
    let r = e.send("POST", "/api/bench/runs", body).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let id = r.body["id"].as_i64().unwrap();
    let run = run_done(&e, id).await;
    assert_eq!(run["status"], "done", "{run}");
    let sid = run["cases"][0]["session_id"].as_str().unwrap().to_string();
    (e, fake, run, sid)
}

#[tokio::test]
async fn a_run_without_skills_gets_none() {
    let (e, fake, run, sid) = run_with_rule(json!({})).await;
    assert_eq!(run["skills"], false, "{run}");
    let skills = enginex_server::sandboxes::session_dir(&e.state, &sid).join("codex/skills");
    assert_eq!(std::fs::read_dir(&skills).unwrap().count(), 0);
    let instr = fake.received("thread/start")[0]["params"]["developerInstructions"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(!instr.contains("Compétences toujours actives"), "{instr}");
    assert!(!instr.contains("Toujours dire bonjour"), "{instr}");
    assert_eq!(e.get("/api/bench/runs").await.body[0]["skills"], false);
}

#[tokio::test]
async fn a_run_with_skills_gets_them() {
    let (e, fake, run, sid) = run_with_rule(json!({"skills": true})).await;
    assert_eq!(run["skills"], true, "{run}");
    let dir = enginex_server::sandboxes::session_dir(&e.state, &sid);
    assert!(dir.join("codex/skills/regle/SKILL.md").is_file());
    let instr = fake.received("thread/start")[0]["params"]["developerInstructions"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(instr.contains("Compétences toujours actives"), "{instr}");
    assert!(instr.contains("Toujours dire bonjour"), "{instr}");
    assert!(
        !instr.contains("EngineX garde des notes") && !instr.contains("skill_save"),
        "{instr}"
    );
    assert_eq!(e.get("/api/bench/runs").await.body[0]["skills"], true);
}

#[tokio::test]
async fn compare_separates_runs_with_and_without_skills() {
    let e = env().await;
    for (id, sk) in [(1, 1), (2, 0)] {
        sqlx::query("INSERT INTO bench_runs (preset_id, status, started_at, skills) VALUES (1, 'done', 1, ?)")
            .bind(sk)
            .execute(e.state.db())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO bench_cases (run_id, case_key, status, points, points_max, verdict, audited_at) \
             VALUES (?, 'calculator', 'done', 20, 20, 'passed', 2)",
        )
        .bind(id)
        .execute(e.state.db())
        .await
        .unwrap();
    }
    let cmp = e.get("/api/bench/compare").await.body;
    let list = cmp.as_array().unwrap();
    assert_eq!(list.len(), 2, "{cmp}");
    assert_eq!((&list[0]["skills"], &list[1]["skills"]), (&json!(false), &json!(true)));
    assert!(list.iter().all(|c| c["runs"] == 1 && c["preset_id"] == 1));
}

#[tokio::test]
async fn a_visual_test_takes_a_rating_from_1_to_5() {
    let e = env().await;
    sqlx::query("INSERT INTO bench_runs (preset_id, status, started_at) VALUES (1, 'done', 1)")
        .execute(e.state.db())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO bench_cases (run_id, case_key, status, points, points_max, verdict, audited_at) \
         VALUES (1, 'calculator', 'done', 20, 20, 'passed', 2)",
    )
    .execute(e.state.db())
    .await
    .unwrap();
    let url = "/api/bench/runs/1/cases/1/rate";
    assert_eq!(
        e.send("POST", url, json!({"visual": 6})).await.status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        e.send("POST", url, json!({"visual": 0})).await.status,
        StatusCode::BAD_REQUEST
    );
    let r = e.send("POST", url, json!({"visual": 4, "comment": "joli"})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    // Un commentaire seul garde la note.
    assert_eq!(
        e.send("POST", url, json!({"comment": "très joli"})).await.status,
        StatusCode::OK
    );
    let run = e.get("/api/bench/runs/1").await.body;
    assert_eq!(run["cases"][0]["visual"], 4);
    assert_eq!(run["summary"]["visual"].as_f64(), Some(4.0));
    assert_eq!(run["summary"]["to_rate"], 0);
    assert_eq!(run["summary"]["passed"], 1);
    // Pas de capture : 404 ; nom inconnu : 404.
    assert_eq!(
        e.get("/api/bench/cases/1/shots/desktop").await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        e.get("/api/bench/cases/1/shots/..%2Fx").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn rating_is_refused_before_the_audit() {
    let e = env().await;
    sqlx::query("INSERT INTO bench_runs (preset_id, status, started_at) VALUES (1, 'done', 1)")
        .execute(e.state.db())
        .await
        .unwrap();
    sqlx::query("INSERT INTO bench_cases (run_id, case_key, status) VALUES (1, 'calculator', 'running')")
        .execute(e.state.db())
        .await
        .unwrap();
    let r = e
        .send("POST", "/api/bench/runs/1/cases/1/rate", json!({"visual": 3}))
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
}

/// Vrai Chromium : l'audit donne les pages du dossier de la session au
/// navigateur sans réseau ; chaque solution de référence des tests visuels
/// réussit tous ses contrôles de page, captures comprises.
#[tokio::test]
#[ignore = "lancé avec un vrai Chromium (ENGINEX_TEST_BROWSER)"]
async fn real_chromium_audits_the_visual_references() {
    let url = std::env::var("ENGINEX_TEST_BROWSER").expect("ENGINEX_TEST_BROWSER");
    let refs = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/bench/refs");
    for key in [
        "landing",
        "calculator",
        "todo",
        "dashboard",
        "snake",
        "signup",
        "calendar",
    ] {
        let mut steps = script(&[(0, ""); 8]);
        // Le temps de poser la solution dans le dossier avant la fin du tour.
        let end = step_pos(&steps, 0, is_send("turn/completed"));
        steps.insert(end, json!({"sleep_ms": 4000}));
        let (e, _fake) = env_sessions_cfg(&steps, "", |c| c.web.browser_url = Some(url.clone())).await;
        make_active_preset(&e).await;
        let r = e.send("POST", "/api/bench/runs", json!({"cases": [key]})).await;
        assert_eq!(r.status, StatusCode::OK, "{key} : {}", r.text);
        let id = r.body["id"].as_i64().unwrap();
        let run = e
            .until(&format!("/api/bench/runs/{id}"), |v| {
                v["cases"][0]["session_id"].is_string()
            })
            .await;
        let sid = run["cases"][0]["session_id"].as_str().unwrap().to_string();
        let topic = e.dir.path().join("data/workspace/projects/bench/topics/bench");
        let dir = loop {
            let b = e.get(&format!("/api/sessions/{sid}")).await.body;
            if let Some(n) = b["session"]["work_dir"].as_str() {
                break topic.join("sessions").join(n);
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        };
        std::fs::create_dir_all(&dir).unwrap();
        for f in std::fs::read_dir(refs.join(key)).unwrap() {
            let f = f.unwrap().path();
            std::fs::copy(&f, dir.join(f.file_name().unwrap())).unwrap();
        }
        let mut run = Value::Null;
        for _ in 0..240 {
            run = e.get(&format!("/api/bench/runs/{id}")).await.body;
            if run["status"] != "running" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        let c = &run["cases"][0];
        assert_eq!(c["status"], "done", "{key} : {c}");
        let checks = c["audit"]["checks"].as_array().unwrap();
        for ch in checks
            .iter()
            .filter(|ch| ch["kind"] == "page" || ch["kind"] == "console")
        {
            assert_eq!(ch["ok"], true, "{key} : {ch}");
        }
        assert_eq!(c["audit"]["shots"], json!(["desktop", "phone"]), "{key} : {c}");
        eprintln!("{key} : {} / 20", c["points"]);
    }
}

#[tokio::test]
async fn refused_binding_never_opens_a_sandbox() {
    let (e, fake) = env_sessions(&[]).await;
    make_active_preset(&e).await;
    sqlx::query(
        "CREATE TRIGGER refuse_binding BEFORE UPDATE OF session_id ON bench_cases BEGIN SELECT RAISE(IGNORE); END",
    )
    .execute(e.state.db())
    .await
    .unwrap();
    let r = e.send("POST", "/api/bench/runs", json!({"cases":["bugfix"]})).await;
    let run = run_done(&e, r.body["id"].as_i64().unwrap()).await;
    assert_eq!(run["cases"][0]["status"], "failed");
    assert!(fake.log().is_empty());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM chat_sessions")
            .fetch_one(e.state.db())
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn harness_selected_by_preset_uses_only_the_running_case_and_is_scored() {
    use axum::{
        body::Body,
        http::{Request, header},
    };
    use tower::ServiceExt;
    let report = json!({"harness":"mini-swe-agent","ok":true,"version":"3.1.0",
        "events":[{"command":"python3 -m unittest -v","exitCode":0}]})
    .to_string();
    let steps = script_with("text", |s| {
        s.truncate(step_pos(s, 0, |v| v["expect"] == "turn/start"));
        s.push(json!({"sleep_ms":1500}));
        s.push(exec(0, &report));
        s.extend([exec(0, ""), exec(0, "OK"), exec(0, "BENCH_SCORE 10/10"), exec(0, "")]);
    });
    let (e, fake) = env_sessions(&steps).await;
    let preset = make_active_preset(&e).await;
    let mut p = e.get("/api/presets").await.body[0].clone();
    assert_eq!(p["bench_harness"], "codex");
    p["bench_harness"] = json!("mini-swe-agent");
    let r = e.send("PUT", &format!("/api/presets/{preset}"), p).await;
    assert_eq!(r.body["reload_needed"], false, "{}", r.text);
    for b in [
        json!({"skills":true}),
        json!({"cases":["landing"]}),
        json!({"harness":"unknown"}),
        json!({"preset_id":-1}),
    ] {
        assert!(e.send("POST", "/api/bench/runs", b).await.status.is_client_error());
    }
    let r = e.send("POST", "/api/bench/runs", json!({"cases":["bugfix"]})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let id = r.body["id"].as_i64().unwrap();
    let run = e
        .until(&format!("/api/bench/runs/{id}"), |v| {
            v["cases"][0]["session_id"].is_string()
        })
        .await;
    let sid = run["cases"][0]["session_id"].as_str().unwrap();
    for _ in 0..500 {
        if enginex_server::bridge::hub(&e.state, sid).snapshot(Value::Null)["turn"]["id"].is_string() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    // La clé de la fausse devbox n’est pas lisible. La remplacer dans cette base de test.
    sqlx::query("DELETE FROM api_keys WHERE internal=1 AND name=?")
        .bind(format!("sandbox:{sid}"))
        .execute(e.state.db())
        .await
        .unwrap();
    let key = sandbox_key(&e, sid).await;
    let chat = || {
        let req = Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header(header::HOST, "enginex:8090")
            .header(header::AUTHORIZATION, format!("Bearer {key}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({"model":"enginex","messages":[{"role":"user","content":"test"}]}).to_string(),
            ))
            .unwrap();
        e.router.clone().oneshot(req)
    };
    assert_eq!(chat().await.unwrap().status(), StatusCode::OK);
    let run = run_done(&e, id).await;
    assert_eq!(run["configuration"]["harness"], "mini-swe-agent");
    assert_eq!(run["configuration"]["harness_version"], "3.1.0");
    assert_eq!(run["cases"][0]["points"], 20.0, "{}", run["cases"][0]);
    assert!(fake.received("turn/start").is_empty());
    assert_eq!(
        fake.received("command/exec")[0]["params"]["command"][3],
        "mini-swe-agent"
    );
    assert_eq!(chat().await.unwrap().status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn missing_sdk_never_starts_codex_or_audits_the_workspace() {
    let steps = script_with("text", |s| {
        s.truncate(step_pos(s, 0, |v| v["expect"] == "turn/start"));
        s.push(exec(127, ""));
    });
    let (e, fake) = env_sessions(&steps).await;
    make_active_preset(&e).await;
    let r = e
        .send(
            "POST",
            "/api/bench/runs",
            json!({"cases":["bugfix"],"harness":"openhands"}),
        )
        .await;
    let run = run_done(&e, r.body["id"].as_i64().unwrap()).await;
    let c = &run["cases"][0];
    assert_eq!(c["status"], "failed");
    assert!(c["reason"].as_str().unwrap().contains("devbox"), "{}", c["reason"]);
    assert!(c["verdict"].is_null());
    assert!(fake.received("turn/start").is_empty());
    assert_eq!(fake.received("command/exec").len(), 1);
}
