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

async fn context(state: &AppState, row: &SessionRow, text: &str, ctx: u64) -> Result<String, &'static str> {
    let topic = workspace::topic(state, row.topic_id).await.map_err(|_| FAILED)?;
    let (memory, _) = crate::memory::block(state, &topic.project_slug, &topic.slug);
    let mut budget = (ctx as usize).min(64000).saturating_sub(text.len());
    let memory = &memory[..memory.floor_char_boundary(memory.len().min(budget / 3))];
    budget -= memory.len();
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT kind,substr(json_extract(data,'$.text'),1,12000) FROM chat_items
         WHERE session_id=? AND turn_id IS NOT NULL AND kind IN ('userMessage','agentMessage')
         AND json_type(data,'$.text')='text' ORDER BY seq DESC LIMIT 32",
    )
    .bind(&row.id)
    .fetch_all(state.db())
    .await
    .map_err(|_| FAILED)?;
    let mut history = Vec::new();
    for (kind, msg) in rows {
        let line = format!(
            "{} · {msg}",
            if kind == "userMessage" {
                "Utilisateur"
            } else {
                "Assistant"
            }
        );
        if line.len() > budget {
            break;
        }
        budget -= line.len();
        history.push(line);
    }
    history.reverse();
    let mut task = String::new();
    if !memory.is_empty() {
        task.push_str(&format!("Mémoire du projet en lecture seule\n{memory}\n\n"));
    }
    if !history.is_empty() {
        task.push_str(&format!(
            "Échanges précédents pour le contexte\n{}\n\n",
            history.join("\n")
        ));
    }
    if let Some(note) = &row.pending_note {
        task.push_str(&format!("Note de reprise\n{note}\n\n"));
    }
    task.push_str("Message actuel\n");
    task.push_str(text);
    Ok(state.masker().mask(&task).into_owned())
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
        let task = context(state, row, text, ctx).await?;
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
        let result = self.exchange(state, &client, &tid, params, &mut rx, &task).await;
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
                .filter(|a| !a.trim().is_empty())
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
        task: &str,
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
                        let payload = format!("{}\n", json!({"task": task}));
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
    Ok(json!({
        "type": "commandExecution",
        "command": event["command"].as_str().ok_or(BAD)?,
        "exitCode": event["exitCode"].as_i64(),
        "aggregatedOutput": event["output"].as_str().unwrap_or_default(),
        "status": if event["exitCode"] == 0 {"completed"} else {"failed"}
    }))
}
