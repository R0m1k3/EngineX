//! Ce qu'EngineX a le droit de demander à Docker. Tout le reste est refusé :
//! la liste est fermée, une clé ou une route inconnue ne passe pas.
//!
//! Docker ne lit pas une requête comme nous (clé donnée deux fois : il
//! fusionne ; casse des clés : il l'ignore). [`Policy::check`] rend donc le
//! corps à transmettre, réécrit d'après ce qui a été contrôlé.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

/// Noms des conteneurs d'EngineX (`spec::container_name`, `helper_name`).
const NAME_PREFIXES: [&str; 2] = ["enginex-sbx-", "enginex-helper-"];
/// Utilisateur des sandboxes et des conteneurs d'aide. Comparé tel quel :
/// Docker lit `00` comme root.
const USER: &str = "1000:1000";
/// Clés permises à la racine de la création d'un conteneur.
const TOP_KEYS: [&str; 8] = [
    "Image",
    "User",
    "WorkingDir",
    "Cmd",
    "Env",
    "Labels",
    "HostConfig",
    "NetworkDisabled",
];
/// Clés permises dans `HostConfig` : celles que produit `enginex-sandbox`.
const HOST_KEYS: [&str; 13] = [
    "AutoRemove",
    "Binds",
    "CapDrop",
    "ExtraHosts",
    "Init",
    "Memory",
    "MemorySwap",
    "NanoCpus",
    "NetworkMode",
    "PidsLimit",
    "Privileged",
    "SecurityOpt",
    "Ulimits",
];

#[derive(Clone, Debug)]
pub struct Policy {
    /// Dossier de données d'EngineX vu par l'hôte : seuls ses sous-dossiers
    /// se montent dans un conteneur.
    pub host_data: PathBuf,
    /// Images permises (la devbox).
    pub images: Vec<String>,
    /// Réseaux permis (celui des sandboxes), en plus de `none`.
    pub networks: Vec<String>,
    /// Le conteneur d'EngineX lui-même (nom, identifiant, hostname) : il
    /// s'inspecte pour trouver son dossier de données.
    pub app_ids: Vec<String>,
}

fn name_ok(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Conteneur créé par EngineX (désigné par son nom, jamais par un identifiant).
pub fn sandbox_name(id: &str) -> bool {
    name_ok(id) && NAME_PREFIXES.iter().any(|p| id.starts_with(p) && id.len() > p.len())
}

fn no(msg: impl Into<String>) -> Result<(), String> {
    Err(msg.into())
}

/// Clés hors de `allowed`, même nulles : `"capdrop": null` efface `CapDrop`
/// du côté de Docker.
fn unknown_keys<'a>(v: &'a Value, allowed: &[&str]) -> Vec<&'a str> {
    v.as_object()
        .into_iter()
        .flatten()
        .map(|(k, _)| k.as_str())
        .filter(|k| !allowed.contains(k))
        .collect()
}

/// Les dossiers qu'EngineX monte, donnés sous le dossier de données. Rien
/// d'autre : la base, `master.key`, les sauvegardes, la mémoire et les jetons
/// des autres sessions sont à côté.
fn mountable(rel: &Path, rw: bool) -> bool {
    let parts: Option<Vec<&str>> = rel.components().map(|c| c.as_os_str().to_str()).collect();
    match parts.as_deref() {
        // Topic, ou dossier propre d'une session dans ce topic.
        Some(["workspace", "projects", _, "topics", _, ..]) => true,
        // Contrôle du dossier de l'hôte (`sandboxes::check_host_data`).
        Some(["workspace"]) => !rw,
        Some(["sessions", _, "codex" | "run" | "attachments" | "work"]) => true,
        Some(["cache" | "snapshots", _]) => true,
        _ => false,
    }
}

fn strings<'a>(v: &'a Value, what: &str) -> Result<Vec<&'a str>, String> {
    match v {
        Value::Null => Ok(Vec::new()),
        Value::Array(a) => a
            .iter()
            .map(|x| x.as_str().ok_or_else(|| format!("{what} : texte attendu")))
            .collect(),
        _ => Err(format!("{what} : liste attendue")),
    }
}

impl Policy {
    fn is_app(&self, id: &str) -> bool {
        name_ok(id)
            && self
                .app_ids
                .iter()
                .any(|a| a == id || (id.len() >= 12 && a.len() == 64 && a.starts_with(id)))
    }

    fn image_ok(&self, image: &str) -> bool {
        self.images.iter().any(|i| i == image)
    }

    /// `source` est-il, sur l'hôte, un dossier qu'EngineX monte ?
    fn bind_source_ok(&self, source: &str, rw: bool) -> bool {
        let p = Path::new(source);
        if !p.is_absolute()
            || !p
                .components()
                .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
        {
            return false;
        }
        p.strip_prefix(&self.host_data).is_ok_and(|rel| mountable(rel, rw))
    }

    /// Création d'un conteneur : le corps entier est contrôlé.
    pub fn check_create(&self, name: &str, body: &Value) -> Result<(), String> {
        if !sandbox_name(name) {
            return no(format!("nom de conteneur refusé : {name}"));
        }
        if !body.is_object() {
            return no("corps de création illisible");
        }
        let extra = unknown_keys(body, &TOP_KEYS);
        if !extra.is_empty() {
            return no(format!("réglages de conteneur refusés : {}", extra.join(", ")));
        }
        let image = body["Image"].as_str().unwrap_or("");
        if !self.image_ok(image) {
            return no(format!("image refusée : {image}"));
        }
        if body["User"] != USER {
            return no(format!("utilisateur refusé : {USER} est exigé"));
        }
        let h = &body["HostConfig"];
        if !h.is_object() {
            return no("HostConfig absent");
        }
        let extra = unknown_keys(h, &HOST_KEYS);
        if !extra.is_empty() {
            return no(format!("réglages d'hôte refusés : {}", extra.join(", ")));
        }
        if !matches!(h["Privileged"], Value::Null | Value::Bool(false)) {
            return no("conteneur privilégié refusé");
        }
        if !strings(&h["CapDrop"], "CapDrop")?.contains(&"ALL") {
            return no("CapDrop doit retirer toutes les capacités (ALL)");
        }
        let sec = strings(&h["SecurityOpt"], "SecurityOpt")?;
        if !sec.contains(&"no-new-privileges:true") || sec.iter().any(|s| *s != "no-new-privileges:true") {
            return no("SecurityOpt doit être exactement no-new-privileges:true");
        }
        let net = h["NetworkMode"].as_str().unwrap_or("");
        if net != "none" && !self.networks.iter().any(|n| n == net) {
            return no(format!("réseau refusé : {net}"));
        }
        for b in strings(&h["Binds"], "Binds")? {
            let parts: Vec<&str> = b.split(':').collect();
            let ok = parts.len() == 3
                && matches!(parts[2], "rw" | "ro")
                && self.bind_source_ok(parts[0], parts[2] == "rw")
                && parts[1].starts_with('/');
            if !ok {
                return no(format!("montage refusé : {b}"));
            }
        }
        for e in strings(&h["ExtraHosts"], "ExtraHosts")? {
            if e != "host.docker.internal:host-gateway" {
                return no(format!("hôte ajouté refusé : {e}"));
            }
        }
        Ok(())
    }

    /// Une requête de l'API Docker : `path` sans le préfixe de version, déjà
    /// décodé. Rend le corps à transmettre : l'objet contrôlé pour la création
    /// d'un conteneur, rien pour les autres appels (`start` acceptait autrefois
    /// un `HostConfig`).
    pub fn check(
        &self,
        method: &str,
        path: &str,
        query: &HashMap<String, String>,
        body: &[u8],
    ) -> Result<Vec<u8>, String> {
        let seg: Vec<&str> = path.trim_matches('/').split('/').collect();
        if (method, seg.as_slice()) == ("POST", &["containers", "create"]) {
            let v: Value = serde_json::from_slice(body).map_err(|_| "corps de création illisible".to_string())?;
            self.check_create(query.get("name").map(String::as_str).unwrap_or(""), &v)?;
            return serde_json::to_vec(&v).map_err(|e| e.to_string());
        }
        self.check_call(method, path, &seg, query).map(|()| Vec::new())
    }

    /// Les appels sans corps.
    fn check_call(
        &self,
        method: &str,
        path: &str,
        seg: &[&str],
        query: &HashMap<String, String>,
    ) -> Result<(), String> {
        match (method, seg) {
            ("GET" | "HEAD", ["_ping"]) | ("GET", ["version"]) => Ok(()),
            ("GET", ["containers", "json"]) => {
                // La liste de tous les conteneurs de l'hôte ne sort pas :
                // seulement ceux d'une instance d'EngineX.
                let f: Value =
                    serde_json::from_str(query.get("filters").map(String::as_str).unwrap_or("")).unwrap_or_default();
                let owned = strings(&f["label"], "filters")
                    .unwrap_or_default()
                    .iter()
                    .any(|l| l.starts_with("enginex.owner="));
                if owned {
                    Ok(())
                } else {
                    no("liste des conteneurs : filtre enginex.owner exigé")
                }
            }
            ("GET", ["containers", id, "json"]) if sandbox_name(id) || self.is_app(id) => Ok(()),
            ("GET", ["containers", id, "logs"]) if sandbox_name(id) => Ok(()),
            ("POST", ["containers", id, "start" | "stop" | "kill" | "wait"]) if sandbox_name(id) => Ok(()),
            ("DELETE", ["containers", id]) if sandbox_name(id) => Ok(()),
            ("POST", ["images", "create"]) => {
                let from = query.get("fromImage").map(String::as_str).unwrap_or("");
                let image = match query.get("tag").map(String::as_str).filter(|t| !t.is_empty()) {
                    Some(tag) if !from.rsplit('/').next().unwrap_or("").contains(':') => format!("{from}:{tag}"),
                    _ => from.to_string(),
                };
                let only_pull = query
                    .keys()
                    .all(|k| matches!(k.as_str(), "fromImage" | "tag" | "platform"));
                if only_pull && self.image_ok(&image) {
                    Ok(())
                } else {
                    no(format!("tirage d'image refusé : {image}"))
                }
            }
            ("GET", ["images", name @ .., "json"]) if self.image_ok(&name.join("/")) => Ok(()),
            _ => no(format!("appel Docker refusé : {method} {path}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn policy() -> Policy {
        Policy {
            host_data: "/mnt/user/appdata/enginex".into(),
            images: vec!["ghcr.io/r0m1k3/enginex-devbox:latest".into()],
            networks: vec!["enginex-sandbox".into()],
            app_ids: vec!["enginex".into(), "a".repeat(64), "aaaaaaaaaaaa".into()],
        }
    }

    fn fixture(name: &str) -> Value {
        let p = format!("{}/../sandbox/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
        serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
    }

    /// Les deux specs que produit `enginex-sandbox` passent telles quelles.
    #[test]
    fn real_specs_pass() {
        let p = policy();
        let sandbox = fixture("container-spec.json");
        p.check_create("enginex-sbx-01234567", &sandbox).unwrap();
        // Et la coupure du réseau local qu'elle demande est comprise.
        let allow = crate::lan::asked(&sandbox["Labels"]).unwrap().unwrap();
        assert_eq!(allow, ["192.168.1.20:5432", "nas.lan"]);
        p.check_create("enginex-helper-01234567-snap", &fixture("helper-spec.json"))
            .unwrap();
        // Contrôle du dossier de l'hôte : tout `workspace`, en lecture.
        let mut check = fixture("helper-spec.json");
        check["HostConfig"]["Binds"] = json!(["/mnt/user/appdata/enginex/workspace:/mnt/ws:ro"]);
        p.check_create("enginex-helper-host-che-ab12", &check).unwrap();
    }

    #[test]
    fn dangerous_creations_are_refused() {
        let p = policy();
        let base = fixture("container-spec.json");
        let with = |f: &dyn Fn(&mut Value)| {
            let mut v = base.clone();
            f(&mut v);
            p.check_create("enginex-sbx-01234567", &v)
        };
        type Tweak = Box<dyn Fn(&mut Value)>;
        let cases: Vec<(&str, Tweak)> = vec![
            ("privilégié", Box::new(|v| v["HostConfig"]["Privileged"] = json!(true))),
            (
                "capacité ajoutée",
                Box::new(|v| v["HostConfig"]["CapAdd"] = json!(["SYS_ADMIN"])),
            ),
            (
                "capacités gardées",
                Box::new(|v| v["HostConfig"]["CapDrop"] = json!([])),
            ),
            (
                "pid de l'hôte",
                Box::new(|v| v["HostConfig"]["PidMode"] = json!("host")),
            ),
            (
                "réseau de l'hôte",
                Box::new(|v| v["HostConfig"]["NetworkMode"] = json!("host")),
            ),
            (
                "réseau du proxy",
                Box::new(|v| v["HostConfig"]["NetworkMode"] = json!("enginex-docker")),
            ),
            (
                "réseau d'un conteneur",
                Box::new(|v| v["HostConfig"]["NetworkMode"] = json!("container:unraid")),
            ),
            (
                "périphérique",
                Box::new(|v| v["HostConfig"]["Devices"] = json!([{"PathOnHost": "/dev/sda"}])),
            ),
            (
                "GPU",
                Box::new(|v| v["HostConfig"]["DeviceRequests"] = json!([{"Count": -1}])),
            ),
            (
                "montage (Mounts)",
                Box::new(|v| v["HostConfig"]["Mounts"] = json!([{"Type": "bind", "Source": "/"}])),
            ),
            (
                "volumes d'un autre",
                Box::new(|v| v["HostConfig"]["VolumesFrom"] = json!(["unraid"])),
            ),
            (
                "seccomp coupé",
                Box::new(|v| v["HostConfig"]["SecurityOpt"] = json!(["seccomp=unconfined"])),
            ),
            (
                "seccomp coupé en plus",
                Box::new(|v| v["HostConfig"]["SecurityOpt"] = json!(["no-new-privileges:true", "seccomp=unconfined"])),
            ),
            (
                "racine de l'hôte",
                Box::new(|v| v["HostConfig"]["Binds"] = json!(["/:/host:rw"])),
            ),
            (
                "socket Docker",
                Box::new(|v| v["HostConfig"]["Binds"] = json!(["/var/run/docker.sock:/d.sock:rw"])),
            ),
            (
                "tout le dossier de données",
                Box::new(|v| v["HostConfig"]["Binds"] = json!(["/mnt/user/appdata/enginex:/d:ro"])),
            ),
            (
                "clé du coffre",
                Box::new(|v| v["HostConfig"]["Binds"] = json!(["/mnt/user/appdata/enginex/master.key:/k:ro"])),
            ),
            (
                "toutes les sessions",
                Box::new(|v| v["HostConfig"]["Binds"] = json!(["/mnt/user/appdata/enginex/sessions:/s:ro"])),
            ),
            (
                "sortie par ..",
                Box::new(|v| {
                    v["HostConfig"]["Binds"] = json!(["/mnt/user/appdata/enginex/cache/../../../../etc:/e:ro"])
                }),
            ),
            (
                "dossier voisin",
                Box::new(|v| v["HostConfig"]["Binds"] = json!(["/mnt/user/appdata/enginex-autre/cache/site:/e:ro"])),
            ),
            (
                "option de montage",
                Box::new(|v| v["HostConfig"]["Binds"] = json!(["/mnt/user/appdata/enginex/cache/site:/e:rw,rshared"])),
            ),
            (
                "hôte ajouté",
                Box::new(|v| v["HostConfig"]["ExtraHosts"] = json!(["enginex:1.2.3.4"])),
            ),
            ("runtime", Box::new(|v| v["HostConfig"]["Runtime"] = json!("nvidia"))),
            (
                "sysctl",
                Box::new(|v| v["HostConfig"]["Sysctls"] = json!({"net.ipv4.ip_forward": "1"})),
            ),
            ("autre image", Box::new(|v| v["Image"] = json!("alpine:latest"))),
            ("root", Box::new(|v| v["User"] = json!("0:0"))),
            ("root écrit autrement", Box::new(|v| v["User"] = json!("00:1000"))),
            ("uid trop grand", Box::new(|v| v["User"] = json!("4294967296:1000"))),
            // Docker lit les clés sans leur casse et la dernière gagne : ces deux-là
            // effaceraient un réglage contrôlé.
            ("HostConfig effacé", Box::new(|v| v["hostconfig"] = Value::Null)),
            ("CapDrop effacé", Box::new(|v| v["HostConfig"]["capdrop"] = Value::Null)),
            (
                "privilégié en texte",
                Box::new(|v| v["HostConfig"]["Privileged"] = json!("true")),
            ),
            ("root par son nom", Box::new(|v| v["User"] = json!("root"))),
            ("sans utilisateur", Box::new(|v| v["User"] = Value::Null)),
            ("point d'entrée", Box::new(|v| v["Entrypoint"] = json!(["/bin/sh"]))),
            (
                "réseaux (NetworkingConfig)",
                Box::new(|v| v["NetworkingConfig"] = json!({"EndpointsConfig": {}})),
            ),
            ("volumes", Box::new(|v| v["Volumes"] = json!({"/x": {}}))),
        ];
        for (what, f) in cases {
            assert!(with(&*f).is_err(), "{what} devrait être refusé");
        }
        assert!(p.check_create("unraid-vm", &base).is_err());
        assert!(p.check_create("", &base).is_err());
    }

    /// Seuls les dossiers qu'EngineX monte vraiment : ni la base, ni les clés, ni ce
    /// qui les contient (sauvegardes, données mises de côté).
    #[test]
    fn only_the_folders_enginex_mounts() {
        let p = policy();
        let mount = |rel: &str, mode: &str| {
            let mut v = fixture("helper-spec.json");
            v["HostConfig"]["Binds"] = json!([format!("/mnt/user/appdata/enginex/{rel}:/x:{mode}")]);
            p.check_create("enginex-helper-01234567-snap", &v)
        };
        for rel in [
            "workspace/projects/site/topics/front",
            "workspace/projects/site/topics/front/sessions/2026-12-31-01234567",
            "sessions/0123456789abcdef/codex",
            "sessions/0123456789abcdef/run",
            "sessions/0123456789abcdef/attachments",
            "sessions/0123456789abcdef/work",
            // Témoin d'un dossier monté seul (`enginex_sandbox::sources::with_witness`).
            "sessions/.temoin/run",
            "cache/site",
            "snapshots/topic-7.git",
        ] {
            mount(rel, "rw").unwrap_or_else(|e| panic!("{rel} : {e}"));
        }
        for rel in [
            "",
            "master.key",
            "enginex.db",
            "backups/enginex-2026-12-31.tar.gz",
            "before-restore-1/master.key",
            "app/db-before-1.sqlite",
            "tmp/backup",
            "workspace/memory",
            "workspace/projects",
            "workspace/projects/site",
            "workspace/projects/site/topics",
            "sessions",
            "sessions/0123456789abcdef",
            "cache",
            "snapshots",
        ] {
            assert!(mount(rel, "ro").is_err(), "« {rel} » devrait être refusé");
        }
        // Tout `workspace` : en lecture, pour le contrôle du dossier de l'hôte.
        mount("workspace", "ro").unwrap();
        assert!(mount("workspace", "rw").is_err());
    }

    #[test]
    fn only_the_calls_enginex_makes() {
        let p = policy();
        let q = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
            pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
        };
        let none = HashMap::new();
        let owner = q(&[("all", "true"), ("filters", r#"{"label":["enginex.owner=abcd"]}"#)]);
        let ok: Vec<(&str, &str, &HashMap<String, String>)> = vec![
            ("GET", "/_ping", &none),
            ("HEAD", "/_ping", &none),
            ("GET", "/version", &none),
            ("GET", "/containers/json", &owner),
            ("GET", "/containers/enginex-sbx-01234567/json", &none),
            ("GET", "/containers/enginex/json", &none),
            ("GET", "/containers/aaaaaaaaaaaa/json", &none),
            ("GET", "/containers/enginex-sbx-01234567/logs", &none),
            ("POST", "/containers/enginex-sbx-01234567/start", &none),
            ("POST", "/containers/enginex-helper-01234567-snap/wait", &none),
            ("DELETE", "/containers/enginex-sbx-01234567", &none),
            ("GET", "/images/ghcr.io/r0m1k3/enginex-devbox:latest/json", &none),
        ];
        for (m, path, query) in ok {
            p.check(m, path, query, b"")
                .unwrap_or_else(|e| panic!("{m} {path} : {e}"));
        }
        let pull = q(&[("fromImage", "ghcr.io/r0m1k3/enginex-devbox:latest")]);
        p.check("POST", "/images/create", &pull, b"").unwrap();
        let pull = q(&[("fromImage", "ghcr.io/r0m1k3/enginex-devbox"), ("tag", "latest")]);
        p.check("POST", "/images/create", &pull, b"").unwrap();

        let all = q(&[("all", "true")]);
        let other_pull = q(&[("fromImage", "alpine:latest")]);
        let import = q(&[
            ("fromImage", "ghcr.io/r0m1k3/enginex-devbox:latest"),
            ("fromSrc", "http://x/y.tar"),
        ]);
        let bad: Vec<(&str, &str, &HashMap<String, String>)> = vec![
            ("GET", "/containers/json", &none),
            ("GET", "/containers/json", &all),
            ("GET", "/containers/unraid-vm/json", &none),
            ("GET", "/containers/bbbbbbbbbbbb/json", &none),
            ("POST", "/containers/unraid-vm/stop", &none),
            ("DELETE", "/containers/unraid-vm", &none),
            ("DELETE", "/containers/enginex", &none),
            ("POST", "/containers/enginex/stop", &none),
            ("POST", "/containers/enginex-sbx-01234567/exec", &none),
            ("POST", "/containers/enginex-sbx-01234567/attach", &none),
            ("GET", "/containers/enginex-sbx-01234567/archive", &none),
            ("PUT", "/containers/enginex-sbx-01234567/archive", &none),
            ("POST", "/containers/enginex-sbx-01234567/update", &none),
            ("POST", "/exec/abc/start", &none),
            ("POST", "/images/create", &other_pull),
            ("POST", "/images/create", &import),
            ("GET", "/images/json", &none),
            ("DELETE", "/images/ghcr.io/r0m1k3/enginex-devbox:latest", &none),
            ("POST", "/build", &none),
            ("GET", "/volumes", &none),
            ("POST", "/volumes/create", &none),
            ("POST", "/networks/create", &none),
            ("GET", "/info", &none),
            ("GET", "/events", &none),
            ("POST", "/swarm/init", &none),
            ("GET", "/containers/enginex-sbx-0123/../unraid-vm/json", &none),
        ];
        for (m, path, query) in bad {
            assert!(p.check(m, path, query, b"").is_err(), "{m} {path} devrait être refusé");
        }
    }
}
