//! Les résumés sont normaux sur un long tour. Seuls les cycles qui répètent
//! les mêmes actions ou n'en terminent aucune indiquent un blocage.
use serde_json::Value;
use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};

pub(super) const STALLED_LIMIT: u32 = 3;

#[derive(Default)]
pub(super) struct Guard {
    summaries: HashSet<String>,
    actions: HashSet<u64>,
    advanced: bool,
    stalled: u32,
}

impl Guard {
    /// Une empreinte exclut les identifiants, les temps de calcul et les
    /// sorties volatiles. Une même lecture dans trois cycles ne suffit pas.
    pub(super) fn completed(&mut self, item: &Value) -> bool {
        let kind = item["type"].as_str().unwrap_or_default();
        if kind == "contextCompaction" {
            let Some(id) = item["id"].as_str().filter(|s| !s.is_empty()) else {
                return false;
            };
            if !self.summaries.insert(id.to_owned()) {
                return false;
            }
            self.stalled = if std::mem::take(&mut self.advanced) {
                0
            } else {
                self.stalled + 1
            };
            return self.stalled == STALLED_LIMIT;
        }
        let mut h = DefaultHasher::new();
        kind.hash(&mut h);
        match kind {
            "commandExecution" if item["exitCode"] == 0 => {
                let Some(cmd) = item["command"].as_str().filter(|s| !s.trim().is_empty()) else {
                    return false;
                };
                cmd.trim().hash(&mut h);
                item["cwd"].hash(&mut h);
            }
            "fileChange"
                if item["status"] == "completed" && item["changes"].as_array().is_some_and(|a| !a.is_empty()) =>
            {
                item["changes"].hash(&mut h);
            }
            "mcpToolCall" if item["status"] == "completed" && item["result"]["isError"] != true => {
                item["server"].hash(&mut h);
                item["tool"].hash(&mut h);
                item["arguments"].hash(&mut h);
            }
            _ => return false,
        }
        self.advanced |= self.actions.insert(h.finish());
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn summary(i: u32) -> Value {
        json!({"type":"contextCompaction","id":format!("s{i}")})
    }

    #[test]
    fn new_results_reset_stalls_and_duplicates_are_ignored() {
        let mut g = Guard::default();
        for n in 0..15 {
            assert!(!g.completed(&summary(3 * n)));
            assert!(!g.completed(&summary(3 * n)));
            assert!(!g.completed(&summary(3 * n + 1)));
            let action = match n % 3 {
                0 => json!({"type":"fileChange","status":"completed","changes":[{"diff": n}]}),
                1 => json!({"type":"mcpToolCall","status":"completed","tool":"browser_click","arguments":{"id":n}}),
                _ => json!({"type":"commandExecution","exitCode":0,"command":format!("cat f{n}")}),
            };
            assert!(!g.completed(&action));
            assert!(!g.completed(&summary(3 * n + 2)));
        }
    }

    #[test]
    fn repeated_commands_and_failures_cannot_keep_a_loop_alive() {
        let mut g = Guard::default();
        for i in 0..5 {
            g.completed(&json!({"type":"commandExecution","id":i,"exitCode":0,"command":"ls","durationMs":i}));
            g.completed(&json!({"type":"mcpToolCall","status":"failed","arguments":{"id":i}}));
            g.completed(&json!({"type":"commandExecution","exitCode":1,"command":format!("test {i}")}));
            assert_eq!(g.completed(&summary(i)), i == 3);
        }
    }
}
