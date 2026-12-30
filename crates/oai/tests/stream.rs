mod common;

use common::{counter_ids, fixture_path, golden};
use enginex_oai::{NameMap, Translator};
use serde_json::{Value, json};

fn names() -> NameMap {
    let mut n = NameMap::new();
    n.insert(None, "exec_command");
    n.insert(Some("mcp__test"), "echo");
    n
}

fn run(file: &str) -> Vec<Value> {
    let mut t = Translator::new("resp_1".into(), "qwen".into(), names(), counter_ids());
    let mut events = t.start();
    let raw = std::fs::read_to_string(fixture_path(file)).unwrap();
    let mut done = false;
    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        if line.trim() == "[DONE]" {
            done = true;
            break;
        }
        events.extend(t.push_chunk(&serde_json::from_str(line).unwrap()));
    }
    events.extend(t.finish(done));
    let seqs: Vec<u64> = events
        .iter()
        .map(|e| e.data["sequence_number"].as_u64().unwrap())
        .collect();
    assert_eq!(
        seqs,
        (0..events.len() as u64).collect::<Vec<_>>(),
        "sequence_number croissant"
    );
    for e in &events {
        assert_eq!(e.data["type"], e.name);
        assert!(e.to_sse().starts_with(&format!("event: {}\ndata: {{", e.name)));
    }
    events.into_iter().map(|e| e.data).collect()
}

fn names_of(ev: &[Value]) -> Vec<&str> {
    ev.iter().map(|e| e["type"].as_str().unwrap()).collect()
}

#[test]
fn text() {
    let ev = run("chat-chunks-text.jsonl");
    golden("expected-events-text.json", &json!(ev));
    let last = ev.last().unwrap();
    assert_eq!(last["type"], "response.completed");
    assert_eq!(last["response"]["output"][0]["content"][0]["text"], "Bonjour");
    assert_eq!(last["response"]["usage"]["input_tokens_details"]["cached_tokens"], 100);
    assert_eq!(last["response"]["usage"]["total_tokens"], 128);
}

#[test]
fn reasoning_then_tool() {
    let ev = run("chat-chunks-reasoning-tool.jsonl");
    golden("expected-events-reasoning-tool.json", &json!(ev));
    let out = &ev.last().unwrap()["response"]["output"];
    assert_eq!(out[0]["type"], "reasoning");
    assert_eq!(out[0]["content"][0]["text"], "Je dois lister.");
    assert_eq!(out[1]["type"], "function_call");
    assert_eq!(out[1]["name"], "echo");
    assert_eq!(out[1]["namespace"], "mcp__test");
    assert_eq!(out[1]["call_id"], "call_abc");
    assert_eq!(out[1]["arguments"], "{\"text\":\"hi\"}");
    let done: Vec<&Value> = ev.iter().filter(|e| e["type"] == "response.output_item.done").collect();
    assert_eq!(done[1]["output_index"], 1);
}

#[test]
fn parallel_tools() {
    let ev = run("chat-chunks-parallel-tools.jsonl");
    golden("expected-events-parallel-tools.json", &json!(ev));
    let out = &ev.last().unwrap()["response"]["output"];
    assert_eq!(out.as_array().unwrap().len(), 2);
    assert!(
        out[0]["call_id"].as_str().unwrap().starts_with("call_"),
        "id absent → call_ généré"
    );
    assert!(out[0].get("namespace").is_none());
    assert_eq!(out[1]["call_id"], "call_2");
    assert_eq!(out[1]["arguments"], "{\"cmd\":\"pwd\"}");
    // Usage absent → zéros.
    assert_eq!(ev.last().unwrap()["response"]["usage"]["input_tokens"], 0);
}

#[test]
fn truncated_call_becomes_a_notice() {
    let ev = run("chat-chunks-length-tool.jsonl");
    let types = names_of(&ev);
    // L'appel coupé n'est jamais « terminé » : Codex ne l'exécute ni ne le garde.
    assert!(
        !ev.iter()
            .any(|e| e["type"] == "response.output_item.done" && e["item"]["type"] == "function_call"),
        "{types:?}"
    );
    let last = ev.last().unwrap();
    assert_eq!(last["type"], "response.completed");
    let out = last["response"]["output"].as_array().unwrap();
    assert_eq!(out.len(), 2, "réflexion + message");
    assert_eq!(out[0]["type"], "reasoning");
    let text = out[1]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("32768 jetons"), "{text}");
    assert!(text.contains("`exec_command`"), "{text}");
    assert!(text.contains("plusieurs fichiers"), "{text}");
}

#[test]
fn complete_call_survives_length() {
    // Coupé juste après un appel complet : il reste transmis.
    let raw = std::fs::read_to_string(fixture_path("chat-chunks-reasoning-tool.jsonl")).unwrap();
    let mut t = Translator::new("resp_1".into(), "qwen".into(), names(), counter_ids());
    let mut ev = t.start();
    for line in raw.lines().filter(|l| !l.trim().is_empty() && l.trim() != "[DONE]") {
        let mut c: Value = serde_json::from_str(line).unwrap();
        if c["choices"][0]["finish_reason"] == "tool_calls" {
            c["choices"][0]["finish_reason"] = json!("length");
        }
        ev.extend(t.push_chunk(&c));
    }
    ev.extend(t.finish(true));
    let ev: Vec<Value> = ev.into_iter().map(|e| e.data).collect();
    let last = ev.last().unwrap();
    assert_eq!(last["type"], "response.incomplete");
    assert!(
        last["response"]["output"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["type"] == "function_call" && i["arguments"] == "{\"text\":\"hi\"}")
    );
}

#[test]
fn length_is_incomplete() {
    let ev = run("chat-chunks-length.jsonl");
    golden("expected-events-length.json", &json!(ev));
    let last = ev.last().unwrap();
    assert_eq!(last["type"], "response.incomplete");
    assert_eq!(last["response"]["incomplete_details"]["reason"], "max_output_tokens");
}

#[test]
fn error_is_failed() {
    let ev = run("chat-chunks-error.jsonl");
    golden("expected-events-error.json", &json!(ev));
    let last = ev.last().unwrap();
    assert_eq!(last["type"], "response.failed");
    assert_eq!(last["response"]["error"]["code"], "server_error");
    assert_eq!(last["response"]["error"]["message"], "slot crashed");
    assert_eq!(names_of(&ev).iter().filter(|n| **n == "response.failed").count(), 1);
}

#[test]
fn no_done_is_failed() {
    let ev = run("chat-chunks-no-done.jsonl");
    golden("expected-events-no-done.json", &json!(ev));
    assert_eq!(ev.last().unwrap()["type"], "response.failed");
}

#[test]
fn keepalive_and_fail() {
    let mut t = Translator::new("resp_1".into(), "qwen".into(), NameMap::new(), counter_ids());
    let start = t.start();
    assert_eq!(
        names_of(&start.iter().map(|e| e.data.clone()).collect::<Vec<_>>()),
        ["response.created", "response.in_progress"]
    );
    let k = t.keepalive();
    assert_eq!(k.name, "response.in_progress");
    assert_eq!(k.data["sequence_number"], 2);
    let f = t.fail("context_length_exceeded", "trop long");
    assert_eq!(f[0].data["response"]["error"]["code"], "context_length_exceeded");
    assert!(t.finish(true).is_empty(), "rien après la fin");
}

fn chunk(delta: Value, finish: Option<&str>) -> Value {
    json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
}

#[test]
fn only_reasoning_then_retry_continues_the_same_response() {
    let mut t = Translator::new("resp_1".into(), "qwen".into(), names(), counter_ids());
    t.start();
    assert!(!t.only_reasoning(), "rien encore");
    t.push_chunk(&chunk(json!({"reasoning_content": "je rédige le code ici"}), None));
    t.push_chunk(&chunk(json!({}), Some("stop")));
    assert!(t.only_reasoning());
    let closed = t.prepare_retry();
    assert_eq!(closed[0].data["type"], "response.reasoning_text.done");
    assert_eq!(t.finish_reason(), None);
    assert!(t.only_reasoning(), "toujours rien d'autre que la réflexion close");
    // Seconde requête : un appel d'outil, la réponse finit avec les deux.
    t.push_chunk(&chunk(json!({"reasoning_content": "j'écris"}), None));
    t.push_chunk(&chunk(
        json!({"tool_calls": [{"index": 0, "id": "c1", "type": "function",
            "function": {"name": "exec_command", "arguments": "{\"cmd\":\"ls\"}"}}]}),
        None,
    ));
    t.push_chunk(&chunk(json!({}), Some("tool_calls")));
    assert!(!t.only_reasoning());
    let end = t.finish(true);
    let r = &end.last().unwrap().data["response"];
    assert_eq!(r["status"], "completed");
    let kinds: Vec<&str> = r["output"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["type"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["reasoning", "reasoning", "function_call"]);
}

#[test]
fn text_or_call_is_not_only_reasoning() {
    let mut t = Translator::new("resp_1".into(), "qwen".into(), names(), counter_ids());
    t.start();
    t.push_chunk(&chunk(json!({"reasoning_content": "hmm"}), None));
    t.push_chunk(&chunk(json!({"content": "Voilà."}), Some("stop")));
    assert!(!t.only_reasoning());
}

/// Annonce sans action, puis relance dans la même réponse.
fn announced() -> Translator {
    let mut t = Translator::new("resp_1".into(), "qwen".into(), names(), counter_ids());
    t.start();
    assert_eq!(t.text_without_call().as_deref(), Some(""), "rien encore");
    t.push_chunk(&chunk(json!({"content": "Je l'ajoute "}), None));
    t.push_chunk(&chunk(json!({"content": "à config.js."}), Some("stop")));
    assert_eq!(t.text_without_call().as_deref(), Some("Je l'ajoute à config.js."));
    let closed = t.prepare_retry();
    assert_eq!(closed.last().unwrap().data["type"], "response.output_item.done");
    t.expect_done();
    t
}

fn output(end: &[enginex_oai::Event]) -> Vec<String> {
    let r = &end.last().unwrap().data["response"];
    assert_eq!(r["status"], "completed", "{r}");
    r["output"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| match i["type"].as_str().unwrap() {
            "message" => i["content"][0]["text"].as_str().unwrap().to_string(),
            k => k.to_string(),
        })
        .collect()
}

#[test]
fn an_announced_action_can_be_followed_by_its_call() {
    let mut t = announced();
    t.push_chunk(&chunk(
        json!({"tool_calls": [{"index": 0, "id": "c1", "type": "function",
            "function": {"name": "exec_command", "arguments": "{\"cmd\":\"ls\"}"}}]}),
        Some("tool_calls"),
    ));
    assert_eq!(t.text_without_call(), None);
    assert_eq!(output(&t.finish(true)), ["Je l'ajoute à config.js.", "function_call"]);
}

#[test]
fn done_after_an_announced_action_stays_invisible() {
    let mut t = announced();
    let mut seen = Vec::new();
    for d in ["DO", "NE", ".\n"] {
        seen.extend(t.push_chunk(&chunk(json!({"content": d}), None)));
    }
    seen.extend(t.push_chunk(&chunk(json!({}), Some("stop"))));
    assert!(seen.is_empty(), "{seen:?}");
    assert_eq!(output(&t.finish(true)), ["Je l'ajoute à config.js."]);
}

#[test]
fn another_answer_after_an_announced_action_is_shown_whole() {
    let mut t = announced();
    let mut deltas = String::new();
    for d in ["Do", "ne: MOONS", " est exporté."] {
        for e in t.push_chunk(&chunk(json!({"content": d}), None)) {
            deltas.push_str(e.data["delta"].as_str().unwrap_or_default());
        }
    }
    assert_eq!(deltas, "Done: MOONS est exporté.");
    assert_eq!(
        output(&t.finish(true)),
        ["Je l'ajoute à config.js.", "Done: MOONS est exporté."]
    );

    // Un début de mot retenu n'est pas perdu.
    let mut t = announced();
    t.push_chunk(&chunk(json!({"content": "Do"}), Some("stop")));
    assert_eq!(output(&t.finish(true)), ["Je l'ajoute à config.js.", "Do"]);
}

/// La réponse tenait déjà debout : une relance qui échoue ne la casse pas.
#[test]
fn a_failed_retry_keeps_the_first_answer() {
    assert_eq!(
        output(&announced().fail("server_error", "coupé")),
        ["Je l'ajoute à config.js."]
    );
    assert_eq!(output(&announced().finish(false)), ["Je l'ajoute à config.js."]);
    let mut t = announced();
    t.push_chunk(&chunk(json!({"reasoning_content": "long"}), Some("length")));
    assert_eq!(output(&t.finish(true)), ["Je l'ajoute à config.js.", "reasoning"]);
    // Un appel entamé puis coupé reste une erreur : Codex refait la demande.
    let mut t = announced();
    t.push_chunk(&chunk(
        json!({"tool_calls": [{"index": 0, "id": "c1", "type": "function",
            "function": {"name": "exec_command", "arguments": "{\"cmd"}}]}),
        None,
    ));
    assert_eq!(t.finish(false).last().unwrap().data["type"], "response.failed");
}
