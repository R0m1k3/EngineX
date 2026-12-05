//! Garde réseau : ce que le navigateur de la stack (et `web_read`) a le droit
//! de joindre. Le navigateur tourne dans la stack : sans garde, une page ou
//! le modèle atteindrait le réseau local, l'hôte Docker ou EngineX lui-même.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use reqwest::Url;

/// Durée de vie d'un verdict par nom d'hôte.
const VERDICT_TTL: Duration = Duration::from_secs(60);
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
const CACHE_MAX: usize = 512;

/// Adresse joignable depuis Internet (ni privée, ni locale, ni réservée).
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return public_v4(v4);
            }
            let s = v6.segments();
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00 // unique local fc00::/7
                || (s[0] & 0xffc0) == 0xfe80 // lien-local fe80::/10
                || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation
                || (s[0] == 0x0064 && s[1] == 0xff9b) // NAT64 : vise une IPv4 quelconque
                || s[0] == 0 // ::/16 (compatibles IPv4, réservées)
                || v6 == Ipv6Addr::UNSPECIFIED)
        }
    }
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        || o[0] == 0
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // CGNAT 100.64.0.0/10
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24
        || (o[0] == 198 && (o[1] & 0xfe) == 18) // bancs d'essai 198.18.0.0/15
        || o[0] >= 240)
}

/// Ce qu'un onglet a le droit de charger : les adresses publiques, plus les
/// origines ouvertes exprès pour lui (le sas vers l'app de sa session).
///
/// Limite connue : le nom est résolu ici puis une seconde fois par Chromium ;
/// un domaine qui change de réponse entre les deux passe encore.
#[derive(Default)]
pub struct Guard {
    /// Tests et dev local : tout passe.
    allow_private: bool,
    origins: Mutex<HashSet<String>>,
    verdicts: Mutex<HashMap<String, (Instant, bool)>>,
}

fn origin_of(u: &Url) -> String {
    u.origin().ascii_serialization()
}

impl Guard {
    pub fn new(allow_private: bool) -> Self {
        Self {
            allow_private,
            ..Default::default()
        }
    }

    /// Ouvre une origine privée à cet onglet (`http://ip:port` du sas).
    pub fn allow_origin(&self, origin: &str) {
        if let Ok(u) = Url::parse(origin) {
            self.origins
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(origin_of(&u));
        }
    }

    /// La requête vers `url` peut-elle partir ?
    pub async fn permits(&self, url: &str) -> bool {
        let Ok(u) = Url::parse(url) else {
            return false;
        };
        match u.scheme() {
            "http" | "https" | "ws" | "wss" => {}
            // Contenu porté par l'adresse elle-même : aucun réseau.
            "data" | "blob" | "about" => return true,
            _ => return false,
        }
        if self.allow_private {
            return true;
        }
        if self
            .origins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&origin_of(&u))
        {
            return true;
        }
        let Some(host) = u.host_str() else {
            return false;
        };
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        if let Ok(ip) = bare.parse::<IpAddr>() {
            return is_public(ip);
        }
        let host = host.to_ascii_lowercase();
        if let Some((at, ok)) = self
            .verdicts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&host)
            .copied()
            && at.elapsed() < VERDICT_TTL
        {
            return ok;
        }
        let port = u.port_or_known_default().unwrap_or(80);
        let ok = match tokio::time::timeout(LOOKUP_TIMEOUT, tokio::net::lookup_host((host.as_str(), port))).await {
            Ok(Ok(addrs)) => {
                let v: Vec<_> = addrs.collect();
                !v.is_empty() && v.iter().all(|a| is_public(a.ip()))
            }
            _ => false,
        };
        let mut c = self.verdicts.lock().unwrap_or_else(|e| e.into_inner());
        if c.len() >= CACHE_MAX {
            c.clear();
        }
        c.insert(host, (Instant::now(), ok));
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_addresses() {
        for bad in [
            "127.0.0.1",
            "10.1.2.3",
            "172.17.0.2",
            "192.168.1.10",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:192.168.1.1",
            "64:ff9b::a00:1",
        ] {
            assert!(!is_public(bad.parse().unwrap()), "{bad} devrait être refusée");
        }
        for ok in ["1.1.1.1", "93.184.216.34", "2606:4700:4700::1111", "::ffff:8.8.8.8"] {
            assert!(is_public(ok.parse().unwrap()), "{ok} devrait passer");
        }
    }

    #[tokio::test]
    async fn guard_refuses_private_targets() {
        let g = Guard::new(false);
        for bad in [
            "http://192.168.1.1/",
            "http://127.0.0.1:8090/api/sessions",
            "http://localhost:8090/",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]:9222/json",
            "http://0x7f.0.0.1/",
            "http://2130706433/",
            "ws://10.0.0.5:3000/",
            "file:///etc/passwd",
            "chrome://settings",
            "pas une adresse",
        ] {
            assert!(!g.permits(bad).await, "{bad} devrait être refusée");
        }
        for ok in [
            "https://1.1.1.1/",
            "data:text/html,<p>x",
            "about:blank",
            "blob:https://x/1",
        ] {
            assert!(g.permits(ok).await, "{ok} devrait passer");
        }
    }

    #[tokio::test]
    async fn guard_opens_only_the_given_origin() {
        let g = Guard::new(false);
        g.allow_origin("http://172.20.0.3:41000");
        assert!(g.permits("http://172.20.0.3:41000/page?x=1").await);
        // Le sas d'une autre session : même adresse, autre port.
        assert!(!g.permits("http://172.20.0.3:41001/").await);
        assert!(!g.permits("https://172.20.0.3:41000/").await);
    }

    #[tokio::test]
    async fn guard_off_lets_everything_http_through() {
        let g = Guard::new(true);
        assert!(g.permits("http://127.0.0.1:3000/").await);
        assert!(!g.permits("file:///etc/passwd").await);
    }
}
