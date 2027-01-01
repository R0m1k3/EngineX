//! Presets : réglages de lancement d'un modèle local et réglages
//! d'échantillonnage lus sur la page Hugging Face du modèle.

use axum::{
    Json,
    extract::{Path as UrlPath, Query, State},
};
use enginex_engine::args::{DraftKind, PresetSettings, Reasoning};
use enginex_hub::{
    fit::Verdict,
    gguf::GgufMeta,
    sampling::{self, Merged, SourceInputs},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    engine_api,
    error::{ApiError, ApiJson},
    models::{self, ModelRow},
    state::{AppState, now},
    system::{set_setting, setting},
};

/// Niveaux de `base_model` remontés au plus.
const BASE_DEPTH: usize = 2;
const NAME_MAX: usize = 120;

pub(crate) const SELECT:&str="SELECT p.id,p.name,p.model_id,m.repo,p.settings,p.sources,p.updated_at,p.revision,p.bench_harness,
    json_set(p.driver_options,'$.qengine',json(p.qengine_options)) driver_options,
    coalesce(json_extract(m.meta,'$.arch'),'') arch,coalesce(p.external_engine,p.engine,case json_extract(m.meta,'$.arch') when 'maxwell-moe' then 'maxwell' else 'llama.cpp' end) engine
    FROM presets p JOIN models m ON m.id=p.model_id";

#[derive(Clone, sqlx::FromRow)]
pub struct PresetRow {
    pub engine: String,
    pub bench_harness: String,
    pub arch: String,
    pub repo: String,
    pub revision: i64,
    pub driver_options: String,
    pub id: i64,
    pub name: String,
    pub model_id: i64,
    pub settings: String,
    pub sources: String,
    pub updated_at: i64,
}

pub async fn preset(state: &AppState, id: i64) -> Result<PresetRow, ApiError> {
    sqlx::query_as(&format!("{SELECT} WHERE p.id=?"))
        .bind(id)
        .fetch_optional(&state.0.db)
        .await?
        .ok_or(ApiError::NotFound)
}

pub async fn active_id(state: &AppState) -> Result<Option<i64>, ApiError> {
    Ok(setting(state, "preset.active").await?.and_then(|v| v.parse().ok()))
}

/// Preset par défaut des sessions (dernier preset activé par Michael) ; le
/// preset chargé à défaut.
pub async fn default_id(state: &AppState) -> Result<Option<i64>, ApiError> {
    match setting(state, "preset.default").await?.and_then(|v| v.parse().ok()) {
        Some(id) => Ok(Some(id)),
        None => active_id(state).await,
    }
}

/// Note `id` comme preset en service, sauf arrêt demandé entre-temps.
async fn set_active(s: &AppState, id: i64, epoch: u64) -> Result<(), String> {
    let _command = s.0.command.lock().await;
    if epoch != *s.0.stop_epoch.borrow() {
        return Err("Arrêt demandé".into());
    }
    set_setting(s, "preset.active", Some(&id.to_string()))
        .await
        .map_err(|e| e.to_string())
}

/// Un chargement ne change pas le choix par défaut des sessions : l'écrire
/// s'il suivait seulement le preset en service.
async fn pin_default(state: &AppState) -> Result<(), ApiError> {
    if setting(state, "preset.default").await?.is_none()
        && let Some(previous) = active_id(state).await?
    {
        set_setting(state, "preset.default", Some(&previous.to_string())).await?;
    }
    Ok(())
}

/// Garde en service le candidat d'un essai réussi, sans le recharger.
pub(crate) async fn keep_candidate(state: &AppState, id: i64, epoch: u64) -> Result<(), String> {
    pin_default(state).await.map_err(|e| e.to_string())?;
    set_active(state, id, epoch).await
}

/// Charge `id` : porte prise avant de changer de preset (les requêtes en
/// cours finissent sur l'ancien, les suivantes attendent le nouveau).
async fn load(s: &AppState, id: i64, name: &str, epoch: u64) -> Result<String, String> {
    let _gate = engine_api::take_gate(s).await;
    if epoch != *s.0.stop_epoch.borrow() {
        return Err("Arrêt demandé".into());
    }
    engine_api::launch(s, id).await.map_err(engine_api::launch_error)?;
    set_active(s, id, epoch).await?;
    engine_api::activation_result(s, id).await?;
    Ok(format!("preset « {name} » chargé"))
}

/// Chargement demandé par la file d'attente (session sur un autre preset) :
/// attend la fin d'une autre opération du moteur (10 min au plus).
pub async fn load_for_queue(state: &AppState, id: i64) -> Result<(), String> {
    let epoch = *state.0.stop_epoch.borrow();
    let p = preset(state, id).await.map_err(|e| format!("preset {id} : {e}"))?;
    // Moteur arrêté par Michael : rien ne se charge tout seul.
    if active_id(state).await.ok().flatten().is_none() {
        return Err("moteur arrêté : activer un preset dans Modèles".into());
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
    let _reservation = loop {
        if let Ok(g) = engine_api::begin_job(state, "activate", &id.to_string()) {
            break g;
        }
        if epoch != *state.0.stop_epoch.borrow() {
            return Err("Arrêt demandé".into());
        }
        if std::time::Instant::now() >= deadline {
            return Err("le moteur est occupé (téléchargement, mise à jour…)".into());
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    };
    tracing::info!("file : chargement du preset « {} »", p.name);
    let r = load(state, id, &p.name, epoch).await;
    engine_api::end_job(state, r.clone());
    r.map(|_| ()).map_err(|e| format!("chargement de « {} » : {e}", p.name))
}

/// Lit les sources d'échantillonnage d'un dépôt (card, base_model,
/// generation_config) ; les erreurs réseau sont gardées, pas renvoyées.
pub async fn read_sources(state: &AppState, repo: &str, meta: &GgufMeta) -> SourceInputs {
    let hf = &state.0.hf;
    let base = state.config().hf_base.trim_end_matches('/').to_string();
    let mut inputs = SourceInputs {
        gguf: sampling::from_gguf(meta),
        ..Default::default()
    };
    let mut errors = Vec::new();
    match hf.readme(repo).await {
        Ok(Some(md)) => inputs.card_repo = Some((format!("{base}/{repo}"), sampling::parse_card(&md))),
        Ok(None) => {}
        Err(e) => errors.push(format!("card de {repo} : {e}")),
    }
    let mut current = repo.to_string();
    for _ in 0..BASE_DEPTH {
        let b = match hf.base_model(&current).await {
            Ok(Some(b)) if models::valid_repo(&b) && b != current => b,
            Ok(_) => break,
            Err(e) => {
                errors.push(format!("base_model de {current} : {e}"));
                break;
            }
        };
        if inputs.card_base.as_ref().is_none_or(|(_, sets)| sets.is_empty()) {
            match hf.readme(&b).await {
                Ok(Some(md)) => inputs.card_base = Some((format!("{base}/{b}"), sampling::parse_card(&md))),
                Ok(None) => {}
                Err(e) => errors.push(format!("card de {b} : {e}")),
            }
        }
        if inputs.generation_config.is_none() {
            match hf.generation_config(&b).await {
                Ok(Some(v)) => {
                    inputs.generation_config = Some((
                        format!("{base}/{b}/blob/main/generation_config.json"),
                        sampling::from_generation_config(&v),
                    ))
                }
                Ok(None) => {}
                Err(e) => errors.push(format!("generation_config de {b} : {e}")),
            }
        }
        current = b;
    }
    if !errors.is_empty() {
        inputs.error = Some(errors.join(" ; "));
    }
    inputs
}

/// Preset créé à la fin d'un téléchargement.
pub async fn create_auto(state: &AppState, model_id: i64) -> anyhow::Result<i64> {
    create_for_model(state, model_id, None).await
}

async fn create_for_model(state: &AppState, model_id: i64, name: Option<String>) -> anyhow::Result<i64> {
    let m = models::model(state, model_id)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let meta: GgufMeta = serde_json::from_str(&m.meta)?;
    if crate::native::standalone(&m.repo) {
        let options = crate::qengine::Options {
            ctx: 65536,
            mtp: true,
            ..Default::default()
        };
        let mut settings = PresetSettings {
            ctx: options.ctx.into(),
            ..Default::default()
        };
        let (label, inputs) = if m.repo == crate::native::nemo::REPO {
            ("NemoChonk 95B-A7B QEngine", read_sources(state, &m.repo, &meta).await)
        } else {
            let source = format!(
                "https://huggingface.co/{}/blob/{}/generation_config.json",
                m.repo,
                crate::native::venus::REV
            );
            let values = json!({"temperature":1.0,"top_p":0.95,"top_k":20});
            let inputs = SourceInputs {
                generation_config: Some((source, sampling::from_generation_config(&values))),
                ..Default::default()
            };
            ("Agent-Venus 35B-A3B KF4", inputs)
        };
        let merged = sampling::merge(&inputs, true);
        settings.sampling = merged.values.clone();
        let t = now();
        return Ok(sqlx::query_scalar("INSERT INTO presets (name,model_id,settings,sources,created_at,updated_at,external_engine,qengine_options) VALUES(?,?,?,?,?,?,'qengine',?) RETURNING id")
            .bind(name.unwrap_or_else(||label.into())).bind(model_id)
            .bind(serde_json::to_string(&settings)?).bind(serde_json::to_string(&merged)?).bind(t).bind(t)
            .bind(serde_json::to_string(&options)?).fetch_one(state.db()).await?);
    }
    let inputs = read_sources(state, &m.repo, &meta).await;
    let merged = sampling::merge(&inputs, true);
    let mut s = PresetSettings::default();
    if let Some(c) = meta.context_length {
        s.ctx = s.ctx.min(c.max(512));
    }
    s.sampling = merged.values.clone();
    s.mmproj = m.mmproj.is_some();
    // Couches MTP dans le GGUF : brouillon MTP actif d'office (désactivable).
    if meta.has_mtp() {
        s.spec.draft = DraftKind::Mtp;
        // Qwen4 : 2 jetons par étape (mesures d'Unsloth : acceptation 0,68 à
        // 2, 0,5 à 3 ; 3 et 4 plus lents que 2).
        if meta.arch == "qwen4exp" {
            s.spec.draft_max = 2;
        }
    }
    // Modèle dense qui ne tient pas : contexte réduit (jusqu'à 16k) plutôt
    // que des couches calculées par le processeur.
    while s.ctx > 16384
        && let Ok(r) = models::local_fit(state, &m, &s).await
        && r.verdict == Verdict::NoFit
    {
        s.ctx = (s.ctx / 2).max(16384);
    }
    match models::local_fit(state, &m, &s).await.map(|r| r.verdict) {
        // MoE plus gros que la VRAM (experts en RAM) : lots plus grands, comme Loki.
        Ok(Verdict::Offload) => {
            s.batch = Some(4096);
            s.ubatch = Some(2048);
        }
        // Dense qui déborde encore à 16k : des couches sur le processeur, où le
        // brouillon ralentit au lieu d'accélérer (Loki, `cpu_weights`) ; sa
        // VRAM revient au modèle.
        Ok(Verdict::NoFit) => s.spec.draft = DraftKind::None,
        // Dense qui tient avec de la marge : lot physique de 1024 (lecture du
        // prompt plus rapide que les 512 de llama.cpp), gardé seulement s'il
        // tient encore.
        Ok(Verdict::Fits) => {
            s.batch = Some(2048);
            s.ubatch = Some(1024);
            if !matches!(
                models::local_fit(state, &m, &s).await.map(|r| r.verdict),
                Ok(Verdict::Fits)
            ) {
                s.batch = None;
                s.ubatch = None;
            }
        }
        _ => {}
    }
    let quant = enginex_hub::hf::quant_of(&m.file);
    let short = m.repo.rsplit('/').next().unwrap_or(&m.repo).trim_end_matches("-GGUF");
    let t = now();
    let id = sqlx::query_scalar(
        "INSERT INTO presets (name, model_id, settings, sources, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?) RETURNING id",
    )
    .bind(name.unwrap_or_else(|| format!("{short} {quant}")))
    .bind(model_id)
    .bind(serde_json::to_string(&s)?)
    .bind(serde_json::to_string(&merged)?)
    .bind(t)
    .bind(t)
    .fetch_one(&state.0.db)
    .await?;
    Ok(id)
}

pub(crate) fn to_json(p: &PresetRow, active: Option<i64>) -> Result<Value, ApiError> {
    Ok(json!({
        "id": p.id, "name": p.name, "model_id": p.model_id,
        "settings": serde_json::to_value(serde_json::from_str::<PresetSettings>(&p.settings)?)?,
        "sources": serde_json::from_str::<Value>(&p.sources)?,
        "active": Some(p.id) == active,"engine":p.engine,"bench_harness":p.bench_harness,"revision":p.revision,
        "driver_options":serde_json::from_str::<crate::drivers::Options>(&p.driver_options)?,
        "unavailable":p.engine_reason(&p.engine),
        "qengine_only":crate::native::standalone(&p.repo),
        "qengine_supported":crate::qengine::supported(&p.arch) || crate::native::qwen27(p) || crate::native::standalone(&p.repo),
        "drivers":crate::drivers::ENGINES.map(|name|json!({"name":name,"reason":p.engine_reason(name)})),
    }))
}

pub async fn list(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    // QEngine d'abord : c'est le moteur le plus rapide sur ces cartes.
    let order = "ORDER BY p.external_engine IS NOT 'qengine',p.name,p.id";
    let rows: Vec<PresetRow> = sqlx::query_as(&format!("{SELECT} {order}"))
        .fetch_all(&state.0.db)
        .await?;
    let loaded = running(&state).filter(|_| {
        matches!(
            state.supervisor().state(),
            enginex_engine::supervisor::EngineState::Ready { .. }
        )
    });
    let active = loaded.as_ref().map(|p| p.id).or(state.supervisor().state().preset_id());
    let default = default_id(&state).await?;
    let mut out = Vec::new();
    for p in &rows {
        let mut v = to_json(p, active)?;
        if crate::native::trial_ready(&state, p) {
            v["trial_ready"] = json!(true);
            v["unavailable"] = if crate::native::qualified(&state, p).await? {
                Value::Null
            } else {
                json!("Lancez un essai du preset pour vérifier le texte et les outils.")
            };
            if let Some(index) = crate::drivers::ENGINES.iter().position(|&n| n == p.engine) {
                v["drivers"][index]["reason"] = v["unavailable"].clone();
            }
        }
        if let Some(l) = loaded.as_ref().filter(|l| l.id == p.id) {
            v["loaded_harness"] = json!(l.bench_harness);
            v["loaded_revision"] = json!(l.revision);
            v["loaded_engine"] = json!(l.engine);
            v["reload_needed"] = json!(l.reload(p)?);
        }
        v["default"] = json!(Some(p.id) == default);
        out.push(v);
    }
    Ok(Json(Value::Array(out)))
}

fn check_name(name: &str) -> Result<String, ApiError> {
    let n = name.trim();
    if n.is_empty() || n.chars().count() > NAME_MAX {
        return Err(ApiError::BadRequest);
    }
    Ok(n.to_string())
}

#[derive(Deserialize)]
pub struct CopyBody {
    from: Option<i64>,
    model_id: Option<i64>,
    name: String,
}

pub async fn copy(State(state): State<AppState>, ApiJson(b): ApiJson<CopyBody>) -> Result<Json<Value>, ApiError> {
    let name = check_name(&b.name)?;
    if let (None, Some(model_id)) = (b.from, b.model_id) {
        let m = models::model(&state, model_id).await?;
        if m.draft_only()? {
            return Err(ApiError::BadRequest);
        }
        let id = create_for_model(&state, model_id, Some(name)).await?;
        return Ok(Json(json!({"id":id})));
    }
    if b.from.is_none() || b.model_id.is_some() {
        return Err(ApiError::BadRequest);
    }
    let id:i64=sqlx::query_scalar("INSERT INTO presets(name,model_id,settings,sources,created_at,updated_at,engine,driver_options,external_engine,qengine_options,bench_harness) SELECT ?,model_id,settings,sources,?,?,engine,driver_options,external_engine,qengine_options,bench_harness FROM presets WHERE id=? RETURNING id")
        .bind(name).bind(now()).bind(now()).bind(b.from).fetch_optional(state.db()).await?.ok_or(ApiError::NotFound)?;
    Ok(Json(json!({ "id": id })))
}

/// Une tête externe doit compléter les blocs du même modèle et du même dépôt.
pub(crate) fn compatible_mtp(m: &ModelRow, d: &ModelRow) -> Result<bool, ApiError> {
    let a: GgufMeta = serde_json::from_str(&m.meta)?;
    let b: GgufMeta = serde_json::from_str(&d.meta)?;
    Ok(m.id != d.id
        && m.repo == d.repo
        && enginex_hub::hf::is_mtp_file(&d.repo, &d.file)
        && a.arch == b.arch
        && a.embedding_length == b.embedding_length
        && b.has_mtp()
        && b.block_count.and_then(|n| n.checked_sub(b.nextn_predict_layers?)) == a.block_count
        && a.block_count.is_some())
}

/// Un DFlash est entraîné pour un seul modèle, dont il lit les couches : même
/// vocabulaire et même taille d'état. Le dépôt peut être différent. Un petit
/// modèle ordinaire est accepté tel quel, comme avant.
pub(crate) fn compatible_draft(m: &ModelRow, d: &ModelRow) -> Result<bool, ApiError> {
    if m.id == d.id || crate::native::standalone(&d.repo) || enginex_hub::hf::is_mtp_file(&d.repo, &d.file) {
        return Ok(false);
    }
    let b: GgufMeta = serde_json::from_str(&d.meta)?;
    if !b.is_dflash() {
        return Ok(true);
    }
    let a: GgufMeta = serde_json::from_str(&m.meta)?;
    let same = |x: Option<u64>, y: Option<u64>| x.is_none() || y.is_none() || x == y;
    Ok(!a.is_dflash() && same(a.vocab_size, b.vocab_size) && same(a.embedding_length, b.embedding_length))
}

async fn check_accel(state: &AppState, model_id: i64, s: &PresetSettings) -> Result<(), ApiError> {
    match s.spec.draft {
        DraftKind::Mtp => {
            let m = models::model(state, model_id).await?;
            let meta: GgufMeta = serde_json::from_str(&m.meta)?;
            if let Some(id) = s.spec.draft_model_id {
                let d = models::model(state, id).await?;
                if !compatible_mtp(&m, &d)? {
                    return Err(ApiError::BadRequest);
                }
            } else if !meta.has_mtp() {
                return Err(ApiError::BadRequest);
            }
        }
        DraftKind::Model => {
            let did = s.spec.draft_model_id.ok_or(ApiError::BadRequest)?;
            let m = models::model(state, model_id).await?;
            let d = models::model(state, did).await.map_err(|_| ApiError::BadRequest)?;
            if !compatible_draft(&m, &d)? {
                return Err(ApiError::BadRequest);
            }
        }
        DraftKind::None => {}
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct UpdateBody {
    bench_harness: Option<String>,
    engine: Option<String>,
    revision: Option<i64>,
    driver_options: Option<crate::drivers::Options>,
    name: String,
    settings: PresetSettings,
}

pub async fn update(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<i64>,
    ApiJson(b): ApiJson<UpdateBody>,
) -> Result<Json<Value>, ApiError> {
    let name = check_name(&b.name)?;
    if b.settings.invalid().is_some() || b.settings.extra_args.iter().any(|a| a.len() > 1000) {
        return Err(ApiError::BadRequest);
    }
    let _admit = state.0.admissions.lock().await;
    if state.0.trial.load(std::sync::atomic::Ordering::SeqCst) {
        return Err(ApiError::Busy);
    }
    let old = preset(&state, id).await?;
    check_accel(&state, old.model_id, &b.settings).await?;
    if b.revision.is_some_and(|r| r != old.revision)
        || (b.engine.is_some() || b.driver_options.is_some() || b.bench_harness.is_some()) && b.revision.is_none()
    {
        return Err(ApiError::ChangedSince);
    }
    let mut next = old.clone();
    if let Some(h) = b.bench_harness {
        crate::bench::check_harness(&h)?;
        next.bench_harness = h;
    }
    if let Some(engine) = b.engine {
        if !crate::drivers::ENGINES.contains(&engine.as_str()) {
            return Err(ApiError::BadRequest);
        }
        next.engine = engine;
    }
    if let Some(opts) = b.driver_options {
        opts.validate()?;
        next.driver_options = serde_json::to_string(&opts)?;
    }
    let external = next.engine == "qengine";
    let standalone = crate::native::standalone(&next.repo);
    if standalone && !external {
        return Err(ApiError::Invalid("Ces poids ne servent qu’à QEngine.".into()));
    }
    if external && !standalone && !crate::qengine::supported(&next.arch) && !crate::native::qwen27(&next) {
        return Err(ApiError::Invalid(crate::qengine::reason(&next.arch).into()));
    }
    next.name = name;
    next.settings = serde_json::to_string(&b.settings)?;
    next.revision += 1;
    // Des réglages déjà essayés valent ceux d'un moteur intégré.
    if let Err(reason) = next.usable()
        && !crate::native::qualified(&state, &next).await?
    {
        if matches!(next.engine.as_str(), "llama.cpp" | "maxwell") {
            return Err(reason);
        }
        let loading = state
            .0
            .engine_job
            .lock()
            .expect("job")
            .as_ref()
            .is_some_and(|job| !job.finished && job.kind == "activate" && job.tag == id.to_string());
        if loading
            || active_id(&state).await? == Some(id)
            || default_id(&state).await? == Some(id)
            || running(&state).is_some_and(|p| p.id == id)
        {
            return Err(ApiError::Invalid(
                "Dupliquez le preset en service ou par défaut pour essayer ces réglages.".into(),
            ));
        }
    }
    let loaded = running(&state).filter(|p| p.id == id);
    let reload_needed = loaded.as_ref().map(|p| p.reload(&next)).transpose()?.unwrap_or(false);
    let n=sqlx::query("UPDATE presets SET name=?,settings=?,engine=?,external_engine=?,driver_options=json_remove(?,'$.qengine'),qengine_options=json_extract(?,'$.qengine'),bench_harness=?,revision=revision+1,updated_at=? WHERE id=? AND revision=? AND NOT EXISTS (SELECT 1 FROM turn_requests WHERE preset_id=presets.id AND phase IN ('queued','sending','inProgress')) AND NOT EXISTS(SELECT 1 FROM bench_runs WHERE preset_id=presets.id AND status='running')")
        .bind(&next.name).bind(&next.settings).bind((!external).then_some(&next.engine)).bind(external.then_some(&next.engine))
        .bind(&next.driver_options).bind(&next.driver_options).bind(&next.bench_harness).bind(now()).bind(id).bind(old.revision)
        .execute(state.db()).await?.rows_affected();
    if n == 0 {
        return Err(if preset(&state, id).await?.revision == old.revision {
            ApiError::Busy
        } else {
            ApiError::ChangedSince
        });
    }
    if loaded.is_some() {
        let mut current = state.0.loaded.lock().expect("preset");
        if current
            .as_ref()
            .is_some_and(|p| p.id == id && p.revision < next.revision)
        {
            if reload_needed {
                state.0.reload.store(true, std::sync::atomic::Ordering::SeqCst);
            } else {
                *current = Some(next);
                state.0.reload.store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }
    Ok(Json(json!({ "reload_needed": reload_needed })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FitBody {
    engine: Option<String>,
    settings: PresetSettings,
}

/// Place estimée du modèle d'un preset avec des réglages en cours d'édition.
pub async fn fit(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<i64>,
    ApiJson(b): ApiJson<FitBody>,
) -> Result<Json<enginex_hub::fit::FitReport>, ApiError> {
    if b.settings.invalid().is_some() {
        return Err(ApiError::BadRequest);
    }
    let p = preset(&state, id).await?;
    let m: ModelRow = models::model(&state, p.model_id).await?;
    if let Some(reason) = p.engine_reason(b.engine.as_deref().unwrap_or(&p.engine)) {
        return Err(ApiError::Invalid(reason.into()));
    }
    Ok(Json(models::local_fit(&state, &m, &b.settings).await?))
}

async fn delete_row(state: &AppState, id: i64) -> Result<(), ApiError> {
    let mut tx = state.db().begin().await?;
    let n=sqlx::query("DELETE FROM presets WHERE id=? AND NOT EXISTS(SELECT 1 FROM turn_requests WHERE preset_id=? AND phase IN ('queued','sending','inProgress')) AND NOT EXISTS(SELECT 1 FROM bench_runs WHERE preset_id=? AND status='running')")
        .bind(id).bind(id).bind(id).execute(&mut *tx).await?.rows_affected();
    if n != 1 {
        return Err(ApiError::Busy);
    }
    sqlx::query("DELETE FROM settings WHERE key IN ('preset.default','preset.active') AND value=?")
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

#[derive(Deserialize, Default)]
pub struct DeleteQuery {
    /// Supprimer aussi le modèle, s'il ne sert à aucun autre preset.
    #[serde(default)]
    model: bool,
}

/// Modèle du preset `id` à supprimer avec lui : aucun autre preset ne s'en sert
/// (ni comme modèle, ni comme brouillon).
async fn model_to_drop(state: &AppState, id: i64, model_id: i64) -> Result<Option<ModelRow>, ApiError> {
    let others: Vec<(i64, String)> = sqlx::query_as("SELECT model_id, settings FROM presets WHERE id != ?")
        .bind(id)
        .fetch_all(&state.0.db)
        .await?;
    let used = others.iter().any(|(mid, settings)| {
        *mid == model_id
            || serde_json::from_str::<PresetSettings>(settings).is_ok_and(|s| s.spec.draft_model_id == Some(model_id))
    });
    if used {
        return Ok(None);
    }
    Ok(Some(models::model(state, model_id).await?))
}

/// Preset inactif : supprimé tout de suite. Preset actif : tâche en fond qui
/// attend la fin des requêtes /v1, arrête le moteur, puis supprime. Avec
/// `?model=true`, son modèle part aussi s'il ne sert à rien d'autre.
pub async fn delete(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<i64>,
    Query(q): Query<DeleteQuery>,
) -> Result<Json<Value>, ApiError> {
    let _admit = state.0.admissions.lock().await;
    if state.0.trial.load(std::sync::atomic::Ordering::SeqCst) || sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM turn_requests WHERE preset_id=? AND phase IN ('queued','sending','inProgress')) OR EXISTS(SELECT 1 FROM bench_runs WHERE preset_id=? AND status='running')"
    ).bind(id).bind(id).fetch_one(state.db()).await? { return Err(ApiError::Busy); }
    let with_model = q.model;
    let p = preset(&state, id).await?;
    let drop = if with_model {
        model_to_drop(&state, id, p.model_id).await?
    } else {
        None
    };
    let model_kept = with_model && drop.is_none();
    let reservation = engine_api::begin_job(&state, "delete", &id.to_string())?;
    if active_id(&state).await? != Some(id) && running(&state).is_none_or(|p| p.id != id) {
        delete_row(&state, id).await?;
        if let Some(m) = &drop {
            models::remove_model(&state, m).await?;
        }
        engine_api::end_job(&state, Ok("Preset supprimé".into()));
        return Ok(Json(json!({ "ok": true, "model_kept": model_kept })));
    }
    let s = state.clone();
    tokio::spawn(async move {
        let _gate = engine_api::take_gate(&s).await;
        let r = async {
            if !s.supervisor().stop(false).await {
                return Err("Arrêt du moteur non confirmé".to_string());
            }
            delete_row(&s, id).await.map_err(|e| e.to_string())?;
            if let Some(m) = &drop {
                models::remove_model(&s, m).await.map_err(|e| e.to_string())?;
            }
            Ok::<_, String>(())
        }
        .await
        .map(|_| {
            if drop.is_some() {
                "preset et modèle supprimés, moteur arrêté".to_string()
            } else {
                "preset supprimé, moteur arrêté".to_string()
            }
        });
        engine_api::end_job(&s, r);
        std::mem::drop(reservation);
    });
    Ok(Json(json!({ "started": true, "model_kept": model_kept })))
}

#[derive(Deserialize)]
pub struct ActivateBody {
    #[serde(default)]
    confirm_nofit: bool,
    #[serde(default)]
    temporary: bool,
}

pub(crate) fn running(state: &AppState) -> Option<PresetRow> {
    let id = state.supervisor().state().preset_id()?;
    state.0.loaded.lock().expect("preset").clone().filter(|p| p.id == id)
}

pub async fn set_default(State(state): State<AppState>, UrlPath(id): UrlPath<i64>) -> Result<Json<Value>, ApiError> {
    let _admit = state.0.admissions.lock().await;
    crate::native::allowed(&state, &preset(&state, id).await?).await?;
    set_setting(&state, "preset.default", Some(&id.to_string())).await?;
    Ok(Json(json!({"default":id})))
}

pub async fn load_saved(
    state: State<AppState>,
    id: UrlPath<i64>,
    ApiJson(mut b): ApiJson<ActivateBody>,
) -> Result<Json<Value>, ApiError> {
    b.temporary = true;
    activate(state, id, ApiJson(b)).await
}

pub async fn activate(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<i64>,
    ApiJson(b): ApiJson<ActivateBody>,
) -> Result<Json<Value>, ApiError> {
    let epoch = *state.0.stop_epoch.borrow();
    let p = preset(&state, id).await?;
    crate::native::allowed(&state, &p).await?;
    let s: PresetSettings = serde_json::from_str(&p.settings)?;
    let m: ModelRow = models::model(&state, p.model_id).await?;
    let report = if crate::native::trial_ready(&state, &p) {
        None
    } else {
        Some(models::local_fit(&state, &m, &s).await?)
    };
    if !b.confirm_nofit && report.as_ref().is_some_and(|r| r.verdict == Verdict::NoFit) {
        return Err(ApiError::NofitConfirmRequired);
    }
    let _admit = state.0.admissions.lock().await;
    if preset(&state, id).await?.revision != p.revision {
        return Err(ApiError::ChangedSince);
    }
    let reservation = engine_api::begin_job(&state, "activate", &id.to_string())?;
    // Compatibilité de /activate. /load et /default sont indépendants.
    if b.temporary {
        pin_default(&state).await?;
    } else {
        set_setting(&state, "preset.default", Some(&id.to_string())).await?;
    }
    let s = state.clone();
    tokio::spawn(async move {
        while !s.queue().sessions_idle() && epoch == *s.0.stop_epoch.borrow() {
            engine_api::set_job(&s, |j| j.step = "wait_sessions");
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        }
        let r = load(&s, id, &p.name, epoch).await;
        engine_api::end_job(&s, r);
        std::mem::drop(reservation);
    });
    Ok(Json(json!({ "started": true, "fit": report })))
}

pub async fn refresh_sources(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<i64>,
) -> Result<Json<Value>, ApiError> {
    let p = preset(&state, id).await?;
    let m = models::model(&state, p.model_id).await?;
    let meta: GgufMeta = serde_json::from_str(&m.meta)?;
    let mut s: PresetSettings = serde_json::from_str(&p.settings)?;
    let inputs = read_sources(&state, &m.repo, &meta).await;
    let merged: Merged = sampling::merge(&inputs, s.reasoning == Reasoning::On);
    s.sampling = merged.values.clone();
    let _admit = state.0.admissions.lock().await;
    if state.0.trial.load(std::sync::atomic::Ordering::SeqCst) {
        return Err(ApiError::Busy);
    }
    let changed = sqlx::query(
        "UPDATE presets SET settings = ?, sources = ?, updated_at = ?,revision=revision+1 WHERE id = ? AND revision=? AND NOT EXISTS (SELECT 1 FROM turn_requests WHERE preset_id=presets.id AND phase IN ('queued','sending','inProgress')) AND NOT EXISTS (SELECT 1 FROM bench_runs WHERE preset_id=presets.id AND status='running')",
    )
    .bind(serde_json::to_string(&s)?)
    .bind(serde_json::to_string(&merged)?)
    .bind(now())
    .bind(id)
    .bind(p.revision)
    .execute(&state.0.db)
    .await?;
    if changed.rows_affected() != 1 {
        return Err(if preset(&state, id).await?.revision == p.revision {
            ApiError::Busy
        } else {
            ApiError::ChangedSince
        });
    }
    let p = preset(&state, id).await?;
    let active = state.supervisor().state().preset_id();
    if active == Some(p.id) {
        let mut current = state.0.loaded.lock().expect("preset");
        if let Some(old) = current.as_ref().filter(|old| old.id == p.id)
            && !old.reload(&p)?
        {
            *current = Some(p.clone());
        }
    }
    Ok(Json(to_json(&p, active)?))
}
