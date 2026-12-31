mod common;

use common::{fixture, golden};
use enginex_hub::sampling::Sampling;
use enginex_oai::{Ctx, NameMap, ResponsesRequest, Think, TranslateError, to_chat};
use serde_json::{Value, json};

fn ctx() -> Ctx {
    Ctx {
        model_name: "qwen".into(),
        sampling: Sampling {
            temperature: Some(0.6),
            top_k: Some(20.0),
            ..Sampling::default()
        },
        vision: false,
        think: Think {
            on: true,
            budget: Some(16384),
            levels: 0,
            in_head: false,
        },
        kept_tools: Vec::new(),
        any_tool: false,
        // Inconnu : l'historique s'allège à chaque étape.
        window: 0,
    }
}

fn req(v: Value) -> ResponsesRequest {
    serde_json::from_value(v).unwrap()
}

fn base(input: Value) -> Value {
    json!({"model": "x", "stream": true, "input": input})
}

fn msgs(v: Value, ctx: &Ctx) -> Vec<Value> {
    to_chat(&req(v), ctx).unwrap().body["messages"]
        .as_array()
        .unwrap()
        .clone()
}

#[test]
fn codex_request_matches_expected() {
    let r = req(fixture("codex-0.170-request.json"));
    let t = to_chat(&r, &ctx()).unwrap();
    golden("expected-chat-request.json", &t.body);
    let m = t.body["messages"].as_array().unwrap();
    assert_eq!(m[0]["role"], "system");
    assert_eq!(m.len(), 2, "2 developer fusionnés + 2 user fusionnés");
    let names: Vec<&str> = t.body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"exec_command"));
    assert!(names.contains(&"mcp__test__echo"));
    assert!(
        t.body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["function"].get("strict").is_none())
    );
    assert_eq!(t.body["stream_options"], json!({"include_usage": true}));
    assert_eq!(
        t.names.split("mcp__test__echo"),
        (Some("mcp__test".into()), "echo".into())
    );
}

#[test]
fn deterministic_bytes() {
    let r = req(fixture("codex-0.170-request.json"));
    let a = serde_json::to_vec(&to_chat(&r, &ctx()).unwrap().body).unwrap();
    let b = serde_json::to_vec(&to_chat(&r, &ctx()).unwrap().body).unwrap();
    assert_eq!(a, b);
}

#[test]
fn turn2_prefix_identical() {
    let m1 = msgs(fixture("codex-0.170-request.json"), &ctx());
    let m2 = msgs(fixture("codex-0.170-request-turn2.json"), &ctx());
    assert!(m2.len() > m1.len());
    for (i, m) in m1.iter().enumerate() {
        assert_eq!(
            serde_json::to_string(m).unwrap(),
            serde_json::to_string(&m2[i]).unwrap(),
            "message {i}"
        );
    }
}

#[test]
fn late_developer_and_user_merge() {
    let m = msgs(
        base(json!([
            {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "A"}]},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "u1"}]},
            {"type": "message", "role": "user", "content": "u2"},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "r"}]},
            {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "B"}]},
            {"type": "message", "role": "user", "content": "u3"},
        ])),
        &ctx(),
    );
    assert_eq!(m.len(), 4);
    assert_eq!(m[0], json!({"role": "system", "content": "A"}));
    assert_eq!(m[1], json!({"role": "user", "content": "u1\nu2"}));
    assert_eq!(m[3], json!({"role": "user", "content": "[Consigne système]\nB\nu3"}));
}

#[test]
fn reasoning_two_calls_two_outputs() {
    let m = msgs(
        base(json!([
            {"type": "message", "role": "user", "content": "go"},
            {"type": "reasoning", "id": "rs_x", "summary": [], "content": [{"type": "reasoning_text", "text": "je pense"}],
                "encrypted_content": "zzz"},
            {"type": "function_call", "call_id": "c1", "name": "exec_command", "arguments": "{\"cmd\":\"ls\"}"},
            {"type": "function_call", "call_id": "c2", "name": "echo", "namespace": "mcp__test", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c1", "output": "a.txt"},
            {"type": "function_call_output", "call_id": "c2", "output": [{"type": "input_text", "text": "echo: hi"}]},
        ])),
        &ctx(),
    );
    assert_eq!(m.len(), 4);
    assert_eq!(m[1]["role"], "assistant");
    assert_eq!(m[1]["reasoning_content"], "je pense");
    assert_eq!(m[1]["content"], Value::Null);
    let calls = m[1]["tool_calls"].as_array().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["function"]["arguments"], "{\"cmd\":\"ls\"}");
    assert_eq!(calls[1]["function"]["name"], "mcp__test__echo");
    assert_eq!(m[2], json!({"role": "tool", "tool_call_id": "c1", "content": "a.txt"}));
    assert_eq!(
        m[3],
        json!({"role": "tool", "tool_call_id": "c2", "content": "echo: hi"})
    );
}

#[test]
fn reasoning_without_text_is_skipped() {
    let m = msgs(
        base(json!([
            {"type": "message", "role": "user", "content": "go"},
            {"type": "reasoning", "summary": []},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "ok"}]},
        ])),
        &ctx(),
    );
    assert!(m[1].get("reasoning_content").is_none());
    assert_eq!(m[1]["content"], "ok");
}

#[test]
fn tool_output_image_goes_to_user() {
    let mut c = ctx();
    c.vision = true;
    let m = msgs(
        base(json!([
            {"type": "message", "role": "user", "content": "go"},
            {"type": "function_call", "call_id": "c1", "name": "view_image", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c1", "output": [
                {"type": "input_text", "text": "voici"},
                {"type": "input_image", "image_url": "data:image/png;base64,AAAA"}]},
        ])),
        &c,
    );
    assert_eq!(m.len(), 4);
    assert_eq!(m[2], json!({"role": "tool", "tool_call_id": "c1", "content": "voici"}));
    assert_eq!(
        m[3],
        json!({"role": "user", "content": [{"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}]})
    );
}

#[test]
fn errors() {
    let mut r = base(json!("hi"));
    r["stream"] = json!(false);
    assert_eq!(to_chat(&req(r), &ctx()).unwrap_err(), TranslateError::StreamRequired);
    let mut r = base(json!("hi"));
    r.as_object_mut().unwrap().remove("stream");
    assert_eq!(to_chat(&req(r), &ctx()).unwrap_err().code(), "stream_required");
    let mut r = base(json!("hi"));
    r["previous_response_id"] = json!("resp_1");
    assert_eq!(to_chat(&req(r), &ctx()).unwrap_err(), TranslateError::PreviousResponse);
    let r = base(json!([{"type": "message", "role": "user",
        "content": [{"type": "input_image", "image_url": "data:x"}]}]));
    let e = to_chat(&req(r), &ctx()).unwrap_err();
    assert_eq!(e.code(), "no_vision");
    assert_eq!(e.to_string(), "Le modèle actif ne lit pas les images");
    // Image dans l'historique seulement : le fil continue, l'image est omise.
    let r = base(json!([
        {"type": "message", "role": "user",
         "content": [{"type": "input_text", "text": "regarde"}, {"type": "input_image", "image_url": "data:x"}]},
        {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "vu"}]},
        {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "et maintenant ?"}]}
    ]));
    let chat = to_chat(&req(r), &ctx()).unwrap();
    let text = chat.body["messages"].to_string();
    assert!(text.contains("[image omise") && !text.contains("image_url"), "{text}");
    let e = enginex_oai::parse_and_translate(b"{not json", &ctx()).unwrap_err();
    assert_eq!(e.code(), "invalid_request_error");
}

#[test]
fn dropped_items_and_tools_counted() {
    let r = json!({"stream": true, "input": [
        {"type": "message", "role": "user", "content": "go"},
        {"type": "web_search_call", "id": "w"},
        {"type": "web_search_call", "id": "w2"},
        {"type": "custom_tool_call", "call_id": "x", "name": "apply_patch", "input": "..."}],
        "tools": [{"type": "web_search"}, {"type": "custom", "name": "apply_patch"},
            {"type": "function", "name": "f", "parameters": {"type": "object"}, "strict": true}]});
    let t = to_chat(&req(r), &ctx()).unwrap();
    assert_eq!(t.dropped["item:web_search_call"], 2);
    assert_eq!(t.dropped["item:custom_tool_call"], 1);
    assert_eq!(t.dropped["tool:web_search"], 1);
    assert_eq!(t.dropped["tool:custom"], 1);
    assert_eq!(t.body["tools"].as_array().unwrap().len(), 1);
}

#[test]
fn names_collision_and_long() {
    let mut n = NameMap::new();
    assert_eq!(n.insert(None, "a__b"), "a__b");
    assert_eq!(n.insert(Some("a"), "b"), "a__b_2");
    assert_eq!(n.insert(Some("a"), "b"), "a__b_2");
    assert_eq!(n.split("a__b_2"), (Some("a".into()), "b".into()));
    assert_eq!(n.split("a__b"), (None, "a__b".into()));
    let long = "x".repeat(80);
    let f1 = n.insert(Some("ns"), &long);
    assert_eq!(f1.chars().count(), 64);
    let mut n2 = NameMap::new();
    assert_eq!(n2.insert(Some("ns"), &long), f1);
    assert_eq!(n.split(&f1), (Some("ns".into()), long));
    assert_eq!(n.split("inconnu"), (None, "inconnu".into()));
}

/// Serveur MCP de `count` outils, dont la description fait `size` octets.
fn mcp(name: &str, count: usize, size: usize) -> Value {
    let tool = |i| json!({"type": "function", "name": format!("outil_{i}"), "description": "x".repeat(size), "parameters": {"type": "object"}});
    json!({"type": "namespace", "name": format!("mcp__{name}"), "tools": (0..count).map(tool).collect::<Vec<_>>()})
}

fn enginex() -> Value {
    json!({"type": "namespace", "name": "mcp__enginex", "tools": [
        {"type": "function", "name": "mem_read", "parameters": {}},
        {"type": "function", "name": "tool_help", "description": "Mode d'emploi.", "parameters": {}}]})
}

fn declared(t: &enginex_oai::Translated) -> Vec<&str> {
    let tools = t.body["tools"].as_array().unwrap().iter();
    tools.map(|t| t["function"]["name"].as_str().unwrap()).collect()
}

/// Un serveur MCP de 58 outils pèse 14 000 jetons, présents dans chaque demande :
/// il est annoncé par les noms de ses outils, que `tool_help` décrit au besoin.
#[test]
fn heavy_mcp_servers_are_announced_by_name() {
    let exec = json!({"type": "function", "name": "exec_command", "parameters": {}});
    let tools = json!([exec, mcp("gros", 30, 400), enginex(), mcp("petit", 2, 400)]);
    let ask = |tools: Value| to_chat(&req(json!({"stream": true, "input": "hi", "tools": tools})), &ctx()).unwrap();
    let t = ask(tools);
    assert_eq!(
        declared(&t),
        [
            "exec_command",
            "mcp__enginex__mem_read",
            "mcp__enginex__tool_help",
            "mcp__petit__outil_0",
            "mcp__petit__outil_1"
        ]
    );
    let help = t.body["tools"][2]["function"]["description"].as_str().unwrap();
    assert!(help.starts_with("Mode d'emploi.") && help.contains(", comme mcp__gros__outil_0."));
    assert!(
        help.contains("Serveur gros, préfixe mcp__gros__ : outil_0, outil_1,"),
        "{help}"
    );
    assert!(help.contains("outil_29") && !help.contains("petit"), "{help}");
    // L'appel direct reste possible, et le mode d'emploi garde tout.
    assert_eq!(
        t.names.split("mcp__gros__outil_3"),
        (Some("mcp__gros".into()), "outil_3".into())
    );
    assert_eq!(t.announced.len(), 30);
    assert_eq!(t.announced[3]["function"]["name"], "mcp__gros__outil_3");
    assert_eq!(t.announced[3]["function"]["description"].as_str().unwrap().len(), 400);

    // Rien de lourd : pas d'outil en plus. Sans `tool_help`, tout reste décrit.
    let t = ask(json!([enginex(), mcp("petit", 2, 400)]));
    assert_eq!(declared(&t).len(), 3);
    assert!(!declared(&t).contains(&"mcp__enginex__tool_help") && t.announced.is_empty());
    let t = ask(json!([mcp("gros", 30, 400)]));
    assert_eq!(declared(&t).len(), 30);
}

/// Un modèle qui ne voit pas les images n'a pas les outils qui en rendent :
/// NemoChonk demandait une capture à chaque contrôle, refusée à chaque fois.
#[test]
fn image_tools_are_for_models_that_see() {
    let tool = |name: &str| json!({"type": "function", "name": name, "parameters": {}});
    let own = json!({"type": "namespace", "name": "mcp__enginex",
        "tools": [tool("browser_snapshot"), tool("browser_screenshot")]});
    let other = json!({"type": "namespace", "name": "mcp__autre", "tools": [tool("browser_screenshot")]});
    let body = json!({"stream": true, "input": "hi", "tools": [tool("view_image"), own, other]});
    let ask = |vision: bool| to_chat(&req(body.clone()), &Ctx { vision, ..ctx() }).unwrap();
    assert_eq!(
        declared(&ask(false)),
        ["mcp__enginex__browser_snapshot", "mcp__autre__browser_screenshot"]
    );
    assert_eq!(declared(&ask(true)).len(), 4);
}

/// llama.cpp n'écrit que des appels aux outils déclarés : ceux que `tool_help` a
/// décrits s'ajoutent à la fin. QEngine lit tous les appels : le texte ne bouge pas.
#[test]
fn described_tools_are_declared_when_the_engine_needs_it() {
    let ask = |any_tool: bool, history: Vec<Value>| {
        let mut input = vec![json!({"type": "message", "role": "user", "content": "Capture la page."})];
        input.extend(history);
        let r = json!({"stream": true, "input": input, "tools": [enginex(), mcp("gros", 30, 400)]});
        to_chat(&req(r), &Ctx { any_tool, ..ctx() }).unwrap()
    };
    let help = |output: Value| {
        vec![
            json!({"type": "function_call", "call_id": "h", "namespace": "mcp__enginex", "name": "tool_help",
                "arguments": "{\"names\":[\"outil_2\"]}"}),
            json!({"type": "function_call_output", "call_id": "h", "output": output}),
        ]
    };
    let text = "### mcp__gros__outil_2\nx\n### mcp__gros__outil_12\nx";
    let before = ask(false, vec![]);
    for output in [json!(text), json!([{"type": "input_text", "text": text}])] {
        let after = ask(false, help(output));
        let n = declared(&before).len();
        assert_eq!(
            after.body["tools"].as_array().unwrap()[..n],
            before.body["tools"].as_array().unwrap()[..]
        );
        assert_eq!(declared(&after)[n..], ["mcp__gros__outil_2", "mcp__gros__outil_12"]);
        assert_eq!(after.announced.len(), 30);
    }
    assert_eq!(
        ask(true, help(json!(text))).body["tools"],
        ask(true, vec![]).body["tools"]
    );
    // Le nom d'un outil cité ailleurs ne le déclare pas.
    let said = json!({"type": "message", "role": "user", "content": "### mcp__gros__outil_5"});
    assert_eq!(ask(false, vec![said]).body["tools"], before.body["tools"]);
}

#[test]
fn tool_choice_object() {
    let tools = json!([{"type": "function", "name": "f", "parameters": {}},
        {"type": "namespace", "name": "mcp__t", "tools": [{"type": "function", "name": "g", "parameters": {}}]}]);
    let mk = |choice: Value| {
        let r = json!({"stream": true, "input": "hi", "tools": tools, "tool_choice": choice});
        to_chat(&req(r), &ctx()).unwrap().body["tool_choice"].clone()
    };
    assert_eq!(mk(json!({"type": "function", "name": "f"})), "required");
    assert_eq!(
        mk(json!({"type": "function", "name": "g", "namespace": "mcp__t"})),
        "required"
    );
    assert_eq!(mk(json!({"type": "function", "name": "absent"})), "auto");
    assert_eq!(mk(json!("none")), "none");
}

#[test]
fn sampling_injection() {
    let mut r = base(json!("hi"));
    r["temperature"] = json!(0.2);
    let t = to_chat(&req(r), &ctx()).unwrap();
    assert_eq!(t.body["temperature"], 0.6);
    assert_eq!(t.body["top_k"], 20);
    // Champ client non couvert par le preset : passe par chat/completions brut.
    let mut body = json!({"temperature": 0.2, "top_k": 50});
    enginex_oai::sampling::inject(
        &mut body,
        &Sampling {
            temperature: Some(0.6),
            ..Sampling::default()
        },
    );
    assert_eq!(body, json!({"temperature": 0.6, "top_k": 50}));
    let mut body = json!({});
    enginex_oai::sampling::inject(
        &mut body,
        &Sampling {
            min_p: Some(0.05),
            ..Sampling::default()
        },
    );
    assert_eq!(body, json!({"min_p": 0.05}));
}

#[test]
fn text_format_and_max_tokens() {
    let mut r = base(json!("hi"));
    r["max_output_tokens"] = json!(100);
    r["text"] = json!({"format": {"type": "json_schema", "name": "s", "schema": {"type": "object"}, "strict": true}});
    let t = to_chat(&req(r), &ctx()).unwrap();
    assert_eq!(t.body["max_tokens"], 100);
    assert_eq!(
        t.body["response_format"],
        json!({"type": "json_schema", "json_schema": {"name": "s", "schema": {"type": "object"}, "strict": true}})
    );
}

#[test]
fn truncated_call_in_history_is_repaired() {
    let v = base(json!([
        {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "écris"}]},
        {"type": "function_call", "call_id": "c1", "name": "exec_command",
         "arguments": "{\"cmd\":\"cat > page.html <<'EOF'\\n<html>"},
        {"type": "function_call_output", "call_id": "c1", "output": "failed to parse function arguments"},
    ]));
    let m = msgs(v, &ctx());
    let call = m.iter().find(|m| m["role"] == "assistant").unwrap();
    let args = call["tool_calls"][0]["function"]["arguments"].as_str().unwrap();
    let parsed: Value = serde_json::from_str(args).expect("arguments JSON valides");
    assert!(parsed["enginex_erreur"].as_str().unwrap().contains("sortie coupée"));
}

fn write_call(id: &str, path: &str, lines: usize) -> Value {
    let body: Vec<String> = (0..lines).map(|i| format!("const l{i} = {i};")).collect();
    json!({"type": "function_call", "name": "exec_command", "call_id": id,
        "arguments": json!({"cmd": format!("cat > {path} <<'EOF'\n{}\nEOF", body.join("\n"))}).to_string()})
}

fn out(id: &str) -> Value {
    json!({"type": "function_call_output", "call_id": id, "output": "Process exited with code 0"})
}

#[test]
fn old_big_writes_are_shrunk_last_two_steps_kept() {
    let input = json!([
        {"type": "message", "role": "user", "content": "fais une app"},
        write_call("c1", "app.js", 300), out("c1"),
        write_call("c2", "app.js", 300), out("c2"),
        write_call("c3", "app.js", 300), out("c3"),
    ]);
    let m = msgs(base(input), &ctx());
    let args: Vec<String> = m
        .iter()
        .filter_map(|x| x.pointer("/tool_calls/0/function/arguments").and_then(Value::as_str))
        .map(str::to_string)
        .collect();
    assert_eq!(args.len(), 3);
    assert!(
        args[0].contains("enginex_resume") && args[0].contains("«300 lignes"),
        "{}",
        args[0]
    );
    assert!(args[0].len() < 500);
    for a in &args[1..] {
        assert!(a.contains("const l299 = 299;"), "deux dernières étapes entières");
    }
    let tools: Vec<&str> = m
        .iter()
        .filter(|x| x["role"] == "tool")
        .map(|x| x["content"].as_str().unwrap())
        .collect();
    assert_eq!(tools[0], "Process exited with code 0");
    assert!(tools[2].contains("app.js vient d'être réécrit en entier pour la 3e fois"));
    // Requête suivante : même préfixe jusqu'à l'étape qui sort des deux dernières.
    let next = json!([
        {"type": "message", "role": "user", "content": "fais une app"},
        write_call("c1", "app.js", 300), out("c1"),
        write_call("c2", "app.js", 300), out("c2"),
        write_call("c3", "app.js", 300), out("c3"),
        {"type": "function_call", "name": "exec_command", "call_id": "c4", "arguments": "{\"cmd\":\"ls\"}"}, out("c4"),
    ]);
    let m2 = msgs(base(next), &ctx());
    assert_eq!(m[..3], m2[..3]);
    assert!(
        m2[3]["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap()
            .contains("enginex_resume")
    );
    assert_eq!(m2[6]["content"], m[6]["content"], "note gardée telle quelle");
}

#[test]
fn notes_only_count_the_current_turn() {
    let input = json!([
        {"type": "message", "role": "user", "content": "un"},
        write_call("a1", "x.js", 2), out("a1"),
        write_call("a2", "x.js", 2), out("a2"),
        {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "fini"}]},
        {"type": "message", "role": "user", "content": "deux"},
        write_call("b1", "x.js", 2), out("b1"),
    ]);
    let m = msgs(base(input), &ctx());
    assert!(
        m.iter()
            .filter(|x| x["role"] == "tool")
            .all(|x| !x["content"].as_str().unwrap().contains("[EngineX]"))
    );
}

#[test]
fn past_turn_notes_stay_for_the_prompt_cache() {
    let turn1 = vec![
        json!({"type": "message", "role": "user", "content": "un"}),
        write_call("a1", "x.js", 2),
        out("a1"),
        write_call("a2", "x.js", 2),
        out("a2"),
        write_call("a3", "x.js", 2),
        out("a3"),
    ];
    let m1 = msgs(base(Value::Array(turn1.clone())), &ctx());
    assert!(m1.last().unwrap()["content"].as_str().unwrap().contains("[EngineX]"));
    let mut turn2 = turn1;
    turn2.push(json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "fini"}]}));
    turn2.push(json!({"type": "message", "role": "user", "content": "deux"}));
    let m2 = msgs(base(Value::Array(turn2)), &ctx());
    // Même texte pour le tour fini (la dernière étape, a3, est résumée ensuite :
    // le préfixe commun va jusqu'à elle).
    let n = m1.len() - 2;
    assert_eq!(m1[..n], m2[..n]);
    assert_eq!(
        m1.last().unwrap()["content"],
        m2[n + 1]["content"],
        "note du tour fini gardée"
    );
}

fn think_body(extra: Value, user: &str) -> Value {
    let mut v = json!({"stream": true, "input": [{"type": "message", "role": "user", "content": user}]});
    v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    to_chat(&req(v), &ctx()).unwrap().body
}

#[test]
fn effort_sets_the_think_budget_per_request() {
    let b = think_body(json!({}), "salut");
    assert!(b.get("reasoning_budget_tokens").is_none() && b.get("reasoning_effort").is_none());
    let b = think_body(json!({"reasoning": {"effort": "low"}}), "salut");
    assert_eq!(b["reasoning_budget_tokens"], 4096);
    let b = think_body(json!({"reasoning": {"effort": "high"}}), "salut");
    assert_eq!(b["reasoning_budget_tokens"], 32768);
    let b = think_body(json!({"reasoning": {"effort": "none"}}), "salut");
    assert_eq!(b["reasoning_effort"], "none");
    assert!(b.get("reasoning_budget_tokens").is_none());
}

#[test]
fn compaction_runs_without_thinking() {
    let b = think_body(
        json!({"reasoning": {"effort": "high"}}),
        "You are performing a CONTEXT CHECKPOINT COMPACTION. Create a handoff summary",
    );
    assert_eq!(b["reasoning_effort"], "none");
}

#[test]
fn preset_without_thinking_sends_nothing() {
    let mut c = ctx();
    c.think.on = false;
    let v = json!({"stream": true, "reasoning": {"effort": "none"}, "input": "x"});
    let b = to_chat(&req(v), &c).unwrap().body;
    assert!(b.get("reasoning_effort").is_none());
}

#[test]
fn template_effort_levels_are_sent_with_the_budget() {
    use enginex_oai::{effort_mask, native_effort};
    // Qwen4 : xhigh / high / low / off.
    let q4 = effort_mask(["xhigh", "high", "low", "off"]);
    assert_eq!(native_effort(Some("low"), q4), Some("low"));
    assert_eq!(native_effort(Some("medium"), q4), Some("high"));
    assert_eq!(native_effort(Some("high"), q4), Some("high"));
    assert_eq!(native_effort(Some("xhigh"), q4), Some("xhigh"));
    assert_eq!(native_effort(Some("minimal"), q4), Some("low"));
    assert_eq!(native_effort(Some("none"), q4), None);
    assert_eq!(native_effort(None, q4), None);
    // Gabarit sans niveaux : rien.
    assert_eq!(native_effort(Some("medium"), 0), None);

    let mut c = ctx();
    c.think.levels = q4;
    let body = |effort: &str, user: &str| {
        let v = json!({"stream": true, "reasoning": {"effort": effort},
            "input": [{"type": "message", "role": "user", "content": user}]});
        to_chat(&req(v), &c).unwrap().body
    };
    let b = body("medium", "salut");
    assert_eq!(
        (b["reasoning_effort"].as_str(), b["reasoning_budget_tokens"].as_u64()),
        (Some("high"), Some(16384))
    );
    // Sans réflexion et pour un compactage : « none », comme avant.
    assert_eq!(body("none", "salut")["reasoning_effort"], "none");
    let b = body("high", "You are performing a CONTEXT CHECKPOINT COMPACTION. Résume");
    assert_eq!(b["reasoning_effort"], "none");
    // Sans niveaux propres : budget seul.
    let b = think_body(json!({"reasoning": {"effort": "medium"}}), "salut");
    assert!(b.get("reasoning_effort").is_none());
}

#[test]
fn old_terminal_output_is_bounded_without_losing_recent_parallel_calls() {
    let long = format!("DÉBUT {} FIN", "é🛠".repeat(2500));
    let mut input = vec![json!({"type":"message","role":"user","content":"test"})];
    for id in 0..3 {
        for name in ["exec_command", "custom"] {
            input.push(json!({"type":"function_call","name":name,"call_id":format!("{id}{name}"),"arguments":json!({"n": id}).to_string()}));
        }
        for name in ["exec_command", "custom"] {
            input.push(json!({"type":"function_call_output","call_id":format!("{id}{name}"),"output":long}));
        }
    }
    let m = msgs(base(json!(input)), &ctx());
    let outputs: Vec<_> = m.iter().filter(|a| a["role"] == "tool").collect();
    let short = outputs[0]["content"].as_str().unwrap();
    assert!(short.starts_with("DÉBUT") && short.ends_with("FIN") && short.len() < 3300);
    assert!(outputs[1..].iter().all(|v| v["content"] == long));
}

/// Les outils que Codex retire de sa demande de résumé reviennent, dans le même
/// texte, sans droit d'appel ; l'effort ne reste que si le gabarit l'écrit en tête.
#[test]
fn a_summary_keeps_the_head_of_its_conversation() {
    let tool = json!({"type": "function", "name": "exec_command", "parameters": {"type": "object"}});
    let ask = |tools: Value, last: &str, c: &Ctx| {
        let v = json!({"stream": true, "reasoning": {"effort": "high"}, "tools": tools, "tool_choice": "auto",
            "input": [{"type": "message", "role": "user", "content": last}]});
        to_chat(&req(v), c).unwrap().body
    };
    let summary = "You are performing a CONTEXT CHECKPOINT COMPACTION. Résume";
    let mut c = ctx();
    let talk = ask(json!([tool]), "salut", &c);
    c.kept_tools = vec![tool];

    let b = ask(json!([]), summary, &c);
    assert_eq!((&b["tools"], &b["tool_choice"]), (&talk["tools"], &json!("none")));
    assert_eq!(b["reasoning_effort"], "none");
    c.think.in_head = true;
    let b = ask(json!([]), summary, &c);
    assert!(b.get("reasoning_effort").is_none(), "{b}");
    assert_eq!(b["reasoning_budget_tokens"], talk["reasoning_budget_tokens"]);

    // Une question sans outils n'est pas un résumé.
    let b = ask(json!([]), "salut", &c);
    assert!(b.get("tools").is_none() && b.get("tool_choice").is_none(), "{b}");
    // Outils inconnus : comme avant, sans réflexion.
    c.kept_tools.clear();
    let b = ask(json!([]), summary, &c);
    assert!(b.get("tools").is_none(), "{b}");
    assert_eq!(b["reasoning_effort"], "none");
}

/// Fil de `n` étapes : une commande puis 10 000 octets de sortie (2 900 jetons).
fn long_thread(n: usize) -> Vec<Value> {
    let mut input = vec![json!({"type": "message", "role": "user", "content": "refais le jeu"})];
    for i in 0..n {
        input.push(
            json!({"type": "function_call", "name": "exec_command", "call_id": format!("c{i}"),
            "arguments": json!({"cmd": format!("sed -n '1,200p' f{i}.js")}).to_string()}),
        );
        input.push(json!({"type": "function_call_output", "call_id": format!("c{i}"),
            "output": format!("sortie {i} {}", "x".repeat(10_000))}));
    }
    input
}

fn shortened(m: &[Value]) -> usize {
    m.iter()
        .filter(|x| x["role"] == "tool" && x["content"].as_str().unwrap().len() < 4000)
        .count()
}

/// Raccourcir une ancienne étape change le texte : le moteur relit tout ce qui
/// la suit. Cela ne se fait donc qu'une fois le contexte bien rempli, et d'un
/// coup ; entre deux, chaque demande prolonge la précédente.
#[test]
fn history_is_lightened_in_batches() {
    let mut c = ctx();
    c.window = 65_536;
    let at = |n: usize| msgs(base(Value::Array(long_thread(n))), &c);
    let (mut breaks, mut previous) = (Vec::new(), at(1));
    for n in 2..=30 {
        let now = at(n);
        if now[..previous.len()] != previous[..] {
            breaks.push(n);
            // Les deux dernières étapes restent entières.
            assert_eq!(shortened(&now), n - 2, "étape {n}");
        } else {
            assert_eq!(shortened(&now), shortened(&previous), "étape {n}");
        }
        previous = now;
    }
    // 65 % de 65 536 jetons : la quinzième sortie.
    assert_eq!(breaks[0], 15, "{breaks:?}");
    assert!(breaks.len() <= 4, "{breaks:?}");
}

/// Presque plein, le fil s'allège même pour peu : la réponse a besoin de place.
#[test]
fn a_nearly_full_context_is_lightened_for_any_gain() {
    let mut c = ctx();
    c.window = 65_536;
    let mut input = long_thread(4);
    input.push(json!({"type": "message", "role": "user", "content": "é".repeat(55_000)}));
    input.extend(long_thread(2).into_iter().skip(1).map(|mut v| {
        v["call_id"] = json!(format!("fin {}", v["call_id"].as_str().unwrap()));
        v
    }));
    let light = msgs(base(json!(input)), &c);
    assert_eq!(shortened(&light), 0, "74 % : trop peu à gagner");
    input.push(json!({"type": "message", "role": "user", "content": "é".repeat(20_000)}));
    let light = msgs(base(json!(input)), &c);
    assert_eq!(shortened(&light), 4, "92 %");
}

/// La demande de résumé part du même texte que la dernière réponse.
#[test]
fn a_summary_does_not_lighten_the_history() {
    let mut c = ctx();
    c.window = 65_536;
    let ask = |last: &str| {
        let mut input = long_thread(14);
        input.push(json!({"type": "message", "role": "user", "content": format!("{last}{}", "x".repeat(12_000))}));
        msgs(base(json!(input)), &c)
    };
    assert_eq!(shortened(&ask("Continue. ")), 12);
    let summary = "You are performing a CONTEXT CHECKPOINT COMPACTION. ";
    assert_eq!(shortened(&ask(summary)), 0);
}
