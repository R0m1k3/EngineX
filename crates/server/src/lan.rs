//! Réseau local coupé aux sandboxes (Paramètres → Sessions). Le relais Docker
//! fait la coupure (`enginex_dockergate::lan`) ; EngineX la demande et donne
//! les adresses à garder : celles de l'utilisateur, et celles qu'il a déjà
//! réglées pour ses sessions (`/v1`, serveurs MCP, adresses du coffre).

use std::{
    net::{Ipv4Addr, SocketAddrV4},
    time::Duration,
};

use enginex_dockergate::lan::Allowed;
use reqwest::{StatusCode, Url};
use serde_json::{Value, json};

use crate::{
    config::SandboxBackend,
    error::ApiError,
    feed::{self, Note},
    mcp_servers::Server,
    state::AppState,
    system::{set_setting, setting},
};

const CUT: &str = "sandbox.lan_cut";
const ALLOW: &str = "sandbox.lan_allow";
/// Note déjà mise dans le fil : le relais ne coupe pas.
const TOLD: &str = "sandbox.lan_told";
const ALLOW_MAX: usize = 64;

/// Consigne du modèle quand la coupure est faite.
pub const INSTRUCTIONS: &str = "Internet est ouvert dans la sandbox, le réseau local (192.168.…, 10.…, la machine \
hôte) est coupé, sauf les adresses permises par Michael. Si une de ces adresses échoue aussitôt (« Couldn't connect \
to server », « Operation not permitted », EPERM), n'insiste pas et ne contourne pas : demande-lui de l'ajouter dans \
Paramètres → Sessions → Adresses permises.";

/// Le réglage : coupé, sauf choix contraire.
pub async fn wanted(state: &AppState) -> bool {
    setting(state, CUT).await.ok().flatten().as_deref() != Some("0")
}

/// Adresses permises par l'utilisateur.
pub async fn allowed(state: &AppState) -> Vec<String> {
    let list = setting(state, ALLOW).await.ok().flatten().unwrap_or_default();
    list.lines().map(String::from).collect()
}

/// Liste saisie, contrôlée avant d'être gardée : espaces, vides et doublons retirés.
pub fn parse(list: &[String]) -> Result<Vec<String>, ApiError> {
    let mut out: Vec<String> = Vec::new();
    for a in list.iter().map(|a| a.trim()).filter(|a| !a.is_empty()) {
        a.parse::<Allowed>().map_err(ApiError::Invalid)?;
        if !out.iter().any(|x| x == a) {
            out.push(a.into());
        }
    }
    if out.len() > ALLOW_MAX {
        return Err(ApiError::Invalid(format!("{ALLOW_MAX} adresses permises au plus")));
    }
    Ok(out)
}

pub async fn save(state: &AppState, cut: Option<bool>, allow: Option<&[String]>) -> Result<(), ApiError> {
    if let Some(on) = cut {
        set_setting(state, CUT, Some(if on { "1" } else { "0" })).await?;
    }
    if let Some(a) = allow {
        set_setting(state, ALLOW, Some(&a.join("\n"))).await?;
    }
    Ok(())
}

/// `postgres://moi:secret@nas.lan/base` → `nas.lan:5432`. `None` : pas une
/// adresse (un mot de passe, un jeton), jamais transmise ni résolue.
fn address(value: &str) -> Option<String> {
    let v = value.trim();
    if v.parse::<Ipv4Addr>().is_ok() || v.parse::<SocketAddrV4>().is_ok() {
        return Some(v.into());
    }
    let url = Url::parse(v).ok()?;
    let port = url.port_or_known_default().or(match url.scheme() {
        "postgres" | "postgresql" => Some(5432),
        "mysql" | "mariadb" => Some(3306),
        "redis" | "rediss" => Some(6379),
        "mongodb" => Some(27017),
        "amqp" => Some(5672),
        "mqtt" => Some(1883),
        _ => None,
    })?;
    let a = format!("{}:{port}", url.host_str()?);
    a.parse::<Allowed>().is_ok().then_some(a)
}

/// Adresses à garder pour une sandbox ; `None` : réseau local ouvert (réglage).
pub async fn plan(state: &AppState, secrets: &[(String, String)], servers: &[Server]) -> Option<Vec<String>> {
    if !wanted(state).await {
        return None;
    }
    let mut out = allowed(state).await;
    let cfg = &state.config().sandbox;
    if cfg.host_gateway {
        // EngineX hors de Docker (développement, CI) : il joint la sandbox par l'hôte.
        out.push(enginex_dockergate::lan::GATEWAY.into());
    }
    let api = &cfg.api_url;
    let mcp = servers.iter().flat_map(|s| s.url.iter().chain(&s.args));
    for v in std::iter::once(api).chain(mcp).chain(secrets.iter().map(|(_, v)| v)) {
        if let Some(a) = address(v)
            && !out.contains(&a)
        {
            out.push(a);
        }
    }
    Some(out)
}

/// Le relais Docker sait-il couper ? `None` : pas de Docker, ou relais
/// injoignable (Docker l'est alors aussi, et le dit).
async fn relay(state: &AppState) -> Option<Result<(), String>> {
    let cfg = &state.config().sandbox;
    if cfg.backend != SandboxBackend::Docker {
        return None;
    }
    let Some(host) = cfg.docker_host.strip_prefix("tcp://") else {
        return Some(Err("EngineX parle à Docker sans le relais filtrant".into()));
    };
    let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(5));
    let res = client
        .build()
        .ok()?
        .get(format!("http://{host}/enginex/cut"))
        .send()
        .await;
    let res = res.ok()?;
    Some(match res.status() {
        StatusCode::OK => Ok(()),
        // Relais d'avant : la question n'est pas dans sa liste.
        StatusCode::FORBIDDEN => Err(
            "le relais Docker est trop ancien, mettez à jour le conteneur docker-proxy (même image qu’EngineX)".into(),
        ),
        _ => {
            let v: Value = res.json().await.unwrap_or_default();
            let why = v["message"].as_str().unwrap_or("le relais Docker a échoué");
            Err(why.trim_start_matches("dockergate : ").into())
        }
    })
}

/// La coupure sera-t-elle faite ? Sinon une note du fil le dit, une seule fois.
pub async fn relay_cuts(state: &AppState) -> bool {
    let told = setting(state, TOLD).await.ok().flatten().is_some();
    match relay(state).await {
        Some(Ok(())) => {
            if told {
                let _ = set_setting(state, TOLD, None).await;
            }
            true
        }
        Some(Err(e)) => {
            if !told {
                let _ = set_setting(state, TOLD, Some("1")).await;
                let note = Note::new("app", "warning", "Réseau local encore ouvert aux sessions")
                    .body(format!("Le réglage demande de le couper, mais {e}."))
                    .link("#settings/sessions");
                feed::emit(state, note);
            }
            false
        }
        None => false,
    }
}

/// État pour Paramètres → Sessions.
pub async fn status(state: &AppState) -> Value {
    let relay = match wanted(state).await {
        true => relay(state).await,
        false => None,
    };
    let error = relay.as_ref().and_then(|r| r.as_ref().err());
    json!({"cut": matches!(relay, Some(Ok(()))), "error": error})
}
