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

/// L'extrait pour un Codex installé hors d'EngineX annonce le contexte de
/// QEngine, pas celui que le preset garde pour llama.cpp.
#[tokio::test]
async fn codex_config_announces_the_qengine_context() {
    let e = common::env().await;
    let loaded = common::make_active_preset(&e).await;
    let copy = json!({"from":loaded,"name":"QEngine"});
    let id = e.send("POST", "/api/presets", copy).await.body["id"].as_i64().unwrap();
    let stop = e.send("POST", "/api/engine/stop", json!({})).await;
    assert_eq!(stop.status, 200, "{}", stop.text);
    sqlx::query("UPDATE presets SET external_engine='qengine', qengine_options='{\"ctx\":131072}' WHERE id=?")
        .bind(id)
        .execute(e.state.db())
        .await
        .unwrap();
    sqlx::query("INSERT OR REPLACE INTO settings(key,value) VALUES('preset.active',?)")
        .bind(id.to_string())
        .execute(e.state.db())
        .await
        .unwrap();
    let r = e.get("/api/codex-config").await;
    let toml = r.body["toml"].as_str().expect(&r.text);
    assert!(toml.contains("model_context_window = 131072"), "{toml}");
}

const NEMO: &str = "mistralai/NemoChonk-Nano-95B-A7B-Preview";
const NEMO_DIR: &str = ".enginex-mistral5-001e8a39";
const NEMO_FILES: [&str; 8] = [
    "consolidated-00001-of-00004.safetensors",
    "consolidated-00002-of-00004.safetensors",
    "consolidated-00003-of-00004.safetensors",
    "consolidated-00004-of-00004.safetensors",
    "consolidated.safetensors.index.json",
    "params.json",
    "tekken.json",
    "complete",
];

/// QEngine factice, rangé comme le vrai : son « python » note l'environnement
/// et les arguments reçus, puis répond aux deux contrôles d'un essai.
/// `served` : contexte que le moteur annonce, celui demandé par défaut.
struct Native {
    e: common::Env,
    /// Preset llama.cpp en service avant l'essai.
    before: i64,
    /// Preset QEngine à essayer.
    candidate: i64,
    seen: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

fn executable(path: &std::path::Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

async fn native(options: serde_json::Value, served: Option<u32>) -> Native {
    measured(options, served, json!({"content":"Le renard saute."})).await
}

/// `last` : réponse à la mesure de vitesse, après les deux contrôles.
async fn measured(options: serde_json::Value, served: Option<u32>, last: serde_json::Value) -> Native {
    let dir = tempfile::tempdir().unwrap();
    let smi = two_cards(dir.path());
    let e = common::env_cfg("", |c| c.nvidia_smi = smi).await;
    installed(e, dir, options, served, last).await
}

/// `nvidia-smi` factice : une RTX 5060 Ti et une RTX 3060.
fn two_cards(dir: &std::path::Path) -> std::path::PathBuf {
    let smi = dir.join("nvidia-smi");
    executable(
        &smi,
        "#!/bin/sh\necho '0, NVIDIA GeForce RTX 5060 Ti, 16311, 500, 40, 620.70.06'\n\
         echo '1, NVIDIA GeForce RTX 3060, 12288, 300, 45, 620.70.06'\n",
    );
    smi
}

/// QEngine et ses poids posés dans `e`, avec un preset prêt à essayer.
async fn installed(
    e: common::Env,
    dir: tempfile::TempDir,
    options: serde_json::Value,
    served: Option<u32>,
    last: serde_json::Value,
) -> Native {
    let before = common::make_active_preset(&e).await;
    sqlx::query("UPDATE models SET meta=json_set(meta,'$.arch','nemochonk')")
        .execute(e.state.db())
        .await
        .unwrap();
    let answers = dir.path().join("answers.json");
    let tool = json!({"name":"get_weather","arguments":"{\"city\":\"Paris\"}"});
    std::fs::write(
        &answers,
        json!([{"content":"42"},{"tool_calls":[tool]},last]).to_string(),
    )
    .unwrap();
    let seen = dir.path().join("seen");
    let root = e.state.config().engines_dir().join("native/qengine-mistral5-1");
    executable(
        &root.join("terminal/python/bin/python3.12"),
        &format!(
            "#!/bin/sh\ncase \"$*\" in *--help) exit 0;; esac\n\
             (env; echo \"argv $*\") > '{seen}'\n\
             while [ $# -gt 0 ]; do case \"$1\" in --port) port=$2;; --max-ctx) ctx=$2;; esac; shift; done\n\
             FAKE_CHAT_LOG='{seen}.chat' FAKE_CHAT_SCRIPT='{answers}' exec '{fake}' --port \"$port\" -c {served}\n",
            seen = seen.display(),
            answers = answers.display(),
            fake = common::fake_bin().display(),
            served = served.map_or("\"$ctx\"".into(), |n| n.to_string()),
        ),
    );
    let weights = e.state.config().models_dir.join(NEMO_DIR);
    let mut files = vec![root.join("complete"), root.join("build_mistral5/libqmistral5.so")];
    files.extend(NEMO_FILES.map(|f| weights.join(f)));
    for file in files {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, file.file_name().unwrap().as_encoded_bytes()).unwrap();
    }
    let copy = json!({"from":before,"name":"QEngine 65k"});
    let candidate = e.send("POST", "/api/presets", copy).await.body["id"].as_i64().unwrap();
    let settings = e.get("/api/presets").await.body[0]["settings"].clone();
    let edit = json!({"name":"QEngine 65k","settings":settings,"revision":1,"engine":"qengine",
        "driver_options":{"qengine":options}});
    let r = e.send("PUT", &format!("/api/presets/{candidate}"), edit).await;
    assert_eq!(r.status, 200, "{}", r.text);
    Native {
        e,
        before,
        candidate,
        seen,
        _dir: dir,
    }
}

impl Native {
    /// Lance l'essai et attend sa fin.
    async fn trial(&self, body: serde_json::Value) -> serde_json::Value {
        let path = format!("/api/presets/{}/try", self.candidate);
        let r = self.e.send("POST", &path, body).await;
        assert_eq!(r.status, 200, "{}", r.text);
        let all = self
            .e
            .until("/api/engine/trials", |v| v[0]["status"] != "running")
            .await;
        self.e
            .until("/api/engine/versions", |v| v["job"]["finished"] == true)
            .await;
        all[0].clone()
    }
    /// Valeur reçue par le moteur (`QE_MAX_SEQS=1` → `1`).
    fn var(&self, name: &str) -> Option<String> {
        let seen = std::fs::read_to_string(&self.seen).unwrap();
        let line = seen.lines().find_map(|l| l.strip_prefix(&format!("{name}=")));
        line.map(str::to_string)
    }
    fn argv(&self) -> String {
        let seen = std::fs::read_to_string(&self.seen).unwrap();
        seen.lines().find_map(|l| l.strip_prefix("argv ")).unwrap().to_string()
    }
    /// Essaie le preset, le garde en service et rend une clé pour lui parler.
    async fn serve(&self) -> String {
        assert_eq!(self.trial(json!({"keep":true})).await["status"], "done");
        self.e
            .until("/api/engine", |v| v["trial"] == false && v["tools_ok"] == true)
            .await;
        common::new_key(&self.e, "codex").await
    }
    /// Dernière demande reçue par le moteur.
    fn asked(&self) -> serde_json::Value {
        let log = std::fs::read_to_string(self.seen.with_extension("chat")).unwrap();
        serde_json::from_str(log.lines().last().unwrap()).unwrap()
    }
    /// Envoie une demande de Codex et rend ce que le moteur a reçu.
    async fn respond(&self, key: &str, body: serde_json::Value) -> serde_json::Value {
        use axum::http::{Request, header};
        let req = Request::post("/v1/responses")
            .header(header::HOST, "enginex:8090")
            .header(header::AUTHORIZATION, format!("Bearer {key}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        let res = tower::ServiceExt::oneshot(self.e.router.clone(), req).await.unwrap();
        let sse = http_body_util::BodyExt::collect(res.into_body())
            .await
            .unwrap()
            .to_bytes();
        let sse = String::from_utf8_lossy(&sse);
        assert!(sse.contains("event: response.completed"), "{sse}");
        self.asked()
    }
}

/// Le moteur le plus rapide ici : ses presets ouvrent chaque liste.
#[tokio::test]
async fn qengine_presets_come_first() {
    let n = native(json!({}), None).await;
    sqlx::query("UPDATE presets SET name='A' WHERE id=?")
        .bind(n.before)
        .execute(n.e.state.db())
        .await
        .unwrap();
    let all = n.e.get("/api/presets").await.body;
    let ids: Vec<i64> = all
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, [n.candidate, n.before]);
}

/// Un modèle de 63 Go met un quart d'heure à se charger : un essai réussi peut
/// le garder en service au lieu de recharger l'ancien puis de nouveau le sien.
#[tokio::test]
async fn a_successful_trial_can_stay_loaded() {
    let n = native(json!({"primary":0,"secondary":1,"ctx":65536,"mtp":true}), None).await;
    let t = n.trial(json!({"keep":true})).await;
    assert_eq!(t["status"], "done", "{t}");
    assert_eq!(t["result"]["n_ctx"], 65536);
    let engine =
        n.e.until("/api/engine", |v| v["trial"] == false && v["tools_ok"] == true)
            .await;
    assert_eq!(engine["loaded"]["id"], n.candidate, "{engine}");
    let presets = n.e.get("/api/presets").await.body;
    let of = |id: i64| presets.as_array().unwrap().iter().find(|p| p["id"] == id).unwrap();
    assert_eq!(of(n.candidate)["active"], true);
    assert_eq!(of(n.candidate)["unavailable"], serde_json::Value::Null);
    // Les sessions sans choix explicite gardent leur preset.
    assert_eq!(of(n.before)["default"], true);
    assert!(n.argv().contains("--max-ctx 65536"), "{}", n.argv());
    assert!(!n.argv().contains("--mtp-k"), "{}", n.argv());
}

/// Un essai dure un quart d'heure. Il vaut pour des réglages, pas pour un nom :
/// renommer le preset ou donner les mêmes réglages à un autre ne le perd pas.
#[tokio::test]
async fn a_trial_survives_a_rename_and_covers_the_same_settings_elsewhere() {
    let options = |ctx: u32| json!({"primary":0,"secondary":1,"ctx":ctx,"mtp":true});
    let n = native(options(65536), None).await;
    let read = async |id: i64| {
        let all = n.e.get("/api/presets").await.body;
        all.as_array().unwrap().iter().find(|p| p["id"] == id).unwrap().clone()
    };
    let edit = async |id: i64, name: &str, ctx: u32| {
        let p = read(id).await;
        let body = json!({"name":name,"settings":p["settings"],"revision":p["revision"],"engine":"qengine",
            "driver_options":{"qengine":options(ctx)}});
        let r = n.e.send("PUT", &format!("/api/presets/{id}"), body).await;
        assert_eq!(r.status, 200, "{}", r.text);
        read(id).await["unavailable"].clone()
    };
    assert!(read(n.candidate).await["unavailable"].is_string());
    assert_eq!(n.trial(json!({})).await["status"], "done");
    assert!(edit(n.candidate, "Grand contexte", 65536).await.is_null());

    let copy = json!({"from":n.before,"name":"Autre"});
    let other = n.e.send("POST", "/api/presets", copy).await.body["id"]
        .as_i64()
        .unwrap();
    assert!(edit(other, "Autre", 65536).await.is_null());
    assert!(edit(other, "Autre", 131072).await.is_string(), "contexte jamais essayé");
}

/// QEngine sert de moteur par défaut : son preset se renomme et reçoit des
/// réglages déjà essayés. Un réglage jamais essayé passe par une copie.
#[tokio::test]
async fn the_default_qengine_preset_takes_tried_settings() {
    let options = |ctx: u32| json!({"primary":0,"secondary":1,"ctx":ctx,"mtp":true});
    let n = native(options(131072), None).await;
    let read = async || {
        let all = n.e.get("/api/presets").await.body;
        all.as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == n.candidate)
            .unwrap()
            .clone()
    };
    let edit = async |name: &str, ctx: u32| {
        let p = read().await;
        let body = json!({"name":name,"settings":p["settings"],"revision":p["revision"],"engine":"qengine",
            "driver_options":{"qengine":options(ctx)}});
        n.e.send("PUT", &format!("/api/presets/{}", n.candidate), body).await
    };
    assert_eq!(n.trial(json!({})).await["status"], "done");
    assert_eq!(edit("Agent", 65536).await.status, 200);
    assert_eq!(n.trial(json!({"keep":true})).await["status"], "done");
    n.e.until("/api/engine", |v| v["trial"] == false && v["tools_ok"] == true)
        .await;
    let path = format!("/api/presets/{}/default", n.candidate);
    assert_eq!(n.e.send("POST", &path, json!({})).await.status, 200);

    let r = edit("Renommé", 65536).await;
    assert_eq!(
        (r.status.as_u16(), &r.body["reload_needed"]),
        (200, &json!(false)),
        "{}",
        r.text
    );
    let r = edit("Renommé", 131072).await;
    assert_eq!(
        (r.status.as_u16(), &r.body["reload_needed"]),
        (200, &json!(true)),
        "{}",
        r.text
    );
    let r = edit("Renommé", 98304).await;
    assert_eq!(r.status, 400, "contexte jamais essayé");
    let p = read().await;
    assert_eq!(p["name"], "Renommé");
    assert_eq!(p["driver_options"]["qengine"]["ctx"], 131072);
    assert!(p["unavailable"].is_null(), "{p}");
}

/// QEngine n'utilise pas llama.cpp : une nouvelle version de llama.cpp entre en
/// service sans recharger un modèle qui met plusieurs minutes à revenir.
#[tokio::test]
async fn a_llama_update_leaves_qengine_running() {
    let n = native(json!({"primary":0,"secondary":1,"ctx":65536,"mtp":true}), None).await;
    assert_eq!(n.trial(json!({"keep":true})).await["status"], "done");
    n.e.until("/api/engine", |v| v["trial"] == false && v["tools_ok"] == true)
        .await;
    // Réécrit à chaque lancement du faux moteur.
    std::fs::remove_file(&n.seen).unwrap();
    common::publish(&n.e.reg, "b12500", "");
    for _ in 0..20 {
        enginex_server::autoupdate::tick(&n.e.state).await;
        if n.e.get("/api/engine/versions").await.body["active"] == "server-cuda-b12500" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let versions = n.e.get("/api/engine/versions").await.body;
    assert_eq!(versions["active"], "server-cuda-b12500", "{versions}");
    let engine = n.e.get("/api/engine").await.body;
    assert_eq!(engine["auto_last"]["ok"], true, "{engine}");
    assert_eq!(engine["loaded"]["id"], n.candidate, "{engine}");
    assert_eq!(engine["state"]["state"], "ready", "{engine}");
    assert_eq!(engine["tools_ok"], true, "{engine}");
    assert!(!n.seen.exists(), "QEngine a été relancé");
}

/// EngineX se met à jour : la version suivante reprend QEngine chargé.
#[tokio::test]
async fn an_enginex_update_leaves_qengine_running() {
    let n = native(json!({"primary":0,"secondary":1,"ctx":65536,"mtp":true}), None).await;
    let key = n.serve().await;
    std::fs::remove_file(&n.seen).unwrap();
    let next = common::next_version(&n.e).await;
    let engine = next.until("/api/engine", |v| v["state"]["state"] == "ready").await;
    assert_eq!(engine["loaded"]["id"], n.candidate, "{engine}");
    assert!(!n.seen.exists(), "QEngine a été relancé");
    let n = Native { e: next, ..n };
    let asked = n
        .respond(&key, json!({"model":"enginex","input":"Bonjour","stream":true}))
        .await;
    assert_eq!(asked["messages"][0]["content"], "Bonjour", "{asked}");
}

/// Sans cette demande, l'essai rend le moteur précédent, comme avant.
#[tokio::test]
async fn a_trial_gives_the_engine_back_by_default() {
    let n = native(json!({"primary":0,"secondary":1,"ctx":65536}), None).await;
    let t = n.trial(json!({})).await;
    assert_eq!(t["status"], "done", "{t}");
    let engine =
        n.e.until("/api/engine", |v| v["trial"] == false && v["loaded"].is_object())
            .await;
    assert_eq!(engine["loaded"]["id"], n.before);
    assert!(n.argv().contains("--mtp-k 0"), "{}", n.argv());
    // Sans archive, QEngine relit toute la conversation à chaque appel.
    let archive: f64 = n.var("QE_KV_ARCHIVE_GB").unwrap().parse().unwrap();
    assert!(archive >= 1.0, "{archive}");
    // Avec sa réserve d'origine (8 Go libres), il la vide dès qu'un gros modèle
    // remplit la mémoire vive, et relit tout là aussi.
    let reserve: f64 = n.var("QE_MEM_MARGIN_GB").expect("réserve").parse().unwrap();
    assert!((2.0..=4.0).contains(&reserve), "{reserve}");
}

/// QEngine démarre quand même s'il manque de place, avec un contexte plus
/// court. Un tel essai échoue, même quand on veut garder le modèle.
#[tokio::test]
async fn a_shortened_context_fails_the_trial() {
    let n = native(json!({"primary":0,"secondary":1,"ctx":65536}), Some(40960)).await;
    let t = n.trial(json!({"keep":true})).await;
    assert_eq!(t["status"], "failed", "{t}");
    let why = t["error"].as_str().unwrap();
    assert!(why.contains("40960") && why.contains("65536"), "{why}");
    let engine =
        n.e.until("/api/engine", |v| v["trial"] == false && v["loaded"].is_object())
            .await;
    assert_eq!(engine["loaded"]["id"], n.before);
}

/// La vitesse s'ajoute aux contrôles, pour comparer les presets entre eux.
#[tokio::test]
async fn a_trial_reports_the_speed_of_a_local_engine() {
    let n = native(json!({"primary":0,"secondary":1,"ctx":65536,"mtp":true}), None).await;
    let t = n.trial(json!({})).await;
    assert_eq!(t["result"]["text_ok"], true, "{t}");
    for key in ["prompt_per_second", "predicted_per_second"] {
        assert!(t["result"][key].as_f64().is_some_and(|v| v > 0.0), "{key} : {t}");
    }
}

/// Une mesure refusée ne change pas le verdict des contrôles.
#[tokio::test]
async fn a_refused_measure_keeps_the_verdict() {
    let options = json!({"primary":0,"secondary":1,"ctx":65536});
    let n = measured(options, None, json!({"error":"mesure refusée"})).await;
    let t = n.trial(json!({})).await;
    assert_eq!(t["status"], "done", "{t}");
    assert_eq!(t["result"]["tools_ok"], true);
    assert_eq!(t["result"]["predicted_per_second"], serde_json::Value::Null);
}

/// Un moteur mort pendant la mesure n'est ni validé ni gardé.
#[tokio::test]
async fn an_engine_that_dies_after_the_checks_is_not_kept() {
    let options = json!({"primary":0,"secondary":1,"ctx":65536});
    let n = measured(options, None, json!({"crash":true})).await;
    let t = n.trial(json!({"keep":true})).await;
    assert_eq!(t["status"], "failed", "{t}");
    let engine =
        n.e.until("/api/engine", |v| v["trial"] == false && v["loaded"].is_object())
            .await;
    assert_eq!(engine["loaded"]["id"], n.before);
}

/// Cartes de tailles différentes : une bibliothèque compilée pour un partage
/// inégal des experts, et des réglages fins, choisis par preset.
#[tokio::test]
async fn an_uneven_share_runs_its_own_library() {
    let set = json!({"primary":0,"secondary":1,"ctx":65536,"mtp":true,"share":2560,
        "tune":{"M5_PROMOTE_EVERY":8,"M5_PROMOTE_LOG":1}});
    let n = native(set, None).await;
    let lib =
        n.e.state
            .config()
            .engines_dir()
            .join("native/qengine-nemo-share-1/libqmistral5-2560.so");
    std::fs::create_dir_all(lib.parent().unwrap()).unwrap();
    std::fs::write(&lib, "bibliothèque").unwrap();
    let t = n.trial(json!({})).await;
    assert_eq!(t["status"], "done", "{t}");
    assert!(
        n.argv().contains(&format!("--engine-lib {}", lib.display())),
        "{}",
        n.argv()
    );
    assert_eq!(n.var("M5_PROMOTE_EVERY").as_deref(), Some("8"));
    assert_eq!(n.var("M5_PROMOTE_LOG").as_deref(), Some("1"));
    // Une nouvelle compilation de cette bibliothèque redemandera un essai.
    assert_eq!(t["configuration"]["build"], "qengine-nemo-share-1", "{t}");
}

#[tokio::test]
async fn an_equal_share_keeps_the_original_library() {
    let n = native(json!({"primary":0,"secondary":1,"ctx":65536,"mtp":true}), None).await;
    n.trial(json!({})).await;
    assert!(!n.argv().contains("--engine-lib"), "{}", n.argv());
    assert_eq!(n.var("M5_PROMOTE_EVERY"), None);
}

/// Une carte seule : QEngine calcule lui-même la place des experts.
#[tokio::test]
async fn one_card_keeps_the_automatic_plan_and_an_explicit_margin() {
    let n = native(json!({"primary":1,"secondary":null,"ctx":32768,"margin_mib":512}), None).await;
    let t = n.trial(json!({})).await;
    assert_eq!(t["status"], "done", "{t}");
    assert_eq!(n.var("CUDA_VISIBLE_DEVICES").as_deref(), Some("1"));
    assert_eq!(n.var("M5_COLD_KEEP_GB"), None);
    assert_eq!(n.var("M5_KV"), None);
    // --free-vram compte en milliards d'octets.
    assert!(n.argv().contains("--free-vram 0.537"), "{}", n.argv());
}

impl Native {
    async fn model(&self, repo: &str) -> Option<serde_json::Value> {
        let all = self.e.get("/api/models").await.body;
        all.as_array().unwrap().iter().find(|m| m["repo"] == repo).cloned()
    }
    async fn preset(&self, id: i64) -> Option<serde_json::Value> {
        let all = self.e.get("/api/presets").await.body;
        all.as_array().unwrap().iter().find(|p| p["id"] == id).cloned()
    }
    async fn load(&self, id: i64) {
        let r = self.e.send("POST", &format!("/api/presets/{id}/load"), json!({})).await;
        assert_eq!(r.status, 200, "{}", r.text);
        self.e
            .until("/api/engine/versions", |v| v["job"]["finished"] == true)
            .await;
        self.e
            .until("/api/engine", |v| {
                v["loaded"]["id"] == id && v["state"]["state"] == "ready"
            })
            .await;
    }
    /// Poids inscrits parmi les modèles, avec des empreintes que les fichiers
    /// factices ne peuvent pas avoir : elles sont retirées.
    async fn adopted(&self) -> i64 {
        enginex_server::models::adopt(&self.e.state).await;
        sqlx::query("UPDATE models SET sha256='{}' WHERE repo=?")
            .bind(NEMO)
            .execute(self.e.state.db())
            .await
            .unwrap();
        self.model(NEMO).await.unwrap()["id"].as_i64().unwrap()
    }
}

/// Le programme de QEngine ouvre des centaines de petits fichiers à chaque
/// lancement. Après un premier chargement il est copié à côté des modèles du
/// SSD, d'où il part ensuite ; l'installation reste, au cas où.
#[tokio::test]
async fn the_program_is_copied_next_to_the_models_on_the_fast_disk() {
    let n = native(json!({"primary":0,"secondary":1,"ctx":65536}), None).await;
    let used = || std::path::PathBuf::from(n.var("LD_LIBRARY_PATH").unwrap());
    let installed = n.e.state.config().engines_dir().join("native/qengine-mistral5-1");
    let ssd = n.e.dir.path().join("stores/ssd");
    let copies = ssd.join(".enginex-native");
    let old = copies.join("qengine-ancien/complete");
    std::fs::create_dir_all(old.parent().unwrap()).unwrap();
    std::fs::write(&old, "1").unwrap();

    // Téléchargements sur `/models` : rien à gagner, rien de copié.
    assert_eq!(n.trial(json!({"keep":true})).await["status"], "done");
    assert_eq!(used(), installed);
    n.load(n.before).await;
    assert!(!copies.join("qengine-mistral5-1").exists());

    let body = json!({"store": ssd.to_string_lossy()});
    assert_eq!(n.e.send("PUT", "/api/stores/default", body).await.status, 200);
    n.load(n.candidate).await;
    assert_eq!(used(), installed);
    let copy = copies.join("qengine-mistral5-1");
    for _ in 0..200 {
        if copy.join("complete").is_file() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    n.load(n.before).await;
    n.load(n.candidate).await;
    assert_eq!(used(), copy);
    assert!(!old.exists(), "copie d'une ancienne version gardée");
    let left: Vec<_> = std::fs::read_dir(&copies).unwrap().flatten().collect();
    assert_eq!(left.len(), 1, "{left:?}");

    std::fs::remove_dir_all(&copies).unwrap();
    n.load(n.before).await;
    n.load(n.candidate).await;
    assert_eq!(used(), installed);
}

/// NemoChonk a ses propres poids dans QEngine : son preset n'a plus besoin du
/// GGUF qui avait servi à le créer, et son essai reste bon.
#[tokio::test]
async fn nemochonk_weights_become_a_model_that_outlives_the_gguf() {
    let n = native(json!({"primary":0,"secondary":1,"ctx":65536,"mtp":true}), None).await;
    assert_eq!(n.trial(json!({})).await["status"], "done");
    let gguf = n.preset(n.before).await.unwrap()["model_id"].as_i64().unwrap();
    assert_eq!(n.preset(n.candidate).await.unwrap()["model_id"], gguf);

    // Premier démarrage avec cette version, puis un autre.
    for _ in 0..2 {
        enginex_server::models::adopt(&n.e.state).await;
    }
    assert_eq!(n.e.get("/api/models").await.body.as_array().unwrap().len(), 2);
    let m = n.model(NEMO).await.unwrap();
    assert_eq!(m["available"], true, "{m}");
    assert_eq!(m["presets"], json!([n.candidate]));
    assert_eq!(m["size_bytes"], 63_329_284_335_u64);
    let p = n.preset(n.candidate).await.unwrap();
    assert_eq!(p["model_id"], m["id"]);
    assert_eq!(p["qengine_only"], true);
    assert_eq!(p["unavailable"], serde_json::Value::Null, "essai perdu");
    assert_eq!(n.preset(n.before).await.unwrap()["model_id"], gguf);

    n.load(n.candidate).await;
    let r = n.e.send("DELETE", &format!("/api/models/{gguf}"), json!({})).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert!(n.preset(n.before).await.is_none());
    n.load(n.candidate).await;
    let dir = n.e.state.config().models_dir.join(NEMO_DIR);
    assert!(
        n.argv().contains(&format!("--model {} ", dir.display())),
        "{}",
        n.argv()
    );
}

/// Les 63 Go se lisent huit fois plus vite sur le SSD. Le déplacement vérifie
/// les fichiers : il ne coûte pas un nouvel essai.
#[tokio::test]
async fn nemochonk_weights_move_to_another_disk_without_a_new_trial() {
    let n = native(json!({"primary":0,"secondary":1,"ctx":65536,"mtp":true}), None).await;
    let id = n.adopted().await;
    assert_eq!(n.trial(json!({})).await["status"], "done");
    let ssd = n.e.dir.path().join("stores/ssd");
    std::fs::create_dir_all(&ssd).unwrap();
    let to = async |store: &std::path::Path| {
        let body = json!({"store": store.to_string_lossy()});
        n.e.send("POST", &format!("/api/models/{id}/move"), body).await
    };
    let r = to(&ssd).await;
    assert_eq!(r.status, 200, "{}", r.text);
    n.e.until("/api/stores", |v| v["job"].is_null()).await;
    let m = n.model(NEMO).await.unwrap();
    assert_eq!(m["store"], json!(ssd.to_string_lossy()), "{m}");
    assert_eq!(m["available"], true);
    for f in NEMO_FILES {
        assert_eq!(std::fs::read(ssd.join(NEMO_DIR).join(f)).unwrap(), f.as_bytes());
    }
    let note = n.e.get("/api/feed").await.text;
    assert!(
        note.contains("Modèle déplacé : NemoChonk-Nano-95B-A7B-Preview"),
        "{note}"
    );
    let main = n.e.state.config().models_dir.clone();
    assert!(!main.join(NEMO_DIR).exists(), "ancien dossier resté");

    let p = n.preset(n.candidate).await.unwrap();
    assert_eq!(p["unavailable"], serde_json::Value::Null, "essai perdu");
    n.load(n.candidate).await;
    let dir = ssd.join(NEMO_DIR);
    assert!(
        n.argv().contains(&format!("--model {} ", dir.display())),
        "{}",
        n.argv()
    );
    // En service : ni déplacement ni suppression.
    assert_eq!(to(&main).await.status, 409);
    let r = n.e.send("DELETE", &format!("/api/models/{id}"), json!({})).await;
    assert_eq!(r.status, 409, "{}", r.text);

    n.load(n.before).await;
    let r = n.e.send("DELETE", &format!("/api/models/{id}"), json!({})).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert!(!dir.exists());
    enginex_server::models::adopt(&n.e.state).await;
    assert!(n.model(NEMO).await.is_none(), "modèle supprimé revenu");
    let engines = n.e.get("/api/engines").await.body;
    assert_eq!(engines["engines"][4]["qengine_weights"]["nemochonk"], false);
}

/// Un preset QEngine créé sur le GGUF lit les mêmes poids : ils ne bougent pas
/// tant qu'il est en service.
#[tokio::test]
async fn weights_read_through_a_gguf_preset_stay_in_place() {
    let n = native(json!({"primary":0,"secondary":1,"ctx":65536}), None).await;
    let id = n.adopted().await;
    let gguf = n.preset(n.before).await.unwrap()["model_id"].clone();
    sqlx::query("UPDATE presets SET model_id=? WHERE id=?")
        .bind(gguf.as_i64())
        .bind(n.candidate)
        .execute(n.e.state.db())
        .await
        .unwrap();
    assert_eq!(n.trial(json!({"keep":true})).await["status"], "done");
    let ssd = n.e.dir.path().join("stores/ssd");
    std::fs::create_dir_all(&ssd).unwrap();
    let body = json!({"store": ssd.to_string_lossy()});
    let r = n.e.send("POST", &format!("/api/models/{id}/move"), body).await;
    assert_eq!(r.status, 409, "{}", r.text);
}

/// Un preset créé sur ces poids part des réglages mesurés, avec QEngine seul.
#[tokio::test]
async fn a_new_preset_on_nemochonk_weights_uses_qengine() {
    let n = native(json!({"primary":0,"secondary":1,"ctx":32768}), None).await;
    let id = n.adopted().await;
    let body = json!({"model_id":id,"name":"NemoChonk 2"});
    let r = n.e.send("POST", "/api/presets", body).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let new = r.body["id"].as_i64().unwrap();
    let p = n.preset(new).await.unwrap();
    assert_eq!(p["engine"], "qengine");
    assert_eq!(p["qengine_only"], true);
    assert_eq!(p["trial_ready"], true, "{p}");
    let q = &p["driver_options"]["qengine"];
    assert_eq!((&q["ctx"], &q["mtp"]), (&json!(65536), &json!(true)));
    for engine in ["llama.cpp", "strata", "ik_llama.cpp"] {
        let body = json!({"name":"X","revision":p["revision"],"engine":engine,"settings":p["settings"]});
        let r = n.e.send("PUT", &format!("/api/presets/{new}"), body).await;
        assert_eq!(r.status, 400, "{engine} : {}", r.text);
    }
}

/// QEngine n'annonce pas ses niveaux de réflexion et démarre avec `--think 0` : un
/// niveau envoyé seul y reste sans effet, comme le choix de la session.
#[tokio::test]
async fn the_reasoning_chosen_in_a_session_reaches_the_model() {
    let n = native(json!({"primary":0,"secondary":1,"ctx":65536,"mtp":true}), None).await;
    let key = n.serve().await;
    let ask = async |effort: &str| {
        let body = json!({"model":"x","stream":true,"reasoning":{"effort":effort},"input":"Bonjour"});
        n.respond(&key, body).await
    };
    for (effort, level) in [("low", "low"), ("medium", "high"), ("high", "max")] {
        let got = ask(effort).await;
        assert_eq!(got["reasoning_effort"], level, "{effort} : {got}");
        assert_eq!(got["enable_thinking"], true, "{effort} : {got}");
        assert!(got["thinking_budget"].is_null(), "limite cachée : {got}");
    }
    let got = ask("none").await;
    assert_eq!(got["reasoning_effort"], "none");
    assert!(got["enable_thinking"].is_null(), "{got}");
}

/// L'écran d'un preset QEngine n'a pas d'onglet « Réponses » : ce que ses réglages
/// gardent du GGUF ne coupe pas la réflexion sans que personne ne le voie.
#[tokio::test]
async fn hidden_reasoning_settings_do_not_apply_to_qengine() {
    let n = native(json!({"primary":0,"secondary":1,"ctx":65536,"mtp":true}), None).await;
    sqlx::query("UPDATE presets SET settings=json_set(settings,'$.reasoning','off','$.reasoning_budget',512)")
        .execute(n.e.state.db())
        .await
        .unwrap();
    let key = n.serve().await;
    let body = json!({"model":"x","stream":true,"reasoning":{"effort":"medium"},"input":"Bonjour"});
    let got = n.respond(&key, body).await;
    assert_eq!(got["reasoning_effort"], "high", "{got}");
    // Codex résume assez tôt pour laisser sa place à cette réflexion.
    let toml = n.e.get("/api/codex-config").await.body["toml"].to_string();
    assert!(toml.contains("model_auto_compact_token_limit = 38912"), "{toml}");
}

/// Codex demande son résumé sans les outils. Or QEngine les écrit, avec l'effort,
/// en tête du texte : il relirait toute la conversation (30 s à 49 000 jetons).
#[tokio::test]
async fn a_summary_starts_like_its_conversation() {
    let n = native(json!({"primary":0,"secondary":1,"ctx":65536,"mtp":true}), None).await;
    assert_eq!(n.trial(json!({"keep":true})).await["status"], "done");
    n.e.until("/api/engine", |v| v["trial"] == false && v["tools_ok"] == true)
        .await;
    let key = common::new_key(&n.e, "codex").await;
    let ask = async |thread: &str, tools: serde_json::Value, last: &str| {
        let user = |t: &str| json!({"type":"message","role":"user","content":[{"type":"input_text","text":t}]});
        let said = json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"Fait."}]});
        let body = json!({"model":"x","stream":true,"prompt_cache_key":thread,"reasoning":{"effort":"high"},
            "tools":tools,"input":[user("Ajoute une lune."), said, user(last)]});
        n.respond(&key, body).await
    };
    let tools = json!([{"type":"function","name":"exec_command","parameters":{"type":"object"}}]);
    let summary = "You are performing a CONTEXT CHECKPOINT COMPACTION. Create a handoff summary";

    let talk = ask("fil", tools.clone(), "Continue.").await;
    assert_eq!(talk["tools"][0]["function"]["name"], "exec_command", "{talk}");
    let asked = ask("fil", json!([]), summary).await;
    assert_eq!(asked["tools"], talk["tools"], "{asked}");
    assert_eq!(asked["tool_choice"], "none", "un résumé n'agit pas");
    assert_eq!(talk["reasoning_effort"], "max", "{talk}");
    for same in ["reasoning_effort", "enable_thinking"] {
        assert_eq!(asked[same], talk[same], "{same}");
    }
    assert_eq!(asked["messages"][1], talk["messages"][1]);
    // Même niveau, mais fermé tout de suite : un résumé n'a pas à réfléchir.
    assert_eq!(asked["thinking_budget"], 64, "{asked}");
    assert!(talk["thinking_budget"].is_null(), "{talk}");

    // Conversation inconnue (EngineX redémarré) : la demande part telle quelle.
    let asked = ask("autre", json!([]), summary).await;
    assert!(asked["tools"].is_null() && asked["tool_choice"].is_null(), "{asked}");
}

/// Dix minutes sans message, et un tour de mémoire suit dans la même conversation.
/// À un autre niveau, elle serait relue en entier, puis encore au retour.
#[tokio::test]
async fn the_memory_turn_keeps_the_reasoning_of_its_conversation() {
    let steps = common::script_with("text", |_| {});
    let end = common::step_pos(&steps, 0, common::is_send("turn/completed"));
    let dir = tempfile::tempdir().unwrap();
    let smi = two_cards(dir.path());
    let (e, codex) = common::env_sessions_cfg(&steps[..=end], "", |c| c.nvidia_smi = smi).await;
    let options = json!({"primary":0,"secondary":1,"ctx":65536,"mtp":true});
    let n = installed(e, dir, options, None, json!({"content":"Le renard saute."})).await;
    n.serve().await;
    let sid = common::new_session(&n.e, "auto").await;
    let choice = json!({"preset_id":n.candidate,"effort":"high"});
    let r = n.e.send("PATCH", &format!("/api/sessions/{sid}"), choice).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let mut ev = common::sse(&n.e, &format!("/api/sessions/{sid}/events")).await;
    assert!(enginex_server::bridge::hub(&n.e.state, &sid).start_memory_turn(&n.e.state));
    ev.until("turn_stored", |v| v["turn"]["origin"] == "memory").await;
    let start = &codex.received("turn/start")[0]["params"];
    assert_eq!(start["effort"], "high", "{start}");
}

/// Raccourcir une ancienne étape fait relire tout ce qui la suit : tant que le
/// contexte du preset n'est pas chargé, le texte ne fait que s'allonger.
#[tokio::test]
async fn a_conversation_that_fits_keeps_its_text() {
    let n = native(json!({"primary":0,"secondary":1,"ctx":65536,"mtp":true}), None).await;
    assert_eq!(n.trial(json!({"keep":true})).await["status"], "done");
    n.e.until("/api/engine", |v| v["trial"] == false && v["tools_ok"] == true)
        .await;
    let key = common::new_key(&n.e, "codex").await;
    let steps = async |count: usize| {
        let mut input =
            vec![json!({"type":"message","role":"user","content":[{"type":"input_text","text":"Écris les pages."}]})];
        for i in 0..count {
            let page = "<p>ligne</p>\n".repeat(80);
            let cmd = format!("cat > page{i}.html <<'EOF'\n{page}EOF");
            input.push(
                json!({"type":"function_call","name":"exec_command","call_id":format!("c{i}"),
                "arguments":json!({"cmd":cmd}).to_string()}),
            );
            input.push(json!({"type":"function_call_output","call_id":format!("c{i}"),"output":"écrit"}));
        }
        let body = json!({"model":"x","stream":true,"prompt_cache_key":"fil","input":input});
        n.respond(&key, body).await["messages"].as_array().unwrap().clone()
    };
    let (before, after) = (steps(3).await, steps(4).await);
    assert_eq!(before[..], after[..before.len()]);
}

/// NemoChonk lit tous les appels : un outil décrit en cours de route n'entre pas
/// dans la liste qui ouvre le texte, la conversation n'est pas relue.
#[tokio::test]
async fn a_described_tool_leaves_the_text_alone_on_nemochonk() {
    let n = native(json!({"primary":0,"secondary":1,"ctx":65536,"mtp":true}), None).await;
    assert_eq!(n.trial(json!({"keep":true})).await["status"], "done");
    n.e.until("/api/engine", |v| v["trial"] == false && v["tools_ok"] == true)
        .await;
    let key = common::new_key(&n.e, "codex").await;
    let heavy: Vec<serde_json::Value> = (0..30)
        .map(|i| json!({"type":"function","name":format!("outil_{i}"),"description":"x".repeat(300),"parameters":{}}))
        .collect();
    let tools = json!([
        {"type":"namespace","name":"mcp__enginex","tools":[{"type":"function","name":"tool_help","parameters":{}}]},
        {"type":"namespace","name":"mcp__gros","tools":heavy}]);
    let mut input = vec![json!({"type":"message","role":"user","content":"Capture la page."})];
    let ask = async |input: &[serde_json::Value]| {
        n.respond(&key, json!({"model":"x","stream":true,"tools":tools,"input":input}))
            .await["tools"]
            .clone()
    };
    let before = ask(&input).await;
    assert_eq!(before.as_array().unwrap().len(), 1);
    input.push(
        json!({"type":"function_call","call_id":"h","namespace":"mcp__enginex","name":"tool_help","arguments":"{}"}),
    );
    input.push(json!({"type":"function_call_output","call_id":"h","output":"### mcp__gros__outil_3\nx"}));
    assert_eq!(ask(&input).await, before);
}
