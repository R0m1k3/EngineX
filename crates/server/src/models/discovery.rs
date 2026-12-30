//! Recherche HF. Les étiquettes distantes servent à la découverte uniquement.
//! L'installation native est limitée aux manifestes contrôlés par EngineX.
use super::{REPO_TTL, SEARCH_TTL, cache_get, cache_put, valid_repo, venus};
use crate::{engine_api::MAXWELL_ARCH, error::ApiError, state::AppState};
use axum::{
    Json,
    extract::{Query, State},
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
pub struct SearchQuery {
    #[serde(default)]
    q: String,
    #[serde(default)]
    engine: String,
}
fn valid_tag(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
}

pub async fn libraries(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let key = "hf:library";
    if let Some(v) = cache_get(&state, key, REPO_TTL) {
        return Ok(Json(v));
    }
    let libs = state.0.hf.libraries().await?;
    let v = Value::Array(
        libs.into_iter()
            .filter(|(id, label)| valid_tag(id) && label.len() <= 80)
            .map(|(id, label)| json!({"id":id,"label":label}))
            .collect(),
    );
    cache_put(&state, key.into(), v.clone());
    Ok(Json(v))
}
fn normalize(q: &str) -> &str {
    let s = q.trim();
    if let Some(path) = s
        .strip_prefix("https://huggingface.co/")
        .or_else(|| s.strip_prefix("https://hf.co/"))
    {
        let path = path.split(['?', '#']).next().unwrap_or("").trim_matches('/');
        if let Some((owner, rest)) = path.split_once('/') {
            return &path[..owner.len() + 1 + rest.split('/').next().unwrap_or("").len()];
        }
        return path;
    }
    s
}
fn matches_repo(repo: &str, text: &str) -> bool {
    let compact = |s: &str| {
        s.chars()
            .filter(char::is_ascii_alphanumeric)
            .collect::<String>()
            .to_ascii_lowercase()
    };
    let name = compact(repo);
    text.split_whitespace().all(|word| name.contains(&compact(word)))
}
fn accepts(engine: &str, arch: &str, repo: &str) -> bool {
    match engine {
        "llama.cpp" => arch != MAXWELL_ARCH,
        "maxwell" => arch == MAXWELL_ARCH,
        "ik_llama.cpp" => crate::native::compatible(engine, arch),
        "strata" => arch == "nemochonk" && repo.to_ascii_lowercase().contains("gsq-rco"),
        _ => true,
    }
}
fn venus_hit() -> Value {
    json!({"repo":venus::REPO,"kind":"venus","gated":false,"bytes":venus::model_bytes(),"program_bytes":venus::program_bytes()})
}

pub async fn search(State(state): State<AppState>, Query(q): Query<SearchQuery>) -> Result<Json<Value>, ApiError> {
    let text = normalize(&q.q);
    let engine = q.engine.as_str();
    if text.len() > 200 || (text.is_empty() && engine.is_empty()) {
        return Err(ApiError::BadRequest);
    }
    let tag = match engine {
        "" | "llama.cpp" | "maxwell" | "ik_llama.cpp" | "strata" => "gguf",
        "all" => "",
        "qengine" => "qengine",
        _ => engine
            .strip_prefix("hf:")
            .filter(|s| valid_tag(s))
            .ok_or(ApiError::BadRequest)?,
    };
    let key = format!("search:{engine}:{text}");
    if let Some(v) = cache_get(&state, &key, SEARCH_TTL) {
        return Ok(Json(v));
    }
    let mut list = Vec::new();
    if matches!(engine, "" | "all" | "qengine") && matches_repo(venus::REPO, text) {
        list.push(venus_hit());
    }
    if matches!(engine, "all" | "qengine") && (!text.is_empty() || engine == "qengine") {
        for (repo, profile) in [
            ("mistralai/NemoChonk-Nano-95B-A7B-Preview", "nemochonk"),
            ("RedHatAI/Qwen3.8-27B-INT4", "qwen38-27b"),
        ] {
            if matches_repo(repo, text) {
                list.push(json!({"repo":repo,"kind":"profile","profile":profile,"gated":false}));
            }
        }
    }
    let query = match (engine, text) {
        ("maxwell", "") => "Maxwell",
        ("strata", "") => "NemoChonk",
        ("ik_llama.cpp", "") => "Qwen",
        _ => text,
    };
    if !list
        .iter()
        .any(|v| v["repo"].as_str().is_some_and(|s| s.eq_ignore_ascii_case(text)))
    {
        let hits = match state.0.hf.search_tag(query, tag).await {
            Ok(rows) => rows,
            Err(_) if !list.is_empty() => return Ok(Json(Value::Array(list))),
            Err(e) => return Err(e.into()),
        };
        for hit in hits {
            if !valid_repo(&hit.repo)
                || !accepts(engine, hit.arch.as_deref().unwrap_or(""), &hit.repo)
                || list.iter().any(|v| v["repo"] == hit.repo)
            {
                continue;
            }
            if hit.repo == venus::REPO {
                list.push(venus_hit());
                continue;
            }
            let mut v = serde_json::to_value(&hit)?;
            v["kind"] = json!(if hit.gguf && engine != "qengine" {
                "gguf"
            } else {
                "external"
            });
            list.push(v);
        }
    }
    let v = Value::Array(list);
    cache_put(&state, key, v.clone());
    Ok(Json(v))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn filter_by_architecture_and_repository() {
        assert_eq!(
            normalize(&format!("https://huggingface.co/{}/tree/main?x=1", venus::REPO)),
            venus::REPO
        );
        assert!(matches_repo(venus::REPO, "agent venus kf4"));
        assert!(!matches_repo(venus::REPO, "INT6"));
        assert!(accepts("strata", "nemochonk", "org/model-GSQ-RCO-GGUF"));
        assert!(!accepts("strata", "nemochonk", "org/another"));
        assert!(!accepts("llama.cpp", MAXWELL_ARCH, "x/y"));
        assert!(accepts("maxwell", MAXWELL_ARCH, "x/y"));
        assert!(accepts("ik_llama.cpp", "qwen4exp", "x/y"));
        assert!(!accepts("ik_llama.cpp", "unknown", "x/y"));
        assert!(valid_tag("transformers.js"));
        assert!(!valid_tag("tag&limit=100"));
    }
}
