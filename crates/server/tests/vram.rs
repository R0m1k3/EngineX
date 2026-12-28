//! Place estimée d'un preset en cours d'édition (`/api/presets/{id}/fit`),
//! avec deux fausses cartes (5060 Ti 16 Go + 3060 12 Go).

mod common;

use axum::http::StatusCode;
use common::*;
use serde_json::json;

#[tokio::test]
async fn fit_follows_edited_settings() {
    let gpus = tempfile::tempdir().unwrap();
    let smi = gpus.path().join("nvidia-smi");
    std::fs::write(
        &smi,
        "#!/bin/sh\necho '0, NVIDIA GeForce RTX 5060 Ti, 16311, 500, 40, 595.112.07'\n\
         echo '1, NVIDIA GeForce RTX 3060, 12288, 300, 45, 595.112.07'\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&smi, std::fs::Permissions::from_mode(0o755)).unwrap();
    let e = env_cfg("", |c| c.nvidia_smi = smi.clone()).await;
    let id = make_active_preset(&e).await;
    let p = e.get("/api/presets").await.body[0].clone();
    let mut s = p["settings"].clone();

    let r = e
        .send("POST", &format!("/api/presets/{id}/fit"), json!({"settings": s}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["verdict"], "fits", "{}", r.body);
    assert_eq!(
        (r.body["no_fa_mib"].as_u64(), r.body["cpu_mib"].as_u64()),
        (Some(0), Some(0))
    );
    assert_eq!(r.body["cards"].as_array().unwrap().len(), 2);

    let mut restricted = s.clone();
    restricted["extra_args"] = json!(["--device", "CUDA1"]);
    let selected = e
        .send(
            "POST",
            &format!("/api/presets/{id}/fit"),
            json!({"settings": restricted}),
        )
        .await;
    assert_eq!(selected.body["cards"].as_array().unwrap().len(), 1);
    assert_eq!(selected.body["cards"][0]["device"], 1);
    assert_eq!(selected.body["cards"][0]["avail_mib"], r.body["cards"][1]["avail_mib"]);

    // Sans flash attention : 16 têtes × lot physique × contexte × 4 octets
    // par carte (preset auto qui tient : lot de 1024).
    s["flash_attn"] = json!(false);
    let ctx = s["ctx"].as_u64().unwrap();
    let ub = s["ubatch"].as_u64().unwrap_or(512);
    assert_eq!(ub, 1024, "{s}");
    let r = e
        .send("POST", &format!("/api/presets/{id}/fit"), json!({"settings": s}))
        .await;
    assert_eq!(
        r.body["no_fa_mib"].as_u64(),
        Some((16 * ub * ctx * 4).div_ceil(1 << 20)),
        "{}",
        r.body
    );

    // Réglages invalides ou preset absent.
    s["ctx"] = json!(10);
    let r = e
        .send("POST", &format!("/api/presets/{id}/fit"), json!({"settings": s}))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = e
        .send("POST", "/api/presets/999/fit", json!({"settings": p["settings"]}))
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn refresh_external_vram_only_while_stopped() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let smi = dir.path().join("nvidia-smi");
    let set = |used: u64| {
        std::fs::write(
            &smi,
            format!("#!/bin/sh\necho '0, NVIDIA GeForce RTX 3060, 12288, {used}, 45, 595.112.07'\n"),
        )
        .unwrap();
        std::fs::set_permissions(&smi, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    set(300);
    let e = env_cfg("", |c| c.nvidia_smi = smi.clone()).await;
    let available = || async {
        let r = e
            .get(&format!("/api/hf/fit?repo={REPO}&file=Qwen3-0.6B-Q8_0.gguf&ctx=2048"))
            .await;
        r.body["report"]["cards"][0]["avail_mib"].as_u64().unwrap()
    };
    assert_eq!(available().await, 11988);
    set(11588);
    assert_eq!(available().await, 700);
    set(500);
    make_active_preset(&e).await;
    set(7500);
    assert_eq!(available().await, 11788);
}
