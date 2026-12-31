//! Les SDK tournent dans la devbox. Le fil SQLite reste la source de vérité,
//! y compris après un arrêt de la sandbox ou un retour arrière.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use tokio::sync::mpsc;
use uuid::Uuid;

const MISSING: &str =
    "Harnais indisponible. Mettez à jour la devbox dans Paramètres → Sessions puis relancez la sandbox.";
const BAD: &str = "La devbox n’a pas renvoyé une réponse valide du harnais.";
const FAILED: &str = "Le harnais n’a pas terminé ce tour. Les modifications restent dans la session.";

pub(super) struct Live {
    pub tx: mpsc::UnboundedSender<Vec<u8>>,
    pub interrupted: bool,
    pub effort: String,
}

/// Ce que le harnais reçoit à chaque tour : les consignes, la mémoire, le fil, le message. Le
/// texte d'un tour prolonge celui du précédent, sans quoi le moteur relirait
/// tout le fil à chaque message.
async fn context(state: &AppState, row: &SessionRow, text: &str, ctx: u64) -> Result<String, &'static str> {
    let topic = workspace::topic(state, row.topic_id).await.map_err(|_| FAILED)?;
    let (memory, _) = crate::memory::block(state, &topic.project_slug, &topic.slug);
    // Un octet par jeton de contexte, soit le tiers du contexte : le reste sert au travail.
    let room = ctx as usize;
    let memory = &memory[..memory.floor_char_boundary(memory.len().min(room / 3))];
    let budget = room
        .min((room + room / 2).saturating_sub(text.len()))
        .saturating_sub(memory.len());
    let rows: Vec<(String, Option<String>, Option<i64>)> = sqlx::query_as(
        "SELECT kind,coalesce(json_extract(data,'$.text'),json_extract(data,'$.command'),
           json_extract(data,'$.changes[0].path')),json_extract(data,'$.exitCode')
         FROM chat_items WHERE session_id=? AND turn_id IS NOT NULL
         AND kind IN ('userMessage','agentMessage','commandExecution','fileChange') ORDER BY seq",
    )
    .bind(&row.id)
    .fetch_all(state.db())
    .await
    .map_err(|_| FAILED)?;
    let thread = |max| -> Vec<String> {
        rows.iter()
            .filter_map(|(kind, text, code)| Some(line(kind, text.as_deref()?, *code, max)))
            .collect()
    };
    let mut lines = thread(usize::MAX);
    if size(&lines) > budget {
        // Un seul message ne prend jamais plus de la moitié de la place.
        lines = thread(budget / 2);
    }
    let mut task = format!("{}\n\n", crate::verify::WORK_RULES);
    if !memory.is_empty() {
        task.push_str(&format!("Mémoire du projet en lecture seule\n{memory}\n\n"));
    }
    task.push_str("Conversation\n");
    for l in recent(&lines, budget) {
        task.push_str(l);
        task.push('\n');
    }
    if let Some(note) = &row.pending_note {
        task.push_str(&format!("Note de reprise · {note}\n"));
    }
    task.push_str("Utilisateur · ");
    task.push_str(text);
    Ok(state.masker().mask(&task).into_owned())
}

/// Un élément du fil, sur une ligne pour les commandes.
fn line(kind: &str, text: &str, code: Option<i64>, max: usize) -> String {
    let short = || clip(text.lines().next().unwrap_or_default(), 200, " […] ");
    match kind {
        "userMessage" => format!("Utilisateur · {}", clip(text, max, CUT)),
        "agentMessage" => format!("Assistant · {}", clip(text, max, CUT)),
        "fileChange" => format!("Fichier modifié · {}", short()),
        _ => match code {
            Some(c) => format!("Commande · {} (code {c})", short()),
            None => format!("Commande · {}", short()),
        },
    }
}

const CUT: &str = "\n[… passage retiré, message trop long pour le contexte …]\n";

/// Garde les deux premiers tiers et la fin d'un texte trop long, et le dit.
fn clip(text: &str, max: usize, mark: &str) -> String {
    if text.len() <= max {
        return text.into();
    }
    let head = &text[..text.floor_char_boundary(max * 2 / 3)];
    let tail = &text[text.ceil_char_boundary(text.len() - max / 3)..];
    format!("{head}{mark}{tail}")
}

fn size(lines: &[String]) -> usize {
    lines.iter().map(|l| l.len() + 1).sum()
}

/// Fin du fil qui tient dans `budget` octets. Son début n'avance que par
/// demi-budget : entre deux avancées, le moteur garde tout ce qu'il a lu.
fn recent(lines: &[String], budget: usize) -> &[String] {
    let step = (budget / 2).max(1);
    let skip = size(lines).saturating_sub(budget).div_ceil(step) * step;
    let mut before = 0;
    let from = lines.iter().position(|l| {
        let here = before;
        before += l.len() + 1;
        here >= skip
    });
    &lines[from.unwrap_or(lines.len())..]
}

impl Hub {
    pub(super) async fn run_live(
        self: &Arc<Self>,
        state: &AppState,
        row: &SessionRow,
        text: &str,
    ) -> Result<(), &'static str> {
        if !matches!(row.harness.as_str(), "openhands" | "mini-swe-agent")
            || row.approval != "auto"
            || !matches!(self.turn_origin(), Some("user" | "verify"))
        {
            return Err(FAILED);
        }
        let p = v1::active(state).await.ok().flatten().ok_or(FAILED)?;
        let ctx = crate::engine_api::effective_ctx(state, p.id, p.settings.ctx);
        let limit = crate::codex_config::compact_limit(ctx, crate::codex_config::reserve_for(&p.settings));
        let order = json!({"task": context(state, row, text, ctx).await?, "compact": limit});
        let (client, cwd) = self.client_cwd().ok_or(MISSING)?;
        let tid = format!("ex-live-{}", Uuid::new_v4());
        let (tx, mut rx) = mpsc::unbounded_channel();
        {
            let mut st = self.st.lock().expect("verrou");
            let turn = st.turn.as_mut().ok_or(FAILED)?;
            turn.live = Some(Live {
                tx,
                interrupted: false,
                effort: row.effort.clone().unwrap_or_else(|| "medium".into()),
            });
            turn.harness_preset = Some(p.id);
        }
        self.on_notification(state, "turn/started", json!({"turn":{"id":tid,"status":"inProgress"}}))
            .await;
        let python = format!("/opt/enginex/{}/bin/python", row.harness);
        let mut params = types::command_exec(
            &[
                &python,
                "-I",
                "/usr/local/lib/enginex/harness.py",
                &row.harness,
                &state.config().sandbox.api_url,
                &ctx.to_string(),
            ],
            &cwd,
            Some(&tid),
            None,
            None,
        );
        params["streamStdin"] = json!(true);
        params["streamStdoutStderr"] = json!(true);
        params["outputBytesCap"] = json!(4 * 1024 * 1024);
        let result = self.exchange(state, &client, &tid, params, &mut rx, &order).await;
        let interrupted = {
            let st = self.st.lock().expect("verrou");
            let Some(turn) = st.turn.as_ref().filter(|t| t.id.as_deref() == Some(&tid)) else {
                return Ok(());
            };
            turn.live.as_ref().is_some_and(|l| l.interrupted)
        };
        let status = if interrupted {
            "interrupted"
        } else {
            let reply = result?;
            if reply["ok"] != true {
                return Err(super::harness::failure(&reply, FAILED));
            }
            let answer = reply["answer"]
                .as_str()
                // Un petit modèle recopie parfois la forme du fil.
                .map(|a| a.trim().trim_start_matches("Assistant · "))
                .filter(|a| !a.is_empty())
                .ok_or("Le harnais a terminé sans réponse écrite.")?;
            self.live_item(
                state,
                &tid,
                json!({"type":"agentMessage","text":answer,"phase":"final_answer"}),
            )
            .await;
            let _ = sessions::set_session_field(state, &self.id, "pending_note", None).await;
            let _ = sessions::set_session_field(state, &self.id, "undo_snap", None).await;
            "completed"
        };
        self.on_notification(state, "turn/completed", json!({"turn":{"id":tid,"status":status}}))
            .await;
        Ok(())
    }

    async fn live_item(self: &Arc<Self>, state: &AppState, tid: &str, mut item: Value) {
        item["id"] = json!(Uuid::new_v4().to_string());
        self.on_notification(state, "item/completed", json!({"turnId":tid,"item":item}))
            .await;
    }

    async fn exchange(
        self: &Arc<Self>,
        state: &AppState,
        client: &Client,
        tid: &str,
        params: Value,
        rx: &mut mpsc::UnboundedReceiver<Vec<u8>>,
        order: &Value,
    ) -> Result<Value, &'static str> {
        let exec = client.request_with_timeout("command/exec", params, None);
        tokio::pin!(exec);
        let mut buffer = Vec::new();
        let mut started = false;
        let mut done = None;
        let mut exited = false;
        let result = async {
            loop {
                // Les notifications et la réponse RPC sont lues par deux tâches distinctes.
                let chunk = tokio::select! {
                    response = &mut exec, if !exited => {
                        let response = response.map_err(|_| MISSING)?;
                        exited = true;
                        if response["exitCode"] != 0 {
                            return Err(if started { FAILED } else { MISSING });
                        }
                        if done.is_some() {
                            break;
                        }
                        continue;
                    }
                    bytes = rx.recv() => bytes.ok_or(FAILED)?,
                    _ = tokio::time::sleep(Duration::from_secs(5)), if exited => return Err(BAD),
                    _ = tokio::time::sleep(Duration::from_secs(30)), if !started => return Err(MISSING),
                };
                buffer.extend(chunk);
                while let Some(end) = buffer.iter().position(|&b| b == b'\n') {
                    let event: Value = serde_json::from_slice(&buffer[..end]).map_err(|_| BAD)?;
                    buffer.drain(..=end);
                    if !started && event["ready"] == true {
                        started = true;
                        let payload = format!("{order}\n");
                        let mut write = types::exec_write(tid, &STANDARD.encode(payload));
                        write["closeStdin"] = json!(true);
                        client.request("command/exec/write", write).await.map_err(|_| MISSING)?;
                    } else if started && done.is_none() {
                        if event["done"] == true {
                            done = Some(event);
                        } else {
                            self.live_item(state, tid, tool_item(&event)?).await;
                        }
                    } else {
                        return Err(BAD);
                    }
                }
                if exited && done.is_some() {
                    break;
                }
            }
            done.ok_or(BAD)
        }
        .await;
        if result.is_err() && !exited {
            let _ = client
                .request("command/exec/terminate", types::exec_terminate(tid))
                .await;
        }
        result
    }
}

fn tool_item(event: &Value) -> Result<Value, &'static str> {
    if event["edit"] == true {
        return Ok(json!({
            "type": "fileChange", "status": "completed",
            "changes": [{"path": event["path"].as_str().ok_or(BAD)?, "kind":{"type":"update"}, "diff":""}]
        }));
    }
    let mut item = json!({
        "type": "commandExecution",
        "command": event["command"].as_str().ok_or(BAD)?,
        "exitCode": event["exitCode"].as_i64(),
        "aggregatedOutput": event["output"].as_str().unwrap_or_default(),
        "status": if event["exitCode"] == 0 {"completed"} else {"failed"}
    });
    if let Some(ms) = event["ms"].as_u64() {
        item["durationMs"] = json!(ms);
    }
    Ok(item)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_duration_of_an_action_is_kept_when_known() {
        let item = tool_item(&json!({"command":"ls","exitCode":0,"output":"a","ms":1200})).unwrap();
        assert_eq!(
            (&item["durationMs"], &item["status"]),
            (&json!(1200), &json!("completed"))
        );
        let item = tool_item(&json!({"command":"ls","exitCode":2})).unwrap();
        assert!(item.get("durationMs").is_none() && item["status"] == "failed", "{item}");
    }

    fn numbered(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("{i:09}")).collect()
    }

    #[test]
    fn the_window_moves_by_half_budgets_so_the_engine_keeps_its_cache() {
        // Dix octets par ligne, saut de ligne compris.
        assert_eq!(recent(&numbered(10), 100).len(), 10);
        let starts: Vec<String> = (11..=20).map(|n| recent(&numbered(n), 100)[0].clone()).collect();
        assert!(starts[..5].iter().all(|s| s == "000000005"), "{starts:?}");
        assert!(starts[5..].iter().all(|s| s == "000000010"), "{starts:?}");
        for n in 0..60 {
            let lines = numbered(n);
            let kept = recent(&lines, 100);
            assert!(kept.len() <= 10 && kept.last() == lines.last(), "{n}");
        }
        assert!(recent(&numbered(3), 0).is_empty());
    }

    #[test]
    fn a_long_message_keeps_its_start_and_its_end_and_says_so() {
        let text = format!("début é{}é fin", "x".repeat(9000));
        let cut = clip(&text, 900, CUT);
        assert!(cut.starts_with("début é") && cut.ends_with("é fin") && cut.contains("passage retiré"));
        assert!(cut.len() < 1000, "{}", cut.len());
        assert_eq!(clip("court", 900, CUT), "court");
        let l = line("commandExecution", "cat <<'EOF' > a.py\nimport os\nEOF", Some(0), 900);
        assert_eq!(l, "Commande · cat <<'EOF' > a.py (code 0)");
    }
}
