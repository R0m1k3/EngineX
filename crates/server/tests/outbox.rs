//! Messages écrits pendant que le modèle travaille : gardés, envoyés un par un
//! quand le travail finit bien, ou glissés tout de suite dans le tour.
//! `cargo build -p enginex-fake-llama` d'abord.

mod common;

use std::time::Duration;

use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};

/// Le script `text`, arrêté `ms` millisecondes au milieu de sa réponse.
fn paused(ms: u64) -> Vec<Value> {
    script_with("text", |s| {
        let i = step_pos(s, 0, is_send("item/agentMessage/delta"));
        s.insert(i + 1, json!({ "sleep_ms": ms }));
    })
}

async fn write(e: &Env, sid: &str, text: &str) -> Resp {
    e.send("POST", &format!("/api/sessions/{sid}/outbox"), json!({ "text": text }))
        .await
}

async fn send_now(e: &Env, sid: &str, msg: &Value) -> Resp {
    e.send("POST", &format!("/api/sessions/{sid}/outbox/{msg}/send"), json!({}))
        .await
}

/// Ce qu'un écran qui s'ouvre trouve en attente.
async fn waiting(e: &Env, sid: &str) -> Vec<Value> {
    let mut ev = sse(e, &format!("/api/sessions/{sid}/events")).await;
    let snap = ev.until("snapshot", |_| true).await;
    snap["outbox"].as_array().expect("file absente").clone()
}

fn texts(list: &Value) -> Vec<&str> {
    let list = list.as_array().expect("liste");
    list.iter().map(|m| m["text"].as_str().unwrap()).collect()
}

/// Premier texte de chaque `turn/start` reçu par Codex.
fn starts(fake: &FakeAs) -> Vec<String> {
    let text = |s: &Value| s["params"]["input"][0]["text"].as_str().unwrap_or("").to_string();
    fake.received("turn/start").iter().map(text).collect()
}

/// Session dont le premier tour est au milieu de sa réponse.
async fn answering(e: &Env, text: &str) -> (String, Sse) {
    make_active_preset(e).await;
    let sid = new_session(e, "auto").await;
    let mut ev = sse(e, &format!("/api/sessions/{sid}/events")).await;
    let r = turn(e, &sid, text).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    ev.until("codex", |v| v["method"] == "item/agentMessage/delta").await;
    (sid, ev)
}

/// Session dont le premier tour vient de finir : sa vérification tourne jusqu'à ce que
/// `then` y réponde, et les messages `texts` attendent.
async fn verifying(then: Vec<Value>, texts: &[&str]) -> (Env, FakeAs, String, Sse) {
    let mut script = script_with("text", |s| {
        let i = step_pos(s, 0, is_send("turn/completed"));
        s.insert(i, json!({"sleep_ms": 700}));
    });
    script.push(json!({"expect": "command/exec", "defer": true}));
    script.extend(then);
    let (e, fake) = env_sessions(&script).await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    let dir = work_dir(&e, &sid).await;
    std::fs::create_dir_all(dir.join(".enginex")).unwrap();
    let recipe = "[[step]]\nname = \"rapide\"\nrun = \"true\"\n";
    std::fs::write(dir.join(".enginex/verify.toml"), recipe).unwrap();
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    turn(&e, &sid, "un").await;
    ev.until("codex", |v| v["method"] == "turn/started").await;
    std::fs::write(dir.join("a.txt"), "x").unwrap();
    for text in texts {
        assert_eq!(write(&e, &sid, text).await.status, StatusCode::ACCEPTED);
    }
    ev.until("verify", |v| v["status"] == "running").await;
    while fake.received("command/exec").is_empty() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    (e, fake, sid, ev)
}

/// La vérification finit seule, `ms` millisecondes plus tard.
fn passes(ms: u64) -> Vec<Value> {
    let result = json!({"exitCode": 0, "stdout": "", "stderr": ""});
    vec![
        json!({"sleep_ms": ms}),
        json!({"answer": "command/exec", "result": result}),
    ]
}

/// Arrêtée, elle met `ms` millisecondes à finir.
fn stops(ms: u64) -> Vec<Value> {
    let result = json!({"exitCode": -1, "stdout": "", "stderr": ""});
    vec![
        json!({"expect": "command/exec/terminate"}),
        json!({"sleep_ms": ms}),
        json!({"answer": "command/exec", "result": result}),
    ]
}

#[tokio::test]
async fn waiting_messages_leave_one_by_one_when_the_turn_ends() {
    let mut script = paused(800);
    script.extend(turn_steps("text", 2));
    script.extend(turn_steps("text", 3));
    let (e, fake) = env_sessions(&script).await;
    let (sid, mut ev) = answering(&e, "un").await;
    // Le même envoi répété (réponse perdue) ne compte qu'une fois.
    for _ in 0..2 {
        let body = json!({"text": "deux", "client_id": "envoi-1"});
        let r = e.send("POST", &format!("/api/sessions/{sid}/outbox"), body).await;
        assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    }
    assert_eq!(write(&e, &sid, "trois").await.status, StatusCode::ACCEPTED);
    assert_eq!(write(&e, &sid, " ").await.status, StatusCode::BAD_REQUEST);
    let list = ev.until("outbox", |v| v["items"].as_array().unwrap().len() == 2).await;
    assert_eq!(texts(&list["items"]), ["deux", "trois"]);
    assert_eq!(json!(waiting(&e, &sid).await), list["items"], "écran ouvert après coup");
    for id in ["turn-1", "turn-2", "turn-3"] {
        let t = ev.until("turn_stored", |_| true).await;
        assert_eq!(
            (&t["turn"]["id"], &t["turn"]["status"]),
            (&json!(id), &json!("completed"))
        );
    }
    assert_eq!(starts(&fake), ["un", "deux", "trois"]);
    let s = e.get(&format!("/api/sessions/{sid}")).await.body;
    let kinds: Vec<&str> = s["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["userMessage", "agentMessage"].repeat(3));
    assert!(waiting(&e, &sid).await.is_empty());
    assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
}

/// Le tour finit pendant que le message arrive : il part tout de suite.
#[tokio::test]
async fn a_message_that_finds_nothing_running_leaves_at_once() {
    let (e, fake) = env_sessions(&script_with("text", |_| {})).await;
    make_active_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    assert_eq!(write(&e, &sid, "Dis bonjour").await.status, StatusCode::ACCEPTED);
    let t = ev.until("turn_stored", |_| true).await;
    assert_eq!(t["turn"]["status"], "completed", "{t}");
    assert_eq!(starts(&fake), ["Dis bonjour"]);
    assert!(waiting(&e, &sid).await.is_empty());
}

#[tokio::test]
async fn a_stopped_turn_keeps_the_message_until_it_is_sent_by_hand() {
    let mut script = script_with("interrupt", |_| {});
    script.extend(turn_steps("text", 2));
    let (e, fake) = env_sessions(&script).await;
    let (sid, mut ev) = answering(&e, "Parle longtemps").await;
    write(&e, &sid, "La suite").await;
    write(&e, &sid, "Une erreur").await;
    e.send("POST", &format!("/api/sessions/{sid}/interrupt"), json!({}))
        .await;
    let t = ev.until("turn_stored", |_| true).await;
    assert_eq!(t["turn"]["status"], "interrupted");
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(starts(&fake).len(), 1, "rien ne part après un arrêt");
    let list = waiting(&e, &sid).await;
    assert!(
        list.len() == 2 && list.iter().all(|m| m["held"] == "interrupted"),
        "{list:?}"
    );

    let gone = format!("/api/sessions/{sid}/outbox/{}", list[1]["id"]);
    assert_eq!(e.send("DELETE", &gone, json!({})).await.status, StatusCode::OK);
    assert_eq!(e.send("DELETE", &gone, json!({})).await.status, StatusCode::NOT_FOUND);
    let r = send_now(&e, &sid, &list[0]["id"]).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let t = ev.until("turn_stored", |_| true).await;
    assert_eq!(t["turn"]["status"], "completed", "{t}");
    assert_eq!(starts(&fake), ["Parle longtemps", "La suite"]);
    assert!(waiting(&e, &sid).await.is_empty());
    assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
}

/// « Envoyer maintenant », échange enregistré avec le vrai Codex : la réponse en
/// cours est coupée, le message prend sa place dans la conversation.
#[tokio::test]
async fn the_model_reads_a_message_in_the_middle_of_its_answer() {
    let (e, fake) = env_sessions(&script_with("steer", |_| {})).await;
    let (sid, mut ev) = answering(&e, "Compte jusqu'à vingt").await;
    let path = format!("/api/sessions/{sid}/outbox");
    for (client, text) in [("envoi-1", "Arrête à trois"), ("envoi-2", "Continue ensuite")] {
        let r = e.send("POST", &path, json!({"text": text, "client_id": client})).await;
        assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    }
    let first = waiting(&e, &sid).await[0]["id"].clone();
    let r = send_now(&e, &sid, &first).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let read = ev.until("steered", |_| true).await;
    assert_eq!(read["item"]["text"], "Arrête à trois", "{read}");
    assert_eq!(read["dropped"], json!(["item-2"]), "la réponse coupée quitte l'écran");
    ev.until("turn_stored", |v| v["turn"]["id"] == "turn-2").await;
    let s = e.get(&format!("/api/sessions/{sid}")).await.body;
    let said: Vec<(&str, &str)> = s["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| (i["turn_id"].as_str().unwrap(), i["data"]["text"].as_str().unwrap()))
        .collect();
    assert_eq!(
        said,
        [
            ("turn-1", "Compte jusqu'à vingt"),
            ("turn-1", "Arrête à trois"),
            ("turn-1", "Arrêté à trois."),
            ("turn-2", "Continue ensuite"),
            ("turn-2", "Voilà la suite."),
        ]
    );
    assert!(waiting(&e, &sid).await.is_empty());
    // Un retour avant ce tour rend les deux textes.
    let r = e
        .send(
            "POST",
            &format!("/api/sessions/{sid}/turns/turn-1/revert"),
            json!({"conversation": true}),
        )
        .await;
    assert_eq!(
        r.body["user"]["text"], "Compte jusqu'à vingt\n\nArrête à trois",
        "{}",
        r.text
    );
    assert!(fake.unexpected().iter().all(|m| m["method"] == "thread/revert"));
}

/// Codex a pris le message, mais la réponse finit sans qu'il l'ait lu : le
/// message n'est pas perdu, il devient le tour suivant.
#[tokio::test]
async fn a_message_the_model_did_not_read_becomes_the_next_turn() {
    let mut script = script_with("text", |s| {
        let i = step_pos(s, 0, is_send("item/agentMessage/delta"));
        s.insert(i + 1, json!({"expect": "turn/steer", "result": {"turnId": "$turn:1"}}));
    });
    script.extend(turn_steps("text", 2));
    let (e, fake) = env_sessions(&script).await;
    let (sid, mut ev) = answering(&e, "un").await;
    write(&e, &sid, "deux").await;
    let id = waiting(&e, &sid).await[0]["id"].clone();
    let r = send_now(&e, &sid, &id).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let sent = ev.until("outbox", |v| v["items"][0]["sending"] == true).await;
    assert_eq!(texts(&sent["items"]), ["deux"]);
    let steer = &fake.received("turn/steer")[0]["params"];
    assert_eq!(steer["expectedTurnId"], "turn-1", "{steer}");
    assert_eq!(steer["input"][0]["text"], "deux", "{steer}");
    for id in ["turn-1", "turn-2"] {
        ev.until("turn_stored", |v| v["turn"]["id"] == id).await;
    }
    assert_eq!(starts(&fake), ["un", "deux"]);
    assert!(waiting(&e, &sid).await.is_empty());
    assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
}

/// Codex refuse (résumé en cours, tour fini entre-temps) : le message reste.
#[tokio::test]
async fn a_refused_message_stays_and_leaves_at_the_end() {
    let mut script = script_with("text", |s| {
        let i = step_pos(s, 0, is_send("item/agentMessage/delta"));
        let error = json!({"code": -32600, "message": "cannot steer a compact turn"});
        s.insert(i + 1, json!({"expect": "turn/steer", "error": error}));
    });
    script.extend(turn_steps("text", 2));
    let (e, fake) = env_sessions(&script).await;
    let (sid, mut ev) = answering(&e, "un").await;
    write(&e, &sid, "deux").await;
    let id = waiting(&e, &sid).await[0]["id"].clone();
    let r = send_now(&e, &sid, &id).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    assert!(r.body["detail"].as_str().unwrap().contains("partira"), "{}", r.text);
    ev.until("turn_stored", |v| v["turn"]["id"] == "turn-2").await;
    assert_eq!(starts(&fake), ["un", "deux"]);
    assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
}

/// Le message attend la vérification : elle appartient encore au travail en cours.
#[tokio::test]
async fn the_verification_comes_before_the_waiting_message() {
    let mut then = passes(0);
    then.extend(turn_steps("text", 2));
    let (_e, fake, _sid, mut ev) = verifying(then, &["deux"]).await;
    ev.until("verify", |v| v["status"] == "passed").await;
    ev.until("turn_stored", |v| v["turn"]["id"] == "turn-2").await;
    assert_eq!(starts(&fake), ["un", "deux"]);
    assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
}

/// Pendant la vérification, l'écran n'a plus de tour en cours : il envoie tout droit.
#[tokio::test]
async fn a_message_written_during_the_verification_stays_behind_the_first() {
    let mut then = passes(800);
    then.extend(turn_steps("text", 2));
    then.extend(turn_steps("text", 3));
    let (e, fake, sid, mut ev) = verifying(then, &["deux"]).await;
    let r = turn(&e, &sid, "trois").await;
    assert_eq!(r.body["error"], "turn_in_progress", "{}", r.text);
    // L'écran le met alors dans la file.
    write(&e, &sid, "trois").await;
    ev.until("verify", |v| v["status"] == "passed").await;
    ev.until("turn_stored", |v| v["turn"]["id"] == "turn-3").await;
    assert_eq!(starts(&fake), ["un", "deux", "trois"]);
    assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
}

/// « Résumer » ne coupe pas la vérification du tour qui vient de finir.
#[tokio::test]
async fn a_summary_waits_for_the_end_of_the_verification() {
    let (e, _fake, sid, mut ev) = verifying(passes(800), &[]).await;
    let r = e.send("POST", &format!("/api/sessions/{sid}/compact"), json!({})).await;
    assert_eq!(r.body["error"], "turn_in_progress", "{}", r.text);
    let v = ev.until("verify", |v| v["status"] != "running").await;
    assert_eq!(v["status"], "passed", "{v}");
}

/// « Arrêter » pendant la vérification : le message ne part pas non plus.
#[tokio::test]
async fn a_stopped_verification_keeps_the_message() {
    let (e, fake, sid, mut ev) = verifying(stops(0), &["deux"]).await;
    e.send("POST", &format!("/api/sessions/{sid}/interrupt"), json!({}))
        .await;
    ev.until("verify", |v| v["status"] == "cancelled").await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(starts(&fake), ["un"]);
    let list = waiting(&e, &sid).await;
    assert!(list.len() == 1 && list[0]["held"] == "interrupted", "{list:?}");
}

/// Envoyer un message arrête d'abord la vérification, ce qui peut prendre des secondes.
/// Retiré pendant ce temps, il ne part pas et laisse sa place au suivant.
#[tokio::test]
async fn a_message_removed_while_it_leaves_is_not_sent() {
    let mut then = stops(1200);
    then.extend(turn_steps("text", 2));
    let (e, fake, sid, mut ev) = verifying(then, &["deux", "trois"]).await;
    let id = waiting(&e, &sid).await[0]["id"].clone();
    let path = format!("/api/sessions/{sid}/outbox/{id}");
    let remove = async {
        tokio::time::sleep(Duration::from_millis(400)).await;
        e.send("DELETE", &path, json!({})).await
    };
    let (sent, removed) = tokio::join!(send_now(&e, &sid, &id), remove);
    assert_eq!(removed.status, StatusCode::OK, "{}", removed.text);
    assert_eq!(sent.status, StatusCode::ACCEPTED, "{}", sent.text);
    ev.until("turn_stored", |v| v["turn"]["id"] == "turn-2").await;
    assert_eq!(starts(&fake), ["un", "trois"]);
    assert!(waiting(&e, &sid).await.is_empty());
    assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
}

/// Message en pause puis « Envoyer maintenant » : refusé par Codex, ou pas lu à temps, il
/// part à la fin du tour, comme l'écran l'annonce.
#[tokio::test]
async fn a_paused_message_sent_by_hand_leaves_at_the_end_at_the_latest() {
    let error = json!({"code": -32600, "message": "cannot steer a compact turn"});
    for (reply, status) in [
        (json!({"error": error}), StatusCode::BAD_REQUEST),
        (json!({"result": {"turnId": "$turn:2"}}), StatusCode::ACCEPTED),
    ] {
        let mut script = script_with("interrupt", |_| {});
        let mut second = turn_steps("text", 2);
        let i = step_pos(&second, 0, is_send("item/agentMessage/delta"));
        let mut steer = json!({"expect": "turn/steer"});
        steer
            .as_object_mut()
            .unwrap()
            .extend(reply.as_object().unwrap().clone());
        second.insert(i + 1, steer);
        script.extend(second);
        script.extend(turn_steps("text", 3));
        let (e, fake) = env_sessions(&script).await;
        let (sid, mut ev) = answering(&e, "un").await;
        write(&e, &sid, "deux").await;
        e.send("POST", &format!("/api/sessions/{sid}/interrupt"), json!({}))
            .await;
        ev.until("turn_stored", |v| v["turn"]["status"] == "interrupted").await;
        turn(&e, &sid, "trois").await;
        ev.until("codex", |v| v["method"] == "item/agentMessage/delta").await;
        let id = waiting(&e, &sid).await[0]["id"].clone();
        let r = send_now(&e, &sid, &id).await;
        assert_eq!(r.status, status, "{}", r.text);
        ev.until("turn_stored", |v| v["turn"]["id"] == "turn-3").await;
        assert_eq!(starts(&fake), ["un", "trois", "deux"]);
        assert!(waiting(&e, &sid).await.is_empty());
        assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
    }
}

/// Un message refusé retient ceux qui le suivent : ils s'appuient souvent sur lui.
#[tokio::test]
async fn a_refused_message_keeps_the_next_ones_behind_it() {
    let (e, fake) = env_sessions(&paused(900)).await;
    let (sid, mut ev) = answering(&e, "un").await;
    write(&e, &sid, "deux").await;
    write(&e, &sid, "trois").await;
    // Son image a disparu du disque.
    sqlx::query("UPDATE outbox SET attachments = '[\"perdue.png\"]' WHERE text = 'deux'")
        .execute(e.state.db())
        .await
        .unwrap();
    ev.until("turn_stored", |_| true).await;
    let list = ev.until("outbox", |v| !v["items"][0]["held"].is_null()).await;
    assert_eq!(texts(&list["items"]), ["deux", "trois"]);
    assert_eq!(list["items"][0]["held"], "bad_request", "{list}");
    let list = waiting(&e, &sid).await;
    assert_eq!(list[1]["held"], "blocked", "{list:?}");
    assert_eq!(starts(&fake), ["un"]);
}

/// Sandbox perdue au milieu du tour : le message ne part pas dans la suivante.
#[tokio::test]
async fn a_lost_sandbox_keeps_the_message() {
    let script = script_with("text", |s| {
        let i = step_pos(s, 0, is_send("item/agentMessage/delta"));
        s.insert(i + 1, json!({"sleep_ms": 800}));
        s.insert(i + 2, json!({"close": true}));
    });
    let (e, fake) = env_sessions(&script).await;
    let (sid, mut ev) = answering(&e, "un").await;
    write(&e, &sid, "deux").await;
    let t = ev.until("turn_stored", |_| true).await;
    assert_eq!(t["turn"]["status"], "failed", "{t}");
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(starts(&fake), ["un"]);
    let list = waiting(&e, &sid).await;
    assert!(list.len() == 1 && list[0]["held"] == "failed", "{list:?}");
}

/// Le modèle ne lit pas les images : le dire tout de suite, pas en faisant échouer le tour.
#[tokio::test]
async fn an_image_the_model_cannot_read_stays_out_of_the_turn() {
    // Changer de modèle relance la sandbox : deux lancements de Codex.
    let script = script_with("resume", |s| {
        let i = step_pos(s, 0, is_send("item/agentMessage/delta"));
        s.insert(i + 1, json!({"sleep_ms": 1200}));
    });
    let (e, fake) = env_sessions(&script).await;
    make_active_preset(&e).await;
    let vision = vision_preset(&e).await;
    let sid = new_session(&e, "auto").await;
    let up = upload(&e, &format!("/api/sessions/{sid}/attachments"), "image/png", png(4, 4)).await;
    let body = json!({"text": "Comme ici", "attachments": [up.body["id"]]});
    let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
    turn(&e, &sid, "un").await;
    ev.until("codex", |v| v["method"] == "item/agentMessage/delta").await;
    let path = format!("/api/sessions/{sid}/outbox");
    let r = e.send("POST", &path, body.clone()).await;
    assert_eq!(r.body["error"], "no_vision", "{}", r.text);
    assert!(waiting(&e, &sid).await.is_empty());

    // Le modèle choisi pour la suite les lit, pas celui qui travaille encore.
    let change = json!({"preset_id": vision});
    e.send("PATCH", &format!("/api/sessions/{sid}"), change).await;
    let r = e.send("POST", &path, body).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let id = waiting(&e, &sid).await[0]["id"].clone();
    let r = send_now(&e, &sid, &id).await;
    assert_eq!(r.body["error"], "no_vision", "{}", r.text);
    for _ in 0..2 {
        let t = ev.until("turn_stored", |_| true).await;
        assert_eq!(t["turn"]["status"], "completed", "{t}");
    }
    assert_eq!(starts(&fake), ["un", "Comme ici"]);
    assert!(fake.unexpected().is_empty(), "{:?}", fake.unexpected());
}

/// Session menée par un agent ou une tâche planifiée : son compte rendu reste le
/// sien, le message part ensuite.
#[tokio::test]
async fn a_message_written_during_a_background_run_waits_for_its_report() {
    let agent = json!({"name": "Rapport", "role": "Écris le rapport."});
    let cron = json!({"name": "Rapport", "kind": "prompt", "body": "Écris le rapport.", "schedule": "every:60"});
    for (route, mut body) in [("/api/agents", agent), ("/api/crons", cron)] {
        let mut script = paused(1500);
        script.extend(turn_steps("text", 2));
        let (e, fake) = env_sessions(&script).await;
        make_active_preset(&e).await;
        body["topic_id"] = json!(inbox(&e).await);
        let id = e.send("POST", route, body).await.body["id"].clone();
        e.send("POST", &format!("{route}/{id}/run"), json!({})).await;
        let runs = format!("{route}/{id}/runs");
        let run = e.until(&runs, |v| v[0]["session_id"].is_string()).await;
        let sid = run[0]["session_id"].as_str().unwrap().to_string();
        let mut ev = sse(&e, &format!("/api/sessions/{sid}/events")).await;
        ev.until("snapshot", |_| true).await;
        write(&e, &sid, "Et le graphique ?").await;
        let run = e.until(&runs, |v| v[0]["status"] != "running").await;
        assert_eq!(run[0]["status"], "ok", "{run}");
        ev.until("turn_stored", |v| v["turn"]["id"] == "turn-2").await;
        let last = starts(&fake).pop().unwrap();
        assert_eq!(last, "Et le graphique ?");
        let s = e.get(&format!("/api/sessions/{sid}")).await.body;
        assert_eq!(s["turns"][1]["origin"], "user", "{}", s["turns"]);
        let took = |t: &Value, k: &str| t[k].as_i64().unwrap();
        assert!(
            took(&run[0], "ended_at") <= took(&s["turns"][1], "started_at"),
            "le compte rendu est rendu avant le message : {run} {}",
            s["turns"]
        );
    }
}

#[tokio::test]
async fn a_restart_keeps_the_messages_without_sending_them() {
    let e = env().await;
    let sid = new_session(&e, "auto").await;
    sqlx::query(
        "INSERT INTO outbox(session_id,client_id,text,attachments,created_at) VALUES(?,'a','plus tard','[]',1)",
    )
    .bind(&sid)
    .execute(e.state.db())
    .await
    .unwrap();
    let dir = e.dir.path().join("data");
    e.state.db().close().await;
    let pool = enginex_server::db::open(&dir).await.unwrap();
    let kept: (String, Option<String>) = sqlx::query_as("SELECT text, held FROM outbox")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(kept, ("plus tard".to_string(), Some("restart".to_string())));
}

#[tokio::test]
async fn a_vault_secret_is_not_written_in_the_waiting_list() {
    let (e, _fake) = env_sessions(&paused(600)).await;
    let secret = "jeton-tres-secret-42";
    let body = json!({"scope": "global", "name": "JETON", "value": secret});
    let r = e.send("PUT", "/api/vault", body).await;
    assert!(r.status.is_success(), "{}", r.text);
    let (sid, _ev) = answering(&e, "un").await;
    write(&e, &sid, &format!("Utilise {secret}")).await;
    let kept: String = sqlx::query_scalar("SELECT text FROM outbox")
        .fetch_one(e.state.db())
        .await
        .unwrap();
    assert_eq!(kept, "Utilise ***");
}
