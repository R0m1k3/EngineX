//! Serveurs MCP trop lourds pour être décrits dans chaque demande.
//!
//! La liste des outils ouvre le texte de chaque conversation. Un serveur de 58
//! outils y prend 14 000 jetons : autant de moins pour le travail, et des
//! résumés deux fois plus fréquents. Les plus lourds ne sont donc annoncés que
//! par les noms de leurs outils ; `tool_help`, servi par EngineX, donne leur
//! mode d'emploi quand le modèle en a besoin.

use serde_json::{Value, json};

use crate::types::Input;

/// Serveur MCP d'EngineX et son outil qui décrit les autres.
pub(crate) const OWN: &str = "mcp__enginex";
const HELP: &str = "tool_help";
/// Octets d'outils tiers décrits en entier, les serveurs les plus légers d'abord.
const INLINE: usize = 6000;
/// Ligne qui ouvre chaque mode d'emploi rendu par `tool_help`, suivie du nom.
pub const HELP_TITLE: &str = "### ";

pub(crate) fn name(tool: &Value) -> &str {
    tool.pointer("/function/name").and_then(Value::as_str).unwrap_or("")
}

/// Sépare les outils (`serveur MCP`, outil) : ceux que la demande décrit, et ceux
/// qu'elle annonce par leur nom. Sans `tool_help`, tous sont décrits.
pub(crate) fn announce(tools: Vec<(Option<String>, Value)>) -> (Vec<Value>, Vec<Value>) {
    let help = format!("{OWN}__{HELP}");
    let mut servers: Vec<(&str, usize)> = Vec::new();
    for (ns, t) in &tools {
        let Some(ns) = ns.as_deref().filter(|ns| ns.starts_with("mcp__") && *ns != OWN) else {
            continue;
        };
        let bytes = t.to_string().len();
        match servers.iter_mut().find(|(n, _)| *n == ns) {
            Some((_, sum)) => *sum += bytes,
            None => servers.push((ns, bytes)),
        }
    }
    servers.sort_by_key(|(_, bytes)| *bytes);
    let mut total = 0;
    servers.retain(|(_, bytes)| {
        total += bytes;
        total > INLINE
    });
    let heavy: Vec<String> = match tools.iter().any(|(_, t)| name(t) == help) {
        true => servers.iter().map(|(ns, _)| ns.to_string()).collect(),
        false => Vec::new(),
    };
    let (announced, mut declared): (Vec<_>, Vec<_>) = tools
        .into_iter()
        .partition(|(ns, _)| ns.as_ref().is_some_and(|ns| heavy.contains(ns)));
    if announced.is_empty() {
        declared.retain(|(_, t)| name(t) != help);
    } else if let Some((_, t)) = declared.iter_mut().find(|(_, t)| name(t) == help) {
        let mut text = t["function"]["description"].as_str().unwrap_or("").to_string();
        text.push_str(&format!(
            "\nNom complet : le préfixe du serveur, puis le nom de l'outil, comme {}.",
            name(&announced[0].1)
        ));
        for ns in &heavy {
            let prefix = format!("{ns}__");
            let names = announced.iter().filter(|(n, _)| n.as_ref() == Some(ns));
            let names: Vec<&str> = names
                .map(|(_, t)| name(t).strip_prefix(&prefix).unwrap_or(name(t)))
                .collect();
            let server = ns.trim_start_matches("mcp__");
            text.push_str(&format!("\nServeur {server}, préfixe {prefix} : {}", names.join(", ")));
        }
        t["function"]["description"] = json!(text);
    }
    let bare = |v: Vec<(Option<String>, Value)>| v.into_iter().map(|(_, t)| t).collect();
    (bare(declared), bare(announced))
}

/// Outils de `announced` dont `tool_help` a rendu le mode d'emploi dans le fil,
/// dans l'ordre : la liste ne fait que s'allonger.
pub(crate) fn described(input: &Input, announced: &[Value]) -> Vec<Value> {
    let Input::Items(items) = input else {
        return Vec::new();
    };
    let field = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let mut calls = Vec::new();
    let mut out: Vec<Value> = Vec::new();
    for it in items {
        match it.get("type").and_then(Value::as_str) {
            Some("function_call") if field(it, "namespace") == OWN && field(it, "name") == HELP => {
                calls.push(field(it, "call_id"));
            }
            Some("function_call_output") if calls.contains(&field(it, "call_id")) => {
                let text = match &it["output"] {
                    Value::Array(parts) => parts.iter().map(|p| field(p, "text")).collect::<Vec<_>>().join("\n"),
                    v => v.as_str().unwrap_or("").to_string(),
                };
                for rest in text.split(HELP_TITLE).skip(1) {
                    let end = rest.find(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-'));
                    let asked = &rest[..end.unwrap_or(rest.len())];
                    if !out.iter().any(|t| name(t) == asked) {
                        out.extend(announced.iter().find(|t| name(t) == asked).cloned());
                    }
                }
            }
            _ => {}
        }
    }
    out
}
