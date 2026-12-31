use super::{present, program, root, weights};
use crate::{
    drivers::{Cache, Options},
    presets::PresetRow,
};
use crate::{engine_api, error::ApiError, state::AppState};
use enginex_engine::{args::PresetSettings, supervisor::LaunchSpec};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
fn python_env(dir: &Path, name: &str) -> Vec<(String, String)> {
    let path = |p: &str| dir.join(p).display().to_string();
    vec![
        (
            "PYTHONPATH".into(),
            path(if name == "strata" { "terminal" } else { "packages" }),
        ),
        ("PYTHONDONTWRITEBYTECODE".into(), "1".into()),
        ("PYTHONNOUSERSITE".into(), "1".into()),
        (
            "LD_LIBRARY_PATH".into(),
            if name == "strata" {
                path("ncx")
            } else {
                dir.display().to_string()
            },
        ),
        ("HOME".into(), path("home")),
        ("STRATA_DATA_DIR".into(), path("home")),
        ("HF_HUB_OFFLINE".into(), "1".into()),
    ]
}
fn script(dir: &Path, name: &str) -> String {
    dir.join(if name == "strata" {
        "terminal/serve/server.py"
    } else {
        "server/app.py"
    })
    .display()
    .to_string()
}
pub async fn diagnostic(dir: &Path, name: &str) -> anyhow::Result<()> {
    let mut programs = vec![(
        program(dir, name),
        if name == "ik_llama.cpp" {
            // ik 5562 affiche son aide puis quitte avec le code 1.
            vec!["--version".into()]
        } else {
            vec!["-s".into(), script(dir, name), "--help".into()]
        },
    )];
    if name == "strata" {
        programs.push((dir.join("ncx/strata-nemochonk"), vec!["--version".into()]));
    }
    for (bin, args) in programs {
        let output = tokio::time::timeout(
            Duration::from_secs(90),
            enginex_engine::probe::probe_output(
                tokio::process::Command::new(bin)
                    .env_clear()
                    .env("PATH", "/usr/bin:/bin")
                    .envs(python_env(dir, name))
                    .current_dir(dir)
                    .args(args)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .kill_on_drop(true),
            ),
        )
        .await??;
        if !output.status.success() {
            let text = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!(
                "Démarrage de {name} impossible. {}",
                text.lines().last().unwrap_or("").chars().take(240).collect::<String>()
            )
        }
    }
    Ok(())
}

pub fn compatible(name: &str, arch: &str) -> bool {
    match name {
        "strata" | "qengine" => arch == "nemochonk",
        "ik_llama.cpp" => matches!(arch, "nemochonk" | "qwen4exp" | "qwen35" | "qwen3"),
        _ => false,
    }
}
pub fn trial_ready(s: &AppState, p: &PresetRow) -> bool {
    (compatible(&p.engine, &p.arch)
        || (p.engine == "qengine"
            && (super::qwen27(p) || (p.repo == super::venus::REPO && p.arch == super::venus::ARCH))))
        && present(s, super::package(p))
}
/// Un essai réussi vaut pour les réglages exacts du moteur, quels que soient
/// le nom du preset, sa révision et le disque : un déplacement vérifie les fichiers.
pub async fn qualified(s: &AppState, p: &PresetRow) -> Result<bool, ApiError> {
    if !trial_ready(s, p) {
        return Ok(false);
    }
    let config = crate::trials::configuration(s, p).await?.to_string();
    Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM engine_trials WHERE json_remove(configuration,'$.name','$.id','$.revision','$.store')=json_remove(?,'$.name','$.id','$.revision','$.store') AND status='done' AND json_extract(result,'$.text_ok')=1 AND json_extract(result,'$.tools_ok')=1)").bind(config).fetch_one(s.db()).await?)
}
pub async fn allowed(s: &AppState, p: &PresetRow) -> Result<(), ApiError> {
    if qualified(s, p).await? {
        return Ok(());
    }
    if trial_ready(s, p) {
        return Err(ApiError::Invalid(
            "Lancez un essai du preset pour vérifier le texte et les outils avant le chargement.".into(),
        ));
    }
    p.usable()
}

fn cards(primary: u8, other: Option<u8>) -> String {
    other.map_or_else(|| primary.to_string(), |i| format!("{primary},{i}"))
}
fn kv(cache: &Cache, strata: bool) -> &'static str {
    match cache {
        Cache::F16 if strata => "bf16",
        Cache::F16 => "f16",
        Cache::Q4_0 => "q4_0",
        _ => "q8_0",
    }
}
fn ik_args(o: &crate::drivers::Ik, ctx: u64, model: &Path, port: u16) -> Vec<String> {
    let mut args = vec![
        "-m".into(),
        model.display().to_string(),
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        port.to_string(),
        "-c".into(),
        ctx.to_string(),
        "-np".into(),
        "1".into(),
        "-b".into(),
        o.batch.unwrap_or(1024).to_string(),
        "-ub".into(),
        o.ubatch.unwrap_or(256).min(o.batch.unwrap_or(1024)).to_string(),
        "-fa".into(),
        "on".into(),
        "-ctk".into(),
        kv(&o.cache, false).into(),
        "-ctv".into(),
        kv(&o.cache, false).into(),
        "-sm".into(),
        "layer".into(),
        "--fit".into(),
        "--fit-margin".into(),
        o.margin_mib.unwrap_or(1024).to_string(),
        "--jinja".into(),
    ];
    if let Some(a) = o.split_percent {
        args.extend(["-ts".into(), format!("{a},{}", 100 - a)]);
    }
    args
}
/// Réglages communs aux profils Qwen3.8-27B et Agent-Venus de QEngine.
pub(super) fn qwen_args(q: &crate::qengine::Options) -> Vec<String> {
    let mut args = vec!["--kv-bits", if q.kv4 { "4" } else { "8" }, "--drafts"];
    if q.mtp {
        args.push("mtp");
    } else {
        args.extend(["off", "--mtp-k", "0"]);
    }
    args.into_iter().map(String::from).collect()
}
/// NemoChonk. Sur deux cartes, QEngine garde d'office la place de trente-deux
/// conversations (environ 2 Gio par carte) ; EngineX n'en sert qu'une et rend le
/// reste aux experts. Réserve tirée du calcul de QEngine 2.7.3, brouillons
/// compris : trop petite, le moteur démarre quand même avec un contexte plus
/// court, ce que l'essai refuse.
pub(super) fn nemo_env(q: &crate::qengine::Options) -> Vec<(String, String)> {
    let mut env = vec![
        ("M5_GDP", if q.original { "bf16" } else { "int8" }.to_string()),
        ("M5_ROWS", "8".into()),
        ("M5_OWN_FFN", "0".into()),
    ];
    if q.secondary.is_some() {
        let keep = 1.02 + 1.22e-6 * f64::from(q.ctx) + if q.original { 0.07 } else { 0. };
        env.extend([
            // Sans ce choix explicite, une réserve imposée remet le cache sur les cartes.
            ("M5_KV", "ram".into()),
            ("M5_KV_RAM_TOKENS", (2 * q.ctx + 131_072).max(262_144).to_string()),
            ("M5_COLD_KEEP_GB", format!("{keep:.2}")),
        ]);
    }
    let mut env: Vec<(String, String)> = env.into_iter().map(|(k, v)| (k.into(), v)).collect();
    env.retain(|(k, _)| !q.tune.contains_key(k));
    env.extend(q.tune.iter().map(|(k, v)| (k.clone(), v.to_string())));
    env
}
pub async fn spec(
    s: &AppState,
    p: &PresetRow,
    model: &Path,
    bytes: u64,
    settings: &PresetSettings,
) -> Result<LaunchSpec, ApiError> {
    let name = p.engine.as_str();
    let package = super::package(p);
    let dir = root(s, package);
    let opt: Options = serde_json::from_str(&p.driver_options)?;
    opt.validate()?;
    let port = s.config().llama_port;
    let path = |f: &str| dir.join(f).display().to_string();
    let mut env = if name == "ik_llama.cpp" {
        vec![]
    } else {
        python_env(&dir, name)
    };
    let mut args = vec![
        "-s".into(),
        script(&dir, name),
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        port.to_string(),
    ];
    let devices = match name {
        "ik_llama.cpp" => {
            let i = &opt.ik;
            args = ik_args(i, settings.ctx, model, port);
            cards(i.primary, i.secondary)
        }
        "strata" => {
            if !model
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_ascii_lowercase()
                .contains("gsq-rco")
            {
                return Err(ApiError::Invalid("Strata attend un GGUF NemoChonk GSQ-RCO.".into()));
            }
            let o = opt.strata;
            let mut opts = vec![
                "--model".into(),
                model.display().to_string(),
                "--ctx".into(),
                settings.ctx.to_string(),
                "--kv".into(),
                kv(&o.cache, true).into(),
                "--spec".into(),
                "0".into(),
            ];
            if o.peer.is_some() {
                opts.extend(["--peer-device".into(), "1".into()]);
                if o.peer_pool {
                    opts.push("--peer-pool".into())
                }
            }
            if !o.auto_fit {
                for (flag, v) in [
                    ("--vram-gib", o.primary_mib),
                    ("--vram-gib1", o.peer_mib),
                    ("--ram-gib", o.ram_mib),
                ] {
                    if let Some(mib) = v {
                        opts.extend([flag.into(), (f64::from(mib) / 1024.).to_string()])
                    }
                }
            }
            let cfg = json!({"exe":path("ncx/strata-nemochonk"),"cwd":dir,"arch":"nemochonk","family":"nemochonk","tokenizer":path("tokenizer"),"model_name":"nemochonk","model":model,"ctx":settings.ctx,"args":opts,"open_browser":false});
            tokio::fs::write(dir.join("run.json"), cfg.to_string())
                .await
                .map_err(anyhow::Error::from)?;
            args.extend([
                "--engine".into(),
                "strata".into(),
                "--config".into(),
                path("run.json"),
                "--no-api-key".into(),
                "--offline".into(),
            ]);
            cards(o.primary, o.peer)
        }
        "qengine" => {
            let q = opt.qengine;
            args.extend([
                "--model".into(),
                if super::standalone(&p.repo) {
                    model.parent().ok_or(ApiError::BadRequest)?.display().to_string()
                } else {
                    weights(s, package).display().to_string()
                },
                "--max-ctx".into(),
                q.ctx.to_string(),
                "--vision".into(),
                "0".into(),
                "--metrics-port".into(),
                "0".into(),
                "--think".into(),
                "0".into(),
                "--devices".into(),
                if q.secondary.is_some() { "0,1" } else { "0" }.into(),
            ]);
            if package == super::venus::PACKAGE {
                env.push(("FLASH_PAR".into(), "tp".into()));
            }
            if let Some(mib) = q.margin_mib {
                // En milliards d'octets.
                let free = f64::from(mib) * 1_048_576. / 1e9;
                args.extend(["--free-vram".into(), format!("{free:.3}")]);
            }
            // Conversations gardées en mémoire vive (Gio). À zéro, QEngine relit tout
            // le contexte à chaque appel. Il les jette dès que le serveur a moins de
            // mémoire libre que sa réserve : 8 Go par défaut, or NemoChonk n'en laisse
            // pas plus sur 64 Go. L'archive étant bornée, 3 Go suffisent.
            let archive = if matches!(package, super::QWEN27 | super::venus::PACKAGE) {
                args.extend(qwen_args(&q));
                "6"
            } else {
                if !q.mtp {
                    args.extend(["--mtp-k".into(), "0".into()]);
                }
                env.extend(nemo_env(&q));
                if let Some(rows) = q.share {
                    let lib = super::share::library(s, rows).await?;
                    args.extend(["--engine-lib".into(), lib.display().to_string()]);
                }
                "3"
            };
            for (key, value) in [
                ("QE_FETCH_ASSETS", "0"),
                ("QE_MAX_SEQS", "1"),
                ("QE_READ_AHEAD", "0"),
                ("QE_KV_ARCHIVE_GB", archive),
                ("QE_MEM_MARGIN_GB", "3"),
            ] {
                env.push((key.into(), value.into()))
            }
            cards(q.primary, q.secondary)
        }
        _ => return Err(ApiError::BadRequest),
    };
    let gpus = engine_api::sample_gpus(s).await;
    if !devices
        .split(',')
        .all(|v| gpus.iter().any(|g| g.index.to_string() == v))
    {
        return Err(ApiError::Invalid("Carte CUDA absente.".into()));
    }
    env.push(("CUDA_VISIBLE_DEVICES".into(), devices));
    Ok(LaunchSpec {
        bin: program(&dir, name),
        isolated_dir: Some(dir),
        argv: args,
        model_bytes: if name == "qengine" && package != super::venus::PACKAGE {
            super::CATALOG[package]
                .iter()
                .filter(|a| a.kind == "weights")
                .map(|a| a.size)
                .sum()
        } else {
            bytes
        },
        preset_id: p.id,
        env,
        fallback_argv: None,
    })
}

pub(super) fn valid_call(msg: &Value) -> bool {
    let call = &msg["tool_calls"][0]["function"];
    let args = &call["arguments"];
    let Ok(args) = serde_json::from_str::<Value>(args.as_str().unwrap_or_default()) else {
        return false;
    };
    call["name"] == "get_weather" && args["city"] == "Paris"
}
pub async fn exercise(s: &AppState, name: &str) -> Result<Value, String> {
    let start = std::time::Instant::now();
    let mut req = json!({"model":name,"temperature":0.0,"max_tokens":1024,"stream":false,"messages":[{"role":"user","content":"Reply with just the number 42. Do not write anything else."}]});
    let send = |body: &Value| {
        let r = crate::v1::chat_request(s, body);
        async move {
            let res = r
                .timeout(Duration::from_secs(600))
                .send()
                .await
                .map_err(|e| e.to_string())?;
            if !res.status().is_success() {
                let status = res.status();
                let v = res.json::<Value>().await.unwrap_or_default();
                return Err(format!(
                    "Génération HTTP {status}. {}",
                    v.pointer("/error/message")
                        .or(v.get("detail"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .chars()
                        .take(180)
                        .collect::<String>()
                ));
            }
            res.json::<Value>().await.map_err(|e| e.to_string())
        }
    };
    let answer = send(&req).await?;
    let ms = start.elapsed().as_millis() as u64;
    if answer
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        != "42"
    {
        return Err("Le moteur n’a pas rendu le texte de contrôle attendu.".into());
    }
    req["messages"][0]["content"] =
        json!("Call get_weather with city set to Paris. Use the tool now, do not respond with text.");
    req["tools"] = json!([{"type":"function","function":{"name":"get_weather","description":"Get current weather for a city","parameters":{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}}}]);
    let tool = send(&req).await?;
    if !valid_call(&tool["choices"][0]["message"]) {
        return Err("Texte correct, mais l’appel structuré get_weather pour Paris est absent ou invalide.".into());
    }
    Ok(
        json!({"text_ok":true,"tools_ok":true,"text_ms":ms,"total_ms":start.elapsed().as_millis() as u64,"usage":answer["usage"],"tool_usage":tool["usage"]}),
    )
}
