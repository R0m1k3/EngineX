//! Couper le réseau local à une sandbox, depuis son espace réseau.
//!
//! Le relais lance `enginex lan-cut` dans un conteneur à part qui partage le
//! réseau de la sandbox et a seul NET_ADMIN ([`crate::lan::cut_spec`]) : la
//! sandbox, sans capacité, ne peut pas défaire ces règles. Équivalent de :
//!
//! ```text
//! ip rule add pref 90 ipproto udp dport 53 lookup main       # le DNS est souvent la box (tcp aussi)
//! ip rule add pref 90 to <adresse permise> lookup main
//! ip rule add pref 91 to <passerelle> unreachable            # l'hôte Docker
//! ip rule add pref 92 to <réseau des sandboxes> lookup main  # EngineX
//! ip rule add pref 93 to 192.168.0.0/16 unreachable          # et les autres plages privées
//! ```
//!
//! L'IPv6 est coupé en entier, sauf le DNS : à la maison, les appareils y ont
//! une adresse publique, rien ne les distingue d'Internet. EngineX et Internet
//! sont joints en IPv4.

use std::{
    collections::HashMap,
    fs::read_to_string,
    io,
    net::{IpAddr, Ipv4Addr, ToSocketAddrs, UdpSocket},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    sync::mpsc,
    time::{Duration, Instant},
};

use anyhow::Context;

use crate::lan::{Allowed, GATEWAY};

/// Plages qui ne sont pas Internet : réseaux privés, opérateurs et Tailscale, lien local.
const PRIVATE: [Net; 5] = [
    Net::new([10, 0, 0, 0], 8),
    Net::new([100, 64, 0, 0], 10),
    Net::new([169, 254, 0, 0], 16),
    Net::new([172, 16, 0, 0], 12),
    Net::new([192, 168, 0, 0], 16),
];
/// Toutes les adresses, en IPv4 comme en IPv6.
const ANY: Net = Net::new([0; 4], 0);
/// Une adresse d'Internet, pour vérifier que la sortie reste ouverte.
const INTERNET: Ipv4Addr = Ipv4Addr::new(1, 1, 1, 1);
const DNS: u16 = 53;
/// Attente au plus des noms à résoudre : un nom mort ne retarde pas la session.
const RESOLVE: Duration = Duration::from_secs(3);

// Absents de la crate libc (linux/fib_rules.h).
const FRA_DST: u16 = 1;
const FRA_PRIORITY: u16 = 6;
const FRA_IP_PROTO: u16 = 22;
const FRA_DPORT_RANGE: u16 = 24;
const FR_ACT_TO_TBL: u8 = 1;
const FR_ACT_UNREACHABLE: u8 = 7;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Net {
    pub addr: Ipv4Addr,
    pub len: u8,
}

impl Net {
    const fn new(a: [u8; 4], len: u8) -> Self {
        let addr = Ipv4Addr::new(a[0], a[1], a[2], a[3]);
        Self { addr, len }
    }

    fn one(addr: Ipv4Addr) -> Self {
        Self { addr, len: 32 }
    }

    /// Première et dernière adresses.
    fn bounds(self) -> (u32, u32) {
        let mask = u32::MAX.checked_shl(32 - u32::from(self.len)).unwrap_or(0);
        (u32::from(self.addr) & mask, u32::from(self.addr) | !mask)
    }

    fn contains(self, a: Ipv4Addr) -> bool {
        let (first, last) = self.bounds();
        (first..=last).contains(&u32::from(a))
    }
}

/// Réseaux joints directement et passerelle par défaut, lus dans
/// `/proc/net/route` (les adresses y sont l'entier du noyau, en hexadécimal).
fn table(text: &str) -> (Vec<Net>, Option<Ipv4Addr>) {
    let ip = |s: &str| {
        let n = u32::from_str_radix(s, 16).ok()?;
        Some(Ipv4Addr::from(n.to_ne_bytes()))
    };
    let (mut near, mut gateway) = (Vec::new(), None);
    for l in text.lines().skip(1) {
        let f: Vec<&str> = l.split_whitespace().collect();
        if let [_, to, via, _, _, _, _, mask, ..] = f[..]
            && let (Some(addr), Some(via), Some(mask)) = (ip(to), ip(via), ip(mask))
        {
            let len = u32::from(mask).leading_ones() as u8;
            match (via.is_unspecified(), len) {
                (true, 1..) => near.push(Net { addr, len }),
                (false, 0) => gateway = Some(via),
                _ => {}
            }
        }
    }
    (near, gateway)
}

/// `/proc/net/if_inet6` : une adresse ailleurs que sur l'interface locale ?
/// Docker n'en laisse aucune sur un réseau sans IPv6, et la sandbox ne peut
/// pas en ajouter : rien à couper alors.
fn has_v6(text: &str) -> bool {
    text.lines().any(|l| l.split_whitespace().last() != Some("lo"))
}

/// Règles d'une famille d'adresses (`AF_INET`, `AF_INET6`).
struct Rules {
    socket: OwnedFd,
    family: libc::c_int,
}

impl Rules {
    fn open(family: libc::c_int) -> io::Result<Self> {
        // SAFETY: arguments constants ; le descripteur rendu est possédé par OwnedFd.
        let fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                libc::NETLINK_ROUTE,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fd vient d'être ouvert et n'appartient à personne d'autre.
        let socket = unsafe { OwnedFd::from_raw_fd(fd) };
        Ok(Self { socket, family })
    }

    /// Envoie une règle, puis lit l'accusé du noyau.
    fn send(&self, header: [u8; 12], attrs: &[(u16, &[u8])]) -> io::Result<()> {
        let flags = libc::NLM_F_REQUEST | libc::NLM_F_ACK | libc::NLM_F_CREATE | libc::NLM_F_EXCL;
        let mut m = vec![0u8; 4];
        m.extend(libc::RTM_NEWRULE.to_ne_bytes());
        m.extend((flags as u16).to_ne_bytes());
        m.extend([0u8; 8]);
        m.extend(header);
        for (kind, value) in attrs {
            m.extend((value.len() as u16 + 4).to_ne_bytes());
            m.extend(kind.to_ne_bytes());
            m.extend(*value);
            m.resize(m.len().next_multiple_of(4), 0);
        }
        let len = m.len() as u32;
        m[..4].copy_from_slice(&len.to_ne_bytes());
        let mut ack = [0u8; 1024];
        // SAFETY: tampons valides et de la taille donnée, descripteur ouvert.
        let n = unsafe {
            if libc::send(self.socket.as_raw_fd(), m.as_ptr().cast(), m.len(), 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            libc::recv(self.socket.as_raw_fd(), ack.as_mut_ptr().cast(), ack.len(), 0)
        };
        if n < 20 {
            return Err(io::Error::last_os_error());
        }
        // En-tête de 16 octets, puis le code (0 : fait).
        match i32::from_ne_bytes([ack[16], ack[17], ack[18], ack[19]]) {
            0 => Ok(()),
            e => Err(io::Error::from_raw_os_error(-e)),
        }
    }

    /// `ip rule add pref <pref> to <net> [ipproto … dport <port>] lookup main | unreachable`
    fn add(&self, pref: u32, net: Net, port: Option<u16>, open: bool) -> anyhow::Result<()> {
        let to = net.addr.octets();
        let (table, action) = match open {
            true => (libc::RT_TABLE_MAIN, FR_ACT_TO_TBL),
            false => (0, FR_ACT_UNREACHABLE),
        };
        let header = [self.family as u8, net.len, 0, 0, table, 0, 0, action, 0, 0, 0, 0];
        let pref = pref.to_ne_bytes();
        let mut attrs: Vec<(u16, &[u8])> = vec![(FRA_PRIORITY, &pref)];
        if net.len > 0 {
            attrs.push((FRA_DST, &to));
        }
        let add = |attrs: &[(u16, &[u8])]| match self.send(header, attrs) {
            // Déjà posée par un démarrage précédent.
            Err(e) if e.raw_os_error() == Some(libc::EEXIST) => Ok(()),
            r => r.with_context(|| format!("règle vers {}/{}", net.addr, net.len)),
        };
        let Some(port) = port else { return add(&attrs) };
        let range = [port.to_ne_bytes(), port.to_ne_bytes()].concat();
        for proto in [[libc::IPPROTO_TCP as u8], [libc::IPPROTO_UDP as u8]] {
            let ports: [(u16, &[u8]); 2] = [(FRA_IP_PROTO, &proto), (FRA_DPORT_RANGE, &range)];
            add(&[&attrs[..], &ports].concat())?;
        }
        Ok(())
    }
}

/// Adresses IPv4 des noms donnés, résolus en même temps.
fn resolve(names: Vec<String>) -> HashMap<String, Vec<Ipv4Addr>> {
    let (tx, rx) = mpsc::channel();
    let n = names.len();
    for name in names {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let found = (name.as_str(), 0).to_socket_addrs();
            let v4 = found.into_iter().flatten().filter_map(|a| match a.ip() {
                IpAddr::V4(a) => Some(a),
                IpAddr::V6(_) => None,
            });
            let _ = tx.send((name, v4.collect()));
        });
    }
    let end = Instant::now() + RESOLVE;
    (0..n)
        .map_while(|_| rx.recv_timeout(end.saturating_duration_since(Instant::now())).ok())
        .collect()
}

/// Le noyau laisse-t-il partir vers cette adresse ? (`connect` d'un socket
/// UDP : il cherche la route, rien n'est envoyé.)
fn open_to(a: Ipv4Addr, port: u16) -> bool {
    UdpSocket::bind(("0.0.0.0", 0)).is_ok_and(|s| s.connect((a, port)).is_ok())
}

/// Coupe le réseau local, sauf `allow`, puis vérifie que la coupure tient.
pub fn cut(allow: &[Allowed]) -> anyhow::Result<()> {
    // Sans passerelle, rien à couper : la sandbox ne sort pas de son réseau.
    let (near, Some(gateway)) = table(&read_to_string("/proc/net/route")?) else {
        return Ok(());
    };
    let names = allow.iter().filter(|a| a.net.is_none() && a.host != GATEWAY);
    let mut found = resolve(names.map(|a| a.host.clone()).collect());
    found.insert(GATEWAY.into(), vec![gateway]);
    let mut open = Vec::new();
    for a in allow {
        match (a.net, found.get(&a.host)) {
            (Some(net), _) => open.push((net, a.port)),
            (None, Some(ips)) if !ips.is_empty() => open.extend(ips.iter().map(|ip| (Net::one(*ip), a.port))),
            _ => eprintln!("adresse permise introuvable : {}", a.host),
        }
    }

    let rules = Rules::open(libc::AF_INET)?;
    rules.add(90, ANY, Some(DNS), true)?;
    for (net, port) in &open {
        rules.add(90, *net, *port, true)?;
    }
    rules.add(91, Net::one(gateway), None, false)?;
    for net in &near {
        rules.add(92, *net, None, true)?;
    }
    for net in PRIVATE {
        rules.add(93, net, None, false)?;
    }
    if has_v6(&read_to_string("/proc/net/if_inet6").unwrap_or_default()) {
        let rules = Rules::open(libc::AF_INET6)?;
        rules.add(90, ANY, Some(DNS), true)?;
        rules.add(93, ANY, None, false)?;
    }
    check(gateway, &near, &open)
}

/// Un vieux noyau ignore ce qu'il ne connaît pas (le port d'une règle, avant
/// Linux 4.17) : on demande au noyau ce qu'il laisse vraiment partir.
fn check(gateway: Ipv4Addr, near: &[Net], open: &[(Net, Option<u16>)]) -> anyhow::Result<()> {
    let edges = PRIVATE.iter().flat_map(|n| {
        let (first, last) = n.bounds();
        [first + 1, last - 1].map(Ipv4Addr::from)
    });
    let closed: Vec<Ipv4Addr> = edges
        .filter(|a| !near.iter().any(|n| n.contains(*a)))
        .chain([gateway])
        .filter(|a| !open.iter().any(|(n, _)| n.contains(*a)))
        .collect();
    for a in closed {
        // Port 9 (discard) : aucune règle ne le vise.
        anyhow::ensure!(!open_to(a, 9), "{a} reste joignable");
        anyhow::ensure!(open_to(a, DNS), "le DNS ne passe plus vers {a}");
    }
    anyhow::ensure!(open_to(INTERNET, 9), "Internet ne passe plus");
    Ok(())
}

/// `enginex lan-cut <adresse permise>…`
pub fn run(allow: impl Iterator<Item = String>) -> anyhow::Result<()> {
    let allow: Result<Vec<Allowed>, String> = allow.map(|a| a.parse()).collect();
    // Une seule ligne pour le journal du relais.
    cut(&allow.map_err(anyhow::Error::msg)?).map_err(|e| anyhow::anyhow!("{e:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_table() {
        let text = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
                  eth0\t00000000\t010012AC\t0003\t0\t0\t0\t00000000\t0\t0\t0\n\
                  eth0\t000012AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0\n";
        let near = Net::new([172, 18, 0, 0], 16);
        assert_eq!(table(text), (vec![near], Some([172, 18, 0, 1].into())));
        assert_eq!(table("Iface\n"), (Vec::new(), None));
    }

    #[test]
    fn ipv6_beyond_the_loopback() {
        let lo = "00000000000000000000000000000001 01 80 10 80       lo\n";
        assert!(!has_v6("") && !has_v6(lo));
        let eth0 = "fd00abcd000000000000000000000002 05 40 00 80     eth0\n";
        assert!(has_v6(&format!("{eth0}{lo}")));
    }

    #[test]
    fn networks() {
        let n = Net::new([192, 168, 1, 77], 24);
        assert!(n.contains([192, 168, 1, 0].into()) && n.contains([192, 168, 1, 255].into()));
        assert!(!n.contains([192, 168, 2, 0].into()) && !n.contains([192, 168, 0, 255].into()));
        assert!(ANY.contains(INTERNET));
        assert!(!PRIVATE.iter().any(|n| n.contains(INTERNET)));
        assert!(PRIVATE.iter().any(|n| n.contains([172, 31, 255, 254].into())));
    }
}
