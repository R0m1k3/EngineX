//! Serveurs MCP ajoutés dans Paramètres → MCP. Chacun devient une section
//! `[mcp_servers.<nom>]` du `config.toml` de Codex, écrit au démarrage de
//! chaque sandbox (une sandbox déjà lancée garde sa liste).
//!
//! Deux formes, vérifiées sur Codex 0.170 (`codex mcp list --json`) :
//! - URL (HTTP « streamable ») : jeton lu dans la variable `bearer_token_env_var` ;
//! - commande (stdio), lancée dans la sandbox : Codex ne lui passe qu'un
//!   environnement minimal, plus les variables nommées dans `env_vars`.
//!
//! Les valeurs des jetons restent au coffre ; elles arrivent déjà dans
//! l'environnement de la sandbox (`vault::env_for`), on n'écrit que leurs noms.

use std::{collections::HashMap, sync::Mutex, time::Duration};

use axum::{
    Json,
    extract::{Path as UrlPath, State},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    error::{ApiError, ApiJson},
    state::{AppState, now},
    vault,
};

const ARGS_MAX: usize = 32;
const ARG_LEN: usize = 1024;
const ENV_MAX: usize = 16;
/// Démarrage d'une commande : `npx -y` / `uvx` téléchargent le paquet la
/// première fois (10 s par défaut chez Codex).
const STARTUP_SEC: u32 = 60;

/// Nom = clé TOML et préfixe des outils (`mcp__<nom>__…`) : minuscules,
/// chiffres, `_` et `-`. `enginex` est le MCP intégré.
pub fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 32
        && n != "enginex"
        && n.chars()
            .enumerate()
            .all(|(i, c)| c.is_ascii_lowercase() || c.is_ascii_digit() || (i > 0 && (c == '_' || c == '-')))
}

fn valid_url(u: &str) -> bool {
    u.len() <= 2048
        && (u.starts_with("http://") || u.starts_with("https://"))
        && reqwest::Url::parse(u).is_ok_and(|p| p.host_str().is_some())
        && !u.chars().any(char::is_control)
}

fn clean(s: &str, max: usize) -> Option<String> {
    let s = s.trim();
    (!s.is_empty() && s.len() <= max && !s.chars().any(char::is_control)).then(|| s.to_string())
}

#[derive(Debug, Clone, PartialEq)]
pub struct Server {
    pub name: String,
    pub url: Option<String>,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub token_env: Option<String>,
    pub env_vars: Vec<String>,
}

fn toml_str(s: &str) -> String {
    serde_json::to_string(s).expect("chaîne")
}

fn toml_list(v: &[String]) -> String {
    let items: Vec<String> = v.iter().map(|s| toml_str(s)).collect();
    format!("[{}]", items.join(", "))
}

/// Sections TOML des serveurs donnés (approbation automatique, comme le MCP
/// intégré : sinon chaque appel attend un accord).
pub fn render(servers: &[Server]) -> String {
    let mut out = String::new();
    for s in servers {
        out.push_str(&format!("\n[mcp_servers.{}]\n", toml_str(&s.name)));
        if let Some(url) = &s.url {
            out.push_str(&format!("url = {}\n", toml_str(url)));
            if let Some(t) = &s.token_env {
                out.push_str(&format!("bearer_token_env_var = {}\n", toml_str(t)));
            }
        } else if let Some(cmd) = &s.command {
            out.push_str(&format!("command = {}\n", toml_str(cmd)));
            out.push_str(&format!("args = {}\n", toml_list(&s.args)));
            if !s.env_vars.is_empty() {
                out.push_str(&format!("env_vars = {}\n", toml_list(&s.env_vars)));
            }
            out.push_str(&format!("startup_timeout_sec = {STARTUP_SEC}\n"));
        }
        out.push_str("default_tools_approval_mode = \"approve\"\n");
    }
    out
}

type Row = (
    i64,
    String,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
    String,
    bool,
    i64,
    i64,
);

const SELECT: &str =
    "SELECT id, name, url, command, args, token_env, env_vars, enabled, created_at, updated_at FROM mcp_servers";

fn list_of(s: &str) -> Vec<String> {
    serde_json::from_str(s).unwrap_or_default()
}

/// Une option et sa valeur sur la même ligne (« -y paquet ») sont deux
/// arguments : collés, `npx` ouvre un shell vide. Une ligne qui n'est pas une
/// option garde ses espaces.
fn split_option(line: String) -> Vec<String> {
    let first = line.split_whitespace().next().unwrap_or_default();
    if !line.starts_with('-') || first == line || first.contains('=') {
        return vec![line];
    }
    shlex::split(&line).unwrap_or_else(|| line.split_whitespace().map(String::from).collect())
}

/// Dernier démarrage d'un serveur dans une sandbox, annoncé par Codex.
#[derive(Clone, Serialize)]
pub struct Start {
    /// `ready`, `failed` ou `cancelled` ; `starting` : pas prêt à temps.
    status: String,
    ms: u64,
    error: Option<String>,
    at: i64,
}

/// Par nom de serveur, depuis le démarrage d'EngineX.
pub type Starts = Mutex<HashMap<String, Start>>;

pub fn note_start(state: &AppState, name: &str, status: &str, took: Duration, error: Option<&str>) {
    let start = Start {
        status: status.into(),
        ms: took.as_millis() as u64,
        error: error
            .and_then(|e| e.split("MCP startup failed: ").last())
            .map(|e| e.chars().take(300).collect()),
        at: now(),
    };
    let mut all = state.0.mcp_starts.lock().expect("verrou");
    all.insert(name.into(), start);
}

/// Le serveur vaut-il l'attente ? Oui s'il n'a jamais servi, ou s'il était prêt
/// dans ce délai la dernière fois.
pub fn worth_waiting(state: &AppState, name: &str, limit: Duration) -> bool {
    let all = state.0.mcp_starts.lock().expect("verrou");
    all.get(name)
        .is_none_or(|s| s.status == "ready" && u128::from(s.ms) <= limit.as_millis())
}

fn server(r: &Row) -> Server {
    Server {
        name: r.1.clone(),
        url: r.2.clone(),
        command: r.3.clone(),
        args: list_of(&r.4).into_iter().flat_map(split_option).collect(),
        token_env: r.5.clone(),
        env_vars: list_of(&r.6),
    }
}

/// Serveurs actifs, pour le `config.toml` d'une sandbox.
pub async fn enabled(state: &AppState) -> Result<Vec<Server>, sqlx::Error> {
    let rows: Vec<Row> = sqlx::query_as(&format!("{SELECT} WHERE enabled = 1 ORDER BY name"))
        .fetch_all(state.db())
        .await?;
    Ok(rows.iter().map(server).collect())
}

// ---- Routes ----

pub async fn list(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let rows: Vec<Row> = sqlx::query_as(&format!("{SELECT} ORDER BY name"))
        .fetch_all(state.db())
        .await?;
    let starts = state.0.mcp_starts.lock().expect("verrou").clone();
    let servers: Vec<Value> = rows
        .iter()
        .map(|r| {
            let s = server(r);
            json!({
                "id": r.0, "name": s.name, "url": s.url, "command": s.command, "args": s.args,
                "token_env": s.token_env, "env_vars": s.env_vars, "enabled": r.7,
                "created_at": r.8, "updated_at": r.9, "last": starts.get(&r.1),
            })
        })
        .collect();
    Ok(Json(json!({ "servers": servers })))
}

#[derive(Deserialize)]
pub struct Body {
    name: String,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    token_env: Option<String>,
    #[serde(default)]
    env_vars: Vec<String>,
    #[serde(default = "yes")]
    enabled: bool,
}

fn yes() -> bool {
    true
}

/// Vérifie et normalise un serveur reçu.
fn check(b: Body) -> Result<(Server, bool), ApiError> {
    let name = b.name.trim().to_string();
    if !valid_name(&name) {
        return Err(ApiError::InvalidName);
    }
    let url = b.url.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let command = b.command.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let token_env = b.token_env.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if token_env.is_some_and(|t| !vault::valid_name(t)) {
        return Err(ApiError::BadRequest);
    }
    let server = match (url, command) {
        (Some(u), None) => {
            if !valid_url(u) {
                return Err(ApiError::BadRequest);
            }
            Server {
                name,
                url: Some(u.to_string()),
                command: None,
                args: Vec::new(),
                token_env: token_env.map(String::from),
                env_vars: Vec::new(),
            }
        }
        (None, Some(c)) => {
            let command = clean(c, 512).ok_or(ApiError::BadRequest)?;
            let args: Vec<String> = b
                .args
                .iter()
                .map(|a| a.trim())
                .filter(|a| !a.is_empty())
                .map(|a| clean(a, ARG_LEN).ok_or(ApiError::BadRequest))
                .collect::<Result<_, _>>()?;
            let mut env_vars: Vec<String> = b.env_vars.iter().map(|e| e.trim().to_string()).collect();
            env_vars.retain(|e| !e.is_empty());
            env_vars.sort();
            env_vars.dedup();
            if args.len() > ARGS_MAX || env_vars.len() > ENV_MAX || !env_vars.iter().all(|e| vault::valid_name(e)) {
                return Err(ApiError::BadRequest);
            }
            Server {
                name,
                url: None,
                command: Some(command),
                args,
                token_env: None,
                env_vars,
            }
        }
        _ => return Err(ApiError::BadRequest),
    };
    Ok((server, b.enabled))
}

async fn write(state: &AppState, id: Option<i64>, b: Body) -> Result<i64, ApiError> {
    let (s, enabled) = check(b)?;
    let args = serde_json::to_string(&s.args)?;
    let env_vars = serde_json::to_string(&s.env_vars)?;
    let t = now();
    let res = match id {
        None => sqlx::query_scalar(
            "INSERT INTO mcp_servers (name, url, command, args, token_env, env_vars, enabled, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
        )
        .bind(&s.name)
        .bind(&s.url)
        .bind(&s.command)
        .bind(&args)
        .bind(&s.token_env)
        .bind(&env_vars)
        .bind(enabled)
        .bind(t)
        .bind(t)
        .fetch_one(state.db())
        .await,
        Some(id) => sqlx::query_scalar(
            "UPDATE mcp_servers SET name = ?, url = ?, command = ?, args = ?, token_env = ?, env_vars = ?, \
             enabled = ?, updated_at = ? WHERE id = ? RETURNING id",
        )
        .bind(&s.name)
        .bind(&s.url)
        .bind(&s.command)
        .bind(&args)
        .bind(&s.token_env)
        .bind(&env_vars)
        .bind(enabled)
        .bind(t)
        .bind(id)
        .fetch_optional(state.db())
        .await
        .and_then(|r| r.ok_or(sqlx::Error::RowNotFound)),
    };
    match res {
        Ok(id) => {
            tracing::info!("serveur MCP {} enregistré", s.name);
            // Autres réglages : son dernier démarrage ne dit plus rien.
            state.0.mcp_starts.lock().expect("verrou").remove(&s.name);
            Ok(id)
        }
        Err(sqlx::Error::RowNotFound) => Err(ApiError::NotFound),
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => Err(ApiError::NameTaken),
        Err(e) => Err(e.into()),
    }
}

pub async fn create(State(state): State<AppState>, ApiJson(b): ApiJson<Body>) -> Result<Json<Value>, ApiError> {
    let id = write(&state, None, b).await?;
    Ok(Json(json!({ "id": id })))
}

pub async fn update(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<i64>,
    ApiJson(b): ApiJson<Body>,
) -> Result<Json<Value>, ApiError> {
    write(&state, Some(id), b).await?;
    Ok(Json(json!({ "id": id })))
}

pub async fn delete(State(state): State<AppState>, UrlPath(id): UrlPath<i64>) -> Result<Json<Value>, ApiError> {
    let done = sqlx::query("DELETE FROM mcp_servers WHERE id = ?")
        .bind(id)
        .execute(state.db())
        .await?;
    if done.rows_affected() == 0 {
        return Err(ApiError::NotFound);
    }
    Ok(Json(json!({ "ok": true })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(v: Value) -> Body {
        serde_json::from_value(v).expect("corps")
    }

    #[test]
    fn names() {
        assert!(valid_name("github"));
        assert!(valid_name("my-docs_2"));
        assert!(!valid_name("enginex"));
        assert!(!valid_name("GitHub"));
        assert!(!valid_name("-x"));
        assert!(!valid_name("a b"));
        assert!(!valid_name(""));
    }

    #[test]
    fn url_xor_command() {
        assert!(check(body(json!({"name": "a"}))).is_err());
        assert!(check(body(json!({"name": "a", "url": "https://x/mcp", "command": "npx"}))).is_err());
        assert!(check(body(json!({"name": "a", "url": "ftp://x"}))).is_err());
        assert!(
            check(body(
                json!({"name": "a", "url": "https://x/mcp", "token_env": "bad name"})
            ))
            .is_err()
        );
        assert!(
            check(body(
                json!({"name": "a", "command": "npx", "env_vars": ["ENGINEX_API_KEY"]})
            ))
            .is_err()
        );
        let (s, on) = check(body(
            json!({"name": "a", "command": " npx ", "args": ["-y", " ", "pkg"]}),
        ))
        .unwrap();
        assert!(on);
        assert_eq!(s.command.as_deref(), Some("npx"));
        assert_eq!(s.args, vec!["-y", "pkg"]);
    }

    /// « -y paquet » sur une ligne : `npx` ouvrirait un shell vide au lieu du paquet.
    #[test]
    fn an_option_and_its_value_on_one_line_are_two_arguments() {
        let read = |args: Value| {
            let row = (
                1,
                "a".into(),
                None,
                Some("npx".into()),
                args.to_string(),
                None,
                "[]".into(),
                true,
                0,
                0,
            );
            server(&row).args
        };
        assert_eq!(
            read(json!(["-y threenative-asset-mcp"])),
            ["-y", "threenative-asset-mcp"]
        );
        assert_eq!(
            read(json!(["-y paquet --header \"Authorization: Bearer x\""])),
            ["-y", "paquet", "--header", "Authorization: Bearer x"]
        );
        // Une valeur seule sur sa ligne garde ses espaces.
        let kept = [
            "-c",
            "exec serveur --port 1",
            "--titre=Mes notes",
            "Authorization: Bearer x",
        ];
        assert_eq!(read(json!(kept)), kept);
    }

    #[test]
    fn toml_is_what_codex_reads() {
        let t = render(&[
            Server {
                name: "docs".into(),
                url: Some("https://example.com/mcp".into()),
                command: None,
                args: vec![],
                token_env: Some("DOCS_TOKEN".into()),
                env_vars: vec![],
            },
            Server {
                name: "files-x".into(),
                url: None,
                command: Some("npx".into()),
                args: vec!["-y".into(), "pkg \"quoted\"".into()],
                token_env: None,
                env_vars: vec!["GITHUB_TOKEN".into()],
            },
        ]);
        let v: toml::Value = toml::from_str(&t).expect("TOML valide");
        let d = &v["mcp_servers"]["docs"];
        assert_eq!(d["url"].as_str(), Some("https://example.com/mcp"));
        assert_eq!(d["bearer_token_env_var"].as_str(), Some("DOCS_TOKEN"));
        assert_eq!(d["default_tools_approval_mode"].as_str(), Some("approve"));
        let f = &v["mcp_servers"]["files-x"];
        assert_eq!(f["command"].as_str(), Some("npx"));
        assert_eq!(f["args"][1].as_str(), Some("pkg \"quoted\""));
        assert_eq!(f["env_vars"][0].as_str(), Some("GITHUB_TOKEN"));
        assert_eq!(f["startup_timeout_sec"].as_integer(), Some(60));
    }
}

#[cfg(test)]
mod codex_check {
    /// Écrit la config complète dans $MCP_TOML_OUT (essai à la main avec
    /// `codex mcp list --json`) et vérifie qu'elle reste un TOML valide.
    #[test]
    fn full_config_parses() {
        let mut t = crate::codex_config::render("qwen", 65536, 0, "http://x/v1", Some("http://m/mcp"), true);
        t.push_str(&super::render(&[super::Server {
            name: "everything".into(),
            url: None,
            command: Some("npx".into()),
            args: vec!["-y".into(), "@modelcontextprotocol/server-everything".into()],
            token_env: None,
            env_vars: vec!["A_TOKEN".into()],
        }]));
        let v: toml::Value = toml::from_str(&t).expect("TOML valide");
        assert!(v["mcp_servers"]["enginex"]["url"].is_str());
        assert!(v["mcp_servers"]["everything"]["command"].is_str());
        if let Ok(p) = std::env::var("MCP_TOML_OUT") {
            std::fs::write(p, t).unwrap();
        }
    }
}
