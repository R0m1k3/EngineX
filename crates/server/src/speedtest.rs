//! Essai de vitesse : une requête fixe sur le moteur chargé (lecture du
//! prompt, génération, brouillon) avec le fit du preset et le journal moteur.

use std::time::{Duration, Instant};

use axum::{Json, extract::State};
use enginex_oai::sampling;
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    error::{ApiError, ApiJson},
    feed, models, presets,
    state::AppState,
    v1,
};

/// Plafond de l'essai entier (file d'attente comprise).
const LIMIT: Duration = Duration::from_secs(600);
const KEYWORDS: [&str; 5] = ["buffer size", "lazy", "spec", "draft", "offload"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeedBody {
    prompt_tokens: Option<u32>,
    gen_tokens: Option<u32>,
}

/// Prompt déterministe : phrases numérotées jusqu'à ≈ 4 caractères par jeton.
fn prompt(tokens: u32) -> String {
    let want = tokens as usize * 4;
    let mut s = String::with_capacity(want + 64);
    let mut i = 1;
    while s.len() < want {
        s.push_str(&format!(
            "Phrase numéro {i} : le renard brun saute par-dessus le chien. "
        ));
        i += 1;
    }
    s.push_str("\nRésume ce texte.");
    s
}

fn rate(t: &Value, k: &str) -> Value {
    t.get(k).cloned().unwrap_or(Value::Null)
}

pub async fn run(State(state): State<AppState>, ApiJson(b): ApiJson<SpeedBody>) -> Result<Json<Value>, ApiError> {
    let ptok = b.prompt_tokens.unwrap_or(2048);
    let gtok = b.gen_tokens.unwrap_or(256);
    if !(64..=32768).contains(&ptok) || !(16..=4096).contains(&gtok) {
        return Err(ApiError::BadRequest);
    }
    if let Some(cause) = v1::not_ready(&state.supervisor().state()) {
        return Err(ApiError::EngineStopped(cause));
    }
    let started = Instant::now();
    let timings = tokio::time::timeout(LIMIT, measure(&state, ptok, gtok))
        .await
        .map_err(|_| ApiError::Invalid("l'essai a dépassé 10 minutes".into()))??;
    let (preset, t) = timings;
    let fit = {
        let p = presets::preset(&state, preset.id).await?;
        let m = models::model(&state, p.model_id).await?;
        serde_json::to_value(models::local_fit(&state, &m, &preset.settings).await?).map_err(anyhow::Error::from)?
    };
    let n = t.get("draft_n").and_then(Value::as_f64).filter(|n| *n > 0.0);
    let acc = t.get("draft_n_accepted").and_then(Value::as_f64);
    let draft = match (n, acc) {
        (Some(n), Some(a)) => json!({"n": n, "accepted": a, "rate": (a * 1000.0 / n).round() / 1000.0}),
        _ => Value::Null,
    };
    let log: Vec<String> = state
        .supervisor()
        .logs(2000)
        .into_iter()
        .filter(|l| KEYWORDS.iter().any(|k| l.contains(k)))
        .collect();
    let log = &log[log.len().saturating_sub(40)..];
    let (p_ps, g_ps) = (t.get("prompt_per_second"), t.get("predicted_per_second"));
    let mut body = format!(
        "lecture {:.1} t/s, génération {:.1} t/s",
        p_ps.and_then(Value::as_f64).unwrap_or(0.0),
        g_ps.and_then(Value::as_f64).unwrap_or(0.0)
    );
    if let Some(r) = draft.get("rate").and_then(Value::as_f64) {
        body.push_str(&format!(", brouillon {:.0} %", r * 100.0));
    }
    let mut note = feed::Note::new("engine", "info", format!("Essai de vitesse : {}", preset.name));
    note.body = body;
    feed::emit(&state, note);
    Ok(Json(json!({
        "preset": {"id": preset.id, "name": preset.name},
        "fit": fit,
        "prompt": {"tokens": rate(&t, "prompt_n"), "per_second": rate(&t, "prompt_per_second")},
        "gen": {"tokens": rate(&t, "predicted_n"), "per_second": rate(&t, "predicted_per_second")},
        "draft": draft,
        "first_text_ms":t["first_text_ms"],
        "total_ms": started.elapsed().as_millis() as u64,
        "log": log,
    })))
}

/// Requête llama-server en flux, bail de file et porte tenus jusqu'au bout.
async fn measure(state: &AppState, ptok: u32, gtok: u32) -> Result<(v1::Active, Value), ApiError> {
    use crate::queue::{Ask, USER};
    let ask = Ask {
        who: state.queue().request_id(),
        priority: USER,
        preset: None,
        label: "essai de vitesse".into(),
    };
    let _lease = state
        .queue()
        .acquire(state, ask, &|_| {}, std::future::pending())
        .await
        .map_err(ApiError::EngineStopped)?;
    let _gate = state.serve_gate().clone().read_owned().await;
    if let Some(cause) = v1::not_ready(&state.supervisor().state()) {
        return Err(ApiError::EngineStopped(cause));
    }
    let p = v1::active(state)
        .await
        .map_err(|_| ApiError::NoActivePreset)?
        .ok_or(ApiError::NoActivePreset)?;
    let mut stop = state.0.stop_epoch.subscribe();
    tokio::select! {r=sample(state,p,ptok,gtok)=>r,_=stop.changed()=>Err(ApiError::EngineNotReady)}
}

pub(crate) async fn sample(
    state: &AppState,
    p: v1::Active,
    ptok: u32,
    gtok: u32,
) -> Result<(v1::Active, Value), ApiError> {
    let started = Instant::now();
    let mut first = None;
    let mut req = json!({
        "model": p.name,
        "messages": [{"role": "user", "content": prompt(ptok)}],
        "stream": true,
        "stream_options": {"include_usage": true},
        "cache_prompt": false,
        "max_tokens": gtok,
        "ignore_eos": true,
    });
    sampling::inject(&mut req, &p.settings.sampling);
    let res = v1::chat_request(state, &req)
        .send()
        .await
        .map_err(|e| ApiError::Invalid(format!("llama-server injoignable : {e}")))?;
    if !res.status().is_success() {
        let st = res.status();
        let txt = res.text().await.unwrap_or_default();
        return Err(ApiError::Invalid(format!(
            "llama-server : HTTP {st} {}",
            txt.chars().take(300).collect::<String>()
        )));
    }
    let mut usage = None;
    let mut stream = res.bytes_stream();
    let (mut pending, mut timings) = (Vec::<u8>::new(), None::<Value>);
    while let Some(chunk) = stream.next().await {
        let b = chunk.map_err(|e| ApiError::Invalid(format!("flux coupé : {e}")))?;
        if pending.len() + b.len() > 8 << 20 {
            return Err(ApiError::Invalid("Réponse trop volumineuse".into()));
        }
        pending.extend_from_slice(&b);
        while let Some(i) = pending.iter().position(|c| *c == b'\n') {
            let line: Vec<u8> = pending.drain(..=i).collect();
            let Some(data) = line.strip_prefix(b"data:") else {
                continue;
            };
            if let Ok(v) = serde_json::from_slice::<Value>(data)
                && v["usage"].is_object()
            {
                usage = Some(v["usage"].clone());
            }
            if first.is_none()
                && serde_json::from_slice::<Value>(data).ok().is_some_and(|v| {
                    v.pointer("/choices/0/delta/content")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty())
                })
            {
                first = Some(started.elapsed().as_millis() as u64);
            }
            if !data.windows(9).any(|w| w == b"\"timings\"") {
                continue;
            }
            if let Ok(v) = serde_json::from_slice::<Value>(data)
                && let Some(t) = v.get("timings").filter(|t| t.is_object())
            {
                timings = Some(t.clone());
            }
        }
    }
    if timings.is_none()
        && let (Some(u), Some(ms)) = (usage, first)
        && let Some(n) = u["completion_tokens"].as_u64()
    {
        let elapsed = (started.elapsed().as_millis() as u64).saturating_sub(ms).max(1);
        timings = Some(
            json!({"source":"usage","prompt_n":u["prompt_tokens"],"predicted_n":n,"predicted_per_second":(n.saturating_sub(1) as f64)*1000./elapsed as f64}),
        );
    }
    let mut t = timings.ok_or_else(|| ApiError::Invalid("llama-server n'a pas renvoyé de timings".into()))?;
    t["first_text_ms"] = json!(first);
    t["total_ms"] = json!(started.elapsed().as_millis() as u64);
    Ok((p, t))
}
