//! Couper le réseau local à une sandbox, depuis son espace réseau.
//!
//! Le relais lance `enginex lan-cut` dans un conteneur à part qui partage le
//! réseau de la sandbox et a seul NET_ADMIN ([`crate::lan::cut_spec`]) : la
//! sandbox, sans capacité, ne peut pas défaire ces politiques. Équivalent de :
//!
//! ```text
//! P="ip xfrm policy add dir out"       # dans l'ordre : la première qui correspond décide
//! $P proto udp dport 53                # le DNS est souvent la box (tcp aussi)
//! $P dst <adresse permise>
//! $P dst <passerelle> action block     # l'hôte Docker, et la diffusion sur son réseau
//! $P dst <réseau des sandboxes>        # EngineX
//! $P dst 192.168.0.0/16 action block   # et les autres plages privées
//! ```
//!
//! XFRM sert d'habitude à IPsec. Le noyau le consulte à chaque envoi, alors
//! qu'une règle de routage (`ip rule … unreachable`) ne tient pas devant un
//! programme qui nomme l'interface (`curl --interface eth0`) : l'hôte répond.
//!
//! L'IPv6 est coupé en entier, sauf le DNS : à la maison, les appareils y ont
//! une adresse publique, rien ne les distingue d'Internet. EngineX et Internet
//! sont joints en IPv4.

use std::{
    collections::HashMap,
    fs::read_to_string,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs, UdpSocket},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    sync::mpsc,
    time::{Duration, Instant},
};

use anyhow::{Context, ensure};

use crate::lan::{Allowed, GATEWAY, NEAR};

/// Plages qui ne sont pas Internet : réseaux privés, opérateurs et Tailscale,
/// lien local, multidiffusion et diffusion.
const LOCAL: [Net; 6] = [
    Net::new([10, 0, 0, 0], 8),
    Net::new([100, 64, 0, 0], 10),
    Net::new([169, 254, 0, 0], 16),
    Net::new([172, 16, 0, 0], 12),
    Net::new([192, 168, 0, 0], 16),
    Net::new([224, 0, 0, 0], 3),
];
/// Toutes les adresses, en IPv4 comme en IPv6.
const ANY: Net = Net::new([0; 4], 0);
/// Une adresse d'Internet, pour vérifier que la sortie reste ouverte.
const INTERNET: Ipv4Addr = Ipv4Addr::new(1, 1, 1, 1);
/// Voisin, groupe et Internet en IPv6 : rien ne doit y partir.
const V6: [Ipv6Addr; 3] = [
    Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1),
    Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1),
    Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888),
];
const DNS: u16 = 53;
/// Port qu'aucune politique ne vise (discard), pour les vérifications.
const DISCARD: u16 = 9;
const TCP: u8 = libc::IPPROTO_TCP as u8;
const UDP: u8 = libc::IPPROTO_UDP as u8;
const ICMPV6: u8 = libc::IPPROTO_ICMPV6 as u8;
/// Attente au plus des noms à résoudre : un nom mort ne retarde pas la session.
const RESOLVE: Duration = Duration::from_secs(3);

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

/// Une politique de sortie. La première qui correspond décide.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Rule {
    to: Net,
    /// Protocole et port visé (type du message en ICMPv6) ; `None` : tous.
    only: Option<(u8, u16)>,
    open: bool,
}

/// Laisser passer, vers un port seulement s'il est donné.
fn open(to: Net, port: Option<u16>) -> Vec<Rule> {
    let only = match port {
        Some(p) => vec![Some((TCP, p)), Some((UDP, p))],
        None => vec![None],
    };
    let rule = |only| Rule { to, only, open: true };
    only.into_iter().map(rule).collect()
}

fn closed(to: Net) -> Rule {
    let only = None;
    Rule { to, only, open: false }
}

/// Politiques en IPv4. `near` : les réseaux joints sans passer par la
/// passerelle, ouverts si `allow` les contient.
fn rules(near: &[Net], gateway: Ipv4Addr, allow: &[(Net, Option<u16>)], near_open: bool) -> Vec<Rule> {
    let mut r = open(ANY, Some(DNS));
    r.extend(allow.iter().flat_map(|(net, port)| open(*net, *port)));
    r.push(closed(Net::one(gateway)));
    if near_open {
        // Tout le réseau, sauf son adresse de diffusion : l'hôte la reçoit.
        r.extend(near.iter().map(|n| closed(Net::one(n.bounds().1.into()))));
        r.extend(near.iter().flat_map(|n| open(*n, None)));
    }
    r.extend(LOCAL.map(closed));
    r
}

/// Politiques en IPv6 : le DNS, et la découverte des voisins dont il a besoin.
fn rules_v6() -> Vec<Rule> {
    let mut r = open(ANY, Some(DNS));
    // Question « qui a cette adresse ? » et sa réponse.
    for kind in [135, 136] {
        let only = Some((ICMPV6, kind));
        r.push(Rule {
            to: ANY,
            only,
            open: true,
        });
    }
    r.push(closed(ANY));
    r
}

/// Ce que ces politiques laissent partir.
fn passes(rules: &[Rule], to: Ipv4Addr, proto: u8, port: u16) -> bool {
    let hit = |r: &&Rule| r.to.contains(to) && r.only.is_none_or(|o| o == (proto, port));
    rules.iter().find(hit).is_none_or(|r| r.open)
}

/// Lu dans `/proc/net/route`.
#[derive(Debug, PartialEq)]
struct Routes {
    /// Interface de la route par défaut.
    dev: String,
    gateway: Ipv4Addr,
    /// Réseaux joints directement.
    near: Vec<Net>,
}

/// `None` : pas de passerelle. (Les adresses y sont l'entier du noyau, en hexadécimal.)
fn table(text: &str) -> Option<Routes> {
    let ip = |s: &str| {
        let n = u32::from_str_radix(s, 16).ok()?;
        Some(Ipv4Addr::from(n.to_ne_bytes()))
    };
    let (mut near, mut out) = (Vec::new(), None);
    for l in text.lines().skip(1) {
        let f: Vec<&str> = l.split_whitespace().collect();
        if let [dev, to, via, _, _, _, _, mask, ..] = f[..]
            && let (Some(addr), Some(via), Some(mask)) = (ip(to), ip(via), ip(mask))
        {
            let len = u32::from(mask).leading_ones() as u8;
            match (via.is_unspecified(), len) {
                (true, 1..) => near.push(Net { addr, len }),
                (false, 0) => out = Some((dev.to_string(), via)),
                _ => {}
            }
        }
    }
    let (dev, gateway) = out?;
    Some(Routes { dev, gateway, near })
}

/// `/proc/net/if_inet6` : une adresse ailleurs que sur l'interface locale ?
/// Docker n'en laisse aucune sur un réseau sans IPv6, et la sandbox ne peut
/// pas en ajouter : rien à couper alors.
fn has_v6(text: &str) -> bool {
    text.lines().any(|l| l.split_whitespace().last() != Some("lo"))
}

/// Les politiques XFRM de cet espace réseau, posées par netlink.
struct Policies(OwnedFd);

impl Policies {
    fn connect() -> io::Result<Self> {
        let kind = libc::SOCK_RAW | libc::SOCK_CLOEXEC;
        // SAFETY: arguments constants ; le descripteur rendu est possédé par OwnedFd.
        let fd = unsafe { libc::socket(libc::AF_NETLINK, kind, libc::NETLINK_XFRM) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fd vient d'être ouvert et n'appartient à personne d'autre.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    /// Pose une politique de rang `rank` (la plus petite l'emporte), puis lit
    /// l'accusé du noyau.
    fn add(&self, family: libc::c_int, rank: u32, r: &Rule) -> io::Result<()> {
        let m = message(family, rank, r);
        let mut ack = [0u8; 1024];
        // SAFETY: tampons valides et de la taille donnée, descripteur ouvert.
        let n = unsafe {
            if libc::send(self.0.as_raw_fd(), m.as_ptr().cast(), m.len(), 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            libc::recv(self.0.as_raw_fd(), ack.as_mut_ptr().cast(), ack.len(), 0)
        };
        if n < 20 {
            return Err(io::Error::last_os_error());
        }
        // En-tête de 16 octets, puis le code (0 : fait).
        match -i32::from_ne_bytes([ack[16], ack[17], ack[18], ack[19]]) {
            // Même cible qu'une politique d'avant, qui l'emporte de toute façon.
            0 | libc::EEXIST => Ok(()),
            e => Err(io::Error::from_raw_os_error(e)),
        }
    }

    fn add_all(&self, family: libc::c_int, rules: &[Rule]) -> anyhow::Result<()> {
        for (rank, r) in (1..).zip(rules) {
            self.add(family, rank, r)
                .with_context(|| format!("politique vers {}/{}", r.to.addr, r.to.len))?;
        }
        Ok(())
    }
}

/// `XFRM_MSG_NEWPOLICY` et sa `struct xfrm_userpolicy_info` (`linux/xfrm.h`,
/// absente de la crate libc), derrière l'en-tête netlink de 16 octets.
fn message(family: libc::c_int, rank: u32, r: &Rule) -> [u8; 16 + 168] {
    const NEW_POLICY: u16 = 0x13;
    const DIR_OUT: u8 = 1;
    const BLOCK: u8 = 1;
    let mut m = [0u8; 16 + 168];
    let mut put = |at: usize, b: &[u8]| m[at..at + b.len()].copy_from_slice(b);
    let flags = libc::NLM_F_REQUEST | libc::NLM_F_ACK;
    put(0, &(16u32 + 168).to_ne_bytes());
    put(4, &NEW_POLICY.to_ne_bytes());
    put(6, &(flags as u16).to_ne_bytes());
    // Sélecteur (56 octets) : adresse visée, d'où, ports et leurs masques, famille, préfixes, protocole.
    put(16, &r.to.addr.octets());
    if let Some((proto, port)) = r.only {
        // Le type d'un message ICMPv6 prend la place du port de départ.
        let at = if proto == ICMPV6 { 52 } else { 48 };
        put(at, &port.to_be_bytes());
        put(at + 2, &u16::MAX.to_be_bytes());
        put(60, &[proto]);
    }
    put(56, &(family as u16).to_ne_bytes());
    put(58, &[r.to.len]);
    // Durée de vie : aucune limite d'octets ni de paquets, aucune échéance.
    put(72, &[0xff; 32]);
    put(168, &rank.to_ne_bytes());
    put(176, &[DIR_OUT, if r.open { 0 } else { BLOCK }]);
    m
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
/// UDP : il cherche la route, rien n'est envoyé.) Avec `dev`, le programme
/// nomme l'interface, ce qui passe outre les règles de routage.
fn open_to(a: impl Into<IpAddr>, port: u16, dev: Option<&str>) -> bool {
    let a = a.into();
    let from: IpAddr = match a {
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    let Ok(s) = UdpSocket::bind((from, 0)) else {
        return false;
    };
    // Sans quoi la diffusion serait refusée pour une autre raison.
    let _ = s.set_broadcast(true);
    if let Some(dev) = dev {
        let (name, len) = (dev.as_ptr().cast(), dev.len() as libc::socklen_t);
        // SAFETY: nom lu sur la longueur donnée, descripteur ouvert.
        let r = unsafe { libc::setsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_BINDTODEVICE, name, len) };
        if r != 0 {
            // Noyau d'avant 5.7 : la sandbox ne le peut pas non plus.
            return false;
        }
    }
    s.connect((a, port)).is_ok()
}

/// Le noyau de cette machine sait-il couper ? Ouvrir la prise netlink suffit :
/// il charge son module s'il l'a, et ne demande aucun droit pour cela.
pub fn supported() -> Result<(), String> {
    let missing = |e| format!("le noyau de cette machine n’a pas les politiques XFRM (CONFIG_XFRM_USER : {e})");
    Policies::connect().map(drop).map_err(missing)
}

/// Coupe le réseau local, sauf `allow`, puis vérifie que la coupure tient.
pub fn cut(allow: &[Allowed]) -> anyhow::Result<()> {
    // Sans passerelle, rien à couper : la sandbox ne sort pas de son réseau.
    let Some(net) = table(&read_to_string("/proc/net/route")?) else {
        return Ok(());
    };
    let named = |a: &&Allowed| a.net.is_none() && a.host != GATEWAY && a.host != NEAR;
    let mut found = resolve(allow.iter().filter(named).map(|a| a.host.clone()).collect());
    found.insert(GATEWAY.into(), vec![net.gateway]);
    let mut open = Vec::new();
    for a in allow.iter().filter(|a| a.host != NEAR) {
        match (a.net, found.get(&a.host)) {
            (Some(net), _) => open.push((net, a.port)),
            (None, Some(ips)) if !ips.is_empty() => open.extend(ips.iter().map(|ip| (Net::one(*ip), a.port))),
            _ => eprintln!("adresse permise introuvable : {}", a.host),
        }
    }
    let near_open = allow.iter().any(|a| a.host == NEAR);
    let v4 = rules(&net.near, net.gateway, &open, near_open);
    let v6 = has_v6(&read_to_string("/proc/net/if_inet6").unwrap_or_default());

    let policies = Policies::connect().context("politiques XFRM")?;
    policies.add_all(libc::AF_INET, &v4)?;
    if v6 {
        policies.add_all(libc::AF_INET6, &rules_v6())?;
    }
    check(&v4, v6, &net)
}

/// Le noyau peut ne pas appliquer ce qu'il a accepté (`disable_xfrm` sur
/// l'interface) : on lui demande ce qu'il laisse vraiment partir.
fn check(v4: &[Rule], v6: bool, net: &Routes) -> anyhow::Result<()> {
    // Les bords de chaque plage fermée, sauf ce qu'une politique d'avant y garde ouvert.
    let edges = v4.iter().filter(|r| !r.open).flat_map(|r| {
        let (first, last) = r.to.bounds();
        [(first + 1).min(last), last].map(Ipv4Addr::from)
    });
    let shut = edges.filter(|a| !passes(v4, *a, UDP, DISCARD)).map(IpAddr::from);
    let v6 = V6.iter().filter(|_| v6).map(|a| IpAddr::from(*a));
    for a in shut.chain(v6) {
        for dev in [None, Some(net.dev.as_str())] {
            ensure!(!open_to(a, DISCARD, dev), "{a} reste joignable");
        }
    }
    ensure!(open_to(net.gateway, DNS, None), "le DNS ne passe plus");
    ensure!(open_to(INTERNET, DISCARD, None), "Internet ne passe plus");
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
        let want = Routes {
            dev: "eth0".into(),
            gateway: [172, 18, 0, 1].into(),
            near: vec![Net::new([172, 18, 0, 0], 16)],
        };
        assert_eq!(table(text), Some(want));
        assert_eq!(table("Iface\n"), None);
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
        assert!(!LOCAL.iter().any(|n| n.contains(INTERNET)));
        assert!(LOCAL.iter().any(|n| n.contains([172, 31, 255, 254].into())));
    }

    #[test]
    fn what_a_sandbox_reaches() {
        let near = [Net::new([172, 18, 0, 0], 16)];
        let allow = [
            (Net::one([192, 168, 1, 20].into()), Some(5432)),
            (Net::new([10, 1, 0, 0], 16), None),
        ];
        let r = rules(&near, [172, 18, 0, 1].into(), &allow, true);
        let goes = |a: [u8; 4], port| passes(&r, a.into(), TCP, port);
        // Internet, EngineX, le DNS de la box et ce que l'utilisateur permet.
        assert!(goes([1, 1, 1, 1], 443) && goes([172, 18, 0, 3], 8090) && goes([192, 168, 1, 1], 53));
        assert!(goes([192, 168, 1, 20], 5432) && goes([10, 1, 2, 3], 80));
        // L'hôte (sa passerelle, la diffusion), le reste du réseau local, les autres ports.
        for a in [[172, 18, 0, 1], [172, 18, 255, 255], [255; 4], [239, 255, 255, 250]] {
            assert!(!goes(a, 80), "{a:?}");
        }
        for a in [
            [192, 168, 1, 20],
            [192, 168, 1, 1],
            [172, 17, 0, 1],
            [10, 2, 0, 1],
            [100, 100, 1, 1],
        ] {
            assert!(!goes(a, 80), "{a:?}");
        }
        // Réseau des sandboxes qui est le réseau local lui-même (macvlan) : fermé aussi.
        let r = rules(&near, [172, 18, 0, 1].into(), &allow, false);
        assert!(!passes(&r, [172, 18, 0, 3].into(), TCP, 80));
    }

    /// Ce qu'envoie `ip xfrm policy add dir out …` (iproute2 6.1, lu par strace), sans l'en-tête.
    #[test]
    fn same_messages_as_iproute2() {
        let (v4, v6) = (libc::AF_INET, libc::AF_INET6);
        let db = open(Net::one([192, 168, 1, 20].into()), Some(5432))[0];
        let neighbour = rules_v6()[2];
        let ours = [
            message(v4, 3, &db),
            message(v6, 4, &neighbour),
            message(v4, 5, &closed(LOCAL[3])),
        ];
        let theirs = include_str!("../tests/xfrm-policy.txt").lines();
        for (ours, theirs) in ours.iter().zip(theirs) {
            let (what, want) = theirs.split_once(" : ").unwrap();
            let hex: String = ours[16..].iter().map(|b| format!("{b:02x}")).collect();
            assert_eq!(hex, want, "{what}");
        }
    }
}
