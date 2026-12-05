//! Adresse du client. `client_ip` et les plages de confiance viennent de
//! Presencia (`server/src/client_ip.rs`) ; `limiter_key` est propre à
//! EngineX.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

fn trusted_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 127                               // loopback 127.0.0.0/8
        || (a == 169 && b == 254)          // linklocal 169.254.0.0/16
        || a == 10                         // uniquelocal 10.0.0.0/8
        || (a == 172 && (16..=31).contains(&b)) // 172.16.0.0/12
        || (a == 192 && b == 168) // 192.168.0.0/16
}

fn trusted_v6(ip: Ipv6Addr) -> bool {
    let s0 = ip.segments()[0];
    ip == Ipv6Addr::LOCALHOST              // ::1
        || (s0 & 0xffc0) == 0xfe80         // fe80::/10
        || (s0 & 0xfe00) == 0xfc00 // fc00::/7
}

/// Adresse privée ou locale (ancien `ENGINEX_TRUST_PROXY=true` sans liste).
pub fn private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => trusted_v4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => trusted_v4(v4) || trusted_v6(v6),
            None => trusted_v6(v6),
        },
    }
}

/// Une plage d'adresses (`192.168.1.5`, `172.18.0.0/16`, `fd00::/8`) de
/// `ENGINEX_TRUSTED_PROXIES`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cidr {
    base: u128,
    mask: u128,
}

fn bits(ip: IpAddr) -> u128 {
    match ip {
        // IPv4 rangée comme son adresse mappée : `::ffff:a.b.c.d` y entre aussi.
        IpAddr::V4(v4) => u128::from(v4.to_ipv6_mapped()),
        IpAddr::V6(v6) => u128::from(v6),
    }
}

impl Cidr {
    pub fn parse(s: &str) -> Result<Self, String> {
        let s = s.trim();
        let (addr, len) = match s.split_once('/') {
            Some((a, l)) => (a, Some(l)),
            None => (s, None),
        };
        let ip: IpAddr = addr.parse().map_err(|_| format!("adresse illisible : {s}"))?;
        let (max, shift) = if ip.is_ipv4() { (32u32, 96u32) } else { (128, 0) };
        let len = match len {
            Some(l) => l
                .parse::<u32>()
                .ok()
                .filter(|l| *l <= max)
                .ok_or_else(|| format!("longueur de préfixe illisible : {s}"))?,
            None => max,
        };
        let len = len + shift;
        let mask = if len == 0 { 0 } else { u128::MAX << (128 - len) };
        Ok(Self {
            base: bits(ip) & mask,
            mask,
        })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        bits(ip) & self.mask == self.base
    }
}

/// `a, b/n, …` → plages ; une entrée illisible est une erreur (pas un trou
/// silencieux dans la liste).
pub fn parse_list(s: &str) -> Result<Vec<Cidr>, String> {
    s.split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(Cidr::parse)
        .collect()
}

/// Adresse du pair au format de Node (`::ffff:a.b.c.d` pour l'IPv4).
pub fn peer_string(peer: &SocketAddr) -> String {
    match peer.ip() {
        IpAddr::V4(v4) => format!("::ffff:{v4}"),
        IpAddr::V6(v6) => v6.to_string(),
    }
}

/// Le pair, puis les sauts de `X-Forwarded-For` de droite à gauche : la
/// première adresse hors confiance l'emporte, sinon le saut le plus à gauche.
///
/// `trusted` dit si une adresse est un proxy de confiance ; une adresse
/// illisible ne l'est pas.
pub fn client_ip(peer: &SocketAddr, forwarded_for: Option<&str>, trusted: &dyn Fn(IpAddr) -> bool) -> String {
    let trusted = |a: &str| {
        let a = a.split('%').next().unwrap_or(a);
        a.parse::<IpAddr>().is_ok_and(trusted)
    };
    let mut addrs = vec![peer_string(peer)];
    if let Some(h) = forwarded_for {
        addrs.extend(h.split(',').rev().map(|s| s.trim_matches(' ').to_string()));
    }
    let last = addrs.len() - 1;
    for (i, a) in addrs.iter().enumerate() {
        if i == last || !trusted(a) {
            return a.clone();
        }
    }
    unreachable!()
}

/// Clé du limiteur : IPv4 mappée ramenée en IPv4, IPv6 réduite à son /64
/// (un accès IPv6 domestique reçoit un /64 entier), chaîne illisible
/// gardée telle quelle.
pub fn limiter_key(ip: String) -> String {
    let bare = ip.split('%').next().unwrap_or(&ip);
    match bare.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4.to_string(),
        Ok(IpAddr::V6(v6)) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => {
                let s = v6.segments();
                format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
            }
        },
        Err(_) => ip,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapped_and_ranges() {
        let p = |s: &str| private(s.parse().unwrap());
        assert!(p("::ffff:10.1.2.3") && p("172.31.0.1") && p("fd00::1") && p("fe80::1"));
        assert!(!p("172.32.0.1") && !p("8.8.8.8"));
    }

    #[test]
    fn cidr_lists() {
        let l = parse_list("192.168.1.5, 172.18.0.0/16,fd00::/8").unwrap();
        let has = |s: &str| l.iter().any(|c| c.contains(s.parse().unwrap()));
        assert!(has("192.168.1.5") && has("::ffff:192.168.1.5") && has("172.18.3.4") && has("fd12::1"));
        assert!(!has("192.168.1.6") && !has("172.19.0.1") && !has("10.0.0.1") && !has("fe80::1"));
        assert!(parse_list("10.0.0.0/33").is_err() && parse_list("proxy").is_err());
        assert!(parse_list(" ").unwrap().is_empty());
        assert!(Cidr::parse("0.0.0.0/0").unwrap().contains("8.8.8.8".parse().unwrap()));
        assert!(
            !Cidr::parse("0.0.0.0/0")
                .unwrap()
                .contains("2001:db8::1".parse().unwrap())
        );
    }

    #[test]
    fn forwarded_for_only_through_trusted_hops() {
        let only = Cidr::parse("192.168.1.5").unwrap();
        let t = |ip: IpAddr| only.contains(ip);
        let proxy: SocketAddr = "192.168.1.5:1".parse().unwrap();
        assert_eq!(client_ip(&proxy, Some("203.0.113.7"), &t), "203.0.113.7");
        // Un saut privé qui n'est pas le proxy : c'est lui le client (une
        // sandbox ne se fait pas passer pour une autre adresse).
        assert_eq!(client_ip(&proxy, Some("1.2.3.4, 172.20.0.9"), &t), "172.20.0.9");
        let sandbox: SocketAddr = "172.20.0.9:1".parse().unwrap();
        assert_eq!(client_ip(&sandbox, Some("1.2.3.4"), &t), "::ffff:172.20.0.9");
    }

    #[test]
    fn keys() {
        assert_eq!(limiter_key("::ffff:10.0.0.1".into()), "10.0.0.1");
        assert_eq!(limiter_key("10.0.0.1".into()), "10.0.0.1");
        assert_eq!(
            limiter_key("2001:db8:1:2:aaaa::1".into()),
            limiter_key("2001:db8:1:2:bbbb::9".into())
        );
        assert_ne!(
            limiter_key("2001:db8:1:2::1".into()),
            limiter_key("2001:db8:1:3::1".into())
        );
        let peer: SocketAddr = "[::ffff:10.0.0.5]:1".parse().unwrap();
        assert_eq!(
            limiter_key(client_ip(&peer, Some("203.0.113.7"), &private)),
            "203.0.113.7"
        );
        let peer: SocketAddr = "10.0.0.5:1".parse().unwrap();
        assert_eq!(limiter_key(client_ip(&peer, None, &private)), "10.0.0.5");
    }
}
