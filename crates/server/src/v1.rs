//! API compatible OpenAI pour Codex : `/v1/responses` (traduit vers le
//! chat/completions de llama-server par le crate `oai`),
//! `/v1/chat/completions` (relayé tel quel), `/v1/models`.
//!
//! Protégée par une clé d'API (pas de cookie de session, pas de garde « même
//! origine ») ; erreurs au format OpenAI (`V1Error`). Chaque requête prend la
//! porte de service en lecture jusqu'à la fin de son flux : un chargement de
//! llama-server ne la coupe jamais, et elle ne part que si le moteur est prêt.

use std::time::Duration;
use std::{collections::BTreeMap, convert::Infallible, net::SocketAddr, time::Instant};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{ConnectInfo, DefaultBodyLimit, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use enginex_engine::{
    args::{PresetSettings, Reasoning},
    supervisor::EngineState,
};
use enginex_oai::{Ctx, Event, Translator, random_id, sampling, stall};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::sync::{OwnedRwLockReadGuard, mpsc};
use tokio_stream::wrappers::ReceiverStream;

use crate::{
    api_keys,
    auth::ip_of,
    error::V1Error,
    models, presets,
    state::{AppState, now},
};

/// Corps maximal de `/v1` (une image en data: URL et un long contexte).
pub const BODY_LIMIT: usize = 32 * 1024 * 1024;

pub fn router(state: &AppState) -> Router<AppState> {
    Router::new()
        .route("/v1/responses", post(responses))
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/models", get(list_models))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_api_key))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
}

/// Masque les secrets dans chaque chaîne du corps JSON (les valeurs
/// échappées sont comparées décodées). Corps illisible : rendu tel quel, la
/// traduction le refusera.
fn mask_body(state: &AppState, body: Bytes) -> Bytes {
    let m = state.masker();
    if m.is_empty() {
        return body;
    }
    match serde_json::from_slice::<Value>(&body) {
        Ok(mut v) => {
            m.mask_json(&mut v);
            Bytes::from(serde_json::to_vec(&v).expect("JSON"))
        }
        Err(_) => body,
    }
}

/// Routes permises aux clés `internal` (sandboxes).
const INTERNAL_ROUTES: &[&str] = &["/v1/responses", "/v1/models"];

// ---- Clé d'API ----

pub(crate) fn bearer(headers: &HeaderMap) -> Option<&str> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, key) = v.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| key.trim())
}

/// Contrôle de la clé d'API (limiteur d'échecs par IP compris) : rend
/// `(id, internal, name)` de la clé, ou la réponse d'erreur au format `/v1`.
pub(crate) async fn authenticate(
    state: &AppState,
    peer: SocketAddr,
    headers: &HeaderMap,
) -> Result<(i64, bool, String), V1Error> {
    let ip = ip_of(state, &peer, headers);
    let wait = state
        .0
        .v1_limiter
        .lock()
        .expect("verrou")
        .locked_for(&ip, Instant::now());
    if !wait.is_zero() {
        return Err(V1Error::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_failures",
            format!(
                "trop de clés refusées depuis cette adresse : réessayer dans {} s",
                wait.as_secs().max(1)
            ),
        ));
    }
    let found = match bearer(headers) {
        Some(k) if k.starts_with(api_keys::PREFIX) => api_keys::find(state, k).await,
        _ => Ok(None),
    };
    match found {
        Ok(Some(k)) => {
            state.0.v1_limiter.lock().expect("verrou").clear(&ip);
            Ok(k)
        }
        Ok(None) => {
            state
                .0
                .v1_limiter
                .lock()
                .expect("verrou")
                .record_failure(&ip, Instant::now());
            Err(V1Error::new(
                StatusCode::UNAUTHORIZED,
                "invalid_api_key",
                "clé d'API absente ou inconnue (Paramètres → API)",
            ))
        }
        Err(e) => {
            tracing::error!("clé d'API : {e}");
            Err(V1Error::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "base de données",
            ))
        }
    }
}

pub(crate) fn peer_of(ext: &axum::http::Extensions) -> SocketAddr {
    use axum::extract::connect_info::MockConnectInfo;
    ext.get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0)
        // Les tests posent l'adresse du pair par `MockConnectInfo`.
        .or_else(|| ext.get::<MockConnectInfo<SocketAddr>>().map(|c| c.0))
        .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], 0)))
}

async fn harness_session(state: &AppState, name: &str) -> Option<(String, i64, String)> {
    let sid = name.strip_prefix("sandbox:")?;
    if !state.queue().holds(&crate::queue::Who::Session(sid.into())) {
        return None;
    }
    let (preset, effort) = crate::bridge::hub(state, sid).harness_preset()?;
    if let Some(effort) = effort {
        let valid: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM chat_sessions s WHERE s.id=? AND s.harness IN ('mini-swe-agent','openhands') AND s.approval='auto' AND NOT EXISTS(SELECT 1 FROM bench_cases c WHERE c.session_id=s.id))")
            .bind(sid).fetch_one(state.db()).await.ok()?;
        return valid.then(|| (sid.into(), preset, effort));
    }
    let running: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM bench_cases c JOIN bench_runs r ON r.id=c.run_id
        WHERE c.session_id=? AND r.preset_id=? AND c.status='running' AND r.status='running'
        AND json_extract(r.configuration,'$.harness') IN ('mini-swe-agent','openhands'))",
    )
    .bind(sid)
    .bind(preset)
    .fetch_one(state.db())
    .await
    .ok()?;
    running.then(|| (sid.into(), preset, "medium".to_owned()))
}

pub async fn require_api_key(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    match authenticate(&state, peer_of(req.extensions()), req.headers()).await {
        Ok((_, internal, name)) => {
            if internal
                && !INTERNAL_ROUTES.contains(&req.uri().path())
                && !(req.uri().path() == "/v1/chat/completions" && harness_session(&state, &name).await.is_some())
            {
                return V1Error::new(
                    StatusCode::FORBIDDEN,
                    "key_scope",
                    "Cette clé de sandbox ne permet pas cet appel hors d’un tour autorisé.",
                )
                .into_response();
            }
            req.extensions_mut().insert(Caller { internal, name });
            next.run(req).await
        }
        Err(e) => e.into_response(),
    }
}

/// Clé de la requête (posée par [`require_api_key`]).
#[derive(Clone)]
pub struct Caller {
    pub internal: bool,
    pub name: String,
}

/// Place dans la file commune (`queue.rs`). Une sandbox dont le tour tient un
/// bail passe ; une sandbox occupée sans bail (approbation tout juste donnée)
/// attend que son bail revienne ; une requête hors tour ou d'une clé externe
/// prend un bail le temps de la requête, sur le modèle chargé.
async fn queue_slot(state: &AppState, caller: Option<&Caller>) -> Result<Option<crate::queue::Lease>, String> {
    use crate::queue::{Ask, USER, Who};
    let Some(c) = caller else { return Ok(None) };
    let label = if c.internal {
        let sid = c.name.strip_prefix("sandbox:").unwrap_or(&c.name);
        let who = Who::Session(sid.to_string());
        let hub = crate::bridge::hub(state, sid);
        loop {
            if state.queue().holds(&who) {
                return Ok(None);
            }
            if !hub.busy() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        format!("session {sid} (hors tour)")
    } else {
        format!("clé d'API « {} »", c.name)
    };
    let ask = Ask {
        who: state.queue().request_id(),
        priority: USER,
        preset: None,
        label,
    };
    state
        .queue()
        .acquire(state, ask, &|_| {}, std::future::pending())
        .await
        .map(Some)
}

// ---- Preset actif ----

/// Réflexion du preset pour la traduction (budget réglé ensuite par requête),
/// avec les niveaux d'effort du gabarit relevés au chargement. Pour QEngine,
/// ceux d'une session : [`native_body`] les traduit pour chaque modèle.
fn think(state: &AppState, p: &Active) -> enginex_oai::Think {
    let levels = if crate::native::is_qengine(&p.package) {
        enginex_oai::effort_mask(["low", "medium", "high"])
    } else {
        probed(state, p, |x| {
            enginex_oai::effort_mask(x.effort_levels.iter().map(String::as_str))
        })
    };
    enginex_oai::Think {
        on: p.settings.reasoning == Reasoning::On,
        budget: p.settings.reasoning_budget,
        levels,
        in_head: effort_in_head(state, p),
    }
}

/// Relevé au chargement du modèle ; valeur par défaut si un autre est actif.
fn probed<T: Default>(state: &AppState, p: &Active, read: impl Fn(&crate::state::EngineProbe) -> T) -> T {
    let probe = state.0.probe.lock().expect("sonde");
    probe
        .as_ref()
        .filter(|x| x.preset_id == p.id)
        .map(read)
        .unwrap_or_default()
}

/// Le niveau de réflexion est écrit avant la conversation : en changer la fait
/// relire en entier.
pub(crate) fn effort_in_head(state: &AppState, p: &Active) -> bool {
    crate::native::effort_in_head(&p.package) || probed(state, p, |x| x.head.effort)
}

/// Réglages de la traduction pour ce preset et la demande `raw`.
fn context(state: &AppState, p: &Active, raw: &[u8]) -> Ctx {
    Ctx {
        model_name: p.name.clone(),
        sampling: p.settings.sampling.clone(),
        vision: p.vision,
        think: think(state, p),
        kept_tools: kept_tools(state, p, raw),
        window: window(state, p),
        any_tool: crate::native::reads_any_call(&p.package),
    }
}

/// Contexte du preset, tel que le moteur l'a chargé.
fn window(state: &AppState, p: &Active) -> u64 {
    crate::engine_api::effective_ctx(state, p.id, p.settings.ctx)
}

/// Outils à remettre dans une demande de résumé (voir [`crate::heads`]).
fn kept_tools(state: &AppState, p: &Active, raw: &[u8]) -> Vec<Value> {
    if !crate::native::bans_tool_calls(&p.package) && !probed(state, p, |x| x.head.tools) {
        return Vec::new();
    }
    let heads = state.0.heads.lock().expect("têtes");
    heads.tools_for_summary(raw, window(state, p))
}

pub(crate) struct Active {
    pub id: i64,
    pub name: String,
    pub settings: PresetSettings,
    pub vision: bool,
    pub updated_at: i64,
    pub package: String,
}

pub(crate) async fn active(state: &AppState) -> Result<Option<Active>, V1Error> {
    if let Some(p) = presets::running(state) {
        return info_from_row(state, p).await;
    }
    let id = presets::active_id(state).await.map_err(internal_err)?;
    match id {
        Some(id) => preset_info(state, id).await,
        None => Ok(None),
    }
}

fn internal_err(e: crate::error::ApiError) -> V1Error {
    tracing::error!("preset actif : {e}");
    V1Error::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server_error",
        "lecture du preset actif",
    )
}

/// Réglages et vision du preset `id` (`None` s'il n'existe plus).
pub(crate) async fn preset_info(state: &AppState, id: i64) -> Result<Option<Active>, V1Error> {
    let p = match presets::preset(state, id).await {
        Ok(p) => p,
        Err(crate::error::ApiError::NotFound) => return Ok(None),
        Err(e) => return Err(internal_err(e)),
    };
    info_from_row(state, p).await
}
async fn info_from_row(state: &AppState, p: presets::PresetRow) -> Result<Option<Active>, V1Error> {
    let id = p.id;
    let package = crate::native::package(&p).to_string();
    let mut settings: PresetSettings = serde_json::from_str(&p.settings).map_err(|e| internal_err(e.into()))?;
    if crate::native::version(&p.engine).is_some() {
        settings.mmproj = false;
        settings.parallel = 1;
        if p.engine == "qengine" {
            let opt: crate::drivers::Options =
                serde_json::from_str(&p.driver_options).map_err(|e| internal_err(e.into()))?;
            settings.ctx = u64::from(opt.qengine.ctx);
            // Son écran n'a pas d'onglet « Réponses » : ce que les réglages gardent
            // du GGUF ne coupe pas la réflexion sans que personne ne le voie.
            settings.reasoning = Reasoning::On;
            settings.reasoning_budget = None;
        }
    }
    let m = models::model(state, p.model_id).await.map_err(internal_err)?;
    let vision = settings.mmproj && m.mmproj.is_some();
    Ok(Some(Active {
        id,
        updated_at: p.updated_at,
        name: p.name,
        settings,
        vision,
        package,
    }))
}

fn unavailable() -> V1Error {
    V1Error::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "engine_unavailable",
        "Aucun modèle chargé : activer un preset dans Modèles",
    )
}

/// Requête servie : porte en lecture tenue, `last_done` posé à la fin (y
/// compris quand le client coupe la connexion).
struct Served {
    state: AppState,
    _gate: Option<OwnedRwLockReadGuard<()>>,
    _lease: Option<crate::queue::Lease>,
}

impl Drop for Served {
    fn drop(&mut self) {
        self.state.mark_done();
    }
}

pub(crate) fn not_ready(st: &EngineState) -> Option<String> {
    match st {
        EngineState::Ready { .. } => None,
        EngineState::Failed { cause, .. } => Some(format!("le moteur a échoué : {cause}")),
        EngineState::Stopped => Some("le moteur est arrêté".into()),
        _ => Some("le moteur n'est pas prêt".into()),
    }
}

pub(crate) fn chat_url(state: &AppState) -> String {
    format!("http://127.0.0.1:{}/v1/chat/completions", state.supervisor().port())
}

pub(crate) fn chat_request(state: &AppState, body: &Value) -> reqwest::RequestBuilder {
    let request = state.0.http.post(chat_url(state));
    if let Some(p) = presets::running(state)
        && let Some(adapted) = native_body(crate::native::package(&p), &p.arch, body)
    {
        return request.json(&adapted);
    }
    request.json(body)
}

/// Traduction finale commune aux sessions, à l'API Chat et aux essais.
fn native_body(package: &str, arch: &str, body: &Value) -> Option<Value> {
    if package == "ik_llama.cpp" && arch == "nemochonk" {
        // Le gabarit NemoChonk d'ik refuse « none », y compris lors du
        // compactage. Le niveau le plus court qu'il accepte est « low ».
        let effort = body.get("reasoning_effort")?.as_str()?;
        let level = match effort {
            "none" | "minimal" => "low",
            "medium" => "high",
            "xhigh" | "ultra" => "max",
            _ => return None,
        };
        let mut adapted = body.clone();
        adapted["reasoning_effort"] = json!(level);
        return Some(adapted);
    }
    let model = match package {
        "qengine" => "mistral-5-nano-qengine",
        crate::native::QWEN27 => "qwen3.8-27b-qengine",
        crate::native::venus::PACKAGE => "qwen4-35b-a3b-qengine",
        "strata" => "nemochonk",
        _ => return None,
    };
    let mut adapted = body.clone();
    let obj = adapted.as_object_mut()?;
    obj.insert("model".into(), json!(model));
    for key in [
        "ignore_eos",
        "cache_prompt",
        "reasoning_budget_tokens",
        "id_slot",
        "chat_template_kwargs",
    ] {
        obj.remove(key);
    }
    // Lancé avec `--think 0`, QEngine ignore un niveau envoyé seul.
    let effort = obj.get("reasoning_effort").and_then(Value::as_str);
    if let Some(level) = effort.and_then(|e| crate::native::effort_level(package, e)) {
        obj.insert("reasoning_effort".into(), json!(level));
        obj.entry("enable_thinking").or_insert(json!(true));
    }
    Some(adapted)
}

// ---- /v1/responses ----

type Tx = mpsc::Sender<Result<Bytes, Infallible>>;

async fn send(tx: &Tx, events: Vec<Event>, outcome: &mut Option<String>) -> bool {
    for e in events {
        if e.name == "response.failed" {
            *outcome = e
                .data
                .pointer("/response/error/code")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        if tx
            .send_timeout(Ok(Bytes::from(e.to_sse())), Duration::from_secs(30))
            .await
            .is_err()
        {
            return false;
        }
    }
    true
}

fn sse_response(rx: mpsc::Receiver<Result<Bytes, Infallible>>) -> Response {
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(ReceiverStream::new(rx)))
        .expect("réponse SSE")
}

/// Attend la place dans la file en émettant des maintiens ; `Ok(None)` =
/// client parti.
#[allow(clippy::type_complexity)]
async fn wait_slot(
    state: &AppState,
    caller: Option<&Caller>,
    tx: &Tx,
    tr: &mut Translator,
) -> Result<Option<Option<crate::queue::Lease>>, String> {
    let t = &state.config().timings;
    let deadline = Instant::now() + t.wait_limit;
    let fut = queue_slot(state, caller);
    tokio::pin!(fut);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("file d'attente : le modèle est occupé par d'autres tours depuis trop longtemps".into());
        }
        tokio::select! {
            r = &mut fut => return r.map(Some),
            _ = tx.closed() => return Ok(None),
            _ = tokio::time::sleep(t.keepalive.min(left)) => {
                if Instant::now() < deadline
                    && tx.send_timeout(Ok(Bytes::from(tr.keepalive().to_sse())),Duration::from_secs(30)).await.is_err()
                {
                    return Ok(None);
                }
            }
        }
    }
}

/// Attend la porte en lecture en émettant un maintien toutes les
/// `keepalive` ; `Err` = délai dépassé, `Ok(None)` = client parti.
async fn wait_gate(state: &AppState, tx: &Tx, tr: &mut Translator) -> Result<Option<OwnedRwLockReadGuard<()>>, ()> {
    let t = &state.config().timings;
    let deadline = Instant::now() + t.wait_limit;
    let acquire = state.serve_gate().clone().read_owned();
    tokio::pin!(acquire);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(());
        }
        tokio::select! {
            g = &mut acquire => return Ok(Some(g)),
            _ = tx.closed() => return Ok(None),
            _ = tokio::time::sleep(t.keepalive.min(left)) => {
                if Instant::now() < deadline
                    && tx.send_timeout(Ok(Bytes::from(tr.keepalive().to_sse())),Duration::from_secs(30)).await.is_err()
                {
                    return Ok(None);
                }
            }
        }
    }
}

struct Log {
    route: &'static str,
    preset: String,
    sampling: String,
    started: Instant,
    dropped: BTreeMap<String, usize>,
    /// Temps processeur de llama-server au moment où la requête lui part.
    cpu0: Option<(u32, f64, Instant)>,
    /// Session de la sandbox appelante (débit par action dans le fil).
    session: Option<String>,
}

/// Secondes de processeur consommées par llama-server (`/proc/<pid>/stat`).
fn llama_cpu(state: &AppState) -> Option<(u32, f64, Instant)> {
    let EngineState::Ready { pid, .. } = state.supervisor().state() else {
        return None;
    };
    let ticks = stat_ticks(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)?;
    // SAFETY: sysconf sans effet de bord.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
    Some((pid, ticks as f64 / hz, Instant::now()))
}

/// utime + stime (champs 14 et 15) d'une ligne `/proc/<pid>/stat` ; le nom
/// entre parenthèses peut contenir des espaces.
fn stat_ticks(stat: &str) -> Option<u64> {
    let rest = stat.get(stat.rfind(')')? + 1..)?;
    let f: Vec<&str> = rest.split_whitespace().collect();
    Some(f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?)
}

/// Cœurs occupés en moyenne par llama-server pendant la requête (si elle a
/// duré assez pour que la mesure ait un sens). Tout sur GPU : ≈ 1 cœur (le
/// fil qui attend les cartes) ; des couches sur le processeur : un cœur par
/// fil de calcul.
fn cpu_cores(state: &AppState, cpu0: Option<(u32, f64, Instant)>) -> Option<f64> {
    let (pid0, t0, at) = cpu0?;
    let (pid1, t1, _) = llama_cpu(state)?;
    let elapsed = at.elapsed().as_secs_f64();
    (pid0 == pid1 && elapsed >= 3.0).then(|| ((t1 - t0) / elapsed * 10.0).round() / 10.0)
}

/// `vitesse=… t/s brouillon=a/n (p %)` tiré des `timings` de llama-server.
pub(crate) fn speed_of(t: Option<&Value>) -> (String, Option<Value>) {
    let Some(t) = t else { return (String::new(), None) };
    let f = |k: &str| t.get(k).and_then(Value::as_f64);
    let tps = f("predicted_per_second").filter(|v| v.is_finite() && *v > 0.0);
    let draft = f("draft_n").filter(|n| *n > 0.0);
    let accepted = f("draft_n_accepted");
    let mut s = String::new();
    if let Some(v) = tps {
        s.push_str(&format!(" vitesse={v:.1} t/s"));
    }
    if let (Some(n), Some(a)) = (draft, accepted) {
        s.push_str(&format!(" brouillon={a}/{n} ({:.0} %)", a * 100.0 / n));
    }
    let stats = tps.map(|v| {
        json!({
            "at": now(),
            "tokens_per_s": (v * 10.0).round() / 10.0,
            "predicted": f("predicted_n"),
            "predicted_ms": f("predicted_ms"),
            "draft_n": draft,
            "draft_accepted": draft.and(accepted),
            "prompt_n": f("prompt_n"),
            "prompt_ms": f("prompt_ms"),
            "cache_n": f("cache_n"),
        })
    });
    (s, stats)
}

impl Log {
    fn write(&self, state: &AppState, outcome: &str, usage: Option<&Value>, timings: Option<&Value>) {
        let tok = |k: &str| usage.and_then(|u| u.get(k)).and_then(Value::as_u64).unwrap_or(0);
        let dropped = if self.dropped.is_empty() {
            String::new()
        } else {
            let d: Vec<String> = self.dropped.iter().map(|(k, n)| format!("{k}×{n}")).collect();
            format!(" ignorés=[{}]", d.join(", "))
        };
        if self.route == "/v1/chat/completions"
            && let Some(sid) = &self.session
        {
            crate::bridge::hub(state, sid).harness_usage(
                tok("prompt_tokens") + tok("completion_tokens"),
                timings.and_then(|t| t["predicted_per_second"].as_f64()),
            );
        }
        let (mut speed, stats) = speed_of(timings);
        let cores = cpu_cores(state, self.cpu0);
        if let Some(c) = cores {
            speed.push_str(&format!(" cpu={c} cœurs"));
        }
        if let Some(mut st) = stats {
            st["preset"] = json!(self.preset);
            st["cpu_cores"] = json!(cores);
            if let Some(sid) = &self.session
                && self.route == "/v1/responses"
            {
                crate::bridge::hub(state, sid).note_gen(&st);
            }
            *state.0.last_gen.lock().expect("stats") = Some(st);
        }
        tracing::info!(
            "{} preset=« {} » [{}] {} ms entrée={} sortie={}{} → {}{}",
            self.route,
            self.preset,
            self.sampling,
            self.started.elapsed().as_millis(),
            tok("prompt_tokens"),
            tok("completion_tokens"),
            speed,
            outcome,
            dropped
        );
    }
}

pub async fn responses(
    State(state): State<AppState>,
    caller: Option<axum::Extension<Caller>>,
    body: Bytes,
) -> Response {
    let caller = caller.map(|c| c.0);
    let started = Instant::now();
    let body = mask_body(&state, body);
    let preset = match active(&state).await {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };
    let ctx = match &preset {
        Some(p) => context(&state, p, &body),
        // Sans preset la requête finit en 503 : ne pas refuser ses images avant.
        None => Ctx {
            vision: true,
            ..Ctx::default()
        },
    };
    let translated = match enginex_oai::parse_and_translate(&body, &ctx) {
        Ok(t) => t,
        Err(e) => {
            tracing::info!("/v1/responses refusée : {} ({e})", e.code());
            return V1Error::new(StatusCode::BAD_REQUEST, e.code(), e.to_string()).into_response();
        }
    };
    let Some(p) = preset else {
        return unavailable().into_response();
    };
    if !translated.dropped.is_empty() {
        tracing::warn!("/v1/responses : éléments ou outils ignorés {:?}", translated.dropped);
    }
    let session = caller.as_ref().and_then(|c| {
        let sid = c.name.strip_prefix("sandbox:").filter(|_| c.internal);
        sid.map(str::to_string)
    });
    if let Some(sid) = &session {
        let mut announced = state.0.announced.lock().expect("outils annoncés");
        announced.remember(sid, translated.announced);
    }
    let (tx, rx) = mpsc::channel(64);
    let mut tr = Translator::new(random_id("resp"), p.name.clone(), translated.names, Box::new(random_id))
        .with_created_at(now().max(0) as u64);
    let mut log = Log {
        route: "/v1/responses",
        preset: p.name,
        sampling: String::new(),
        started,
        dropped: translated.dropped,
        cpu0: llama_cpu(&state),
        session,
    };
    tokio::spawn(async move {
        let mut outcome = None;
        let ok = relay_responses(&state, caller.as_ref(), &tx, &mut tr, &body, &mut log, &mut outcome).await;
        let usage = tr.usage().cloned();
        if let Some(u) = &usage {
            let tokens = ["prompt_tokens", "completion_tokens"]
                .iter()
                .filter_map(|k| u[k].as_u64());
            state.0.heads.lock().expect("têtes").remember(&body, tokens.sum());
        }
        let result = match (ok, outcome) {
            (false, _) => "client parti".to_string(),
            (true, Some(code)) => code,
            (true, None) => tr.finish_reason().unwrap_or("fin").to_string(),
        };
        log.write(&state, &result, usage.as_ref(), tr.timings());
    });
    sse_response(rx)
}

/// `false` si le client est parti.
async fn relay_responses(
    state: &AppState,
    caller: Option<&Caller>,
    tx: &Tx,
    tr: &mut Translator,
    raw: &Bytes,
    log: &mut Log,
    outcome: &mut Option<String>,
) -> bool {
    if !send(tx, tr.start(), outcome).await {
        state.mark_done();
        return false;
    }
    let lease = match wait_slot(state, caller, tx, tr).await {
        Ok(Some(l)) => l,
        Ok(None) => {
            state.mark_done();
            return false;
        }
        Err(msg) => {
            state.mark_done();
            return send(tx, tr.fail("server_error", &msg), outcome).await;
        }
    };
    let gate = match wait_gate(state, tx, tr).await {
        Ok(Some(g)) => g,
        Ok(None) => {
            state.mark_done();
            return false;
        }
        Err(()) => {
            state.mark_done();
            let msg = "le moteur n'est pas devenu disponible à temps (chargement trop long)";
            return send(tx, tr.fail("server_error", msg), outcome).await;
        }
    };
    let _served = Served {
        state: state.clone(),
        _gate: Some(gate),
        _lease: lease,
    };
    let mut abort = state.v1_abort_rx();
    let served = tokio::select! {
        r = relay_served(state, tx, tr, raw, log, outcome) => Some(r),
        _ = abort.changed() => None,
    };
    drop(_served);
    match served {
        Some(r) => r,
        None => send(tx, tr.fail("server_error", ABORTED), outcome).await,
    }
}

/// Message des requêtes coupées par « Forcer ».
const ABORTED: &str = "requête interrompue : le moteur change (bascule forcée)";

/// Réflexion d'un résumé qui garde le niveau de sa conversation. La couper en
/// changerait le texte ; le moteur la ferme lui-même, sans y toucher.
const SUMMARY_BUDGET: u64 = 64;

/// Fin de cette réflexion, à la place de celle du preset, qui pousse à agir.
const SUMMARY_NOTE: &str = "\n\nI will now write the summary.\n";

/// Suite de `relay_responses`, porte tenue.
async fn relay_served(
    state: &AppState,
    tx: &Tx,
    tr: &mut Translator,
    raw: &Bytes,
    log: &mut Log,
    outcome: &mut Option<String>,
) -> bool {
    if let Some(cause) = not_ready(&state.supervisor().state()) {
        return send(tx, tr.fail("server_error", &cause), outcome).await;
    }
    // Le preset a pu changer pendant l'attente : traduction refaite avec
    // l'actuel (l'échantillonnage modifié s'applique tout de suite).
    let p = match active(state).await {
        Ok(Some(p)) => p,
        Ok(None) => return send(tx, tr.fail("server_error", "aucun preset actif"), outcome).await,
        Err(e) => return send(tx, tr.fail("server_error", &e.message), outcome).await,
    };
    let mut ctx = context(state, &p, raw);
    let mut body = match enginex_oai::parse_and_translate(raw, &ctx) {
        Ok(t) => t.body,
        Err(e) => return send(tx, tr.fail("invalid_request_error", &e.to_string()), outcome).await,
    };
    let mut again = String::new();
    if !ctx.kept_tools.is_empty() && crate::native::bans_tool_calls(&p.package) {
        body["thinking_budget"] = json!(SUMMARY_BUDGET);
    } else if !ctx.kept_tools.is_empty() {
        body["reasoning_budget_tokens"] = json!(SUMMARY_BUDGET);
        body["reasoning_budget_message"] = json!(SUMMARY_NOTE);
        log.sampling = sampling::describe(&body);
        let why = match held_summary(state, tx, tr, &body, outcome).await {
            Held::Sent(ok) => return ok,
            Held::Redo(why) => why,
        };
        tracing::warn!("/v1/responses : résumé redemandé sans les outils ({why})");
        again = format!(" · résumé redemandé après {why}");
        ctx.kept_tools.clear();
        body = match enginex_oai::parse_and_translate(raw, &ctx) {
            Ok(t) => t.body,
            Err(e) => return send(tx, tr.fail("invalid_request_error", &e.to_string()), outcome).await,
        };
    }
    let note = log
        .session
        .as_deref()
        .map(|sid| crate::bridge::hub(state, sid).turn_origin());
    if ctx.think.in_head && note == Some(Some("memory")) {
        shorten(&mut body, ctx.think.budget);
    }
    log.sampling = sampling::describe(&body) + &again;
    let done = match stream_llama(state, tx, tr, &body, outcome).await {
        Sent::Done(done) => done,
        s => return s.into(),
    };
    // Codex prendrait cette réponse pour la fin du tour alors que rien n'est
    // fait : une relance, dans la même réponse.
    let Some((again, why)) = follow_up(&body, tr).filter(|_| done) else {
        return send(tx, tr.finish(done), outcome).await;
    };
    tracing::warn!(
        "/v1/responses : {why} ({}), relance pour agir",
        tr.finish_reason().unwrap_or("?")
    );
    let settled = tr.text_without_call().is_some_and(|t| !t.trim().is_empty());
    if !send(tx, tr.prepare_retry(), outcome).await {
        return false;
    }
    if settled {
        tr.expect_done();
    }
    log.sampling.push_str(&format!(" · relance après {why}"));
    match stream_llama(state, tx, tr, &again, outcome).await {
        Sent::Done(done) => send(tx, tr.finish(done), outcome).await,
        s => s.into(),
    }
}

/// La note de mémoire garde le niveau de sa conversation, écrit en tête du texte,
/// avec la réflexion du niveau le plus court. `budget` : celui du preset.
fn shorten(body: &mut Value, budget: Option<u64>) {
    let short = enginex_oai::request::effort_budget(Some("low"), budget);
    if let Some(short) = short.filter(|_| body["reasoning_effort"] != "none") {
        let now = body["reasoning_budget_tokens"].as_u64().unwrap_or(u64::MAX);
        body["reasoning_budget_tokens"] = json!(now.min(short));
    }
}

/// Résumé demandé avec les outils sous les yeux du modèle.
enum Held {
    /// Réponse envoyée au client (`false` : il est parti).
    Sent(bool),
    /// Réponse inutilisable, dont rien n'est parti, et sa raison.
    Redo(&'static str),
}

/// llama.cpp n'empêche pas un modèle d'écrire un appel d'outil interdit. Ce
/// résumé va remplacer toute la conversation : il n'est envoyé qu'entier et sûr.
async fn held_summary(
    state: &AppState,
    tx: &Tx,
    tr: &mut Translator,
    body: &Value,
    outcome: &mut Option<String>,
) -> Held {
    let mut chunks = Vec::new();
    let done = match read_llama(state, tx, tr, body, outcome, Some(&mut chunks)).await {
        Sent::Done(done) => done,
        Sent::Refused(..) => return Held::Redo("un refus du moteur"),
        s => return Held::Sent(s.into()),
    };
    if let Some(why) = crate::heads::summary_fault(&chunks, done) {
        return Held::Redo(why);
    }
    for c in &chunks {
        if !send(tx, tr.push_chunk(c), outcome).await {
            return Held::Sent(false);
        }
    }
    Held::Sent(send(tx, tr.finish(done), outcome).await)
}

/// Seconde requête à faire quand le modèle s'est arrêté sans agir ni conclure,
/// et sa raison.
fn follow_up(body: &Value, tr: &Translator) -> Option<(Value, &'static str)> {
    if tr.only_reasoning() {
        return Some((retry_body(body), "réflexion seule"));
    }
    if tr.finish_reason() == Some("length") {
        return None;
    }
    nudge(body, &tr.text_without_call()?)
}

/// `text` : réponse entière, sans appel d'outil. Une demande sans outils (un
/// compactage, une question) n'est jamais relancée.
fn nudge(body: &Value, text: &str) -> Option<(Value, &'static str)> {
    let tools = body["tools"].as_array().is_some_and(|t| !t.is_empty()) && body["tool_choice"] != "none";
    if !tools || !stall::unfinished(text) {
        return None;
    }
    let mut b = body.clone();
    let messages = b.get_mut("messages")?.as_array_mut()?;
    if text.trim().is_empty() {
        messages.push(json!({"role": "user", "content": EMPTY_NOTE}));
        return Some((b, "réponse vide"));
    }
    messages.push(json!({"role": "assistant", "content": text}));
    messages.push(json!({"role": "user", "content": STALL_NOTE}));
    Some((b, "action annoncée sans être lancée"))
}

const EMPTY_NOTE: &str = "[EngineX] Your reply was empty: no tool was called and nothing was written. Continue the \
task with your tools, or write your final answer to the user.";

/// Le mot final est [`stall::DONE`], que personne ne voit.
const STALL_NOTE: &str = "[EngineX] Your last message contained no tool call, so nothing was executed and your turn \
is about to end. If you announced an action or if work remains, call the tool now, without repeating your message. \
Only if everything the user asked for is already done, or if you need their answer first, reply with the single \
word DONE.";

/// Consigne de la relance après une réponse faite de réflexion seule.
pub(crate) const RETRY_NOTE: &str = "[EngineX] Your reasoning reached its limit and was cut before you did \
anything: no file was written, no command was run. Do not write code or file contents in your reasoning. Act \
now with your tools: write each file in full with one command (400 lines at most per file), then continue the task.";

/// Budget de réflexion de la relance.
const RETRY_BUDGET: u64 = 2048;

/// Corps de la relance : la consigne en dernier message, réflexion courte au
/// même niveau (en changer ferait relire toute la conversation).
fn retry_body(body: &Value) -> Value {
    let mut b = body.clone();
    if let Some(m) = b.get_mut("messages").and_then(Value::as_array_mut) {
        m.push(json!({"role": "user", "content": RETRY_NOTE}));
    }
    // Budget réduit seulement s'il y en avait un (preset sans budget : inchangé).
    if let Some(o) = b.as_object_mut()
        && let Some(n) = o.get("reasoning_budget_tokens").and_then(Value::as_u64)
    {
        o.insert("reasoning_budget_tokens".into(), json!(n.min(RETRY_BUDGET)));
    }
    b
}

/// Issue d'une requête à llama-server relayée.
enum Sent {
    /// Flux lu jusqu'au bout (`true` = `[DONE]` reçu), réponse pas encore close.
    Done(bool),
    /// Réponse déjà close (erreur envoyée ou fin dans le flux).
    Closed,
    /// Refus ou silence du moteur : code et message, pas encore envoyés.
    Refused(&'static str, String),
    /// Client parti.
    Gone,
}

impl From<bool> for Sent {
    fn from(ok: bool) -> Self {
        if ok { Sent::Closed } else { Sent::Gone }
    }
}

impl From<Sent> for bool {
    fn from(s: Sent) -> bool {
        !matches!(s, Sent::Gone)
    }
}

/// Envoie `body` à llama-server et relaie son flux dans `tr`.
async fn stream_llama(
    state: &AppState,
    tx: &Tx,
    tr: &mut Translator,
    body: &Value,
    outcome: &mut Option<String>,
) -> Sent {
    match read_llama(state, tx, tr, body, outcome, None).await {
        Sent::Refused(code, msg) => Sent::from(send(tx, tr.fail(code, &msg), outcome).await),
        s => s,
    }
}

/// Lit la réponse de llama-server à `body`. Ses morceaux passent au client par
/// `tr`, ou restent dans `kept` : le client n'a alors que des signes de vie.
async fn read_llama(
    state: &AppState,
    tx: &Tx,
    tr: &mut Translator,
    body: &Value,
    outcome: &mut Option<String>,
    mut kept: Option<&mut Vec<Value>>,
) -> Sent {
    let keepalive = state.config().timings.keepalive;
    let req = chat_request(state, body).send();
    tokio::pin!(req);
    let mut deadline = tokio::time::Instant::now() + Duration::from_secs(600);
    let res = loop {
        tokio::select! {
            _=tokio::time::sleep_until(deadline)=>return Sent::Refused("server_error","Aucune réponse du moteur en 10 minutes".into()),
            r = &mut req => break r,
            _ = tx.closed() => return Sent::Gone,
            _ = tokio::time::sleep(keepalive) => {
                if tx.send_timeout(Ok(Bytes::from(tr.keepalive().to_sse())),Duration::from_secs(30)).await.is_err() {
                    return Sent::Gone;
                }
            }
        }
    };
    let res = match res {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("llama-server injoignable : {e}");
            return Sent::Refused("server_error", "llama-server injoignable".into());
        }
    };
    let status = res.status();
    if !status.is_success() {
        let text = res.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let msg = v
            .pointer("/error/message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("llama-server : HTTP {status}"));
        let code = if v.pointer("/error/type").and_then(Value::as_str) == Some("exceed_context_size_error") {
            "context_length_exceeded"
        } else if status.is_client_error() {
            "invalid_request_error"
        } else {
            "server_error"
        };
        tracing::warn!("llama-server HTTP {status} : {msg}");
        return Sent::Refused(code, msg);
    }
    let mut stream = res.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    let mut done = false;
    let mut spoke = tokio::time::Instant::now();
    'read: loop {
        let next = tokio::select! {
            _=tokio::time::sleep_until(deadline)=>return Sent::Refused("server_error","Le moteur ne produit plus de contenu".into()),
            n = tokio::time::timeout(keepalive, stream.next()) => n,
            _ = tx.closed() => return Sent::Gone,
        };
        let chunk = match next {
            Err(_) => {
                if tx
                    .send_timeout(Ok(Bytes::from(tr.keepalive().to_sse())), Duration::from_secs(30))
                    .await
                    .is_err()
                {
                    return Sent::Gone;
                }
                continue;
            }
            Ok(None) => break,
            Ok(Some(Err(e))) => {
                tracing::warn!("flux de llama-server coupé : {e}");
                break;
            }
            Ok(Some(Ok(c))) => c,
        };
        if buf.len() + chunk.len() > 8 << 20 {
            return Sent::Refused("server_error", "Fragment de réponse trop volumineux".into());
        }
        buf.extend_from_slice(&chunk);
        while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line);
            let Some(data) = line.trim_end().strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            if data == "[DONE]" {
                done = true;
                break 'read;
            }
            match serde_json::from_str::<Value>(data) {
                Ok(v) => {
                    if v.pointer("/choices/0/delta")
                        .and_then(Value::as_object)
                        .is_some_and(|d| {
                            d.values().any(|a| {
                                a.as_str().is_some_and(|s| !s.is_empty()) || a.as_array().is_some_and(|a| !a.is_empty())
                            })
                        })
                    {
                        deadline = tokio::time::Instant::now() + Duration::from_secs(180);
                    }
                    let mut events = match kept.as_deref_mut() {
                        Some(kept) => {
                            kept.push(v);
                            Vec::new()
                        }
                        None => tr.push_chunk(&v),
                    };
                    // Le moteur écrit sans que rien n'en parte : Codex abandonnerait au bout de 5 minutes.
                    if events.is_empty() && spoke.elapsed() >= keepalive {
                        events.push(tr.keepalive());
                    }
                    if !events.is_empty() {
                        spoke = tokio::time::Instant::now();
                    }
                    if !send(tx, events, outcome).await {
                        return Sent::Gone;
                    }
                    if tr.is_closed() {
                        return Sent::Closed;
                    }
                }
                Err(e) => tracing::warn!("morceau illisible de llama-server : {e}"),
            }
        }
    }
    Sent::Done(done)
}

// ---- /v1/chat/completions ----

/// Attend la porte (sans événements) puis vérifie que le moteur est prêt.
async fn gate_for_chat(state: &AppState) -> Result<OwnedRwLockReadGuard<()>, V1Error> {
    let limit = state.config().timings.wait_limit;
    let g = tokio::time::timeout(limit, state.serve_gate().clone().read_owned())
        .await
        .map_err(|_| {
            V1Error::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "engine_unavailable",
                "le moteur n'est pas devenu disponible",
            )
        })?;
    if let Some(cause) = not_ready(&state.supervisor().state()) {
        return Err(V1Error::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "engine_unavailable",
            cause,
        ));
    }
    Ok(g)
}

/// Réflexion et longueur des réponses demandées par mini-SWE-agent et OpenHands.
/// Le preset en décide seul : OpenHands limite de lui-même chaque réponse à
/// 16 384 jetons, réflexion comprise. « Sortie max » n'est pas proposée pour
/// QEngine : elle ne s'y applique pas.
fn harness_limits(req: &mut Value, effort: &str, t: enginex_oai::Think, p: &Active) {
    if t.on {
        let budget = enginex_oai::request::effort_budget(Some(effort), t.budget);
        if budget == Some(0) {
            req["reasoning_effort"] = json!("none");
        } else {
            if let Some(n) = budget {
                req["reasoning_budget_tokens"] = json!(n);
            }
            if let Some(e) = enginex_oai::native_effort(Some(effort), t.levels) {
                req["reasoning_effort"] = json!(e);
            }
        }
    }
    if let Some(o) = req.as_object_mut() {
        o.remove("max_completion_tokens");
        o.remove("max_tokens");
    }
    if let Some(n) = p.settings.max_output.filter(|_| !crate::native::is_qengine(&p.package)) {
        req["max_tokens"] = json!(n);
    }
}

/// Durée d'une réponse de `/v1/chat/completions`, réflexion comprise : de quoi
/// remplir un contexte de 65 536 jetons à 20 jetons/s.
const ANSWER_LIMIT: Duration = Duration::from_secs(3600);

pub async fn chat_completions(
    State(state): State<AppState>,
    caller: Option<axum::Extension<Caller>>,
    body: Bytes,
) -> Response {
    let started = Instant::now();
    let mut req: Value = match serde_json::from_slice(&body) {
        Ok(mut v @ Value::Object(_)) => {
            state.masker().mask_json(&mut v);
            v
        }
        _ => {
            return V1Error::new(StatusCode::BAD_REQUEST, "invalid_request_error", "JSON illisible").into_response();
        }
    };
    let p = match active(&state).await {
        Ok(Some(p)) => p,
        Ok(None) => return unavailable().into_response(),
        Err(e) => return e.into_response(),
    };
    let limit = state.config().timings.wait_limit;
    let lease = match tokio::time::timeout(limit, queue_slot(&state, caller.as_ref().map(|c| &c.0))).await {
        Ok(Ok(l)) => l,
        Ok(Err(msg)) => {
            state.mark_done();
            return V1Error::new(StatusCode::SERVICE_UNAVAILABLE, "engine_unavailable", msg).into_response();
        }
        Err(_) => {
            state.mark_done();
            return V1Error::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "engine_unavailable",
                "file d'attente : le modèle est occupé par d'autres tours depuis trop longtemps",
            )
            .into_response();
        }
    };
    let gate = match gate_for_chat(&state).await {
        Ok(g) => g,
        Err(e) => {
            state.mark_done();
            return e.into_response();
        }
    };
    let served = Served {
        state: state.clone(),
        _gate: Some(gate),
        _lease: lease,
    };
    // Preset relu après l'attente (il a pu changer).
    let p = match active(&state).await {
        Ok(Some(p)) => p,
        _ => p,
    };
    let mut abort = state.v1_abort_rx();
    req["model"] = json!(p.name);
    sampling::inject(&mut req, &p.settings.sampling);
    let session = if let Some(c) = caller.as_ref().filter(|c| c.internal) {
        let Some((sid, _, effort)) = harness_session(&state, &c.name).await.filter(|(_, id, _)| *id == p.id) else {
            return V1Error::new(
                StatusCode::FORBIDDEN,
                "key_scope",
                "Exercice terminé ou preset modifié.",
            )
            .into_response();
        };
        harness_limits(&mut req, &effort, think(&state, &p), &p);
        Some(sid)
    } else {
        None
    };
    let mut log = Log {
        route: "/v1/chat/completions",
        preset: p.name.clone(),
        sampling: sampling::describe(&req),
        started,
        dropped: BTreeMap::new(),
        cpu0: llama_cpu(&state),
        session,
    };
    let streamed = req.get("stream").and_then(Value::as_bool) == Some(true);
    let sent = tokio::select! {
        r = chat_request(&state,&req).timeout(ANSWER_LIMIT).send() => Some(r),
        // Sans flux, le premier octet n'arrive qu'avec la réponse entière.
        _=tokio::time::sleep(state.config().timings.first_byte), if streamed=>return V1Error::new(StatusCode::GATEWAY_TIMEOUT,"server_error","Aucune réponse du moteur").into_response(),
        _ = abort.changed() => None,
    };
    let res = match sent {
        Some(Ok(r)) => r,
        Some(Err(e)) => {
            tracing::warn!("llama-server injoignable : {e}");
            log.write(&state, "server_error", None, None);
            return V1Error::new(StatusCode::BAD_GATEWAY, "server_error", "llama-server injoignable").into_response();
        }
        None => {
            log.write(&state, "interrompu", None, None);
            return V1Error::new(StatusCode::SERVICE_UNAVAILABLE, "engine_unavailable", ABORTED).into_response();
        }
    };
    let status = StatusCode::from_u16(res.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let ctype = res
        .headers()
        .get(header::CONTENT_TYPE)
        .cloned()
        .unwrap_or_else(|| header::HeaderValue::from_static("application/json"));
    if !streamed || !status.is_success() {
        let mut bytes = tokio::select! {
            b = res.bytes() => b.unwrap_or_default(),
            _ = abort.changed() => {
                log.write(&state, "interrompu", None, None);
                return V1Error::new(StatusCode::SERVICE_UNAVAILABLE, "engine_unavailable", ABORTED).into_response();
            }
        };
        let mut body = serde_json::from_slice::<Value>(&bytes).ok();
        // Harnais d'une session : même relance que pour Codex. Un client de
        // l'API reçoit la réponse du modèle telle quelle.
        if log.session.is_some()
            && status.is_success()
            && let Some(first) = &body
            && let Some(text) = text_without_call(first)
            && let Some((again, why)) = nudge(&req, text)
        {
            tracing::warn!("/v1/chat/completions : {why}, relance pour agir");
            let second = tokio::select! {
                v = complete(&state, &again) => v,
                _ = abort.changed() => None,
            };
            if let Some(v) = second.filter(|v| text_without_call(v).is_none_or(|t| !stall::said_done(t))) {
                log.sampling.push_str(&format!(" · relance après {why}"));
                let v = joined(text, v);
                bytes = Bytes::from(v.to_string());
                body = Some(v);
            }
        }
        let field = |k: &str| body.as_ref().and_then(|v| v.get(k));
        log.write(
            &state,
            &format!("HTTP {}", status.as_u16()),
            field("usage"),
            field("timings"),
        );
        drop(served);
        return (status, [(header::CONTENT_TYPE, ctype)], bytes).into_response();
    }
    let (tx, rx) = mpsc::channel::<Result<Bytes, Infallible>>(64);
    tokio::spawn(async move {
        let _served = served;
        let mut stream = res.bytes_stream();
        let mut progress = tokio::time::Instant::now() + Duration::from_secs(600);
        let mut outcome = "fin";
        // Débit et jetons : lus au passage dans les derniers événements SSE.
        let mut pending = Vec::<u8>::new();
        let (mut usage, mut timings) = (None::<Value>, None::<Value>);
        loop {
            let next = tokio::select! {
                _=tokio::time::sleep_until(progress)=>{outcome="moteur silencieux";break}
                n = stream.next() => n,
                _ = tx.closed() => { outcome = "client parti"; break }
                _ = abort.changed() => { outcome = "interrompu"; break }
            };
            match next {
                Some(Ok(b)) => {
                    pending.extend_from_slice(&b);
                    while let Some(i) = pending.iter().position(|c| *c == b'\n') {
                        let line: Vec<u8> = pending.drain(..=i).collect();
                        let Some(data) = line.strip_prefix(b"data: ") else {
                            continue;
                        };
                        if data.windows(7).any(|w| w == b"\"delta\"") {
                            progress = tokio::time::Instant::now() + Duration::from_secs(180);
                        }
                        if !(data.windows(9).any(|w| w == b"\"timings\"") || data.windows(7).any(|w| w == b"\"usage\""))
                        {
                            continue;
                        }
                        if let Ok(v) = serde_json::from_slice::<Value>(data) {
                            if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
                                usage = Some(u.clone());
                            }
                            if let Some(t) = v.get("timings").filter(|t| t.is_object()) {
                                timings = Some(t.clone());
                            }
                        }
                    }
                    if pending.len() > 1 << 20 {
                        pending.clear();
                    }
                    if tokio::select! { _=abort.changed()=>true, r=tx.send_timeout(Ok(b),Duration::from_secs(30))=>r.is_err() }
                    {
                        outcome = "client parti";
                        break;
                    }
                }
                Some(Err(e)) => {
                    tracing::warn!("flux de llama-server coupé : {e}");
                    outcome = "flux coupé";
                    break;
                }
                None => break,
            }
        }
        log.write(&state, outcome, usage.as_ref(), timings.as_ref());
    });
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, ctype)
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(ReceiverStream::new(rx)))
        .expect("réponse")
}

/// Texte d'une réponse entière si le modèle s'est arrêté de lui-même sans
/// appeler d'outil.
fn text_without_call(v: &Value) -> Option<&str> {
    let c = v.pointer("/choices/0")?;
    let called = c["message"]["tool_calls"].as_array().is_some_and(|t| !t.is_empty());
    (!called && c["finish_reason"] == "stop").then(|| c["message"]["content"].as_str().unwrap_or_default())
}

/// Relance non streamée ; `None` si elle échoue : la première réponse reste.
async fn complete(state: &AppState, body: &Value) -> Option<Value> {
    let r = chat_request(state, body)
        .timeout(ANSWER_LIMIT)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status);
    match r {
        Ok(r) => r.json::<Value>().await.ok().filter(|v| v["choices"][0].is_object()),
        Err(e) => {
            tracing::warn!("relance sans réponse du moteur : {e}");
            None
        }
    }
}

/// `second` précédée du texte déjà écrit : le harnais garde les deux dans son
/// historique.
fn joined(text: &str, mut second: Value) -> Value {
    let m = &mut second["choices"][0]["message"];
    let more = m["content"].as_str().unwrap_or_default().trim();
    let all = [text.trim(), more].into_iter().filter(|t| !t.is_empty());
    m["content"] = json!(all.collect::<Vec<_>>().join("\n\n"));
    second
}

// ---- /v1/models ----

pub async fn list_models(State(state): State<AppState>) -> Response {
    match active(&state).await {
        Ok(Some(p)) => Json(json!({"object": "list", "data": [{
            "id": p.name, "object": "model", "owned_by": "enginex", "created": 0,
            "context_window": crate::engine_api::effective_ctx(&state, p.id, p.settings.ctx),
        }]}))
        .into_response(),
        Ok(None) => Json(json!({"object": "list", "data": []})).into_response(),
        Err(e) => e.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ik_nemochonk_uses_only_supported_efforts() {
        for (requested, expected) in [
            ("none", "low"),
            ("minimal", "low"),
            ("medium", "high"),
            ("xhigh", "max"),
            ("ultra", "max"),
        ] {
            let input = json!({"reasoning_effort":requested,"stream":true,"tools":[{"type":"function"}]});
            let out = native_body("ik_llama.cpp", "nemochonk", &input).unwrap();
            assert_eq!(out["reasoning_effort"], expected);
            assert_eq!(out["tools"], input["tools"]);
            assert_eq!(out["stream"], true);
            assert!(native_body("ik_llama.cpp", "qwen4exp", &input).is_none());
            assert!(native_body("llama.cpp", "nemochonk", &input).is_none());
        }
        for level in ["low", "high", "max"] {
            assert!(native_body("ik_llama.cpp", "nemochonk", &json!({"reasoning_effort":level})).is_none());
        }
        assert!(native_body("ik_llama.cpp", "nemochonk", &json!({})).is_none());
    }

    #[test]
    fn qengine_uses_the_served_name_of_each_profile() {
        let input = json!({"model":"mon preset","cache_prompt":true,"messages":[]});
        for (package, model) in [
            ("qengine", "mistral-5-nano-qengine"),
            (crate::native::QWEN27, "qwen3.8-27b-qengine"),
            (crate::native::venus::PACKAGE, "qwen4-35b-a3b-qengine"),
        ] {
            let out = native_body(package, "", &input).unwrap();
            assert_eq!(out, json!({"model":model,"messages":[]}));
        }
    }

    /// Les trois réflexions d'une session deviennent les trois niveaux de chaque
    /// modèle. Lancé avec `--think 0`, QEngine ignore un niveau envoyé seul.
    #[test]
    fn qengine_gets_the_level_of_its_model_and_the_right_to_think() {
        let sent = |package: &str, body: Value| native_body(package, "", &body).unwrap();
        for (package, levels) in [
            ("qengine", ["low", "high", "max"]),
            (crate::native::QWEN27, ["low", "medium", "xhigh"]),
            (crate::native::venus::PACKAGE, ["low", "high", "xhigh"]),
        ] {
            for (effort, level) in ["low", "medium", "high"].into_iter().zip(levels) {
                let out = sent(
                    package,
                    json!({"reasoning_effort":effort,"reasoning_budget_tokens":4096}),
                );
                assert_eq!(out["reasoning_effort"], level, "{package}, {effort}");
                assert_eq!(out["enable_thinking"], true, "{package}, {effort}");
                assert!(out["reasoning_budget_tokens"].is_null(), "{package}, {effort}");
            }
            // Client de l'API : les efforts plus forts qu'une session.
            assert_eq!(
                sent(package, json!({"reasoning_effort":"ultra"}))["reasoning_effort"],
                levels[2]
            );
            let refused = json!({"reasoning_effort":"high","enable_thinking":false});
            assert_eq!(sent(package, refused)["enable_thinking"], false);
            // Sans réflexion, essai et mesure de vitesse compris.
            for body in [json!({"reasoning_effort":"none"}), json!({})] {
                assert!(sent(package, body)["enable_thinking"].is_null(), "{package}");
            }
        }
        let other = sent("strata", json!({"reasoning_effort":"medium"}));
        assert_eq!(
            (&other["reasoning_effort"], &other["enable_thinking"]),
            (&json!("medium"), &Value::Null)
        );
    }

    /// Réflexion plus courte, au même niveau : en changer ferait relire toute la
    /// conversation aux modèles qui l'écrivent avant elle.
    #[test]
    fn a_retry_keeps_the_level_of_its_request() {
        let again = retry_body(&json!({"messages":[],"reasoning_effort":"low","reasoning_budget_tokens":4096}));
        assert_eq!(
            (&again["reasoning_effort"], &again["reasoning_budget_tokens"]),
            (&json!("low"), &json!(2048))
        );
    }

    /// Requête d'un harnais qui pose sa propre limite, telle que relayée au moteur.
    fn harness_request(package: &str, settings: PresetSettings) -> Value {
        let t = enginex_oai::Think {
            on: true,
            budget: settings.reasoning_budget,
            levels: 0,
            in_head: false,
        };
        let p = Active {
            id: 1,
            name: "x".into(),
            settings,
            vision: false,
            updated_at: 0,
            package: package.into(),
        };
        let mut req = json!({"messages":[],"max_completion_tokens":100});
        harness_limits(&mut req, "high", t, &p);
        req
    }

    /// Un preset QEngine ne montre pas « Sortie max » : la valeur restée dans ses
    /// réglages écourterait la réflexion sans que personne ne le voie.
    #[test]
    fn harnesses_never_shorten_the_reasoning_of_qengine() {
        let req = harness_request("llama.cpp", PresetSettings::default());
        assert_eq!(
            (&req["max_tokens"], &req["max_completion_tokens"]),
            (&json!(32768), &Value::Null)
        );
        for package in ["qengine", crate::native::QWEN27, crate::native::venus::PACKAGE] {
            let req = harness_request(package, PresetSettings::default());
            assert!(
                req["max_tokens"].is_null() && req["max_completion_tokens"].is_null(),
                "{package} : {req}"
            );
        }
    }

    /// Réglages vides = illimité : OpenHands envoie de lui-même 16 384 jetons au
    /// plus par réponse, réflexion comprise.
    #[test]
    fn harnesses_add_no_limit_to_an_unlimited_preset() {
        let unlimited = PresetSettings {
            reasoning_budget: None,
            max_output: None,
            ..PresetSettings::default()
        };
        assert_eq!(harness_request("llama.cpp", unlimited), json!({"messages":[]}));
    }

    #[test]
    fn proc_stat_ticks() {
        let line = "4242 (llama server) S 1 4242 4242 0 -1 4194560 1 0 0 0 1500 250 0 0 20 0 9 0 100";
        assert_eq!(stat_ticks(line), Some(1750));
        assert_eq!(stat_ticks("4242 (x) S 1"), None);
        let own = std::fs::read_to_string("/proc/self/stat").unwrap();
        assert!(stat_ticks(&own).is_some());
    }
}
