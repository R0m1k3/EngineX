//! Le Tester conserve la file et le cycle de vie des sessions. Pour les deux
//! harnais expérimentaux, app-server ne sert qu'à exécuter le SDK dans la devbox.
use super::*;
use uuid::Uuid;

const MISSING: &str = "Harnais indisponible ou interrompu. Vérifiez la version de la devbox dans Paramètres.";
const STOPPED: &str = "Série arrêtée ou preset modifié.";

pub(super) fn failure(report: &Value, fallback: &'static str) -> &'static str {
    match report["status"].as_str() {
        Some("stuck") if report["retried"] == true => {
            "OpenHands répète les mêmes actions malgré une reprise. Les fichiers sont conservés."
        }
        Some("error") => "OpenHands a signalé une erreur pendant l’exécution. Les fichiers sont conservés.",
        Some("paused") => "OpenHands s’est mis en pause. Les fichiers sont conservés.",
        Some("waiting_for_confirmation") => {
            "OpenHands attend une confirmation que ce mode automatique ne peut pas fournir."
        }
        Some("incomplete") => "mini-SWE-agent s’est arrêté sans soumettre de réponse finale.",
        Some("limit") => {
            "mini-SWE-agent a atteint sa limite d’étapes. Les fichiers sont conservés : écrivez « continue » pour reprendre."
        }
        Some("format") => "Le modèle n’a ni répondu ni appelé l’outil trois fois de suite. Renvoyez votre message.",
        _ => match report["error"].as_str() {
            Some("ContextWindowExceededError") => {
                "Le contexte du modèle est plein. Ouvrez une nouvelle session ou choisissez un preset au contexte plus grand."
            }
            Some("BadRequestError") => "Le moteur a refusé la demande du harnais. Consultez son journal dans Système.",
            _ => fallback,
        },
    }
}

impl Hub {
    pub(crate) fn harness_preset(&self) -> Option<(i64, Option<String>)> {
        let st = self.st.lock().expect("verrou");
        let t = st.turn.as_ref()?;
        let preset = t.harness_preset?;
        match (&t.live, t.origin) {
            (Some(io), "user" | "verify") if !io.interrupted => Some((preset, Some(io.effort.clone()))),
            (None, "bench") => Some((preset, None)),
            _ => None,
        }
    }

    pub(crate) fn harness_usage(&self, tokens: u64, tps: Option<f64>) {
        let mut st = self.st.lock().expect("verrou");
        if let Some(t) = st.turn.as_mut().filter(|t| t.harness_preset.is_some()) {
            let u = t.usage.get_or_insert_with(|| json!({}));
            u["totalTokens"] = json!(u["totalTokens"].as_u64().unwrap_or_default().saturating_add(tokens));
            if let Some(speed) = tps.filter(|v| *v > 0.) {
                u["speedSum"] = json!(u["speedSum"].as_f64().unwrap_or_default() + speed);
                u["speedCount"] = json!(u["speedCount"].as_u64().unwrap_or_default() + 1);
            }
        }
    }

    /// false laisse le tour normal à Codex. Toute erreur est bloquante.
    pub(super) async fn run_harness(self: &Arc<Self>, state: &AppState, text: &str) -> Result<bool, &'static str> {
        let (run, preset, key, name): (i64, i64, String, String) = sqlx::query_as(
            "SELECT r.id,r.preset_id,c.case_key,json_extract(r.configuration,'$.harness')
             FROM bench_cases c JOIN bench_runs r ON r.id=c.run_id
             WHERE c.session_id=? AND c.status='running' AND r.status='running'",
        )
        .bind(&self.id)
        .fetch_one(state.db())
        .await
        .map_err(|_| STOPPED)?;
        match name.as_str() {
            "codex" => return Ok(false),
            "mini-swe-agent" | "openhands" => (),
            _ => return Err(MISSING),
        }
        let case = crate::bench::cases::get(&key)
            .filter(|c| c.family == crate::bench::cases::Family::Code)
            .ok_or(MISSING)?;
        let p = v1::active(state)
            .await
            .ok()
            .flatten()
            .filter(|p| p.id == preset)
            .ok_or(STOPPED)?;
        let ctx = crate::engine_api::effective_ctx(state, preset, p.settings.ctx).to_string();
        let (client, cwd) = self.client_cwd().ok_or(MISSING)?;
        let tid = format!("bench-{}", Uuid::new_v4());
        self.on_notification(state, "turn/started", json!({"turn":{"id":tid,"status":"inProgress"}}))
            .await;
        {
            let mut st = self.st.lock().expect("verrou");
            let turn = st
                .turn
                .as_mut()
                .filter(|t| t.id.as_deref() == Some(&tid) && t.origin == "bench")
                .ok_or(STOPPED)?;
            turn.harness_preset = Some(preset);
        }
        let python = format!("/opt/enginex/{name}/bin/python");
        let mut params = types::command_exec(
            &[
                &python,
                "-I",
                "/usr/local/lib/enginex/harness.py",
                &name,
                &state.config().sandbox.api_url,
                &ctx,
                text,
            ],
            &cwd,
            Some(&tid),
            None,
            Some(case.timeout_s * 1000),
        );
        params["outputBytesCap"] = json!(1024 * 1024);
        let response = client
            .request_with_timeout("command/exec", params, Some(Duration::from_secs(case.timeout_s + 30)))
            .await;
        if !self
            .st
            .lock()
            .expect("verrou")
            .turn
            .as_ref()
            .is_some_and(|t| t.id.as_deref() == Some(&tid))
        {
            return Ok(true);
        }
        let r = response.map_err(|_| MISSING)?;
        let report: Value = serde_json::from_str(r["stdout"].as_str().ok_or(MISSING)?).map_err(|_| MISSING)?;
        if r["exitCode"] != 0 || report["harness"] != name {
            return Err(MISSING);
        }
        let ver = report["version"]
            .as_str()
            .filter(|s| {
                !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
            })
            .ok_or(MISSING)?;
        let saved = sqlx::query(
            "UPDATE bench_runs SET configuration=json_set(configuration,'$.harness_version',?)
            WHERE id=? AND status='running' AND coalesce(json_extract(configuration,'$.harness_version'),?)=?",
        )
        .bind(ver)
        .bind(run)
        .bind(ver)
        .bind(ver)
        .execute(state.db())
        .await
        .map_err(|_| STOPPED)?;
        if saved.rows_affected() != 1 {
            return Err("Série arrêtée ou version du harnais modifiée.");
        }
        for e in report["events"].as_array().ok_or(MISSING)?.iter().take(500) {
            let mut item = if e["edit"] == true {
                json!({"type":"fileChange","status":"completed","changes":[]})
            } else {
                json!({"type":"commandExecution","status":"completed","command":e["command"].as_str().ok_or(MISSING)?,"exitCode":e["exitCode"].as_i64()})
            };
            item["id"] = json!(Uuid::new_v4().to_string());
            self.on_notification(state, "item/completed", json!({"turnId":tid,"item":item}))
                .await;
        }
        if report["ok"] != true {
            return Err(failure(&report, "Le harnais n’a pas terminé l’exercice."));
        }
        self.on_notification(state, "turn/completed", json!({"turn":{"id":tid,"status":"completed"}}))
            .await;
        Ok(true)
    }
}
