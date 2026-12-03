//! WFP policy for a full NetPulse TUN session.
use crate::model::{Dns, Preferences, Profile, RouteMode};
use crate::routes::{Interface, NetworkView, RouteFamilies};
use crate::wfp::{Action, ConnectionPermit, InterfaceMatch, PersistentRules, Rule};
use crate::{Error, Result};
use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use windows_sys::Win32::Networking::WinSock::{IPPROTO_ICMPV6, IPPROTO_TCP, IPPROTO_UDP};

const LAN: u8 = 4;
const LOCAL_CONTROL: u8 = 6;
pub(crate) const DNS_BLOCK: u8 = 8;
pub(crate) const FAKE_ADDRESS_BLOCK: u8 = 9;
const LOOPBACK: u8 = 12;
const SESSION: u8 = 15;

pub struct FullTunProtection {
    rules: PersistentRules,
    engine_directory: PathBuf,
    fake_ip: bool,
}

pub(crate) struct LanPermissions<P = ConnectionPermit> {
    active: Option<(Vec<Rule>, P)>,
}

impl<P> Default for LanPermissions<P> {
    fn default() -> Self {
        Self { active: None }
    }
}

impl<P> LanPermissions<P> {
    fn refresh(
        &mut self,
        network: Option<&NetworkView>,
        install: impl FnOnce(&[Rule]) -> Result<P>,
    ) -> Result<()> {
        let rules = network.map(lan_rules).unwrap_or_default();
        if self
            .active
            .as_ref()
            .is_some_and(|(current, _)| *current == rules)
        {
            return Ok(());
        }
        // A failed refresh must never preserve permissions for the old link.
        self.active = None;
        if !rules.is_empty() {
            let permit = install(&rules)?;
            self.active = Some((rules, permit));
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub enum CoreExecutable {
    SingBox,
    Xray,
}

#[derive(Clone, Copy)]
pub enum TransportProtocol {
    Tcp,
    Udp,
}

pub struct TransportPeer {
    pub core: CoreExecutable,
    pub protocol: TransportProtocol,
    pub destination: SocketAddr,
}

/// Initial service integration uses numeric addresses so neither the VPN
/// endpoint nor the resolver needs Windows DNS after arming WFP.
pub(crate) fn numeric_peers(
    profile: &Profile,
    prefs: &Preferences,
    xray: bool,
) -> Result<Vec<TransportPeer>> {
    let server = match &prefs.dns {
        Dns::Udp { server } | Dns::Tls { server } | Dns::Https { server, .. } => Some(server),
        Dns::System => None,
    };
    if prefs.dns_route != "vpn"
        || !server.is_some_and(|server| {
            server
                .parse::<IpAddr>()
                .is_ok_and(|ip| !ip.is_unspecified())
        })
    {
        return Err(Error::new(
            "KillSwitchDnsRequiresVpn",
            "kill-switch-plan",
            "Для этого режима защиты задайте DNS по IP-адресу через VPN",
        ));
    }
    let outbound = &profile.outbound;
    let address = outbound["server"]
        .as_str()
        .and_then(|host| host.parse::<IpAddr>().ok())
        .filter(|address| !address.is_unspecified() && !address.is_multicast());
    let port = outbound["server_port"]
        .as_u64()
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port != 0);
    let Some((address, port)) = address
        .zip(port)
        .filter(|_| outbound["server_ports"].is_null())
    else {
        return Err(Error::new(
            "KillSwitchRequiresNumericPeer",
            "kill-switch-plan",
            "Для этого режима защиты нужен числовой IP-адрес VPN-сервера и один фиксированный порт",
        ));
    };
    let mut protocols = vec![TransportProtocol::Tcp];
    match outbound["type"].as_str() {
        Some("hysteria2") => protocols = vec![TransportProtocol::Udp],
        Some("shadowsocks" | "vless" | "trojan" | "socks" | "vmess") => {
            protocols.push(TransportProtocol::Udp)
        }
        _ => {}
    }
    let core = if xray {
        CoreExecutable::Xray
    } else {
        CoreExecutable::SingBox
    };
    Ok(protocols
        .into_iter()
        .map(|protocol| TransportPeer {
            core,
            protocol,
            destination: SocketAddr::new(address, port),
        })
        .collect())
}

impl FullTunProtection {
    pub(crate) fn validate_preferences(prefs: &Preferences) -> Result<()> {
        // Per-app and domain rules may require different direct access while
        // TUN is down. Do not silently apply the full-tunnel policy to them.
        if !prefs.effective_tun()
            || !matches!(prefs.route_mode, RouteMode::Global)
            || !prefs.bypass_domains.is_empty()
            || prefs.routing_rules.iter().any(|rule| rule.enabled)
        {
            return Err(Error::new(
                "UnsupportedKillSwitchMode",
                "kill-switch-plan",
                "Эта политика Kill Switch поддерживает полный TUN без пользовательских правил маршрутизации",
            ));
        }
        Ok(())
    }

    pub fn new(prefs: &Preferences, engine_directory: &Path) -> Result<Self> {
        Self::validate_preferences(prefs)?;
        crate::layout::local_directory(engine_directory)?;
        Ok(Self {
            rules: PersistentRules::new(persistent_rules(prefs.fake_ip)),
            engine_directory: engine_directory.into(),
            fake_ip: prefs.fake_ip,
        })
    }

    /// The caller must pass the protected service directory to `new`. Save
    /// recovery IDs first, including if BFE cannot confirm a commit.
    pub fn arm(&self) -> Result<()> {
        self.rules.recovery().persist(&self.engine_directory)?;
        self.rules.install()
    }

    /// Resolve engine endpoints before installing the block. Each exception
    /// belongs to one protected executable, protocol, destination and port.
    pub fn permit_transport(&self, peers: &[TransportPeer]) -> Result<ConnectionPermit> {
        let permits = peers
            .iter()
            .map(|peer| transport_rule(&self.engine_directory, peer))
            .collect::<Result<Vec<_>>>()?;
        self.rules.permit(&permits)
    }

    pub(crate) fn permit_replacement(
        &self,
        prefs: &Preferences,
        peers: &[TransportPeer],
    ) -> Result<ConnectionPermit> {
        Self::validate_preferences(prefs)?;
        if prefs.fake_ip != self.fake_ip {
            return Err(Error::new(
                "KillSwitchPolicyChanged",
                "kill-switch-replace",
                "Для изменения Fake IP сначала завершите защищённый сеанс",
            ));
        }
        self.permit_verified_transport(peers)
    }

    pub(crate) fn permit_verified_transport(&self, peers: &[TransportPeer]) -> Result<ConnectionPermit> {
        self.rules.verify_recovery(&self.engine_directory)?;
        self.permit_transport(peers)
    }

    pub fn permit_tunnel(
        &self,
        owned: &NetworkView,
        families: RouteFamilies,
    ) -> Result<ConnectionPermit> {
        self.rules.permit(&tunnel_rules(owned, families)?)
    }

    pub(crate) fn refresh_lan(
        &self,
        permits: &mut LanPermissions,
        network: Option<&NetworkView>,
    ) -> Result<()> {
        permits.refresh(network, |rules| self.rules.permit(rules))
    }
}

fn persistent_rules(fake_ip: bool) -> Vec<(Action, Rule)> {
    let mut rules = Vec::new();
    for inbound in [false, true] {
        for ipv6 in [false, true] {
            rules.push((
                Action::Block,
                Rule {
                    ipv6,
                    inbound,
                    ..Default::default()
                },
            ));
            for protocol in [IPPROTO_TCP, IPPROTO_UDP] {
                rules.push((
                    Action::Block,
                    Rule {
                        ipv6,
                        inbound,
                        protocol: Some(protocol as u8),
                        remote_port: Some(53),
                        weight: DNS_BLOCK,
                        ..Default::default()
                    },
                ));
            }
        }

        for (address, prefix) in [
            (Ipv4Addr::LOCALHOST.into(), 8),
            (Ipv6Addr::LOCALHOST.into(), 128),
        ] {
            rules.push((
                Action::Permit,
                Rule {
                    inbound,
                    loopback: true,
                    ..remote_rule(address, prefix, LOOPBACK)
                },
            ));
        }
    }
    // DHCP can set up a new local interface, and mDNS keeps link-local
    // discovery available without allowing conventional DNS off the tunnel.
    for (address, port) in [
        (IpAddr::from(Ipv4Addr::BROADCAST), 67),
        (Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 1, 2).into(), 547),
        (Ipv4Addr::new(224, 0, 0, 251).into(), 5353),
        (Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0xfb).into(), 5353),
    ] {
        let prefix = if address.is_ipv6() { 128 } else { 32 };
        rules.push((
            Action::Permit,
            Rule {
                protocol: Some(IPPROTO_UDP as u8),
                remote_port: Some(port),
                ..remote_rule(address, prefix, LOCAL_CONTROL)
            },
        ));
    }
    // DHCP replies can initiate an ALE flow, for example after a broadcast
    // discover. Match both UDP ports so the exception stays on DHCP sockets.
    for (ipv6, remote_port, local_port) in [(false, 67, 68), (true, 547, 546)] {
        rules.push((
            Action::Permit,
            Rule {
                ipv6,
                inbound: true,
                protocol: Some(IPPROTO_UDP as u8),
                remote_port: Some(remote_port),
                local_port: Some(local_port),
                weight: LOCAL_CONTROL,
                ..Default::default()
            },
        ));
    }
    for (inbound, address, prefix) in [
        (false, Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0), 16),
        (false, Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), 10),
        (true, Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), 10),
        // Duplicate address detection can start from an unspecified source.
        (true, Ipv6Addr::UNSPECIFIED, 128),
    ] {
        rules.push((
            Action::Permit,
            Rule {
                inbound,
                protocol: Some(IPPROTO_ICMPV6 as u8),
                ..remote_rule(address.into(), prefix, LOCAL_CONTROL)
            },
        ));
    }
    if fake_ip {
        use crate::advanced_routing::{FAKE_IPV4_RANGE, FAKE_IPV6_RANGE};
        for range in [FAKE_IPV4_RANGE, FAKE_IPV6_RANGE] {
            let (address, prefix) = range.split_once('/').expect("built-in FakeIP prefix");
            let rule = remote_rule(
                address.parse().unwrap(),
                prefix.parse().unwrap(),
                FAKE_ADDRESS_BLOCK,
            );
            rules.push((Action::Block, rule.clone()));
            rules.push((Action::Block, Rule { inbound: true, ..rule }));
        }
    }
    rules
}

fn lan_rules(network: &NetworkView) -> Vec<Rule> {
    let prefixes: BTreeSet<_> = crate::routes::on_link_lan_routes(network)
        .map(|route| (route.address, route.prefix, route.interface.luid))
        .collect();
    let mut rules = Vec::new();
    for (destination, prefix, luid) in prefixes {
        for inbound in [false, true] {
            for interface in interface_matches(luid, inbound) {
                rules.push(Rule {
                    inbound,
                    interface: Some(interface),
                    ..remote_rule(destination, prefix, LAN)
                });
            }
        }
    }
    rules
}

fn remote_rule(address: IpAddr, prefix: u8, weight: u8) -> Rule {
    Rule {
        ipv6: address.is_ipv6(),
        remote: Some((address, prefix)),
        weight,
        ..Default::default()
    }
}

fn interface_matches(luid: u64, inbound: bool) -> [InterfaceMatch; 2] {
    if inbound {
        [
            InterfaceMatch::Arrival(luid),
            InterfaceMatch::NextHopForReauthorization(luid),
        ]
    } else {
        [
            InterfaceMatch::NextHop(luid),
            InterfaceMatch::ArrivalForReauthorization(luid),
        ]
    }
}

fn transport_rule(directory: &Path, peer: &TransportPeer) -> Result<Rule> {
    // WFP authorizes both directions of an outbound-initiated flow at the
    // connect layer. Do not grant the engine an unsolicited inbound flow.
    let destination = peer.destination;
    if destination.port() == 0
        || destination.ip().is_unspecified()
        || destination.ip().is_multicast()
        || matches!(destination, SocketAddr::V6(address) if address.scope_id() != 0)
    {
        return Err(Error::new(
            "InvalidKillSwitchPeer",
            "kill-switch-transport",
            "Не задан точный IP-адрес VPN-сервера",
        ));
    }
    let application = directory.join(match peer.core {
        CoreExecutable::SingBox => "sing-box.exe",
        CoreExecutable::Xray => "xray.exe",
    });
    let protocol = match peer.protocol {
        TransportProtocol::Tcp => IPPROTO_TCP,
        TransportProtocol::Udp => IPPROTO_UDP,
    } as u8;
    let prefix = if destination.is_ipv6() { 128 } else { 32 };
    Ok(Rule {
        application: Some(application),
        protocol: Some(protocol),
        remote_port: Some(destination.port()),
        ..remote_rule(destination.ip(), prefix, SESSION)
    })
}

fn tunnel_rules(owned: &NetworkView, families: RouteFamilies) -> Result<Vec<Rule>> {
    let mut candidates = owned
        .interfaces
        .iter()
        .filter(|interface| is_verified_tun(interface, owned, families));
    let interface = candidates
        .next()
        .filter(|_| candidates.next().is_none())
        .ok_or_else(|| {
            Error::new(
                "UnverifiedKillSwitchInterface",
                "kill-switch-tun",
                "Требуется подтверждённый адаптер TUN NetPulse",
            )
        })?;
    Ok([(false, families.ipv4), (true, families.ipv6)]
        .into_iter()
        .filter(|(_, enabled)| *enabled)
        .flat_map(|(ipv6, _)| {
            [false, true].into_iter().flat_map(move |inbound| {
                interface_matches(interface.luid, inbound).map(|interface| Rule {
                    ipv6,
                    inbound,
                    interface: Some(interface),
                    weight: SESSION,
                    ..Default::default()
                })
            })
        })
        .collect())
}

fn is_verified_tun(interface: &Interface, owned: &NetworkView, families: RouteFamilies) -> bool {
    interface.luid != 0
        && !interface.guid.is_empty()
        && interface.kind == 53
        && interface.alias.eq_ignore_ascii_case("NetPulse")
        && ["wintun", "sing-tun"]
            .iter()
            .any(|name| interface.description.to_ascii_lowercase().contains(name))
        && crate::routes::default_routes_present_on(owned, interface, families)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::Route;

    #[test]
    fn protected_runtime_requires_numeric_peer_and_vpn_dns_before_arming() {
        let numeric = crate::imports::parse_uri("socks5://192.0.2.20:1080#Fixture").unwrap();
        let hostname = crate::imports::parse_uri("socks5://fixture.invalid:1080#Fixture").unwrap();
        let prefs = Preferences {
            dns: Dns::Udp {
                server: "192.0.2.53".into(),
            },
            dns_route: "vpn".into(),
            ..Default::default()
        };
        assert_eq!(
            numeric_peers(&numeric, &Preferences::default(), false)
                .err()
                .unwrap()
                .code,
            "KillSwitchDnsRequiresVpn"
        );
        assert_eq!(
            numeric_peers(&hostname, &prefs, false).err().unwrap().code,
            "KillSwitchRequiresNumericPeer"
        );
        let peers = numeric_peers(&numeric, &prefs, true).unwrap();
        assert!(
            peers
                .iter()
                .all(|peer| matches!(peer.core, CoreExecutable::Xray)
                    && peer.destination == "192.0.2.20:1080".parse().unwrap())
        );
        assert_eq!(peers.len(), 2);
    }

    fn interface(alias: &str, index: u32, kind: u32, description: &str) -> Interface {
        Interface {
            luid: u64::from(index),
            index,
            guid: format!("fixture-{index}"),
            alias: alias.into(),
            up: true,
            description: description.into(),
            kind,
        }
    }

    fn route(index: u32, destination: &str, prefix: u8, gateway: &str) -> Route {
        Route {
            luid: u64::from(index),
            index,
            destination: destination.into(),
            prefix,
            gateway: gateway.into(),
            ..Default::default()
        }
    }

    #[derive(Clone, Copy)]
    struct Flow<'a> {
        remote: IpAddr,
        protocol: u8,
        port: u16,
        local_port: u16,
        inbound: bool,
        loopback: bool,
        next_hop: Option<u64>,
        arrival: Option<u64>,
        reauthorizing: bool,
        app: Option<&'a Path>,
    }

    fn flow(ip: &str, protocol: i32, port: u16, next_hop: u64) -> Flow<'static> {
        let remote: IpAddr = ip.parse().unwrap();
        Flow {
            remote,
            protocol: protocol as u8,
            port,
            local_port: 49152,
            inbound: false,
            loopback: remote.is_loopback(),
            next_hop: Some(next_hop),
            arrival: None,
            reauthorizing: false,
            app: None,
        }
    }

    fn inbound_flow(ip: &str, protocol: i32, port: u16, arrival: u64) -> Flow<'static> {
        Flow {
            inbound: true,
            next_hop: None,
            arrival: Some(arrival),
            ..flow(ip, protocol, port, arrival)
        }
    }

    // Simulate only ordering and matching of the generated filters. The Windows
    // integration tests cover the separate native installation and enforcement.
    fn permitted(rules: &[(Action, Rule)], flow: Flow<'_>) -> bool {
        rules
            .iter()
            .filter(|(_, rule)| {
                rule.ipv6 == flow.remote.is_ipv6()
                    && rule.inbound == flow.inbound
                    && (!rule.loopback || flow.loopback)
                    && rule
                        .protocol
                        .is_none_or(|protocol| protocol == flow.protocol)
                    && rule.remote_port.is_none_or(|port| port == flow.port)
                    && rule.local_port.is_none_or(|port| port == flow.local_port)
                    && rule
                        .application
                        .as_deref()
                        .is_none_or(|path| Some(path) == flow.app)
                    && rule.remote.is_none_or(|(address, prefix)| {
                        let (left, right, bits) = match (address, flow.remote) {
                            (IpAddr::V4(a), IpAddr::V4(b)) => {
                                (u32::from(a) as u128, u32::from(b) as u128, 32)
                            }
                            (IpAddr::V6(a), IpAddr::V6(b)) => (u128::from(a), u128::from(b), 128),
                            _ => return false,
                        };
                        prefix == 0 || left >> (bits - prefix) == right >> (bits - prefix)
                    })
                    && rule.interface.is_none_or(|interface| match interface {
                        InterfaceMatch::NextHop(luid) => flow.next_hop == Some(luid),
                        InterfaceMatch::Arrival(luid) => flow.arrival == Some(luid),
                        InterfaceMatch::ArrivalForReauthorization(luid) => {
                            flow.reauthorizing
                                && flow.next_hop.is_none()
                                && flow.arrival == Some(luid)
                        }
                        InterfaceMatch::NextHopForReauthorization(luid) => {
                            flow.reauthorizing
                                && flow.arrival.is_none()
                                && flow.next_hop == Some(luid)
                        }
                    })
            })
            .max_by_key(|(_, rule)| rule.weight)
            .is_some_and(|(action, _)| *action == Action::Permit)
    }

    #[test]
    fn fake_ip_guards_cover_ipv4_and_ipv6_in_both_directions() {
        let guarded = persistent_rules(true);
        for remote in ["198.18.0.0", "fc00::"].map(|address| address.parse::<IpAddr>().unwrap()) {
            let prefix = if remote.is_ipv4() { 15 } else { 18 };
            for inbound in [false, true] {
                assert!(guarded.iter().any(|(action, rule)| {
                    *action == Action::Block && rule.inbound == inbound
                        && rule.ipv6 == remote.is_ipv6() && rule.remote == Some((remote, prefix))
                        && rule.weight == FAKE_ADDRESS_BLOCK
                }));
            }
        }
        assert!(persistent_rules(false).iter().all(|(_, rule)| rule.weight != FAKE_ADDRESS_BLOCK));
    }

    #[test]
    fn full_tunnel_blocks_public_traffic_and_lan_dns_on_both_families() {
        let network = NetworkView {
            interfaces: vec![
                interface("Ethernet", 7, 6, "Ethernet"),
                interface("NetPulse", 9, 53, "Wintun"),
            ],
            routes: vec![
                route(7, "192.168.10.0", 24, "0.0.0.0"),
                route(7, "192.168.80.0", 24, "192.168.10.1"),
                route(7, "fd00::", 64, "::"),
                route(7, "fc00::", 18, "::"),
                route(9, "10.99.0.0", 24, "0.0.0.0"),
            ],
        };
        let mut rules = persistent_rules(true);
        assert!(!permitted(
            &rules,
            flow("192.168.10.20", IPPROTO_TCP, 443, 7)
        ));
        rules.extend(
            lan_rules(&network)
                .into_iter()
                .map(|rule| (Action::Permit, rule)),
        );
        for remote in ["192.168.10.20", "fd00::20"] {
            assert!(permitted(&rules, flow(remote, IPPROTO_TCP, 443, 7)));
            assert!(permitted(&rules, inbound_flow(remote, IPPROTO_TCP, 443, 7)));
            for protocol in [IPPROTO_TCP, IPPROTO_UDP] {
                assert!(!permitted(&rules, flow(remote, protocol, 53, 7)));
                assert!(!permitted(&rules, inbound_flow(remote, protocol, 53, 7)));
            }
            assert!(!permitted(&rules, flow(remote, IPPROTO_TCP, 443, 8)));
            let mut other_link = inbound_flow(remote, IPPROTO_TCP, 443, 8);
            assert!(!permitted(&rules, other_link));
            other_link.reauthorizing = true;
            other_link.next_hop = Some(7);
            assert!(!permitted(&rules, other_link));
        }
        for remote in [
            "203.0.113.2",
            "2001:db8::2",
            "192.168.80.20",
            "fc00::20",
            "10.99.0.20",
        ] {
            assert!(!permitted(&rules, flow(remote, IPPROTO_TCP, 443, 7)));
            assert!(!permitted(
                &rules,
                inbound_flow(remote, IPPROTO_TCP, 443, 7)
            ));
        }
        for remote in ["127.0.0.1", "::1"] {
            assert!(permitted(&rules, flow(remote, IPPROTO_TCP, 53, 1)));
            let mut local = inbound_flow(remote, IPPROTO_TCP, 53, 1);
            assert!(permitted(&rules, local));
            local.loopback = false;
            assert!(!permitted(&rules, local));
        }
        assert!(permitted(
            &rules,
            flow("255.255.255.255", IPPROTO_UDP, 67, 8)
        ));
        assert!(permitted(&rules, flow("ff02::1:2", IPPROTO_UDP, 547, 8)));
        for remote in ["224.0.0.251", "ff02::fb"] {
            assert!(permitted(&rules, flow(remote, IPPROTO_UDP, 5353, 8)));
            assert!(!permitted(&rules, flow(remote, IPPROTO_UDP, 53, 8)));
        }
    }

    #[test]
    fn unsolicited_dhcp_replies_are_limited_to_dhcp_ports() {
        let rules = persistent_rules(false);
        for (remote, server_port, client_port) in [("192.168.10.1", 67, 68), ("fe80::1", 547, 546)]
        {
            let mut reply = inbound_flow(remote, IPPROTO_UDP, server_port, 8);
            assert!(!permitted(&rules, reply));
            reply.local_port = client_port;
            assert!(permitted(&rules, reply));
            reply.port += 1;
            assert!(!permitted(&rules, reply));
            reply.port = server_port;
            reply.protocol = IPPROTO_TCP as u8;
            assert!(!permitted(&rules, reply));
        }
    }

    #[test]
    fn only_a_verified_tun_and_the_exact_engine_peer_can_bypass_the_block() {
        let mut network = NetworkView {
            interfaces: vec![interface("NetPulse", 9, 53, "Wintun")],
            routes: vec![route(9, "0.0.0.0", 0, "0.0.0.0")],
        };
        let both = RouteFamilies {
            ipv4: true,
            ipv6: true,
        };
        assert!(tunnel_rules(&network, both).is_err());
        network.routes.push(route(9, "::", 0, "::"));
        let mut rules = persistent_rules(true);
        rules.extend(
            tunnel_rules(&network, both)
                .unwrap()
                .into_iter()
                .map(|rule| (Action::Permit, rule)),
        );

        for target in ["203.0.113.2", "2001:db8::2", "198.18.0.20", "fc00::20"] {
            assert!(permitted(&rules, flow(target, IPPROTO_UDP, 53, 9)));
            assert!(!permitted(&rules, flow(target, IPPROTO_UDP, 53, 7)));
            let mut reply = Flow {
                next_hop: None,
                arrival: Some(9),
                reauthorizing: true,
                ..flow(target, IPPROTO_TCP, 443, 9)
            };
            assert!(permitted(&rules, reply));
            reply.next_hop = Some(7);
            assert!(!permitted(&rules, reply));

            let mut incoming = inbound_flow(target, IPPROTO_TCP, 443, 9);
            assert!(permitted(&rules, incoming));
            incoming.arrival = Some(7);
            incoming.next_hop = Some(9);
            incoming.reauthorizing = true;
            assert!(!permitted(&rules, incoming));
            incoming.arrival = None;
            assert!(permitted(&rules, incoming));
            incoming.reauthorizing = false;
            assert!(!permitted(&rules, incoming));
        }
        let directory = Path::new(r"C:\fixture\NetPulse");
        let transport = TransportPeer {
            core: CoreExecutable::Xray,
            protocol: TransportProtocol::Tcp,
            destination: "203.0.113.3:443".parse().unwrap(),
        };
        rules.push((
            Action::Permit,
            transport_rule(directory, &transport).unwrap(),
        ));
        let engine = directory.join("xray.exe");
        let mut flow = Flow {
            app: Some(&engine),
            ..flow("203.0.113.3", IPPROTO_TCP, 443, 7)
        };
        assert!(permitted(&rules, flow));
        let inbound = Flow {
            app: Some(&engine),
            ..inbound_flow("203.0.113.3", IPPROTO_TCP, 443, 7)
        };
        assert!(!permitted(&rules, inbound));
        flow.port = 53;
        assert!(!permitted(&rules, flow));
        flow.port = 443;
        flow.app = None;
        assert!(!permitted(&rules, flow));
    }

    #[test]
    fn lan_refresh_revokes_the_old_link_when_routes_change_or_cannot_be_read() {
        use std::cell::Cell;

        struct TestPermit<'a>(&'a Cell<bool>);
        impl Drop for TestPermit<'_> {
            fn drop(&mut self) {
                self.0.set(false);
            }
        }

        let active = Cell::new(false);
        let old = flow("192.168.10.20", IPPROTO_TCP, 443, 7);
        let new = flow("192.168.20.20", IPPROTO_TCP, 443, 8);
        let mut network = NetworkView {
            interfaces: vec![
                interface("Ethernet", 7, 6, "Ethernet"),
                interface("Wi-Fi", 8, 71, "Wi-Fi"),
            ],
            routes: vec![
                route(7, "192.168.10.0", 24, "0.0.0.0"),
                route(8, "192.168.20.0", 24, "0.0.0.0"),
            ],
        };
        network.interfaces[1].up = false;
        let permitted_in = |rules: &[Rule], candidate| {
            let mut active_rules = persistent_rules(true);
            active_rules.extend(rules.iter().cloned().map(|rule| (Action::Permit, rule)));
            permitted(&active_rules, candidate)
        };
        let mut lease = LanPermissions::default();
        lease
            .refresh(Some(&network), |rules| {
                assert!(permitted_in(rules, old));
                assert!(!permitted_in(rules, new));
                active.set(true);
                Ok(TestPermit(&active))
            })
            .unwrap();
        network.routes.reverse();
        network.routes.push(network.routes[1].clone());
        lease
            .refresh(Some(&network), |_| {
                panic!("identical filters must stay active")
            })
            .unwrap();
        assert!(active.get());
        for route in network.routes.iter_mut().filter(|route| route.luid == 7) {
            route.gateway = "192.168.20.1".into();
        }
        network.interfaces[1].up = true;
        lease
            .refresh(Some(&network), |rules| {
                assert!(
                    !active.get(),
                    "the old link must be revoked before installing the new link"
                );
                assert!(!permitted_in(rules, old));
                assert!(permitted_in(rules, new));
                active.set(true);
                Ok(TestPermit(&active))
            })
            .unwrap();

        lease
            .refresh(None, |_| {
                panic!("unavailable routes cannot justify a permission")
            })
            .unwrap();
        assert!(!active.get());
        assert!(lease.active.is_none());
        lease
            .refresh(Some(&network), |_| {
                active.set(true);
                Ok(TestPermit(&active))
            })
            .unwrap();
        network.routes[0].destination = "192.168.30.0".into();
        let error = lease
            .refresh(Some(&network), |_| {
                assert!(!active.get());
                Err(Error::new("FilterUnavailable", "test", "WFP fixture"))
            })
            .unwrap_err();
        assert_eq!(error.code, "FilterUnavailable");
        assert!(lease.active.is_none());
    }

    #[test]
    fn selective_and_custom_routing_do_not_get_full_tun_rules() {
        let directory = Path::new(r"C:\fixture\NetPulse");
        for route_mode in [
            RouteMode::Whitelist,
            RouteMode::Blacklist,
            RouteMode::Direct,
        ] {
            let prefs = Preferences {
                tun: true,
                route_mode,
                ..Default::default()
            };
            assert_eq!(
                FullTunProtection::new(&prefs, directory)
                    .err()
                    .unwrap()
                    .code,
                "UnsupportedKillSwitchMode"
            );
        }
        let prefs = Preferences {
            tun: true,
            bypass_domains: vec!["fixture.test".into()],
            ..Default::default()
        };
        assert_eq!(
            FullTunProtection::new(&prefs, directory)
                .err()
                .unwrap()
                .code,
            "UnsupportedKillSwitchMode"
        );
    }

    #[test]
    fn replacement_requires_the_same_policy_and_the_matching_recovery_record() {
        let directory = tempfile::tempdir().unwrap();
        let mut prefs = Preferences {
            tun: true,
            ..Default::default()
        };
        let policy = FullTunProtection::new(&prefs, directory.path()).unwrap();

        assert_eq!(
            policy.permit_replacement(&prefs, &[]).err().unwrap().code,
            "InvalidWfpJournal"
        );
        policy.rules.recovery().persist(directory.path()).unwrap();
        policy.rules.verify_recovery(directory.path()).unwrap();

        let different_owner = FullTunProtection::new(&prefs, directory.path()).unwrap();
        assert_eq!(
            different_owner
                .permit_replacement(&prefs, &[])
                .err()
                .unwrap()
                .code,
            "InvalidWfpJournal"
        );
        prefs.fake_ip = !prefs.fake_ip;
        assert_eq!(
            policy.permit_replacement(&prefs, &[]).err().unwrap().code,
            "KillSwitchPolicyChanged"
        );
    }
}
