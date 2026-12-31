//! Mode d'emploi des outils MCP qui ne sont qu'annoncés au modèle (voir
//! [`enginex_oai::catalog`]), pris dans la dernière demande de chaque session.

use enginex_oai::catalog::HELP_TITLE;
use serde_json::Value;

/// Sessions gardées, la plus récente à la fin.
const KEPT: usize = 32;

#[derive(Default)]
pub struct Announced(Vec<(String, Vec<Value>)>);

fn name(tool: &Value) -> &str {
    tool["function"]["name"].as_str().unwrap_or("")
}

impl Announced {
    /// Outils (format chat) annoncés dans une demande de la session.
    pub fn remember(&mut self, session: &str, tools: Vec<Value>) {
        if tools.is_empty() {
            return;
        }
        self.0.retain(|(s, _)| s != session);
        if self.0.len() == KEPT {
            self.0.remove(0);
        }
        self.0.push((session.to_string(), tools));
    }

    /// Mode d'emploi des outils demandés, par nom complet ou sans préfixe.
    pub fn describe(&self, session: &str, asked: &[&str]) -> Result<String, String> {
        let tools = self.0.iter().find(|(s, _)| s == session).map(|(_, t)| t.as_slice());
        let mut found: Vec<&Value> = Vec::new();
        let mut unknown = Vec::new();
        for a in asked.iter().map(|a| a.trim()) {
            let end = format!("__{a}");
            let mut hits = tools
                .unwrap_or_default()
                .iter()
                .filter(|t| !a.is_empty() && (name(t) == a || name(t).ends_with(&end)))
                .peekable();
            if hits.peek().is_none() {
                unknown.push(a);
            }
            for t in hits {
                if !found.iter().any(|f| name(f) == name(t)) {
                    found.push(t);
                }
            }
        }
        if found.is_empty() {
            return Err(format!(
                "Aucun mode d'emploi pour : {}. Prends les noms dans la description de tool_help.",
                unknown.join(", ")
            ));
        }
        let mut out: Vec<String> = found
            .iter()
            .map(|t| {
                let f = &t["function"];
                format!(
                    "{HELP_TITLE}{}\n{}\nParamètres (schéma JSON) : {}",
                    name(t),
                    f["description"].as_str().unwrap_or("").trim(),
                    f["parameters"]
                )
            })
            .collect();
        if !unknown.is_empty() {
            out.push(format!("Noms inconnus : {}.", unknown.join(", ")));
        }
        out.push("Appelle maintenant ces outils directement, par leur nom complet.".into());
        Ok(out.join("\n\n"))
    }
}
