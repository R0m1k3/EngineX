//! Tête de chaque conversation (ses outils), gardée pour sa demande de résumé.
//!
//! Codex demande ses résumés sans les outils. QEngine et le gabarit de presque
//! tous les modèles les écrivent en tête du texte : sans eux, plus rien ne
//! correspond au cache et toute la conversation est relue, 30 s à 49 000 jetons,
//! un résumé toutes les huit minutes. EngineX les remet dans la demande, avec
//! l'interdiction de les appeler.

use serde::Deserialize;
use serde_json::Value;

/// Conversations gardées, la plus récente à la fin.
const KEPT: usize = 32;
/// Jetons à laisser au résumé et à sa réflexion : sans cette place, la demande
/// part sans les outils, comme Codex l'a écrite.
const ROOM: u64 = 8192;

#[derive(Default)]
pub struct Heads(Vec<Head>);

struct Head {
    key: String,
    tools: Vec<Value>,
    /// Octets de la demande sans les outils, et jetons du fil après sa réponse.
    bytes: usize,
    tokens: u64,
}

#[derive(Deserialize)]
struct Request {
    prompt_cache_key: Option<String>,
    #[serde(default)]
    tools: Vec<Value>,
}

fn read(raw: &[u8]) -> Option<(String, Vec<Value>)> {
    let r: Request = serde_json::from_slice(raw).ok()?;
    Some((r.prompt_cache_key.filter(|k| !k.is_empty())?, r.tools))
}

impl Heads {
    /// Après une réponse. `tokens` : texte envoyé et réponse.
    pub fn remember(&mut self, raw: &[u8], tokens: u64) {
        let Some((key, tools)) = read(raw).filter(|(_, tools)| !tools.is_empty()) else {
            return;
        };
        let bytes = raw.len().saturating_sub(Value::from(tools.clone()).to_string().len());
        self.0.retain(|h| h.key != key);
        if self.0.len() == KEPT {
            self.0.remove(0);
        }
        self.0.push(Head {
            key,
            tools,
            bytes,
            tokens,
        });
    }

    /// Outils à remettre dans la demande de résumé `raw`, s'il reste assez de
    /// place dans un contexte de `ctx` jetons ; aucun pour toute autre demande.
    pub fn tools_for_summary(&self, raw: &[u8], ctx: u64) -> Vec<Value> {
        let mark = enginex_oai::COMPACTION_MARK.as_bytes();
        if !raw.windows(mark.len()).any(|w| w == mark) {
            return Vec::new();
        }
        let Some((key, _)) = read(raw).filter(|(_, tools)| tools.is_empty()) else {
            return Vec::new();
        };
        let Some(h) = self.0.iter().find(|h| h.key == key) else {
            return Vec::new();
        };
        // Ce que la dernière réponse n'a pas compté : résultats des outils, consigne.
        let new = raw.len().saturating_sub(h.bytes) as u64 / 3;
        if h.tokens + new + ROOM > ctx {
            return Vec::new();
        }
        h.tools.clone()
    }
}

/// Un vrai résumé est plus long ; « je n'ai pas accès aux outils », non.
const SHORTEST: usize = 200;

/// Débuts d'un appel d'outil écrit dans le texte, selon les modèles.
const CALLS: [&str; 8] = [
    "<tool_call",
    "<function",
    "<invoke",
    "<atem:",
    "<|tool",
    "<｜tool",
    "<｜DSML",
    "[TOOL_CALLS]",
];

/// Ce qui empêche de prendre la réponse `chunks` pour un résumé, s'il y a lieu.
pub fn summary_fault(chunks: &[Value], done: bool) -> Option<&'static str> {
    let deltas = || chunks.iter().filter_map(|c| c.pointer("/choices/0/delta"));
    if chunks.iter().any(|c| c.get("error").is_some()) {
        return Some("une réponse illisible");
    }
    if deltas().any(|d| d["tool_calls"].as_array().is_some_and(|t| !t.is_empty())) {
        return Some("un appel d'outil");
    }
    if !done {
        return Some("une réponse coupée");
    }
    let text: String = deltas().filter_map(|d| d["content"].as_str()).collect();
    let text = text.trim();
    let start: String = text.chars().take(2 * SHORTEST).collect();
    if CALLS.iter().any(|c| start.contains(c)) {
        return Some("un appel d'outil");
    }
    (text.chars().count() < SHORTEST).then_some("une réponse trop courte")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn raw(key: &str, tools: usize, text: &str) -> Vec<u8> {
        let tools: Vec<Value> = (0..tools).map(|i| json!({"name": format!("outil_{i}")})).collect();
        json!({"prompt_cache_key": key, "tools": tools, "input": text})
            .to_string()
            .into_bytes()
    }

    #[test]
    fn tools_come_back_only_for_the_summary_of_the_same_conversation() {
        let ask = format!("{}. Résume", enginex_oai::COMPACTION_MARK);
        let mut h = Heads::default();
        h.remember(&raw("a", 3, "salut"), 49_000);
        assert_eq!(h.tools_for_summary(&raw("a", 0, &ask), 65_536).len(), 3);
        assert!(h.tools_for_summary(&raw("b", 0, &ask), 65_536).is_empty());
        assert!(h.tools_for_summary(&raw("a", 0, "salut"), 65_536).is_empty());
        assert!(h.tools_for_summary(&raw("a", 2, &ask), 65_536).is_empty());
    }

    /// Le fil a grossi depuis la dernière réponse : les outils ne tiennent plus.
    #[test]
    fn a_full_context_keeps_the_request_as_codex_wrote_it() {
        let ask = format!("{}. Résume", enginex_oai::COMPACTION_MARK);
        let mut h = Heads::default();
        h.remember(&raw("a", 3, "salut"), 49_000);
        let long = format!("{ask}{}", "x".repeat(30_000));
        assert!(h.tools_for_summary(&raw("a", 0, &long), 65_536).is_empty());
        assert_eq!(h.tools_for_summary(&raw("a", 0, &long), 131_072).len(), 3);
        h.remember(&raw("a", 3, "salut"), 60_000);
        assert!(h.tools_for_summary(&raw("a", 0, &ask), 65_536).is_empty());
    }

    #[test]
    fn only_the_latest_conversations_are_kept() {
        let ask = format!("{}. Résume", enginex_oai::COMPACTION_MARK);
        let mut h = Heads::default();
        for i in 0..=KEPT {
            h.remember(&raw(&format!("fil {i}"), 1, "salut"), 1000);
            h.remember(&raw("fil 1", 2, "salut"), 1000);
        }
        assert!(h.tools_for_summary(&raw("fil 0", 0, &ask), 65_536).is_empty());
        assert_eq!(h.tools_for_summary(&raw("fil 1", 0, &ask), 65_536).len(), 2);
        assert_eq!(h.0.len(), KEPT);
    }
}
