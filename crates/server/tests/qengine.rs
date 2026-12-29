mod common;
use serde_json::json;

#[tokio::test]
async fn qengine_bench_preserves_live_engine_and_rejects_bad_profiles() {
    let e = common::env().await;
    let a = common::make_active_preset(&e).await;
    let b = e
        .send("POST", "/api/presets", json!({"from":a,"name":"banc"}))
        .await
        .body["id"]
        .as_i64()
        .unwrap();
    let path = format!("/api/presets/{b}");
    let settings = e.get("/api/presets").await.body[0]["settings"].clone();
    let mut edit = json!({"name":"banc","settings":settings,"revision":1,"engine":"qengine",
        "driver_options":{"strata":{"primary":2},"qengine":{"primary":0,"secondary":1,"ctx":65536,"original":true}}});
    // Le faux qwen3 n'a pas de profil natif.
    assert_eq!(e.send("PUT", &path, edit.clone()).await.status, 400);
    sqlx::query("UPDATE models SET meta=json_set(meta,'$.arch','nemochonk')")
        .execute(e.state.db())
        .await
        .unwrap();
    assert_eq!(
        e.send("PUT", &format!("/api/presets/{a}"), edit.clone()).await.status,
        400
    );
    for bad in [
        json!({"primary":1,"secondary":1}),
        json!({"ctx":123}),
        json!({"url":"http://localhost"}),
    ] {
        let mut v = edit.clone();
        v["driver_options"]["qengine"] = bad;
        assert_eq!(e.send("PUT", &path, v).await.status, 400);
    }
    let r = e.send("PUT", &path, edit.clone()).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let topic = common::inbox(&e).await;
    let sid = common::new_session(&e, "auto").await;
    for h in ["codex", "mini-swe-agent", "openhands"] {
        let create = json!({"topic_id":topic,"harness":h,"preset_id":b});
        assert_eq!(e.send("POST", "/api/sessions", create).await.status, 400);
    }
    assert_eq!(
        e.send("PATCH", &format!("/api/sessions/{sid}"), json!({"preset_id":b}))
            .await
            .status,
        400
    );
    for action in ["load", "default", "activate", "try"] {
        assert_eq!(e.send("POST", &format!("{path}/{action}"), json!({})).await.status, 400);
    }
    assert_eq!(e.get(&format!("{path}/qengine/1")).await.status, 409);
    let r = e.get(&format!("{path}/qengine/2")).await;
    assert_eq!(r.status, 200);
    assert!(
        r.text.contains("\"arch\":\"nemochonk\"")
            && r.text.contains("\"ctx\":65536")
            && !r.text.contains("__ENGINEX_PROFILE__")
    );
    let c = e
        .send("POST", "/api/presets", json!({"from":b,"name":"copie"}))
        .await
        .body["id"]
        .as_i64()
        .unwrap();
    assert_eq!(e.get(&format!("/api/presets/{c}/qengine/1")).await.status, 200);
    edit["revision"] = json!(2);
    edit["engine"] = json!("llama.cpp");
    edit.as_object_mut().unwrap().remove("driver_options");
    assert_eq!(e.send("PUT", &path, edit).await.status, 200);
    assert_eq!(e.get(&format!("{path}/qengine/3")).await.status, 400);
    let list = e.get("/api/presets").await.body;
    let p = list.as_array().unwrap().iter().find(|p| p["id"] == b).unwrap();
    assert_eq!(p["engine"], "llama.cpp");
    assert_eq!(p["driver_options"]["qengine"]["original"], true);
    assert_eq!(p["driver_options"]["strata"]["primary"], 2);
    assert_eq!(e.get("/api/engine").await.body["loaded"]["id"], a);
    assert_eq!(enginex_server::presets::default_id(&e.state).await.unwrap(), Some(a));
}
