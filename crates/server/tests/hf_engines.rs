//! Recherche et qualification des modèles natifs, sans accès à Hugging Face.
mod common;
use axum::http::StatusCode;
use common::env;
use serde_json::json;

const VENUS: &str = "Stableapy/Agent-Venus-35BA3B-KF4-QEngine";

#[tokio::test]
async fn engine_scoped_search_and_native_manifest() {
    let e = env().await;
    for url in [
        format!("/api/hf/search?q={VENUS}"),
        format!("/api/hf/search?q=https://huggingface.co/{VENUS}/tree/main&engine=all"),
        "/api/hf/search?engine=qengine&q=agent%20venus".into(),
        "/api/hf/search?engine=qengine".into(),
    ] {
        let r = e.get(&url).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!(r.body[0]["repo"], VENUS);
        assert_eq!(r.body[0]["kind"], "venus");
    }
    assert_eq!(e.get("/api/hf/search?engine=hf:vllm").await.body[0]["kind"], "external");
    assert_eq!(e.get("/api/hf/search?engine=llama.cpp").await.body[0]["kind"], "gguf");
    assert_eq!(e.get("/api/hf/search?engine=strata").await.body, json!([]));
    for engine in ["unknown", "hf:", "hf:evil%26limit%3D0"] {
        assert_eq!(
            e.get(&format!("/api/hf/search?engine={engine}")).await.status,
            StatusCode::BAD_REQUEST
        );
    }
    let info = e.get(&format!("/api/hf/repo?repo={VENUS}")).await.body;
    let group = &info["groups"][0];
    assert_eq!(group["quant"], "KF4");
    assert_eq!(group["total_size"], 46_160_769_382_u64);
    assert_eq!(group["files"][0]["name"], "base.safetensors");
    for body in [
        json!({"repo":VENUS,"quant":"Q8_0"}),
        json!({"repo":VENUS,"quant":"KF4","mmproj":"config.json"}),
        json!({"repo":VENUS,"mtp":"base.safetensors"}),
    ] {
        assert_eq!(
            e.send("POST", "/api/downloads", body).await.status,
            StatusCode::BAD_REQUEST
        );
    }
}

#[tokio::test]
async fn venus_preset_requires_qengine_and_qualification() {
    let e = env().await;
    let meta = enginex_hub::gguf::GgufMeta {
        arch: "qwen4_moe".into(),
        ..Default::default()
    };
    let model:i64=sqlx::query_scalar("INSERT INTO models(repo,file,shards,size_bytes,sha256,meta,created_at) VALUES(?,'base.safetensors','[\"base.safetensors\"]',42,'{}',?,1) RETURNING id")
        .bind(VENUS).bind(serde_json::to_string(&meta).unwrap()).fetch_one(e.state.db()).await.unwrap();
    let r = e
        .send("POST", "/api/presets", json!({"model_id":model,"name":"Agent-Venus"}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let id = r.body["id"].as_i64().unwrap();
    let p = &e.get("/api/presets").await.body[0];
    assert_eq!(p["engine"], "qengine");
    assert_eq!(p["qengine_only"], true);
    assert_eq!(p["settings"]["ctx"], 65536);
    assert_eq!(p["driver_options"]["qengine"]["ctx"], 65536);
    // Mesuré sur l'Unraid : 127 jetons/s sans les brouillons du modèle, 227 avec.
    assert_eq!(p["driver_options"]["qengine"]["mtp"], true);
    assert_eq!(p["default"], false);
    assert!(p["unavailable"].is_string());
    let path = format!("/api/presets/{id}");
    let other = json!({"name":"Venus","revision":p["revision"],"engine":"llama.cpp","settings":p["settings"]});
    assert!(e.send("PUT", &path, other).await.status.is_client_error());
    assert!(
        e.send("POST", &format!("{path}/load"), json!({}))
            .await
            .status
            .is_client_error()
    );
    assert_eq!(e.get("/api/presets").await.body[0]["engine"], "qengine");
}
