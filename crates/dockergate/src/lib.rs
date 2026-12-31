//! Relais filtrant devant le socket Docker.
//!
//! EngineX crée ses sandboxes par l'API Docker. Un accès direct au socket (ou
//! un proxy qui laisse passer `POST /containers/create`) vaut root sur
//! l'hôte : un conteneur privilégié, ou qui monte `/`, suffit. Ce relais est
//! le seul à monter le socket ; il ne laisse passer que les appels qu'EngineX
//! fait vraiment, et relit en entier chaque création de conteneur
//! ([`policy::Policy`]). Si EngineX est compromis, il ne peut toujours créer
//! que des sandboxes.
//!
//! Limite : le relais ne voit pas le disque de l'hôte. Il contrôle le chemin
//! d'un montage, pas un lien qu'EngineX aurait lui-même posé dans son dossier
//! de données : Docker le suivrait, et la sandbox verrait un autre dossier de
//! l'hôte avec les droits de l'uid 1000. (Une sandbox ne peut pas s'en servir
//! contre EngineX : `enginex_sandbox::sources`.)
//!
//! Lancé par `enginex dockergate` (même image qu'EngineX).

pub mod lan;
pub mod netcut;
pub mod policy;

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{Request, State},
    http::{HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde_json::{Value, json};
use tokio::net::UnixStream;

use policy::Policy;

/// Corps d'une requête au plus (une création de conteneur fait quelques Kio).
const BODY_MAX: usize = 1 << 20;

#[derive(Clone, Debug)]
pub struct Config {
    pub bind: SocketAddr,
    pub socket: PathBuf,
    /// Dossier de données d'EngineX vu par l'hôte (`ENGINEX_HOST_DATA`) ;
    /// sinon lu dans les montages du conteneur d'EngineX.
    pub host_data: Option<PathBuf>,
    /// Nom du conteneur d'EngineX (`ENGINEX_GATE_APP`).
    pub app: String,
    /// Point de montage des données dans ce conteneur (`ENGINEX_DATA`).
    pub data_dest: String,
    pub images: Vec<String>,
    pub networks: Vec<String>,
    /// Image du relais, pour le conteneur qui coupe le réseau local
    /// (`ENGINEX_GATE_IMAGE`) ; sinon lue dans son propre conteneur.
    pub image: Option<String>,
    /// Durée au plus de la coupure du réseau local (0,3 s d'habitude).
    pub cut_limit: Duration,
}

impl Config {
    /// Mêmes variables qu'EngineX quand elles existent : on les règle une fois.
    pub fn from_env() -> anyhow::Result<Self> {
        let var = |k: &str, d: &str| {
            std::env::var(k)
                .ok()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| d.into())
        };
        let bind = var("ENGINEX_GATE_BIND", "0.0.0.0:2375");
        let list = |s: String| -> Vec<String> {
            s.split(',')
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect()
        };
        Ok(Self {
            bind: bind
                .parse()
                .map_err(|e| anyhow::anyhow!("ENGINEX_GATE_BIND invalide ({bind}) : {e}"))?,
            socket: var("ENGINEX_GATE_SOCKET", "/var/run/docker.sock").into(),
            host_data: std::env::var("ENGINEX_HOST_DATA")
                .ok()
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            app: var("ENGINEX_GATE_APP", "enginex"),
            data_dest: var("ENGINEX_DATA", "/data"),
            images: list(var("ENGINEX_DEVBOX_IMAGE", "ghcr.io/r0m1k3/enginex-devbox:latest")),
            networks: list(var("ENGINEX_SANDBOX_NETWORK", "enginex-sandbox")),
            image: std::env::var("ENGINEX_GATE_IMAGE").ok().filter(|v| !v.is_empty()),
            cut_limit: Duration::from_secs(30),
        })
    }
}

struct Gate {
    cfg: Config,
    policy: tokio::sync::Mutex<Option<Arc<Policy>>>,
}

fn deny(status: StatusCode, msg: &str) -> Response {
    // Format des erreurs de Docker : le client affiche `message`.
    let mut r = (status, json!({ "message": format!("dockergate : {msg}") }).to_string()).into_response();
    r.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    r
}

/// Une requête au socket Docker ; la réponse est rendue en flux.
async fn docker(
    socket: &std::path::Path,
    req: hyper::Request<Full<Bytes>>,
) -> Result<hyper::Response<hyper::body::Incoming>, String> {
    let stream = UnixStream::connect(socket)
        .await
        .map_err(|e| format!("socket Docker injoignable ({}) : {e}", socket.display()))?;
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|e| format!("socket Docker : {e}"))?;
    // La connexion vit tant que la réponse est lue (journaux, attente).
    tokio::spawn(async move {
        let _ = conn.await;
    });
    sender.send_request(req).await.map_err(|e| format!("Docker : {e}"))
}

impl Gate {
    /// Un appel du relais lui-même ; en cas de refus, le message de Docker.
    async fn ask(&self, method: Method, path: &str, body: Option<Value>) -> Result<Bytes, String> {
        let body = body.map(|v| v.to_string()).unwrap_or_default();
        let req = hyper::Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "docker")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Full::new(body.into()))
            .map_err(|e| e.to_string())?;
        let res = docker(&self.cfg.socket, req).await?;
        let status = res.status();
        let body = res.into_body().collect().await.map_err(|e| e.to_string())?.to_bytes();
        if status.is_success() {
            return Ok(body);
        }
        let v: Value = serde_json::from_slice(&body).unwrap_or_default();
        Err(v["message"].as_str().map_or(status.to_string(), String::from))
    }

    async fn inspect(&self, id: &str) -> Result<Value, String> {
        let body = self.ask(Method::GET, &format!("/containers/{id}/json"), None).await;
        let body = body.map_err(|e| format!("conteneur « {id} » introuvable ({e})"))?;
        serde_json::from_slice(&body).map_err(|e| format!("inspection illisible : {e}"))
    }

    /// Image du relais : celle de son conteneur, nommé par le hostname.
    async fn own_image(&self) -> Result<String, String> {
        if let Some(i) = &self.cfg.image {
            return Ok(i.clone());
        }
        let name = std::fs::read_to_string("/etc/hostname").unwrap_or_default();
        let own = self.inspect(name.trim()).await;
        own.ok()
            .and_then(|v| v["Image"].as_str().map(String::from))
            .ok_or_else(|| "image du relais inconnue : indiquez ENGINEX_GATE_IMAGE".into())
    }

    /// Où une sandbox joint EngineX sur le réseau `net` : partout si c'est un
    /// pont de Docker, qui ne porte que des conteneurs. Un réseau macvlan ou
    /// ipvlan est celui de la maison : seulement à l'adresse qu'EngineX y a.
    async fn enginex_on(&self, net: &str) -> Result<Option<String>, String> {
        let found = self.ask(Method::GET, &format!("/networks/{net}"), None).await;
        let found = found.map_err(|e| format!("réseau « {net} » introuvable ({e})"))?;
        let found: Value = serde_json::from_slice(&found).unwrap_or_default();
        if found["Driver"] == "bridge" {
            return Ok(Some(lan::NEAR.into()));
        }
        let app = self.inspect(&self.cfg.app).await.unwrap_or_default();
        let ip = app["NetworkSettings"]["Networks"][net]["IPAddress"].as_str();
        Ok(ip.filter(|a| !a.is_empty()).map(String::from))
    }

    /// Démarre une sandbox. Si ses étiquettes le demandent, la réponse ne part
    /// qu'une fois son réseau local coupé ; après un échec elle est arrêtée,
    /// elle ne reste jamais ouverte sans qu'on le sache.
    async fn start_sandbox(&self, name: &str, start: hyper::Request<Full<Bytes>>) -> Result<Response, String> {
        let sandbox = self.inspect(name).await?;
        let cut = match lan::asked(&sandbox["Config"]["Labels"])? {
            Some(mut allow) => {
                let net = sandbox["HostConfig"]["NetworkMode"].as_str().unwrap_or("none");
                allow.extend(self.enginex_on(net).await?);
                let id = sandbox["Id"].as_str().unwrap_or(name);
                Some(lan::cut_spec(&self.own_image().await?, id, &allow))
            }
            None => None,
        };
        let res = docker(&self.cfg.socket, start).await?.map(Body::new).into_response();
        let Some(spec) = cut.filter(|_| res.status().is_success()) else {
            return Ok(res);
        };
        let cutter = name.replacen("-sbx-", "-cut-", 1);
        let cut = tokio::time::timeout(self.cfg.cut_limit, self.cut_lan(name, &cutter, spec)).await;
        let cut = cut.unwrap_or_else(|_| Err("délai dépassé".into()));
        // Arrêtée d'elle-même : son journal dit pourquoi, EngineX le lira.
        let left_open = cut.is_err() && !self.inspect(name).await.is_ok_and(|v| v["State"]["Running"] == false);
        if left_open {
            let _ = self.ask(Method::POST, &format!("/containers/{name}/kill"), None).await;
        }
        self.remove(&cutter).await;
        match cut {
            Err(e) if left_open => Err(format!(
                "réseau local non coupé, sandbox arrêtée (Paramètres → Sessions → Réseau local) : {e}"
            )),
            _ => Ok(res),
        }
    }

    /// Lance `cutter`, le conteneur qui coupe, et attend sa fin.
    async fn cut_lan(&self, sandbox: &str, cutter: &str, spec: Value) -> Result<(), String> {
        // Laissé par un arrêt brutal du relais.
        self.remove(cutter).await;
        let create = format!("/containers/create?name={cutter}");
        self.ask(Method::POST, &create, Some(spec)).await?;
        let call = async |method, what: &str| self.ask(method, &format!("/containers/{cutter}/{what}"), None).await;
        call(Method::POST, "start").await?;
        let end = call(Method::POST, "wait").await?;
        let end: Value = serde_json::from_slice(&end).unwrap_or_default();
        let log = call(Method::GET, "logs?stdout=true&stderr=true").await?;
        let log = String::from_utf8_lossy(&log).trim().to_string();
        if end["StatusCode"] != 0 {
            return Err(format!("code {}, {log}", end["StatusCode"]));
        }
        if !log.is_empty() {
            tracing::warn!("{sandbox} : {log}");
        }
        Ok(())
    }

    /// Supprime un conteneur, même en marche ; absent, c'est déjà fait.
    async fn remove(&self, name: &str) {
        let _ = self
            .ask(Method::DELETE, &format!("/containers/{name}?force=true"), None)
            .await;
    }

    async fn build_policy(&self) -> Result<Policy, String> {
        let app = self.inspect(&self.cfg.app).await;
        let mut app_ids = vec![self.cfg.app.clone()];
        if let Ok(v) = &app {
            for id in [v["Id"].as_str(), v["Config"]["Hostname"].as_str()]
                .into_iter()
                .flatten()
            {
                app_ids.push(id.to_string());
            }
        }
        let host_data = match (&self.cfg.host_data, &app) {
            (Some(p), _) => p.clone(),
            (None, Ok(v)) => v["Mounts"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|m| m["Destination"] == self.cfg.data_dest.as_str())
                .and_then(|m| m["Source"].as_str())
                .map(PathBuf::from)
                .ok_or_else(|| {
                    format!(
                        "aucun montage sur {} dans le conteneur « {} » : indiquez ENGINEX_HOST_DATA",
                        self.cfg.data_dest, self.cfg.app
                    )
                })?,
            (None, Err(e)) => return Err(format!("{e} : indiquez ENGINEX_HOST_DATA ou ENGINEX_GATE_APP")),
        };
        Ok(Policy {
            host_data,
            images: self.cfg.images.clone(),
            networks: self.cfg.networks.clone(),
            app_ids,
        })
    }

    /// La politique, relue si `refresh` (le conteneur d'EngineX a pu être
    /// recréé par une mise à jour : son identifiant a changé).
    async fn policy(&self, refresh: bool) -> Result<Arc<Policy>, String> {
        let mut slot = self.policy.lock().await;
        if !refresh && let Some(p) = slot.as_ref() {
            return Ok(p.clone());
        }
        let p = Arc::new(self.build_policy().await?);
        *slot = Some(p.clone());
        Ok(p)
    }
}

/// `a=1&b=x%20y` → table ; une clé donnée deux fois est refusée (Docker
/// prendrait la première, le contrôle la dernière).
fn parse_query(q: &str) -> Result<HashMap<String, String>, String> {
    let mut out = HashMap::new();
    for pair in q.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let dec = |s: &str| {
            percent_decode_str(&s.replace('+', " "))
                .decode_utf8()
                .map(|c| c.into_owned())
                .map_err(|_| "paramètre illisible".to_string())
        };
        if out.insert(dec(k)?, dec(v)?).is_some() {
            return Err(format!("paramètre donné deux fois : {k}"));
        }
    }
    Ok(out)
}

/// Caractères codés dans un paramètre : tous sauf ceux qui n'ont aucun sens dans une adresse.
const ENCODED: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');

/// L'inverse de [`parse_query`] : Docker reçoit les paramètres contrôlés, pas
/// le texte d'origine qu'il pourrait découper autrement.
fn write_query(q: &HashMap<String, String>) -> String {
    let enc = |s: &str| utf8_percent_encode(s, ENCODED).to_string();
    let sorted: BTreeMap<_, _> = q.iter().collect();
    let pairs: Vec<String> = sorted.iter().map(|(k, v)| format!("{}={}", enc(k), enc(v))).collect();
    pairs.join("&")
}

/// `/v1.47/containers/x/json` → `/containers/x/json`.
fn strip_version(path: &str) -> &str {
    let rest = path.strip_prefix("/v").unwrap_or("");
    match rest.split_once('/') {
        Some((v, tail)) if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit() || b == b'.') => {
            &path[path.len() - tail.len() - 1..]
        }
        _ => path,
    }
}

async fn handle(State(g): State<Arc<Gate>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let Ok(body) = axum::body::to_bytes(body, BODY_MAX).await else {
        return deny(StatusCode::PAYLOAD_TOO_LARGE, "corps trop gros");
    };
    let Ok(path) = percent_decode_str(parts.uri.path()).decode_utf8() else {
        return deny(StatusCode::BAD_REQUEST, "chemin illisible");
    };
    // Le chemin transmis à Docker est celui qui a été contrôlé : rien qui
    // puisse se lire autrement de l'autre côté.
    if !path
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'.' | b'-' | b':'))
    {
        return deny(StatusCode::FORBIDDEN, "chemin refusé");
    }
    let query = match parse_query(parts.uri.query().unwrap_or("")) {
        Ok(q) => q,
        Err(e) => return deny(StatusCode::BAD_REQUEST, &e),
    };
    let api = strip_version(&path);
    let method = parts.method.as_str();
    // Question d'EngineX au relais, pas à Docker : peut-il couper le réseau local ? 501 : cette
    // machine ne le permet pas. (Le premier relais à le faire répondait à `/enginex/lan` ; l'hôte
    // y restait joignable.)
    if (method, api) == ("GET", "/enginex/cut") {
        if let Err(e) = netcut::supported() {
            return deny(StatusCode::NOT_IMPLEMENTED, &e);
        }
        return match g.own_image().await {
            Ok(_) => axum::Json(json!({ "cut": true })).into_response(),
            Err(e) => deny(StatusCode::INTERNAL_SERVER_ERROR, &e),
        };
    }
    let mut policy = match g.policy(false).await {
        Ok(p) => p,
        Err(e) => return deny(StatusCode::SERVICE_UNAVAILABLE, &e),
    };
    let mut verdict = policy.check(method, api, &query, &body);
    if verdict.is_err() && method == "GET" && api.starts_with("/containers/") && api.ends_with("/json") {
        // EngineX s'inspecte par son hostname : relire le sien avant de refuser.
        if let Ok(p) = g.policy(true).await {
            policy = p;
            verdict = policy.check(method, api, &query, &body);
        }
    }
    let body = match verdict {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!("refusé : {method} {api} : {e}");
            return deny(StatusCode::FORBIDDEN, &e);
        }
    };
    let uri = match write_query(&query) {
        q if q.is_empty() => path.to_string(),
        q => format!("{path}?{q}"),
    };
    let mut out = hyper::Request::builder().method(parts.method.clone()).uri(uri);
    for (k, v) in &parts.headers {
        // Pas de reprise de connexion (attach, exec) : rien à transmettre.
        if !matches!(
            k.as_str(),
            "connection" | "upgrade" | "host" | "content-length" | "transfer-encoding"
        ) {
            out = out.header(k, v);
        }
    }
    let Ok(out) = out.header(header::HOST, "docker").body(Full::new(body.into())) else {
        return deny(StatusCode::BAD_REQUEST, "requête illisible");
    };
    if method == "POST"
        && let Some(name) = api.strip_prefix("/containers/").and_then(|a| a.strip_suffix("/start"))
    {
        // Tâche à part : elle va au bout même si EngineX s'arrête entre-temps.
        let (g, name) = (g.clone(), name.to_string());
        let started = tokio::spawn(async move { g.start_sandbox(&name, out).await }).await;
        return match started.unwrap_or_else(|e| Err(e.to_string())) {
            Ok(res) => res,
            Err(e) => {
                tracing::error!("{api} : {e}");
                deny(StatusCode::INTERNAL_SERVER_ERROR, &e)
            }
        };
    }
    match docker(&g.cfg.socket, out).await {
        Ok(res) => res.map(Body::new).into_response(),
        Err(e) => deny(StatusCode::BAD_GATEWAY, &e),
    }
}

pub fn router(cfg: Config) -> Router {
    let gate = Arc::new(Gate {
        cfg,
        policy: Default::default(),
    });
    Router::new().fallback(handle).with_state(gate)
}

pub async fn serve(cfg: Config) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(cfg.bind).await?;
    tracing::info!(
        "dockergate écoute sur {} (socket {}, images {:?}, réseaux {:?})",
        cfg.bind,
        cfg.socket.display(),
        cfg.images,
        cfg.networks
    );
    axum::serve(listener, router(cfg)).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_and_queries() {
        assert_eq!(strip_version("/v1.47/containers/json"), "/containers/json");
        assert_eq!(strip_version("/containers/json"), "/containers/json");
        assert_eq!(strip_version("/version"), "/version");
        assert_eq!(strip_version("/volumes/x"), "/volumes/x");
        let q = parse_query("name=enginex-sbx-1&filters=%7B%22label%22%3A%5B%22a%3Db%22%5D%7D").unwrap();
        assert_eq!(q["name"], "enginex-sbx-1");
        assert_eq!(q["filters"], r#"{"label":["a=b"]}"#);
        assert!(parse_query("name=enginex-sbx-1&name=autre").is_err());
        // Réécrits : mêmes paramètres, plus rien à découper autrement (`;`, `&`).
        let sent = write_query(&parse_query("name=enginex-sbx-1&t=a;b%26c+d").unwrap());
        assert_eq!(sent, "name=enginex-sbx-1&t=a%3Bb%26c%20d");
        assert_eq!(write_query(&parse_query("").unwrap()), "");
    }
}
