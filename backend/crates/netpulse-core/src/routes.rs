//! Inspect IPv4/IPv6 routes through IP Helper. Never flush a system route table.
#[cfg(test)]
mod mtu_update_tests {
 use super::*;use std::cell::RefCell;
 fn rows()->[MIB_IPINTERFACE_ROW;2] {
  let mut a=MIB_IPINTERFACE_ROW::default();a.Family=AF_INET;a.NlMtu=1500;a.Metric=37;a.SitePrefixLength=24;
  let mut b=a;b.Family=AF_INET6;b.SitePrefixLength=64;[a,b]
 }
 #[test]
 fn changes_only_mtu_and_required_ipv4_prefix_field() {
  let initial=rows();let state=RefCell::new(initial);
  update_mtu_rows(&initial,1441,|family|Ok(state.borrow()[usize::from(family==AF_INET6)]),|row|{state.borrow_mut()[usize::from(row.Family==AF_INET6)]=*row;Ok(())}).unwrap();
  assert_eq!(state.borrow()[0].NlMtu,1441);assert_eq!(state.borrow()[1].NlMtu,1441);assert_eq!(state.borrow()[0].Metric,37);assert_eq!(state.borrow()[0].SitePrefixLength,0);assert_eq!(state.borrow()[1].SitePrefixLength,64);
 }
 #[test]
 fn second_family_failure_rolls_back_the_first_without_restart() {
  let initial=rows();let state=RefCell::new(initial);
  let error=update_mtu_rows(&initial,1441,|family|Ok(state.borrow()[usize::from(family==AF_INET6)]),|row|{if row.Family==AF_INET6{return Err(Error::new("FixtureFailure","test","owned fixture"));}state.borrow_mut()[0]=*row;Ok(())}).unwrap_err();
  assert_eq!(error.code,"FixtureFailure");assert_eq!(state.borrow()[0].NlMtu,1500);assert_eq!(state.borrow()[1].NlMtu,1500);
 }
 #[test]
 fn refuses_reused_luid_with_a_different_guid() {
  let interface=Interface{luid:12,index:3,guid:"owned".into(),alias:"NetPulse".into(),up:true,description:"Wintun".into(),kind:53};
  let owned=NetworkView{interfaces:vec![interface.clone()],routes:vec![]};let mut current=NetworkView{interfaces:vec![interface],routes:vec![]};
  assert!(owned_interface(&owned,&current).is_ok());current.interfaces[0].guid="foreign".into();assert!(owned_interface(&owned,&current).is_err());
 }
}
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, net::{IpAddr, Ipv4Addr, Ipv6Addr}};
use windows_sys::Win32::{NetworkManagement::IpHelper::*, Networking::WinSock::*};
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Interface {
    pub luid: u64,
    pub index: u32,
    pub guid: String,
    pub alias: String,
    pub up: bool,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub kind: u32,
}
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct Route {
    pub luid: u64,
    pub index: u32,
    pub destination: String,
    pub prefix: u8,
    pub gateway: String,
    pub metric: u32,
    pub protocol: i32,
    pub origin: i32,
    pub loopback: bool,
    pub publish: bool,
    pub immortal: bool,
    pub autoconfigure: bool,
    pub site_prefix: u8,
}
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct NetworkView {
    pub interfaces: Vec<Interface>,
    pub routes: Vec<Route>,
}

pub(crate) struct OnLinkLanRoute<'a> {
    pub interface: &'a Interface,
    pub address: IpAddr,
    pub prefix: u8,
    pub metric: u32,
}

pub(crate) fn on_link_lan_routes(view: &NetworkView) -> impl Iterator<Item = OnLinkLanRoute<'_>> {
    view.routes.iter().filter_map(|route| {
        if route.loopback || route.luid == 0 || !route.gateway.parse::<IpAddr>().ok()?.is_unspecified() {
            return None;
        }
        let address = route.destination.parse::<IpAddr>().ok()?;
        if !is_lan_prefix(address, route.prefix) {
            return None;
        }
        let interface = view.interfaces.iter().find(|interface| {
            interface.luid == route.luid && interface.index == route.index
                && interface.up && !interface.alias.is_empty()
                && !interface.alias.eq_ignore_ascii_case("NetPulse")
                && !matches!(interface.kind, 24 | 53)
                && !["wintun", "sing-tun"].iter().any(|name| interface.description.to_ascii_lowercase().contains(name))
        })?;
        Some(OnLinkLanRoute { interface, address, prefix: route.prefix, metric: route.metric })
    })
}

fn is_lan_prefix(address: IpAddr, prefix: u8) -> bool {
    match address {
        IpAddr::V4(address) if prefix <= 32 => match address.octets() {
            [10, ..] => prefix >= 8,
            [172, second, ..] if (16..=31).contains(&second) => prefix >= 12,
            [192, 168, ..] | [169, 254, ..] => prefix >= 16,
            _ => false,
        },
        IpAddr::V6(address) if prefix <= 128 => {
            (address.is_unique_local() && prefix >= 7)
                || (address.is_unicast_link_local() && prefix >= 10)
        }
        _ => false,
    }
}
pub fn interface_has_ipv6_default(view: &NetworkView, alias: &str) -> bool {
    view.interfaces
        .iter()
        .filter(|i| i.up && i.alias == alias)
        .any(|i| {
            view.routes
                .iter()
                .any(|r| r.luid == i.luid && r.destination == "::" && r.prefix == 0 && !r.loopback)
        })
}
/// A separate interface or a more-specific public route can carry IPv6.
pub(crate) fn has_ipv6_uplink(view: &NetworkView) -> bool {
    view.routes.iter().filter(|route| !route.loopback).any(|route| {
        let Ok(destination) = route.destination.parse::<Ipv6Addr>() else { return false };
        // Check for routes that intersect global unicast 2000::/3. A route
        // installed for just one public subnet may also bypass an IPv4-only TUN.
        let prefix = route.prefix.min(3);
        let mask = if prefix == 0 { 0 } else { u16::MAX << (16 - prefix) };
        route.prefix <= 128
            && destination.segments()[0] & mask == 0x2000 & mask
            && view.interfaces.iter().any(|interface| {
                route.luid == interface.luid && interface.up && interface.kind != 24
                    && !interface.alias.eq_ignore_ascii_case("NetPulse")
            })
    })
}
fn ip(addr: &SOCKADDR_INET) -> String {
    unsafe {
        if addr.si_family == AF_INET {
            std::net::Ipv4Addr::from(addr.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes()).to_string()
        } else if addr.si_family == AF_INET6 {
            std::net::Ipv6Addr::from(addr.Ipv6.sin6_addr.u.Byte).to_string()
        } else {
            "unknown".into()
        }
    }
}
fn route(row: &MIB_IPFORWARD_ROW2) -> Route {
    Route {
        luid: unsafe { row.InterfaceLuid.Value },
        index: row.InterfaceIndex,
        destination: ip(&row.DestinationPrefix.Prefix),
        prefix: row.DestinationPrefix.PrefixLength,
        gateway: ip(&row.NextHop),
        metric: row.Metric,
        protocol: row.Protocol,
        origin: row.Origin,
        loopback: row.Loopback,
        publish: row.Publish,
        immortal: row.Immortal,
        autoconfigure: row.AutoconfigureAddress,
        site_prefix: row.SitePrefixLength,
    }
}
fn native_routes() -> Result<Vec<MIB_IPFORWARD_ROW2>> {
    let mut ptr = std::ptr::null_mut();
    let code = unsafe { GetIpForwardTable2(AF_UNSPEC, &mut ptr) };
    if code != 0 {
        return Err(Error::new(
            "WindowsRoutingError",
            "routes-read",
            format!("GetIpForwardTable2 returned {code}"),
        ));
    }
    let rows =
        unsafe { std::slice::from_raw_parts((*ptr).Table.as_ptr(), (*ptr).NumEntries as usize) }
            .to_vec();
    unsafe { FreeMibTable(ptr as _) };
    Ok(rows)
}
pub fn inspect() -> Result<NetworkView> {
    let mut ptr = std::ptr::null_mut();
    let code = unsafe { GetIfTable2(&mut ptr) };
    if code != 0 {
        return Err(Error::new(
            "WindowsInterfaceError",
            "interfaces-read",
            format!("GetIfTable2 returned {code}"),
        ));
    }
    let rows =
        unsafe { std::slice::from_raw_parts((*ptr).Table.as_ptr(), (*ptr).NumEntries as usize) };
    let interfaces = rows
        .iter()
        .map(|r| {
            let end = r
                .Alias
                .iter()
                .position(|v| *v == 0)
                .unwrap_or(r.Alias.len());
            Interface {
                luid: unsafe { r.InterfaceLuid.Value },
                index: r.InterfaceIndex,
                guid: format!(
                    "{:08x}-{:04x}-{:04x}-{:02x?}",
                    r.InterfaceGuid.data1,
                    r.InterfaceGuid.data2,
                    r.InterfaceGuid.data3,
                    r.InterfaceGuid.data4
                ),
                alias: String::from_utf16_lossy(&r.Alias[..end]),
                up: r.OperStatus == 1,
                description: String::from_utf16_lossy(
                    &r.Description[..r
                        .Description
                        .iter()
                        .position(|v| *v == 0)
                        .unwrap_or(r.Description.len())],
                ),
                kind: r.Type,
            }
        })
        .collect();
    unsafe { FreeMibTable(ptr as _) };
    Ok(NetworkView {
        interfaces,
        routes: native_routes()?.iter().map(route).collect(),
    })
}
pub fn ensure_no_tun_conflict() -> Result<NetworkView> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
    loop {
        let view = inspect()?;
        match validate_tun_reuse(&view) {
            Ok(()) => return Ok(view),
            Err(error) if std::time::Instant::now() >= deadline => return Err(error),
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(100)),
        }
    }
}
/// The pinned Windows backend opens an existing Wintun adapter before starting
/// its exclusive session. A dormant adapter is not an active connection.
fn validate_tun_reuse(view: &NetworkView) -> Result<()> {
    for interface in &view.interfaces {
        if interface.alias.eq_ignore_ascii_case("NetPulse") {
            let wintun = interface.kind == 53
                && ["wintun", "sing-tun"]
                    .iter()
                    .any(|name| interface.description.to_ascii_lowercase().contains(name));
            if interface.up || !wintun {
                return Err(Error::new(
                    "TunInterfaceConflict",
                    "tun-prepare",
                    "Адаптер NetPulse занят другим подключением или не является Wintun. Завершите старый клиент и отключите его VPN; чужие адаптеры не удаляются.",
                ));
            }
        }
    }
    Ok(())
}

fn same_tun_identity(previous: &Interface, current: &Interface) -> bool {
    previous.alias.eq_ignore_ascii_case("NetPulse")
        && current.alias.eq_ignore_ascii_case("NetPulse")
        && previous.luid == current.luid
        && previous.guid == current.guid
        && previous.index == current.index
}

/// A LUID can refer to a different interface after the original adapter is
/// removed. Only rows on an interface with the original identity concern us.
pub(crate) fn remaining_owned_interface_routes(owned: &NetworkView, current: &NetworkView) -> bool {
    current.interfaces.iter().any(|interface| {
        owned.interfaces.iter().any(|previous| same_tun_identity(previous, interface))
            && current.routes.iter().any(|route| route.luid == interface.luid && route.index == interface.index)
    })
}

fn removable_route(owned: &NetworkView, current: &NetworkView, record: &Route) -> bool {
    owned.routes.contains(record) && current.interfaces.iter().any(|interface| {
        interface.luid == record.luid && interface.index == record.index
            && owned.interfaces.iter().any(|previous| same_tun_identity(previous, interface))
    })
}

/// Only rows captured on this session's own LUID/GUID are eligible for deletion.
/// Changes to another route or a modified metric are preserved.
pub fn cleanup_owned(owned: &NetworkView) -> Result<usize> {
    let current = inspect()?;
    let mut removed = 0;
    for row in native_routes()? {
        let record = route(&row);
        if removable_route(owned, &current, &record) {
            let code = unsafe { DeleteIpForwardEntry2(&row) };
            if code != 0 && code != 1168 {
                return Err(Error::new(
                    "RouteRestoreFailed",
                    "tun-cleanup",
                    format!("Deleting an owned route returned Windows error {code}"),
                ));
            }
            removed += 1;
        }
    }
    Ok(removed)
}
pub fn capture_owned() -> Result<NetworkView> {
    let mut view = inspect()?;
    view.interfaces.retain(|i| i.alias.eq_ignore_ascii_case("NetPulse"));
    let luids: Vec<_> = view.interfaces.iter().map(|i| i.luid).collect();
    view.routes.retain(|r| luids.contains(&r.luid));
    Ok(view)
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RouteFamilies {
    pub ipv4: bool,
    pub ipv6: bool,
}
fn owned_interface<'a>(owned:&NetworkView,current:&'a NetworkView)->Result<&'a Interface> {
    let matches=current.interfaces.iter().filter(|i|i.up&&i.alias=="NetPulse"&&owned.interfaces.iter().any(|o|o.alias=="NetPulse"&&o.luid==i.luid&&o.guid==i.guid&&o.index==i.index)).collect::<Vec<_>>();
    if matches.len()!=1 {return Err(Error::new("TunOwnershipChanged","mtu-update","Виртуальный адаптер изменился; MTU не изменён"));}
    Ok(matches[0])
}
fn update_mtu_rows(rows:&[MIB_IPINTERFACE_ROW],mtu:u32,mut read:impl FnMut(u16)->Result<MIB_IPINTERFACE_ROW>,mut write:impl FnMut(&MIB_IPINTERFACE_ROW)->Result<()>)->Result<()> {
    let mut changed=Vec::<MIB_IPINTERFACE_ROW>::new();
    for original in rows {
        if original.NlMtu==mtu {continue;}
        let result=(||{
            let mut row=read(original.Family)?;
            if row.NlMtu!=original.NlMtu{return Err(Error::new("TunMtuChanged","mtu-update","MTU изменён другой операцией; проверка остановлена"));}
            row.NlMtu=mtu;if row.Family==AF_INET{row.SitePrefixLength=0;}
            write(&row)?;changed.push(*original);
            if read(original.Family)?.NlMtu!=mtu{return Err(Error::new("MtuUpdateFailed","mtu-update","Windows не подтвердила MTU виртуального адаптера"));}
            Ok(())
        })();
        if let Err(error)=result {
            let mut rollback_failed=false;
            for old in changed.iter().rev() {
                match read(old.Family) {
                    Ok(mut current) if current.NlMtu==mtu=>{current.NlMtu=old.NlMtu;if current.Family==AF_INET{current.SitePrefixLength=0;}if write(&current).is_err()||!read(old.Family).is_ok_and(|r|r.NlMtu==old.NlMtu){rollback_failed=true;}},
                    Ok(current) if current.NlMtu==old.NlMtu=>(),
                    _=>rollback_failed=true,
                }
            }
            if rollback_failed{return Err(Error::new("MtuRestoreFailed","mtu-update","Не удалось подтвердить восстановление MTU. Чужие изменения сохранены; переподключитесь перед новым тестом."));}
            return Err(error);
        }
    }
    Ok(())
}
/// Change only this session's captured adapter; never touch physical interfaces.
pub fn set_owned_mtu(owned:&NetworkView,families:RouteFamilies,mtu:u16)->Result<()> {
    if !(1280..=9000).contains(&mtu){return Err(Error::new("InvalidMtu","mtu-update","MTU must be 1280–9000"));}
    let identity=owned_interface(owned,&inspect()?)?.clone();
    let read=|family:u16|->Result<MIB_IPINTERFACE_ROW>{
        let current=inspect()?;let interface=owned_interface(owned,&current)?;
        if interface.luid!=identity.luid{return Err(Error::new("TunOwnershipChanged","mtu-update","Виртуальный адаптер изменился"));}
        let mut row=MIB_IPINTERFACE_ROW::default();unsafe{InitializeIpInterfaceEntry(&mut row)};
        row.Family=family;row.InterfaceLuid.Value=identity.luid;
        let code=unsafe{GetIpInterfaceEntry(&mut row)};
        if code!=0{return Err(Error::new("MtuReadFailed","mtu-update",format!("Windows не прочитала MTU ({code})")));}
        Ok(row)
    };
    let write=|row:&MIB_IPINTERFACE_ROW|->Result<()> {
        let current=inspect()?;owned_interface(owned,&current)?;
        let mut update=*row;let code=unsafe{SetIpInterfaceEntry(&mut update)};
        if code!=0{return Err(Error::new("MtuUpdateFailed","mtu-update",format!("Windows не изменила MTU ({code})")));}Ok(())
    };
    let mut rows=Vec::new();if families.ipv4{rows.push(read(AF_INET)?);}if families.ipv6{rows.push(read(AF_INET6)?);}
    if rows.is_empty(){return Err(Error::new("TunRequired","mtu-update","TUN не готов"));}
    update_mtu_rows(&rows,u32::from(mtu),read,write)
}
pub fn default_routes_present(view: &NetworkView, families: RouteFamilies) -> bool {
    view.interfaces.iter().any(|interface| default_routes_present_on(view, interface, families))
}

pub(crate) fn owned_default_routes_present(
    owned: &NetworkView,
    current: &NetworkView,
    families: RouteFamilies,
) -> bool {
    current.interfaces.iter().any(|interface| {
        owned.interfaces.iter().any(|previous| same_tun_identity(previous, interface))
            && default_routes_present_on(current, interface, families)
    })
}

pub fn default_routes_present_on(view: &NetworkView, interface: &Interface, families: RouteFamilies) -> bool {
    if !interface.up || (!families.ipv4 && !families.ipv6) {
        return false;
    }
    let present = |destination: &str, prefix: u8| {
        view.routes.iter().any(|r| {
            r.destination == destination
                && r.prefix == prefix
                && r.luid == interface.luid
        })
    };
    (!families.ipv4 || present("0.0.0.0", 0) || (present("0.0.0.0", 1) && present("128.0.0.0", 1)))
        && (!families.ipv6 || present("::", 0) || (present("::", 1) && present("8000::", 1)))
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct RouteSelection {
    pub tun: usize,
    pub outside_tun: usize,
    pub unknown: usize,
}

pub(crate) struct RouteEvidence {
    pub public_ipv4: RouteSelection,
    pub public_ipv6: RouteSelection,
    pub lan: RouteSelection,
}

/// Ask the Windows routing table which interface would be selected. This only
/// looks up a route in the current compartment and sends no packets.
fn best_interface(destination: IpAddr) -> Option<u32> {
    let address = match destination {
        IpAddr::V4(address) => SOCKADDR_INET { Ipv4: SOCKADDR_IN {
            sin_family: AF_INET,
            sin_addr: IN_ADDR { S_un: IN_ADDR_0 { S_addr: u32::from_ne_bytes(address.octets()) } },
            ..Default::default()
        } },
        IpAddr::V6(address) => SOCKADDR_INET { Ipv6: SOCKADDR_IN6 {
            sin6_family: AF_INET6,
            sin6_addr: IN6_ADDR { u: IN6_ADDR_0 { Byte: address.octets() } },
            ..Default::default()
        } },
    };
    let mut index = 0;
    (unsafe { GetBestInterfaceEx(std::ptr::from_ref(&address).cast(), &mut index) } == 0
        && index != 0).then_some(index)
}

fn local_candidate(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => address.is_private() || address.is_link_local(),
        // A link-local IPv6 route requires a scope ID. Specifying an interface
        // here would influence the selection we are trying to observe.
        IpAddr::V6(address) => address.is_unique_local(),
    }
}

fn lan_destinations(view: &NetworkView) -> BTreeSet<IpAddr> {
    let mut destinations = BTreeSet::new();
    for route in view.routes.iter().filter(|route| !route.loopback) {
        if !view.interfaces.iter().any(|interface| {
            interface.luid == route.luid && interface.up
                && !interface.alias.eq_ignore_ascii_case("NetPulse")
                && !matches!(interface.kind, 24 | 53)
        }) {
            continue;
        }
        let Ok(next_hop) = route.gateway.parse::<IpAddr>() else { continue };
        if local_candidate(next_hop) {
            destinations.insert(next_hop);
        }
        if next_hop.is_unspecified()
            && let Ok(subnet) = route.destination.parse::<IpAddr>()
            && local_candidate(subnet)
        {
            let sample = match subnet {
                IpAddr::V4(address) if (8..=31).contains(&route.prefix) =>
                    u32::from(address).checked_add(1).map(|ip| IpAddr::V4(Ipv4Addr::from(ip))),
                IpAddr::V6(address) if (7..=127).contains(&route.prefix) =>
                    u128::from(address).checked_add(1).map(|ip| IpAddr::V6(Ipv6Addr::from(ip))),
                _ => None,
            };
            if let Some(sample) = sample.filter(|address| local_candidate(*address)) {
                destinations.insert(sample);
            }
        }
    }
    destinations
}

fn inspect_route_selection(
    view: &NetworkView,
    mut lookup: impl FnMut(IpAddr) -> Option<u32>,
) -> RouteEvidence {
    let mut classify = |addresses: &[IpAddr]| {
        let mut result = RouteSelection::default();
        for &address in addresses {
            let selected = lookup(address)
                .and_then(|index| view.interfaces.iter().find(|interface| interface.index == index && interface.up));
            match selected {
                Some(interface) if interface.alias.eq_ignore_ascii_case("NetPulse") => result.tun += 1,
                Some(_) => result.outside_tun += 1,
                None => result.unknown += 1,
            }
        }
        result
    };
    let local = lan_destinations(view);
    let samples = local.iter().filter(|ip| ip.is_ipv4()).take(8)
        .chain(local.iter().filter(|ip| ip.is_ipv6()).take(8))
        .copied().collect::<Vec<_>>();
    // Sample both IPv4 default-route halves and distinct public IPv6 prefixes.
    // They are routing-table query targets only.
    RouteEvidence {
        public_ipv4: classify(&[Ipv4Addr::new(1, 1, 1, 1).into(), Ipv4Addr::new(208, 67, 222, 222).into()]),
        public_ipv6: classify(&[Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111).into(),
            Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888).into()]),
        lan: classify(&samples),
    }
}

pub(crate) fn route_evidence(view: &NetworkView) -> RouteEvidence {
    inspect_route_selection(view, best_interface)
}
/// Bind diagnostic TCP to the best live default interface outside userspace TUN adapters.
/// IP_UNICAST_IF uses network byte order; IPV6_UNICAST_IF uses host byte order.
pub fn bind_outside_tun(
    socket: &tokio::net::TcpSocket,
    destination: std::net::IpAddr,
) -> std::io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    let view = inspect().map_err(std::io::Error::other)?;
    let selected = diagnostic_interface(&view, destination).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NetworkUnreachable,
            "No default interface outside userspace TUN; use HTTPS through profile",
        )
    })?;
    let value = if destination.is_ipv4() {
        selected.to_be()
    } else {
        selected
    };
    let (level, option) = if destination.is_ipv4() {
        (IPPROTO_IP, IP_UNICAST_IF)
    } else {
        (IPPROTO_IPV6, IPV6_UNICAST_IF)
    };
    if unsafe {
        setsockopt(
            socket.as_raw_socket() as _,
            level,
            option,
            &value as *const u32 as _,
            4,
        )
    } != 0
    {
        return Err(std::io::Error::from_raw_os_error(unsafe {
            WSAGetLastError()
        }));
    }
    Ok(())
}

/// Use the physical/default uplink for transport sockets rather than recapturing
/// an isolated probe or Xray bridge in an already active userspace TUN.
pub fn outbound_interface() -> Option<String> {
    let view = inspect().ok()?;
    outbound_interface_in(&view).map(|interface| interface.alias.clone())
}

pub(crate) fn outbound_interface_in(view: &NetworkView) -> Option<&Interface> {
    let index = diagnostic_interface(view, "1.1.1.1".parse().ok()?)
        .or_else(|| diagnostic_interface(view, "2606:4700:4700::1111".parse().ok()?))?;
    view.interfaces
        .iter()
        .find(|i| i.index == index)
}
pub(crate) fn interface_metric(index: u32, ipv4: bool) -> u32 {
    let mut row = MIB_IPINTERFACE_ROW {
        Family: if ipv4 { AF_INET } else { AF_INET6 },
        InterfaceIndex: index,
        ..Default::default()
    };
    if unsafe { GetIpInterfaceEntry(&mut row) } == 0 { row.Metric } else { 0 }
}

fn diagnostic_interface(view: &NetworkView, destination: std::net::IpAddr) -> Option<u32> {
    view.routes
        .iter()
        .filter(|r| r.prefix == 0 && (r.destination == "0.0.0.0") == destination.is_ipv4())
        .filter_map(|r| {
            view.interfaces
                .iter()
                .find(|i| {
                    i.luid == r.luid
                        && i.up
                        && !i.alias.eq_ignore_ascii_case("NetPulse")
                        && !matches!(i.kind, 24 | 53)
                        && !["wintun", "sing-tun"]
                            .iter()
                            .any(|name| i.description.to_ascii_lowercase().contains(name))
                })
                .map(|i| (r, i))
        })
        .min_by_key(|(r, i)| r.metric.saturating_add(interface_metric(i.index, destination.is_ipv4())))
        .map(|(_, i)| i.index)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_preserves_foreign_or_modified_routes_without_mistaking_a_reused_luid_for_ours() {
        let owned = NetworkView {
            interfaces: vec![Interface {
                luid: 14, index: 8, guid: "owned".into(), alias: "NetPulse".into(),
                up: true, description: "Wintun".into(), kind: 53,
            }],
            routes: vec![Route { luid: 14, index: 8, destination: "0.0.0.0".into(), ..Default::default() }],
        };
        let mut current = owned.clone();
        assert!(remaining_owned_interface_routes(&owned, &current));
        assert!(removable_route(&owned, &current, &current.routes[0]));

        current.routes[0].metric = 50;
        assert!(remaining_owned_interface_routes(&owned, &current));
        assert!(!removable_route(&owned, &current, &current.routes[0]));

        current = owned.clone();
        current.interfaces[0].guid = "foreign".into();
        assert!(!remaining_owned_interface_routes(&owned, &current));
        assert!(!removable_route(&owned, &current, &current.routes[0]));

        current = owned.clone();
        current.interfaces[0].up = false;
        current.routes.clear();
        assert!(!remaining_owned_interface_routes(&owned, &current));
    }

    #[test]
    fn ipv6_uplink_can_use_a_separate_adapter() {
        let fixture = |index: u32, kind, alias: &str| Interface {
            index, luid: u64::from(index), kind, alias: alias.into(), up: true,
            guid: format!("fixture-{index}"), description: String::new(),
        };
        let mut view = NetworkView {
            interfaces: vec![fixture(7, 6, "Wi-Fi"), fixture(12, 53, "NetPulse"), fixture(13, 131, "Teredo")],
            routes: vec![
                Route { luid: 7, destination: "0.0.0.0".into(), ..Default::default() },
                Route { luid: 12, destination: "::".into(), ..Default::default() },
                Route { luid: 13, destination: "::".into(), ..Default::default() },
            ],
        };
        assert!(!interface_has_ipv6_default(&view, "Wi-Fi"));
        assert!(has_ipv6_uplink(&view));
        view.routes[2].destination = "2001:4860::".into();
        view.routes[2].prefix = 32;
        assert!(has_ipv6_uplink(&view));
        view.routes[2].destination = "fd12:3456::".into();
        assert!(!has_ipv6_uplink(&view));
        view.routes[2].destination = "::".into();
        view.routes[2].prefix = 1;
        assert!(has_ipv6_uplink(&view));
        view.interfaces[2].up = false;
        assert!(!has_ipv6_uplink(&view));
    }

    #[test]
    fn preferred_routes_can_disagree_with_the_tun_default_routes() {
        let interface = |index, alias: &str, up, kind| Interface {
            luid: u64::from(index), index, guid: format!("fixture-{index}"),
            alias: alias.into(), up, description: String::new(), kind,
        };
        let route = |luid, destination: &str, prefix, gateway: &str| Route {
            luid, destination: destination.into(), prefix, gateway: gateway.into(),
            ..Default::default()
        };
        let view = NetworkView {
            interfaces: vec![
                interface(10, "NetPulse", true, 53),
                interface(20, "Ethernet", true, 6),
                interface(30, "Inactive", false, 6),
            ],
            routes: vec![
                route(10, "0.0.0.0", 0, "0.0.0.0"),
                route(10, "::", 0, "::"),
                route(10, "172.31.255.0", 30, "0.0.0.0"),
                route(20, "0.0.0.0", 0, "192.168.1.1"),
                route(20, "192.168.1.0", 24, "0.0.0.0"),
                route(20, "fd12:3456::", 64, "::"),
                route(20, "::", 0, "fe80::1"),
                route(30, "10.0.0.0", 24, "0.0.0.0"),
            ],
        };
        assert!(default_routes_present(&view, RouteFamilies { ipv4: true, ipv6: true }));
        let evidence = inspect_route_selection(&view, |ip| match ip.to_string().as_str() {
            "1.1.1.1" | "192.168.1.1" => Some(10),
            "208.67.222.222" | "fd12:3456::1" => Some(20),
            "2606:4700:4700::1111" => Some(30),
            "2001:4860:4860::8888" => None,
            _ => panic!("unexpected routing lookup for {ip}"),
        });
        assert_eq!(evidence.public_ipv4, RouteSelection { tun: 1, outside_tun: 1, unknown: 0 });
        assert_eq!(evidence.public_ipv6, RouteSelection { tun: 0, outside_tun: 0, unknown: 2 });
        assert_eq!(evidence.lan, RouteSelection { tun: 1, outside_tun: 1, unknown: 0 });
    }

    #[test]
    fn windows_interface_lookup_resolves_ipv4_loopback_without_sending_traffic() {
        let view = inspect().unwrap();
        let index = best_interface(Ipv4Addr::LOCALHOST.into()).unwrap();
        assert!(view.interfaces.iter().any(|interface| interface.index == index && interface.kind == 24));
    }
    #[test]
    fn ipv6_default_must_belong_to_selected_up_physical_interface() {
        let mut view = NetworkView {
            interfaces: vec![Interface {
                luid: 1,
                index: 1,
                guid: "fixture".into(),
                alias: "Ethernet".into(),
                up: true,
                description: "fixture".into(),
                kind: 6,
            }],
            routes: vec![Route {
                luid: 2,
                destination: "::".into(),
                prefix: 0,
                ..Default::default()
            }],
        };
        assert!(!interface_has_ipv6_default(&view, "Ethernet"));
        view.routes[0].luid = 1;
        assert!(interface_has_ipv6_default(&view, "Ethernet"));
        view.interfaces[0].up = false;
        assert!(!interface_has_ipv6_default(&view, "Ethernet"));
    }
    #[test]
    fn tcp_diagnostic_ignores_other_vpn_tun_even_with_a_better_metric() {
        let interface = |luid, kind, alias: &str, description: &str| Interface {
            luid,
            index: luid as u32,
            guid: format!("fixture-{luid}"),
            alias: alias.into(),
            description: description.into(),
            kind,
            up: true,
        };
        let view = NetworkView {
            interfaces: vec![
                interface(9991, 53, "foreign-tun", "sing-tun Tunnel"),
                interface(9992, 6, "Ethernet", "Ethernet fixture"),
                interface(9993, 53, "NetPulse", "Wintun"),
            ],
            routes: vec![
                Route {
                    luid: 9991,
                    prefix: 0,
                    destination: "0.0.0.0".into(),
                    metric: 0,
                    ..Route::default()
                },
                Route {
                    luid: 9992,
                    prefix: 0,
                    destination: "0.0.0.0".into(),
                    metric: 100,
                    ..Route::default()
                },
            ],
        };
        assert_eq!(
            diagnostic_interface(&view, "203.0.113.1".parse().unwrap()),
            Some(9992)
        );
        let only_tun = NetworkView {
            interfaces: view
                .interfaces
                .into_iter()
                .filter(|i| i.kind == 53)
                .collect(),
            routes: view.routes,
        };
        assert_eq!(
            diagnostic_interface(&only_tun, "203.0.113.1".parse().unwrap()),
            None
        );
    }
    #[test]
    fn windows_route_snapshot_read_only() {
        let v = inspect().unwrap();
        assert!(!v.interfaces.is_empty());
        assert!(v.routes.iter().all(|r| r.prefix <= 128));
    }
    #[test]
    fn readiness_requires_live_interface_and_both_ip_families() {
        let dual_stack = RouteFamilies { ipv4: true, ipv6: true };
        let ipv4_only = RouteFamilies { ipv4: true, ipv6: false };
        let interface = Interface {
            description: "Wintun Userspace Tunnel".into(),
            kind: 53,
            luid: 10,
            index: 1,
            guid: "owned".into(),
            alias: "NetPulse".into(),
            up: true,
        };
        let route = |destination: &str, prefix| Route {
            luid: 10,
            index: 1,
            destination: destination.into(),
            prefix,
            gateway: "0.0.0.0".into(),
            metric: 0,
            ..Route::default()
        };
        let mut v = NetworkView {
            interfaces: vec![interface],
            routes: vec![route("172.31.255.0", 30)],
        };
        assert!(!default_routes_present(&v, dual_stack));
        assert!(!default_routes_present(&v, ipv4_only));
        v.routes = vec![route("0.0.0.0", 1), route("128.0.0.0", 1), route("::", 1)];
        assert!(!default_routes_present(&v, dual_stack));
        assert!(default_routes_present(&v, ipv4_only));
        v.routes.push(route("8000::", 1));
        assert!(default_routes_present(&v, dual_stack));
        let owned = v.clone();
        assert!(owned_default_routes_present(&owned, &v, dual_stack));
        v.interfaces[0].guid = "replacement".into();
        assert!(!owned_default_routes_present(&owned, &v, dual_stack));
        v.interfaces[0].guid = owned.interfaces[0].guid.clone();
        v.interfaces[0].index += 1;
        assert!(!owned_default_routes_present(&owned, &v, dual_stack));
        v.interfaces[0].index = owned.interfaces[0].index;
        assert!(!default_routes_present(&v, RouteFamilies::default()));
        v.routes[2].luid = 11;
        v.routes[3].luid = 11;
        let mut other = v.interfaces[0].clone(); other.luid = 11; v.interfaces.push(other);
        assert!(!default_routes_present(&v, dual_stack));
        v.routes[2].luid = 10; v.routes[3].luid = 10;
        v.interfaces[0].up = false;
        assert!(!default_routes_present(&v, dual_stack));
        assert!(!default_routes_present(&v, ipv4_only));
    }
    #[test]
    fn dormant_wintun_can_be_reused_but_live_or_foreign_adapters_cannot() {
        let mut view = NetworkView {
            interfaces: vec![Interface {
                luid: 42,
                index: 7,
                guid: "fixture".into(),
                alias: "NetPulse".into(),
                up: false,
                description: "Wintun Userspace Tunnel".into(),
                kind: 53,
            }],
            routes: vec![],
        };
        assert!(validate_tun_reuse(&view).is_ok());
        view.interfaces[0].up = true;
        assert_eq!(
            validate_tun_reuse(&view).unwrap_err().code,
            "TunInterfaceConflict"
        );
        view.interfaces[0].up = false;
        view.interfaces[0].description = "Ethernet".into();
        assert!(validate_tun_reuse(&view).is_err());
        view.interfaces[0].alias = "Other VPN".into();
        assert!(validate_tun_reuse(&view).is_ok());
    }
}
