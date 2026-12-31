//! Moteurs complémentaires. Le catalogue est compilé avec EngineX. Aucun chemin,
//! programme, argument libre ou emplacement de téléchargement fourni par HTTP.
use crate::{
    engine_api,
    error::{ApiError, ApiJson},
    state::AppState,
    stores,
};
use axum::{
    Json,
    extract::{Path as Param, State},
};
use enginex_hub::{download, hf::FileSpec};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf},
    sync::LazyLock,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

#[derive(Deserialize)]
struct Artifact {
    #[serde(default)]
    repo: String,
    #[serde(default)]
    url: String,
    kind: String,
    size: u64,
    sha: String,
}
impl Artifact {
    /// Nom du fichier de poids, dernier segment de son adresse.
    fn file_name(&self) -> &str {
        self.url.rsplit('/').next().expect("fichier")
    }
}
static CATALOG: LazyLock<HashMap<String, Vec<Artifact>>> =
    LazyLock::new(|| serde_json::from_str(include_str!("motors.json")).expect("catalogue des moteurs"));
pub mod copy;
pub mod nemo;
pub mod share;
pub mod venus;
pub const QWEN27: &str = "qengine-qwen38";
pub fn package(p: &crate::presets::PresetRow) -> &str {
    if p.engine == "qengine" && p.repo == venus::REPO {
        venus::PACKAGE
    } else if p.engine == "qengine" && p.arch == "qwen35" {
        QWEN27
    } else {
        &p.engine
    }
}
pub fn is_qengine(package: &str) -> bool {
    matches!(package, "qengine" | QWEN27 | venus::PACKAGE)
}
/// QEngine s'interdit lui-même les appels d'outils (`tool_choice: none`) en
/// laissant leur liste dans le texte, sans perdre ses brouillons.
pub fn bans_tool_calls(package: &str) -> bool {
    is_qengine(package)
}
/// NemoChonk sur QEngine lit les appels à des outils qui ne sont pas déclarés.
pub fn reads_any_call(package: &str) -> bool {
    package == "qengine"
}
/// QEngine écrit le niveau de réflexion avant la conversation : en changer la lui
/// fait relire en entier.
pub fn effort_in_head(package: &str) -> bool {
    is_qengine(package)
}
/// Niveau du modèle pour la réflexion d'une session. Chaque modèle de QEngine en a
/// trois, comme elle (courte, normale, longue), mais `/props` ne les annonce pas.
pub fn effort_level(package: &str, effort: &str) -> Option<&'static str> {
    let [low, medium, high] = match package {
        "qengine" => ["low", "high", "max"],
        QWEN27 => ["low", "medium", "xhigh"],
        venus::PACKAGE => ["low", "high", "xhigh"],
        _ => return None,
    };
    match effort {
        "low" => Some(low),
        "medium" => Some(medium),
        "high" | "xhigh" | "max" | "ultra" => Some(high),
        _ => None,
    }
}
pub fn qwen27(p: &crate::presets::PresetRow) -> bool {
    p.arch == "qwen35"
        && matches!(
            p.repo.to_ascii_lowercase().as_str(),
            "unsloth/qwen3.8-27b-gguf" | "qwen/qwen3.8-27b-gguf"
        )
}
pub fn version(name: &str) -> Option<&'static str> {
    match name {
        "ik_llama.cpp" => Some("ik-04cf7a94"),
        "strata" => Some("strata-0.2.46-ncx-0.1.97"),
        "qengine" => Some("qengine-mistral5-1"),
        venus::PACKAGE => Some("qengine-venus-kf4-2b637f6e"),
        QWEN27 => Some("qengine-qwen38-27b-23af0959"),
        share::PACKAGE => Some("qengine-nemo-share-1"),
        _ => None,
    }
}
/// Dossier d'installation d'un moteur, avec les données d'EngineX.
fn home(s: &AppState, name: &str) -> PathBuf {
    s.config()
        .engines_dir()
        .join("native")
        .join(version(name).expect("moteur natif"))
}
/// Dossier d'où lancer un moteur : sa copie sur un disque de modèles, sinon son installation.
pub fn root(s: &AppState, name: &str) -> PathBuf {
    copy::find(s, name).unwrap_or_else(|| home(s, name))
}
/// Modèle autonome de QEngine : ses poids ne servent à aucun autre moteur.
pub fn standalone(repo: &str) -> bool {
    matches!(repo, venus::REPO | nemo::REPO)
}
/// Fichier d'un modèle autonome, d'après le manifeste compilé.
pub fn owns(repo: &str, file: &str) -> bool {
    match repo {
        venus::REPO => venus::FILES.iter().any(|f| f.name == file),
        nemo::REPO => file == nemo::MARKER || nemo::FILES.iter().any(|f| f.name == file),
        _ => false,
    }
}
/// Dossier d'un dépôt sous la racine d'un emplacement.
pub fn folder(repo: &str) -> &str {
    if repo == nemo::REPO { nemo::DIR } else { repo }
}
fn weights_dir(name: &str) -> &'static str {
    if name == QWEN27 {
        ".enginex-Qwen3.8-27B-INT4-23af0959"
    } else {
        nemo::DIR
    }
}
/// Poids natifs, dans l'emplacement qui les contient entiers, sinon dans celui
/// où leur téléchargement a commencé.
fn weights(s: &AppState, name: &str) -> PathBuf {
    let dir = weights_dir(name);
    let dirs: Vec<PathBuf> = stores::list(s.config()).iter().map(|x| x.path.join(dir)).collect();
    dirs.iter()
        .find(|d| d.join(nemo::MARKER).is_file())
        .or_else(|| dirs.iter().find(|d| d.is_dir()))
        .cloned()
        .unwrap_or_else(|| s.config().models_dir.join(dir))
}
/// Modèle dont un preset QEngine créé sur un GGUF lit les poids.
pub async fn borrowed(s: &AppState, p: &crate::presets::PresetRow) -> Result<Option<i64>, ApiError> {
    if package(p) != "qengine" || p.repo == nemo::REPO {
        return Ok(None);
    }
    Ok(sqlx::query_scalar("SELECT id FROM models WHERE repo=?")
        .bind(nemo::REPO)
        .fetch_optional(s.db())
        .await?)
}
pub fn present(s: &AppState, name: &str) -> bool {
    version(name).is_some()
        && programs(&root(s, name), name)
        && (!matches!(name, "qengine" | QWEN27) || weights(s, name).join(nemo::MARKER).is_file())
}
/// Moteur installé, sans regarder ses poids.
fn programs(dir: &Path, name: &str) -> bool {
    dir.join("complete").is_file()
        && program(dir, name).is_file()
        && match name {
            venus::PACKAGE => dir.join("build/libqflash_q35.so").is_file(),
            QWEN27 => dir.join("build/libqengine.so").is_file(),
            "strata" => dir.join("ncx/strata-nemochonk").is_file(),
            "qengine" => dir.join("build_mistral5/libqmistral5.so").is_file(),
            _ => true,
        }
}
/// Fichiers à télécharger : poids seuls si le moteur est déjà là.
fn missing(files: &[Artifact], installed: bool) -> Vec<&Artifact> {
    files.iter().filter(|f| !installed || f.kind == "weights").collect()
}
fn program(dir: &Path, name: &str) -> PathBuf {
    dir.join(if name == "ik_llama.cpp" {
        "llama-server"
    } else {
        "terminal/python/bin/python3.12"
    })
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    #[serde(default)]
    weights: bool,
    model: Option<String>,
}
pub async fn install(
    State(s): State<AppState>,
    Param(name): Param<String>,
    ApiJson(body): ApiJson<Request>,
) -> Result<Json<Value>, ApiError> {
    let package = match (name.as_str(), body.model.as_deref()) {
        ("qengine", Some("qwen38-27b")) => QWEN27,
        ("qengine", None | Some("nemochonk")) => "qengine",
        ("strata", None) => "strata",
        ("ik_llama.cpp", None) => "ik_llama.cpp",
        _ => return Err(ApiError::BadRequest),
    };
    let files = CATALOG.get(package).ok_or(ApiError::BadRequest)?;
    if (name == "qengine") != body.weights {
        return Err(ApiError::Invalid(
            "Confirmez le téléchargement des poids natifs du modèle choisi pour QEngine.".into(),
        ));
    }
    if present(&s, package) {
        return Ok(Json(json!({"installed":true})));
    }
    let job = engine_api::begin_job(&s, "install_native", &name)?;
    let size: u64 = files.iter().map(|f| f.size).sum();
    engine_api::set_job(&s, |j| {
        j.total_bytes = size;
        j.step = "download";
    });
    tokio::spawn(async move {
        let _job = job;
        let res = prepare(&s, package, files, &CancellationToken::new())
            .await
            .map(|()| format!("{name} installé"))
            .map_err(|e| format!("{e:#}"));
        engine_api::end_job(&s, res);
    });
    Ok(Json(json!({"started":true,"bytes":size})))
}
fn destination(kind: &str, path: &Path) -> Option<PathBuf> {
    if !path.components().all(|c| matches!(c, Component::Normal(_))) {
        return None;
    }
    let text = path.to_str()?;
    let flat = path.file_name()?.to_str()?;
    let out = match kind {
        "ikbin" if text == "app/llama-server" => flat.into(),
        "iklib" if text.starts_with("app/lib/") && matches!(flat, "libggml.so" | "libllama.so" | "libmtmd.so") => {
            flat.into()
        }
        "cuda" if flat == "libcudart.so.13.1.80" => "libcudart.so.13".into(),
        "blas" if flat == "libcublas.so.13.2.2.2" => "libcublas.so.13".into(),
        "blas" if flat == "libcublasLt.so.13.2.2.2" => "libcublasLt.so.13".into(),
        "terminal" => Path::new("terminal").join(path.strip_prefix("opt/strata/terminal").ok()?),
        "ncx" => Path::new("ncx").join(path),
        "packages" => Path::new("packages").join(path.strip_prefix("opt/venv/lib/python3.12/site-packages").ok()?),
        "q35" if text == "app/build/libqflash_q35.so" => PathBuf::from("build/libqflash_q35.so"),
        "qwen27" if text == "app/build/libqengine.so" => PathBuf::from("build/libqengine.so"),
        "mistral" if text == "app/build_mistral5/libqmistral5.so" => PathBuf::from("build_mistral5/libqmistral5.so"),
        "share" if text.starts_with("libqmistral5-") && text.ends_with(".so") => text.into(),
        "server" => Path::new("server").join(path.strip_prefix("app/server").ok()?),
        _ => return None,
    };
    Some(out)
}
fn unpack(kind: &str, src: &Path, dir: &Path) -> anyhow::Result<()> {
    use std::{fs, os::unix::fs::PermissionsExt};
    let mut ar = tar::Archive::new(flate2::read::GzDecoder::new(fs::File::open(src)?));
    let mut count = 0;
    for entry in ar.entries()? {
        let mut e = entry?;
        if !e.header().entry_type().is_file() {
            continue;
        }
        let Some(rel) = destination(kind, &e.path()?) else {
            continue;
        };
        let dest = dir.join(rel);
        fs::create_dir_all(dest.parent().expect("dossier"))?;
        let mut f = fs::File::create_new(&dest)?;
        std::io::copy(&mut e, &mut f)?;
        f.set_permissions(fs::Permissions::from_mode(0o600 | (e.header().mode()? & 0o100)))?;
        count += 1;
    }
    anyhow::ensure!(count > 0, "Aucun fichier pour {kind}");
    Ok(())
}
async fn client_for(f: &Artifact) -> anyhow::Result<(reqwest::Client, String)> {
    use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
    let mut headers = HeaderMap::new();
    let url = if f.repo.is_empty() {
        f.url.clone()
    } else {
        let info = reqwest::Client::new()
            .get(format!(
                "https://ghcr.io/token?service=ghcr.io&scope=repository:{}:pull",
                f.repo
            ))
            .timeout(Duration::from_secs(30))
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        let token = info["token"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("Accès au registre indisponible"))?;
        let mut v = HeaderValue::from_str(&format!("Bearer {token}"))?;
        v.set_sensitive(true);
        headers.insert(AUTHORIZATION, v);
        format!("https://ghcr.io/v2/{}/blobs/sha256:{}", f.repo, f.sha)
    };
    let http = reqwest::Client::builder()
        .https_only(true)
        .default_headers(headers)
        .connect_timeout(Duration::from_secs(30))
        .build()?;
    Ok((http, url))
}
pub async fn prepare_venus(s: &AppState, cancel: &CancellationToken) -> anyhow::Result<()> {
    if present(s, venus::PACKAGE) {
        return Ok(());
    }
    // Un chargement ou un essai occupe le moteur : attendre son tour.
    let _job = loop {
        match engine_api::begin_job(s, "install_native", venus::PACKAGE) {
            Ok(job) => break job,
            Err(ApiError::JobRunning) => tokio::select! {
                _ = cancel.cancelled() => anyhow::bail!("installation annulée"),
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            },
            Err(e) => anyhow::bail!("{e}"),
        }
    };
    engine_api::set_job(s, |j| {
        j.total_bytes = venus::program_bytes();
        j.step = "download";
    });
    let res = prepare(s, venus::PACKAGE, &CATALOG[venus::PACKAGE], cancel).await;
    engine_api::end_job(
        s,
        res.as_ref()
            .map(|_| "QEngine pour Agent-Venus installé".into())
            .map_err(|e| format!("{e:#}")),
    );
    res
}
async fn prepare(s: &AppState, name: &str, files: &[Artifact], cancel: &CancellationToken) -> anyhow::Result<()> {
    use tokio::fs;
    let dir = home(s, name);
    let parent = dir.parent().expect("dossier moteur");
    fs::create_dir_all(parent).await?;
    stores::check_room(parent, 5 << 30)?;
    let stage = tempfile::Builder::new().prefix("native-").tempdir_in(parent)?;
    let installed = programs(&dir, name);
    let files = missing(files, installed);
    engine_api::set_job(s, |j| j.total_bytes = files.iter().map(|f| f.size).sum());
    let mut offset = 0;

    let mut model = weights(s, name);
    if matches!(name, "qengine" | QWEN27) {
        let need = files
            .iter()
            .filter(|x| x.kind == "weights" && !model.join(x.file_name()).is_file())
            .map(|x| x.size)
            .sum();
        if !model.is_dir() {
            model = stores::roomy(s, need).await.join(weights_dir(name));
        }
        stores::check_room(model.parent().expect("emplacement"), need)?;
        fs::create_dir_all(&model).await?;
        anyhow::ensure!(!model.is_symlink(), "Dossier de poids non valide");
    }
    fs::create_dir_all(stage.path().join("home")).await?;
    let tested = if installed { dir.as_path() } else { stage.path() }.to_owned();
    let mut checked = false;
    for f in files {
        if f.kind == "weights" && !checked {
            diagnostic(&tested, name).await?;
            checked = true;
        }
        let data = f.kind == "weights";
        let target = if f.kind == "tokenizer" {
            stage.path().join("tekken.json")
        } else if data {
            model.join(f.file_name())
        } else {
            stage.path().join("archive")
        };
        let part = target.with_extension("part");
        anyhow::ensure!(!part.is_symlink() && !target.is_symlink(), "Fichier non valide");
        let spec = FileSpec {
            name: f.kind.clone(),
            size: f.size,
            sha256: f.sha.clone(),
        };
        if !target.is_file() || !download::matches_file(&target, &spec, cancel).await? {
            let (client, url) = client_for(f).await?;
            let progress = |n| engine_api::set_job(s, |j| j.done_bytes = offset + n);
            let fetch = download::fetch(&client, &url, &part, &spec, cancel, &progress).await;
            if matches!(fetch, Err(download::DownloadError::Sha256Mismatch)) {
                fs::remove_file(&part).await?;
            }
            fetch.map_err(|e| match e {
                download::DownloadError::Network(_) => {
                    anyhow::anyhow!("Connexion interrompue pendant le téléchargement de {}", f.kind)
                }
                _ => anyhow::anyhow!("{} : {e}", f.kind),
            })?;
            fs::rename(&part, &target).await?;
        }
        offset += f.size;
        engine_api::set_job(s, |j| j.done_bytes = offset);
        if !data && f.kind != "tokenizer" {
            let dest = stage.path().to_owned();
            let kind = f.kind.clone();
            tokio::task::spawn_blocking(move || {
                unpack(&kind, &target, &dest)?;
                std::fs::remove_file(target)?;
                Ok::<_, anyhow::Error>(())
            })
            .await??;
        }
    }
    engine_api::set_job(s, |j| j.step = "test");
    if !checked {
        diagnostic(&tested, name).await?;
    }
    if matches!(name, "qengine" | QWEN27) {
        fs::write(model.join(nemo::MARKER), b"1").await?;
    }
    if !installed {
        fs::write(stage.path().join("complete"), b"1").await?;
        fs::rename(stage.path(), dir).await?;
    }
    if name == "qengine"
        && let Some((id, 0)) = nemo::adopt(s).await?
    {
        crate::presets::create_auto(s, id).await?;
    }
    Ok(())
}

mod runtime;
pub(crate) use runtime::{allowed, compatible, diagnostic, exercise, qualified, spec, trial_ready};
#[cfg(test)]
mod tests {
    use super::*;
    use runtime::valid_call;
    /// Vérifié avec le serveur et les gabarits de QEngine 2.7.3 : à un autre niveau,
    /// les trois modèles ne retrouvent rien de la conversation en cache.
    #[test]
    fn every_qengine_model_writes_its_effort_first() {
        for package in ["qengine", QWEN27, venus::PACKAGE] {
            assert!(effort_in_head(package), "{package}");
        }
        assert!(!effort_in_head("llama.cpp"));
    }
    #[test]
    fn catalogue() {
        assert_eq!(CATALOG.len(), 6);
        for (name, files) in CATALOG.iter() {
            assert!(version(name).is_some());
            for f in files {
                assert!(f.size > 0 && f.sha.len() == 64 && f.sha.bytes().all(|c| c.is_ascii_hexdigit()));
                assert!(f.url.starts_with("https://") ^ !f.repo.is_empty());
            }
        }
        assert!(destination("server", Path::new("app/server/../../etc/passwd")).is_none());
        assert!(destination("ncx", Path::new("/usr/bin/x")).is_none());
        assert!(destination("ikbin", Path::new("app/llama-server")).is_some());
        assert!(serde_json::from_value::<Request>(json!({"url":"https://example.org"})).is_err());
    }
    /// Poids supprimés puis réinstallés : le moteur, resté là, ne se retélécharge pas.
    #[test]
    fn an_installed_engine_only_fetches_its_weights() {
        let files = &CATALOG["qengine"];
        assert_eq!(missing(files, false).len(), files.len());
        let rest = missing(files, true);
        assert_eq!(rest.len(), nemo::FILES.len());
        assert!(rest.iter().all(|f| f.kind == "weights"));
    }
    /// Valeur qui suit `flag` dans une commande.
    fn after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        args.iter().position(|a| a == flag).map(|i| args[i + 1].as_str())
    }
    #[test]
    fn qwen_profiles_draft_with_mtp_only_when_asked() {
        let mut q = crate::qengine::Options::default();
        let off = runtime::qwen_args(&q);
        assert_eq!(after(&off, "--drafts"), Some("off"));
        assert_eq!(after(&off, "--mtp-k"), Some("0"));
        q.mtp = true;
        let on = runtime::qwen_args(&q);
        assert_eq!(after(&on, "--drafts"), Some("mtp"));
        // Un « --mtp-k 0 » résiduel couperait les brouillons demandés.
        assert_eq!(after(&on, "--mtp-k"), None);
        assert_eq!(after(&on, "--kv-bits"), Some("8"));
    }
    /// NemoChonk sur deux cartes. QEngine réserve d'office la place de trente-deux
    /// conversations ; EngineX n'en sert qu'une et rend le reste aux experts.
    #[test]
    fn nemochonk_reserves_room_for_one_conversation() {
        // Contexte que QEngine 2.7.3 sert selon cette réserve (Gio par carte,
        // brouillons compris), d'après son propre calcul (`m5_run --need`).
        const FAST: &[(f64, u32)] = &[
            (1.0, 53248),
            (1.05, 98304),
            (1.1, 143360),
            (1.16, 196608),
            (1.2, 229376),
        ];
        const BF16: &[(f64, u32)] = &[
            (1.05, 36864),
            (1.12, 98304),
            (1.16, 135168),
            (1.2, 167936),
            (1.25, 212992),
        ];
        for (original, table) in [(false, FAST), (true, BF16)] {
            for ctx in [32768, 65536, 131072] {
                let q = crate::qengine::Options {
                    ctx,
                    original,
                    ..Default::default()
                };
                let env = runtime::nemo_env(&q);
                let get = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
                let keep: f64 = get("M5_COLD_KEEP_GB").expect("réserve").parse().unwrap();
                let served = table.iter().rev().find(|(k, _)| *k <= keep).map_or(0, |r| r.1);
                assert!(
                    served >= ctx + 65536,
                    "{ctx} : {keep} Gio ne servent que {served} jetons"
                );
                // Le calcul automatique garde environ 2 Gio.
                assert!(keep <= 1.3, "{ctx} : {keep}");
                // Sans M5_KV, une réserve imposée remet le cache sur les cartes.
                assert_eq!(get("M5_KV"), Some("ram"));
                let pool: u32 = get("M5_KV_RAM_TOKENS").unwrap().parse().unwrap();
                assert!(pool >= ctx + 57344 + 65536, "{pool}");
            }
        }
    }
    #[test]
    fn structured_tool() {
        let mut msg = json!({"tool_calls":[{"function":{"name":"get_weather","arguments":"{\"city\":\"Paris\"}"}}]});
        assert!(valid_call(&msg));
        msg["tool_calls"][0]["function"]["arguments"] = json!("{}");
        assert!(!valid_call(&msg));
        assert!(!valid_call(&json!({"content":"get_weather(Paris)"})));
    }
}
