//! Un long tour est normal, ses résumés aussi. Seuls les cycles qui répètent
//! les mêmes actions ou n'en terminent aucune indiquent un blocage.
use serde_json::Value;
use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};

pub(super) const STALLED_LIMIT: u32 = 3;
/// Actions brèves déjà vues qui se suivent, avec le même résultat.
pub(super) const REPEAT_LIMIT: u32 = 12;
/// Au-delà, une action répétée est une attente (journal, compilation).
const BRIEF_MS: u64 = 5000;

/// Raison d'arrêter un tour qui n'avance plus.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(super) enum Stuck {
    Summaries,
    Repeats,
}

#[derive(Default)]
pub(super) struct Guard {
    summaries: HashSet<String>,
    actions: HashSet<u64>,
    advanced: bool,
    stalled: u32,
    outcomes: HashSet<u64>,
    repeats: u32,
}

impl Guard {
    /// Vrai à la douzième action de suite déjà faite avec le même résultat.
    fn repeated(&mut self, item: &Value) -> bool {
        let fields: &[&str] = match item["type"].as_str() {
            Some("commandExecution") => &["command", "cwd", "exitCode", "aggregatedOutput"],
            Some("mcpToolCall") => &["server", "tool", "arguments", "result", "error"],
            Some("fileChange") => &["changes"],
            _ => return false,
        };
        if item["durationMs"].as_u64().is_some_and(|ms| ms >= BRIEF_MS) {
            return false;
        }
        // OpenHands ne donne que le chemin : deux modifications peuvent différer.
        let unknown = item["changes"]
            .as_array()
            .is_some_and(|a| a.iter().all(|c| c["diff"].as_str().is_none_or(str::is_empty)));
        let mut h = DefaultHasher::new();
        fields.iter().for_each(|k| item[*k].hash(&mut h));
        let new = unknown || self.outcomes.insert(h.finish());
        self.repeats = if new { 0 } else { self.repeats + 1 };
        self.repeats == REPEAT_LIMIT
    }

    /// Une empreinte exclut les identifiants, les temps de calcul et les
    /// sorties volatiles. Une même lecture dans trois cycles ne suffit pas.
    pub(super) fn completed(&mut self, item: &Value) -> Option<Stuck> {
        if self.repeated(item) {
            return Some(Stuck::Repeats);
        }
        let kind = item["type"].as_str().unwrap_or_default();
        if kind == "contextCompaction" {
            let id = item["id"].as_str().filter(|s| !s.is_empty())?;
            if !self.summaries.insert(id.to_owned()) {
                return None;
            }
            self.stalled = if std::mem::take(&mut self.advanced) {
                0
            } else {
                self.stalled + 1
            };
            return (self.stalled == STALLED_LIMIT).then_some(Stuck::Summaries);
        }
        let mut h = DefaultHasher::new();
        kind.hash(&mut h);
        match kind {
            "commandExecution" if item["exitCode"] == 0 => {
                let cmd = item["command"].as_str().filter(|s| !s.trim().is_empty())?;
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
            _ => return None,
        }
        self.advanced |= self.actions.insert(h.finish());
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn summary(i: u32) -> Value {
        json!({"type":"contextCompaction","id":format!("s{i}")})
    }

    fn run(cmd: &str, out: &str, ms: u32) -> Value {
        json!({"type":"commandExecution","command":cmd,"exitCode":0,"aggregatedOutput":out,"durationMs":ms})
    }

    #[test]
    fn actions_undoing_each_other_stop_the_turn_once() {
        let mut g = Guard::default();
        assert_eq!(g.completed(&run("a en b", "fait", 3)), None);
        assert_eq!(g.completed(&run("b en a", "fait", 3)), None);
        for i in 1..REPEAT_LIMIT + 3 {
            let cmd = if i % 2 == 0 { "b en a" } else { "a en b" };
            let want = (i == REPEAT_LIMIT).then_some(Stuck::Repeats);
            assert_eq!(g.completed(&run(cmd, "fait", i)), want, "{i}");
        }
    }

    #[test]
    fn normal_work_is_never_taken_for_a_loop() {
        let mut g = Guard::default();
        for i in 0..60 {
            // Tests relancés après chaque correction, écrite ou en commande.
            let edit = if i % 2 == 0 {
                json!({"type":"fileChange","status":"completed","changes":[{"path":"a.py","diff":format!("+{i}")}]})
            } else {
                run(&format!("sed -i {i}"), "", 2)
            };
            for item in [
                edit,
                run("tests", "OK", 900),
                json!({"type":"agentMessage","text":"ok"}),
            ] {
                assert_eq!(g.completed(&item), None);
            }
        }
        for i in 0..60 {
            // Journal qui avance, attente longue, fichier modifié sans détail connu.
            assert_eq!(g.completed(&run("tail", &i.to_string(), 5)), None);
        }
        for _ in 0..60 {
            assert_eq!(g.completed(&run("sleep 20; tail", "rien", 20_010)), None);
            let edit = json!({"type":"fileChange","status":"completed","changes":[{"path":"a.py","diff":""}]});
            assert_eq!(g.completed(&edit), None);
        }
    }

    #[test]
    fn new_results_reset_stalls_and_duplicates_are_ignored() {
        let mut g = Guard::default();
        for n in 0..15 {
            assert_eq!(g.completed(&summary(3 * n)), None);
            assert_eq!(g.completed(&summary(3 * n)), None);
            assert_eq!(g.completed(&summary(3 * n + 1)), None);
            let action = match n % 3 {
                0 => json!({"type":"fileChange","status":"completed","changes":[{"diff": n}]}),
                1 => json!({"type":"mcpToolCall","status":"completed","tool":"browser_click","arguments":{"id":n}}),
                _ => json!({"type":"commandExecution","exitCode":0,"command":format!("cat f{n}")}),
            };
            assert_eq!(g.completed(&action), None);
            assert_eq!(g.completed(&summary(3 * n + 2)), None);
        }
    }

    #[test]
    fn repeated_commands_and_failures_cannot_keep_a_loop_alive() {
        let mut g = Guard::default();
        for i in 0..5 {
            g.completed(&json!({"type":"commandExecution","id":i,"exitCode":0,"command":"ls","durationMs":i}));
            g.completed(&json!({"type":"mcpToolCall","status":"failed","arguments":{"id":i}}));
            g.completed(&json!({"type":"commandExecution","exitCode":1,"command":format!("test {i}")}));
            assert_eq!(g.completed(&summary(i)), (i == 3).then_some(Stuck::Summaries));
        }
    }
}
