//! Réseau local des sandboxes : adresses permises et conteneur qui le coupe.

use std::str::FromStr;

use serde_json::{Value, json};

use crate::netcut::Net;

/// Adresse permise : la passerelle de la sandbox, donc l'hôte Docker (même nom
/// que chez systemd-resolved). Pour un EngineX lancé hors de Docker.
pub const GATEWAY: &str = "_gateway";
/// Adresse permise : le réseau des sandboxes, où se trouve EngineX. Ajoutée par
/// le relais quand ce réseau est un pont de Docker, donc sans appareil de la maison.
pub const NEAR: &str = "_near";
/// Mémoire du conteneur qui coupe.
const MEMORY: u64 = 256 << 20;

/// Étiquettes d'une sandbox (posées par `enginex_sandbox::spec`) : les adresses
/// permises, si elle demande la coupure.
pub fn asked(labels: &Value) -> Result<Option<Vec<String>>, String> {
    if labels["enginex.lan"] != "cut" {
        return Ok(None);
    }
    let list = labels["enginex.lan-allow"].as_str().unwrap_or("");
    let allow: Vec<String> = list.split(',').filter(|a| !a.is_empty()).map(String::from).collect();
    for a in &allow {
        a.parse::<Allowed>()?;
    }
    Ok(Some(allow))
}

/// Conteneur qui coupe : l'image du relais, dans le réseau de la sandbox
/// `id`, avec la seule capacité de l'administrer. Aucun montage.
pub fn cut_spec(image: &str, id: &str, allow: &[String]) -> Value {
    json!({
        "Image": image,
        "User": "0:0",
        "Entrypoint": ["/usr/local/bin/enginex", "lan-cut"],
        "Cmd": allow,
        // Aucun GPU, même si le moteur d'exécution de NVIDIA est celui par défaut.
        "Env": ["NVIDIA_VISIBLE_DEVICES=void"],
        // Journal en texte brut.
        "Tty": true,
        "HostConfig": {
            "NetworkMode": format!("container:{id}"),
            "CapDrop": ["ALL"],
            "CapAdd": ["NET_ADMIN"],
            "SecurityOpt": ["no-new-privileges:true"],
            "ReadonlyRootfs": true,
            "PidsLimit": 256,
            "Memory": MEMORY,
            "MemorySwap": MEMORY,
        },
    })
}

/// Une adresse permise : `192.168.1.20`, `192.168.1.0/24`, `nas.lan`, avec ou
/// sans port (`192.168.1.20:5432`).
#[derive(Clone, Debug, PartialEq)]
pub struct Allowed {
    pub host: String,
    /// `None` : un nom, à résoudre.
    pub net: Option<Net>,
    pub port: Option<u16>,
}

impl FromStr for Allowed {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let bad =
            || format!("adresse refusée : {s} (attendu : 192.168.1.20, 192.168.1.20:5432, 192.168.1.0/24 ou un nom)");
        let (host, port) = match s.split_once(':') {
            Some((h, p)) => (h, Some(p.parse::<u16>().ok().filter(|p| *p > 0).ok_or_else(bad)?)),
            None => (s, None),
        };
        let (addr, len) = host.split_once('/').unwrap_or((host, "32"));
        let net = match addr.parse::<std::net::Ipv4Addr>() {
            Ok(a) => {
                let len = len
                    .parse::<u8>()
                    .ok()
                    .filter(|l| (8..=32).contains(l))
                    .ok_or_else(bad)?;
                Some(Net { addr: a, len })
            }
            Err(_) => None,
        };
        let name_ok = host.len() <= 253
            && host.starts_with(|c: char| c.is_ascii_alphanumeric())
            && host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
            // `1.2.3` ou `300.1.1.1` : une adresse mal écrite, pas un nom.
            && host.bytes().any(|b| b.is_ascii_alphabetic());
        if net.is_none() && !name_ok && host != GATEWAY && host != NEAR {
            return Err(bad());
        }
        Ok(Self {
            host: host.to_string(),
            net,
            port,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowed_addresses() {
        let net = |a: [u8; 4], len| Some(Net { addr: a.into(), len });
        let ok = |s: &str| s.parse::<Allowed>().unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            (ok("192.168.1.20").net, ok("192.168.1.20").port),
            (net([192, 168, 1, 20], 32), None)
        );
        assert_eq!(ok("192.168.1.20:5432").port, Some(5432));
        assert_eq!(ok("192.168.1.0/24").net, net([192, 168, 1, 0], 24));
        assert_eq!(ok("192.168.1.0/24:80").port, Some(80));
        let nas = ok("nas.lan:445");
        assert_eq!((nas.host.as_str(), nas.net, nas.port), ("nas.lan", None, Some(445)));
        ok("homeassistant");
        for bad in [
            "",
            " ",
            "192.168.1",
            "300.1.1.1",
            "192.168.1.20:0",
            "192.168.1.20:99999",
            "192.168.1.0/4",
            "0.0.0.0/0",
            "nas.lan/24",
            "http://nas.lan",
            "nas lan",
            "-nas",
            "nas,lan",
            "::1",
            "[fe80::1]:80",
        ] {
            assert!(bad.parse::<Allowed>().is_err(), "« {bad} » devrait être refusé");
        }
    }
}
