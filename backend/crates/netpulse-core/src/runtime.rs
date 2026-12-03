//! One routing/TUN engine; an authenticated loopback Xray bridge only when required.
use crate::{
    Error, Result,
    engine::{self, Engine},
    model::{Preferences, Profile, RouteMode},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
pub const XRAY_VERSION: &str = "26.11.9";
pub const XRAY_SHA256: &str = "1ca7a2cf61ba2c5d20b21a80d405b57933939751081cb289f07bd8ddf7cc3185";
pub const XRAY_ARCHIVE_SHA256: &str =
    "1262522266337b824f07beb8e1375786b437683b3890105469088f8e17e0a69d";
pub(crate) const PREVIOUS_BUNDLED_XRAY_SHA256: &str = "d5b558191cccb1e92a5772b68b8cab67717b26f634b0f15153215f65ae982a7e";
pub fn free_port() -> Result<u16> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")
        .map_err(|e| Error::io("runtime-port", e))?
        .local_addr()
        .map_err(|e| Error::io("runtime-port", e))?
        .port())
}
/// Keep a split tunnel from advertising a default IPv6 route that its direct
/// traffic cannot use. Global/blacklist VPNs retain server-side IPv6; an explicit
/// dual-stack choice is always honored. Unknown capability never disables IPv6.
pub(crate) fn tun_uses_ipv6(prefs: &Preferences, physical_ipv6: Option<bool>) -> bool {
    match prefs.ipv6_mode.as_str() {
        "ipv4_only" => false,
        "dual_stack" => true,
        _ => physical_ipv6 != Some(false) || !matches!(prefs.route_mode, RouteMode::Whitelist | RouteMode::Direct),
    }
}

pub(crate) fn apply_ipv6_policy(config: &mut Value,prefs:&Preferences,physical_ipv6:Option<bool>) {
    if !prefs.effective_tun() || tun_uses_ipv6(prefs, physical_ipv6) { return }
    if let Some(inbounds)=config["inbounds"].as_array_mut() {
        for inbound in inbounds.iter_mut().filter(|v|v["type"]=="tun") {
            if let Some(addresses)=inbound["address"].as_array_mut(){addresses.retain(|v|v.as_str().is_none_or(|s|!s.contains(':')))}
        }
    }
    config["dns"]["strategy"]=json!("ipv4_only");
    if let Some(servers)=config["dns"]["servers"].as_array_mut() {
        for server in servers.iter_mut().filter(|v|v["type"]=="fakeip") {server.as_object_mut().unwrap().remove("inet6_range");}
    }
    // IP routing rules may have an explicit resolve action overriding DNS defaults.
    if let Some(rules)=config["route"]["rules"].as_array_mut() {
        for rule in rules.iter_mut().filter(|r|r["action"]=="resolve"){rule["strategy"]=json!("ipv4_only");}
    }
}

#[cfg(windows)]
fn split_tun_lan_routes<'a>(
    prefs: &Preferences,
    view: Option<&'a crate::routes::NetworkView>,
    mut interface_metric: impl FnMut(u32, bool) -> u32,
) -> Vec<engine::LanRoute<'a>> {
    if !prefs.effective_tun() || !matches!(prefs.route_mode, RouteMode::Whitelist | RouteMode::Blacklist) {
        return Vec::new();
    }
    let Some(view) = view else { return Vec::new() };
    let mut metrics = std::collections::BTreeMap::new();
    let mut candidates: Vec<_> = crate::routes::on_link_lan_routes(view)
        .map(|route| {
            let index = route.interface.index;
            let ipv4 = route.address.is_ipv4();
            let metric = *metrics.entry((index, ipv4)).or_insert_with(|| interface_metric(index, ipv4));
            (std::cmp::Reverse(route.prefix), route.metric.saturating_add(metric), index, route)
        })
        .collect();
    candidates.sort_by_key(|candidate| (candidate.0, candidate.1, candidate.2));

    let mut used_prefixes = std::collections::BTreeSet::new();
    candidates.into_iter().filter_map(|(_, _, _, route)| {
        used_prefixes.insert((route.address, route.prefix)).then(|| engine::LanRoute {
            interface_index: route.interface.index,
            interface_alias: &route.interface.alias,
            cidr: format!("{}/{}", route.address, route.prefix),
        })
    }).collect()
}

#[cfg(windows)]
fn configure_windows_outbounds(
    config: &mut Value,
    bridge: Option<&mut Value>,
    prefs: &Preferences,
    host: &str,
    view: Option<&crate::routes::NetworkView>,
) {
    // Test connections for a switch also need to bypass an already active TUN.
    let avoid_tun = prefs.effective_tun() || view.is_none_or(|view| {
        view.interfaces.iter().any(|interface| {
            interface.up && interface.alias.eq_ignore_ascii_case("NetPulse")
        })
    });
    config["route"]["auto_detect_interface"] = json!(avoid_tun);
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
    if !avoid_tun || loopback {
        return;
    }
    let Some(view) = view else { return };
    let Some(interface) = crate::routes::outbound_interface_in(view) else { return };
    if let Some(xray) = bridge {
        let index = usize::from(prefs.fragmentation.enabled);
        let outbound = &mut xray["outbounds"][index];
        if outbound["streamSettings"]["sockopt"].is_null() {
            outbound["streamSettings"]["sockopt"] = json!({});
        }
        outbound["streamSettings"]["sockopt"]["interface"] = json!(interface.alias);
    } else {
        config["outbounds"][0]["bind_interface"] = json!(interface.alias);
    }
    // The local SOCKS bridge is deliberately left on loopback.
    config["outbounds"][1]["bind_interface"] = json!(interface.alias);
    if !crate::routes::interface_has_ipv6_default(view, &interface.alias) {
        config["outbounds"][1]["domain_resolver"] =
            json!({"server":"bootstrap","strategy":"prefer_ipv4"});
    }
}

pub fn verify_xray(path: &Path) -> Result<()> {
    std::fs::File::open(path).map_err(|e| crate::engine::component_access_error(&path.to_string_lossy(), e))?;
    if crate::core_releases::verify_custom(path, "xray")? {
        return Ok(());
    }
    let actual=crate::core_releases::hash(path)?;
    if [XRAY_SHA256,PREVIOUS_BUNDLED_XRAY_SHA256,"c77a00eb84fb93ae044c2d771a1cabcc033b81e487253fbc35b12df6879c1e15","a743b8c2ce49cb33d6c1cf764c780bf1a475d746ad7485e7c3fcfe6458511c92","15c2d007954ac53ba69b80ec91242786b3c0b71d52649165b4ca1d5cc96ef8f1"].contains(&actual.as_str()) {return Ok(());}
    Err(Error::new("EngineHashMismatch","xray-verify","Xray executable differs from approved official releases"))
}

pub struct RuntimePlan {
    pub config: Value,
    pub bridge: Option<Value>,
    pub probe_port: u16,
    pub direct_probe_port: u16,
    bridge_port: u16,
    pub xray_path: PathBuf,
}
impl Drop for RuntimePlan {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        fn wipe(value: &mut Value) {
            match value {
                Value::String(s) => s.zeroize(),
                Value::Object(m) => m.values_mut().for_each(wipe),
                Value::Array(a) => a.iter_mut().for_each(wipe),
                _ => (),
            }
        }
        wipe(&mut self.config);
        if let Some(bridge) = &mut self.bridge {
            wipe(bridge);
        }
    }
}
impl RuntimePlan {
    #[cfg(windows)]
    pub fn tun_route_families(&self) -> crate::routes::RouteFamilies {
        let mut families = crate::routes::RouteFamilies::default();
        if let Some(inbounds) = self.config["inbounds"].as_array() {
            for inbound in inbounds.iter().filter(|v| v["type"] == "tun") {
                if let Some(addresses) = inbound["address"].as_array() {
                    for address in addresses.iter().filter_map(Value::as_str) {
                        if let Some(ip) = address.split('/').next().and_then(|s| s.parse::<std::net::IpAddr>().ok()) {
                            families.ipv4 |= ip.is_ipv4();
                            families.ipv6 |= ip.is_ipv6();
                        }
                    }
                }
            }
        }
        families
    }
    pub fn new(
        engine_path: &Path,
        profile: &Profile,
        prefs: &Preferences,
        api_port: u16,
        api_secret: &str,
        proxy_secret: &str,
        probe_ports: [u16; 2],
    ) -> Result<Self> {
        let [probe_port, direct_probe_port] = probe_ports;
        profile.validate()?;
        prefs.validate()?;
        let resolved = profile.resolved_with(prefs)?;
        let profile = &resolved;
        let mut routed = profile.clone();
        let mut bridge = None;
        let mut bridge_port = 0;
        let use_xray = crate::transport_options::use_xray(profile, prefs)?;
        if use_xray {
            bridge_port = free_port()?;
            let password = uuid::Uuid::new_v4().to_string();
            let mut xray = xray_config(profile, bridge_port, &password)?;
            crate::transport_options::apply_xray(&mut xray, prefs);
            xray["log"]["loglevel"]=json!(match prefs.logging_level.as_str(){"DEBUG"=>"debug","WARNING"=>"warning","ERROR"=>"error",_=>"info"});
            bridge = Some(xray);
            routed.outbound = json!({"type":"socks","server":"127.0.0.1","server_port":bridge_port,"username":"netpulse","password":password,"version":"5"});
        }
        #[cfg(windows)]
        let view = crate::routes::inspect().ok();
        #[cfg(windows)]
        let lan_routes = split_tun_lan_routes(prefs, view.as_ref(), crate::routes::interface_metric);
        #[cfg(not(windows))]
        let lan_routes = [];
        let mut config = engine::configuration_with_lan(&routed, prefs, api_port, api_secret, proxy_secret, &lan_routes)?;
        #[cfg(windows)]
        let physical_ipv6 = {
            configure_windows_outbounds(
                &mut config, bridge.as_mut(), prefs,
                profile.outbound["server"].as_str().unwrap_or(""), view.as_ref(),
            );
            view.as_ref().map(crate::routes::has_ipv6_uplink)
        };
        #[cfg(not(windows))]
        let physical_ipv6 = None;
        apply_ipv6_policy(&mut config,prefs,physical_ipv6);
        // Diagnostics always traverse the selected outbound, even if this GUI is
        // excluded by a process whitelist. Normal traffic retains its actual rules.
        config["inbounds"].as_array_mut().unwrap().push(json!({"type":"mixed","tag":"diagnostic-proxy","listen":"127.0.0.1","listen_port":probe_port,"users":[{"username":"netpulse","password":proxy_secret}]}));
        config["route"]["rules"].as_array_mut().unwrap().insert(
            0,
            json!({"inbound":"diagnostic-proxy","action":"route","outbound":"proxy"}),
        );
        config["inbounds"].as_array_mut().unwrap().push(json!({"type":"mixed","tag":"diagnostic-direct","listen":"127.0.0.1","listen_port":direct_probe_port,"users":[{"username":"netpulse","password":proxy_secret}]}));
        config["route"]["rules"].as_array_mut().unwrap().insert(
            0,
            json!({"inbound":"diagnostic-direct","action":"route","outbound":"direct"}),
        );
        let xray_path = engine_path.with_file_name("xray.exe");
        if use_xray && prefs.effective_tun() {
            // Xray's transport sockets must leave through the physical NIC. If
            // captured by our TUN, route only this pinned bridge process direct.
            config["route"]["rules"].as_array_mut().unwrap().insert(0,json!({"process_path_regex":crate::app_rules::exact_process_patterns(&[xray_path.to_string_lossy().into_owned()]),"action":"route","outbound":"direct"}));
        }
        Ok(Self {
            config,
            bridge,
            probe_port,
            direct_probe_port,
            bridge_port,
            xray_path,
        })
    }
    #[cfg(windows)]
    pub(crate) fn protect_dns(
        &mut self,
        profile: &Profile,
        prefs: &Preferences,
    ) -> Result<Vec<crate::kill_switch::TransportPeer>> {
        crate::kill_switch::FullTunProtection::validate_preferences(prefs)?;
        let peers = crate::kill_switch::numeric_peers(profile, prefs, self.bridge.is_some())?;
        let dns = &mut self.config["dns"];
        let servers = dns["servers"].as_array_mut().unwrap();
        // Both the VPN endpoint and its resolver are numeric, so a protected
        // start never needs the Windows resolver to bootstrap either side.
        servers.retain(|server| server["tag"] != "bootstrap");
        servers.push(json!({
            "type":"hosts","tag":"local-hosts",
            "predefined":{"localhost":["127.0.0.1","::1"]}
        }));
        if !dns["rules"].is_array() {
            dns["rules"] = json!([]);
        }
        dns["rules"].as_array_mut().unwrap().insert(0, json!({
            "domain":["localhost"],"domain_suffix":[".local",".home.arpa"],
            "action":"route","server":"local-hosts"
        }));
        self.config["route"]["default_domain_resolver"] = json!("resolver");
        let direct = &mut self.config["outbounds"][1];
        // Protected direct routing is for LAN and loopback. Resolve known
        // names from hosts without sending the local name over the tunnel.
        let mut local = direct["domain_resolver"].as_object().cloned().unwrap_or_default();
        local.insert("server".into(), json!("local-hosts"));
        direct["domain_resolver"] = Value::Object(local);
        Ok(peers)
    }

    pub fn validate(&self, engine_path: &Path) -> Result<()> {
        engine::verify_engine(engine_path)?;
        if let Some(c) = &self.bridge {
            verify_xray(&self.xray_path)?;
            let mut e = Engine::spawn_arguments(
                &self.xray_path,
                c,
                &["run", "-test", "-format", "json", "-c", "stdin:"],
            )?;
            e.wait_checked(c)?;
        }
        Engine::validate(engine_path, &self.config)
    }
    pub fn start(&self, engine_path: &Path) -> Result<EngineGroup> {
        let bridge = if let Some(c) = &self.bridge {
            let mut p = Engine::spawn_arguments(
                &self.xray_path,
                c,
                &["run", "-format", "json", "-c", "stdin:"],
            )?;
            wait_endpoint(&mut p, self.bridge_port, c)?;
            Some(p)
        } else {
            None
        };
        let mut primary = Engine::spawn(engine_path, &self.config, false)?;
        wait_endpoint(&mut primary, self.probe_port, &self.config)?;
        Ok(EngineGroup { primary, bridge })
    }
}
fn wait_endpoint(engine: &mut Engine, port: u16, config: &Value) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if !engine.alive()? {
            let _ = engine.stop();
            let detail = engine.diagnostic(config);
            return Err(Error::new(
                "EngineExited",
                "runtime-ready",
                if detail.is_empty() {
                    "Runtime exited before opening its authenticated loopback endpoint".into()
                } else {
                    format!(
                        "Runtime exited before opening its authenticated loopback endpoint: {detail}"
                    )
                },
            ));
        }
        if std::net::TcpStream::connect_timeout(
            &format!("127.0.0.1:{port}").parse().unwrap(),
            Duration::from_millis(100),
        )
        .is_ok()
        {
            return Ok(());
        }
        if Instant::now() > deadline {
            return Err(Error::new(
                "EngineTimeout",
                "runtime-ready",
                "Runtime endpoint did not become available within 8 seconds",
            ));
        }
        std::thread::sleep(Duration::from_millis(30));
    }
}
pub struct EngineGroup {
    primary: Engine,
    bridge: Option<Engine>,
}
impl EngineGroup {
    pub fn recent_diagnostic(&self) -> String {
        let mut output = self.primary.diagnostic(&Value::Null);
        if let Some(b) = &self.bridge {
            output.push_str("\nXray: ");
            output.push_str(&b.diagnostic(&Value::Null));
        }
        output
    }
    pub fn pid(&self) -> u32 {
        self.primary.pid()
    }
    pub fn alive(&mut self) -> Result<bool> {
        Ok(self.primary.alive()?
            && match &mut self.bridge {
                Some(b) => b.alive()?,
                None => true,
            })
    }
    pub fn stop(&mut self) -> Result<()> {
        let result = self.primary.stop();
        if let Some(b) = &mut self.bridge {
            b.stop()?;
        }
        result
    }
    pub fn diagnostic(&self, plan: &RuntimePlan) -> String {
        let primary = self.primary.diagnostic(&plan.config);
        let bridge = self
            .bridge
            .as_ref()
            .zip(plan.bridge.as_ref())
            .map(|(engine, config)| engine.diagnostic(config))
            .unwrap_or_default();
        if bridge.is_empty() {
            primary
        } else {
            format!(
                "sing-box:\n{}Xray:\n{}",
                crate::runtime_log::complete_tail(&primary, 2000),
                crate::runtime_log::complete_tail(&bridge, 2000)
            )
        }
    }
}
impl Drop for EngineGroup {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
pub fn xray_config(profile: &Profile, port: u16, password: &str) -> Result<Value> {
    profile.validate()?;
    let profile = profile.resolved()?;
    let o = &profile.outbound;
    let t = &o["transport"];
    let tls = &o["tls"];
    let transport = t["type"].as_str().unwrap_or("tcp");
    let network = match transport {
        "httpupgrade" => "httpupgrade",
        "ws" => "ws",
        "grpc" => "grpc",
        "xhttp" => "xhttp",
        _ => "tcp",
    };
    let security = if tls["reality"]["enabled"] == true {
        "reality"
    } else if tls["enabled"] == true {
        "tls"
    } else {
        "none"
    };
    let mut stream = json!({"network":network,"security":security});
    match network {
        "xhttp" => {
            let mode = t["mode"].as_str().unwrap_or("auto");
            let mut extra = t.get("extra")
                .map(|value| crate::imports::normalize_xhttp_extra(value, mode))
                .transpose()?.unwrap_or_default();
            let extra_path = extra.remove("path");
            let path = t["path"].as_str().filter(|s| !s.is_empty())
                .or_else(|| extra_path.as_ref().and_then(Value::as_str)).unwrap_or("/");
            let mut settings = json!({"path":path,"mode":mode,"host":t["host"].as_str().unwrap_or("")});
            if !extra.is_empty() {
                settings["extra"] = Value::Object(extra);
            }
            stream["xhttpSettings"] = settings;
        }
        "grpc" => {
            stream["grpcSettings"] = json!({"serviceName":t["service_name"].as_str().unwrap_or(""),"multiMode":t["mode"]=="multi"});
            if let Some(authority) = t.get("authority") {
                stream["grpcSettings"]["authority"] = authority.clone();
            }
        }
        "ws" => {
            stream["wsSettings"] = json!({"path":t["path"].as_str().unwrap_or("/"),"headers":t["headers"].as_object().cloned().unwrap_or_default()})
        }
        "httpupgrade" => {
            stream["httpupgradeSettings"] = json!({"path":t["path"].as_str().unwrap_or("/"),"host":t["host"].as_str().unwrap_or("")})
        }
        _ => (),
    }
    let sni = tls["server_name"].as_str().unwrap_or("");
    let fp = if tls["utls"]["enabled"] == false {
        ""
    } else {
        tls["utls"]["fingerprint"].as_str().unwrap_or("chrome")
    };
    if stream["security"] == "reality" {
        stream["realitySettings"] = json!({"serverName":sni,"fingerprint":fp,"publicKey":tls["reality"]["public_key"],"shortId":tls["reality"]["short_id"]});
        if let Some(path) = tls["reality"].get("spider_x") {
            stream["realitySettings"]["spiderX"] = path.clone();
        }
    } else if security == "tls" {
        let mut settings = json!({"serverName":sni,"allowInsecure":false,"fingerprint":fp});
        if let Some(alpn) = tls.get("alpn") {
            settings["alpn"] = alpn.clone();
        }
        if network == "grpc" {
            settings["alpn"] = json!(["h2"]);
        }
        stream["tlsSettings"] = settings;
    }
    let (protocol, settings) = match o["type"].as_str().unwrap_or("") {
        "vless" => {
            let mut user = json!({"id":o["uuid"],"encryption":"none"});
            if let Some(flow) = o.get("flow") {
                user["flow"] = flow.clone();
            }
            (
                "vless",
                json!({"vnext":[{"address":o["server"],"port":o["server_port"],"users":[user]}]}),
            )
        }
        "trojan" => (
            "trojan",
            json!({"servers":[{"address":o["server"],"port":o["server_port"],"password":o["password"]}]}),
        ),
        "shadowsocks" => (
            "shadowsocks",
            json!({"servers":[{"address":o["server"],"port":o["server_port"],"method":o["method"],"password":o["password"]}]}),
        ),
        "socks" | "http" => {
            let mut server = json!({"address":o["server"],"port":o["server_port"]});
            if o["username"].as_str().is_some_and(|v| !v.is_empty()) {
                server["users"] = json!([{"user":o["username"],"pass":o["password"]}]);
            }
            (
                if o["type"] == "socks" {
                    "socks"
                } else {
                    "http"
                },
                json!({"servers":[server]}),
            )
        }
        _ => {
            return Err(Error::new(
                "UnsupportedRuntime",
                "xray-config",
                "Xray does not support this protocol",
            ));
        }
    };
    Ok(
        json!({"log":{"loglevel":"warning"},"inbounds":[{"listen":"127.0.0.1","port":port,"protocol":"socks","settings":{"auth":"password","accounts":[{"user":"netpulse","pass":password}],"udp":true}}],"outbounds":[{"protocol":protocol,"settings":settings,"streamSettings":stream}]}),
    )
}
pub fn install_xray(data_dir: &Path) -> Result<()> {
    let response = crate::network::client(Duration::from_secs(120))?
        .get(format!("https://github.com/XTLS/Xray-core/releases/download/v{XRAY_VERSION}/Xray-windows-64.zip"))
        .send()
        .map_err(|_| {
            Error::new(
                "EngineDownloadFailed",
                "xray-download",
                "Official Xray download failed",
            )
        })?;
    if !response.status().is_success() {
        return Err(Error::new(
            "EngineDownloadFailed",
            "xray-download",
            format!(
                "Official download returned HTTP {}",
                response.status().as_u16()
            ),
        ));
    }
    let mut bytes = Vec::new();
    response
        .take(100 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| Error::io("xray-download", e))?;
    if bytes.len() > 100 * 1024 * 1024
        || Sha256::digest(&bytes)
            .iter()
            .map(|v| format!("{v:02x}"))
            .collect::<String>()
            != XRAY_ARCHIVE_SHA256
    {
        return Err(Error::new(
            "EngineHashMismatch",
            "xray-download",
            "Xray archive differs from the pinned official release",
        ));
    }
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|_| {
        Error::new(
            "EngineArchiveInvalid",
            "xray-extract",
            "Invalid Xray archive",
        )
    })?;
    let dest = data_dir.join("engine");
    std::fs::create_dir_all(&dest).map_err(|e| Error::io("xray-directory", e))?;
    let temporary = dest.join(format!("xray-{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let options = zip::ZipReadOptions::new().enforce_header_consistency(true);
        let file = archive.by_name_with_options("xray.exe", options).map_err(|_| {
            Error::new(
                "EngineArchiveInvalid",
                "xray-extract",
                "xray.exe missing from archive",
            )
        })?;
        const LIMIT: u64 = 100 * 1024 * 1024;
        if !file.is_file() || file.is_symlink() || file.size() > LIMIT {
            return Err(Error::new("EngineArchiveInvalid", "xray-extract", "Invalid Xray executable entry"));
        }
        let expected = file.size();
        let mut out =
            std::fs::File::create(&temporary).map_err(|e| Error::io("xray-extract", e))?;
        let copied = std::io::copy(&mut file.take(LIMIT + 1), &mut out)
            .map_err(|e| Error::io("xray-extract", e))?;
        if copied != expected {
            return Err(Error::new("EngineArchiveInvalid", "xray-extract", "Xray entry size does not match the archive"));
        }
        drop(out);
        verify_xray(&temporary)?;
        std::fs::rename(&temporary, dest.join("xray.exe")).map_err(|e| Error::io("xray-install", e))
    })(); // Only this UUID file belongs to this operation.
    let _ = std::fs::remove_file(temporary);
    result
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    #[test]
    #[ignore = "Pinned engine; owned IPv6 loopback and synthetic hosts DNS only"]
    fn prefer_ipv4_preserves_ipv6_only_names_without_using_external_dns() {
        use std::{
            io::{Read, Write},
            net::{TcpListener, TcpStream},
        };
        let origin = TcpListener::bind("[::1]:0").unwrap();
        let target = origin.local_addr().unwrap().port();
        origin.set_nonblocking(true).unwrap();
        let responder = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                match origin.accept() {
                    Ok((mut socket, _)) => {
                        // Accepted socket mode can be inherited from the
                        // nonblocking listener on Windows. This echo fixture
                        // requires blocking reads with the configured timeout.
                        socket.set_nonblocking(false).unwrap();
                        socket
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        let mut byte = [0];
                        socket.read_exact(&mut byte).unwrap();
                        socket.write_all(&byte).unwrap();
                        return;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            Instant::now() < deadline,
                            "owned IPv6 origin was never reached"
                        );
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => panic!("owned IPv6 origin: {e}"),
                }
            }
        });
        let path = std::path::PathBuf::from(std::env::var_os("NETPULSE_TEST_ENGINE").unwrap());
        for strategy in ["prefer_ipv4", "ipv4_only"] {
            let port = free_port().unwrap();
            let config = json!({
                "log":{"level":"error"},
                "dns":{"servers":[{"type":"hosts","tag":"fixture","predefined":{"v6.fixture.invalid":["::1"]}}]},
                "inbounds":[{"type":"mixed","listen":"127.0.0.1","listen_port":port}],
                "outbounds":[{"type":"direct","tag":"direct","domain_resolver":{"server":"fixture","strategy":strategy}}],
                "route":{"final":"direct"}
            });
            Engine::validate(&path, &config).unwrap();
            let mut engine = Engine::spawn(&path, &config, false).unwrap();
            wait_endpoint(&mut engine, port, &config).unwrap();
            let mut socket = TcpStream::connect(("127.0.0.1", port)).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            socket.write_all(&[5, 1, 0]).unwrap();
            let mut greeting = [0; 2];
            socket.read_exact(&mut greeting).unwrap();
            assert_eq!(greeting, [5, 0]);
            let name = b"v6.fixture.invalid";
            let mut request = vec![5, 1, 0, 3, name.len() as u8];
            request.extend(name);
            request.extend(target.to_be_bytes());
            socket.write_all(&request).unwrap();
            let mut reply = [0; 4];
            socket.read_exact(&mut reply).unwrap();
            if strategy == "prefer_ipv4" {
                assert_eq!(reply[1], 0, "{}", engine.diagnostic(&config));
                let mut bound = vec![0; if reply[3] == 4 { 18 } else { 6 }];
                socket.read_exact(&mut bound).unwrap();
                socket.write_all(b"v").unwrap();
                let mut echoed = [0];
                socket.read_exact(&mut echoed).unwrap();
                assert_eq!(&echoed, b"v");
            } else {
                assert_ne!(
                    reply[1], 0,
                    "IPv4-only resolver must demonstrate the original empty-result regression"
                );
            }
            engine.stop().unwrap();
        }
        responder.join().unwrap();
    }
    #[test]
    #[ignore = "Requires the pinned official Xray; validates only synthetic configuration"]
    fn actual_xray_accepts_reality_xhttp_and_multi_grpc() {
        let path = std::path::PathBuf::from(
            std::env::var_os("NETPULSE_TEST_XRAY").expect("Set NETPULSE_TEST_XRAY"),
        );
        verify_xray(&path).unwrap();
        for transport in [
            "type=xhttp&path=%2F&mode=auto&spx=%2Fdocs&extra=%7B%22xPaddingBytes%22%3A%22100-200%22%7D",
            "type=grpc&serviceName=fixture&mode=multi&spx=%2Fdocs&authority=edge.example.org%3A443",
        ] {
            let p=crate::imports::parse_uri(&format!("vless://15bc786a-b01b-4a8a-962e-cb52e089e500@example.org:443?encryption=none&security=reality&sni=example.org&fp=firefox&pbk=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA&sid=0123456789abcdef&{transport}")).unwrap();
            let c = xray_config(&p, free_port().unwrap(), "synthetic-fixture").unwrap();
            let mut e = Engine::spawn_arguments(
                &path,
                &c,
                &["run", "-test", "-format", "json", "-c", "stdin:"],
            )
            .unwrap();
            e.wait_checked(&c).unwrap();
        }
    }
    #[test]
    #[ignore = "Requires the bundled Xray runtime; configuration checks only"]
    fn preferred_xray_accepts_supported_transports_without_applying_tun() {
        let xray = std::path::PathBuf::from(std::env::var("NETPULSE_TEST_XRAY").unwrap());
        for uri in [
            "vless://15bc786a-b01b-4a8a-962e-cb52e089e500@example.org:443?security=tls#TCP",
            "vless://15bc786a-b01b-4a8a-962e-cb52e089e500@example.org:443?security=tls&type=ws&path=%2F#WS",
            "trojan://fixture@example.org:443#Trojan",
            "ss://aes-128-gcm:fixture@example.org:443#SS",
            "socks5://127.0.0.1:1080#Socks",
            "http://127.0.0.1:1080#HTTP",
        ] {
            let p = crate::imports::parse_uri(uri).unwrap();
            let config = xray_config(&p, free_port().unwrap(), "fixture").unwrap();
            let mut child = Engine::spawn_arguments(
                &xray,
                &config,
                &["run", "-test", "-format", "json", "-c", "stdin:"],
            )
            .unwrap();
            child.wait_checked(&config).unwrap();
        }
    }
}

#[cfg(test)]
mod runtime_policy_tests {
    use super::*;
    fn config(p:&Preferences)->Value {
        let profile=crate::imports::parse_uri("socks5://127.0.0.1:1080").unwrap();
        engine::configuration(&profile,p,23450,"api","proxy").unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn protected_dns_keeps_only_the_vpn_resolver_and_local_hosts() {
        let profile = crate::imports::parse_uri("socks5://127.0.0.1:1080").unwrap();
        for fake_ip in [false, true] {
            let prefs = Preferences {
                tun: true, dns_route: "vpn".into(), fake_ip,
                dns: crate::model::Dns::Udp { server: "192.0.2.53".into() },
                ..Default::default()
            };
            let mut plan = RuntimePlan::new(Path::new("sing-box.exe"), &profile, &prefs, 23450, "api", "probe", [23451, 23452]).unwrap();
            assert_eq!(plan.config["route"]["default_domain_resolver"], "bootstrap");
            plan.config["outbounds"][1]["domain_resolver"] =
                json!({"server":"bootstrap","strategy":"prefer_ipv4"});
            plan.protect_dns(&profile, &prefs).unwrap();
            let servers = plan.config["dns"]["servers"].as_array().unwrap();
            assert!(servers.iter().all(|server| server["type"] != "local" && server["tag"] != "bootstrap"));
            assert_eq!(servers[0]["detour"], "proxy");
            assert_eq!(servers.iter().any(|server| server["type"] == "fakeip"), fake_ip);
            assert_eq!(plan.config["dns"]["rules"][0]["server"], "local-hosts");
            assert_eq!(plan.config["route"]["default_domain_resolver"], "resolver");
            assert_eq!(plan.config["outbounds"][1]["domain_resolver"], json!({"server":"local-hosts","strategy":"prefer_ipv4"}));
            if let Some(engine) = std::env::var_os("NETPULSE_TEST_ENGINE") {
                plan.validate(Path::new(&engine)).unwrap();
            }
        }
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "Pinned sing-box, loopback DNS and VPN relay only. Does not change TUN or system DNS."]
    fn protected_dns_does_not_send_a_direct_query_after_vpn_loss() {
        use std::net::{Ipv4Addr, TcpStream, UdpSocket};
        use std::io::ErrorKind;

        fn query(id: u16, host: &str) -> Vec<u8> {
            let [high, low] = id.to_be_bytes();
            let mut packet = vec![high, low, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
            for label in host.split('.') {
                packet.push(label.len() as u8);
                packet.extend_from_slice(label.as_bytes());
            }
            packet.extend_from_slice(&[0, 0, 1, 0, 1]);
            packet
        }
        fn wait_tcp(port: u16) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err() {
                assert!(Instant::now() < deadline, "the fixture did not start");
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        let engine = PathBuf::from(std::env::var_os("NETPULSE_TEST_ENGINE").unwrap());
        engine::verify_engine(&engine).unwrap();
        let upstream = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        upstream.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
        let relay_port = free_port().unwrap();
        let relay_config = json!({
            "inbounds":[{"type":"socks","tag":"lab-vpn","listen":"127.0.0.1","listen_port":relay_port}],
            "outbounds":[{"type":"direct","tag":"direct"}],
            "route":{"final":"direct"}
        });
        let mut relay = Engine::spawn(&engine, &relay_config, false).unwrap();
        wait_tcp(relay_port);

        let profile = crate::imports::parse_uri(&format!("socks5://127.0.0.1:{relay_port}")).unwrap();
        let prefs = Preferences {
            tun: true, dns_route: "vpn".into(), proxy_port: free_port().unwrap(),
            dns: crate::model::Dns::Udp { server: "127.0.0.1".into() },
            ..Default::default()
        };
        let api_port = free_port().unwrap();
        let mut plan = RuntimePlan::new(&engine, &profile, &prefs, api_port, "api", "probe",
            [free_port().unwrap(), free_port().unwrap()]).unwrap();
        plan.protect_dns(&profile, &prefs).unwrap();
        let dns_port = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap().port();
        let inbounds = plan.config["inbounds"].as_array_mut().unwrap();
        inbounds.retain(|inbound| inbound["type"] != "tun");
        inbounds.push(json!({"type":"direct","tag":"lab-dns","listen":"127.0.0.1","listen_port":dns_port,"network":"udp"}));
        plan.config["route"]["rules"].as_array_mut().unwrap().insert(0, json!({"inbound":"lab-dns","action":"hijack-dns"}));
        plan.config["dns"]["servers"][0]["server_port"] = json!(upstream.local_addr().unwrap().port());
        plan.config["dns"]["timeout"] = json!("1s");
        plan.validate(&engine).unwrap();
        let mut front = plan.start(&engine).unwrap();
        wait_tcp(api_port);

        let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        client.connect((Ipv4Addr::LOCALHOST, dns_port)).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut reply = [0; 2048];
        client.send(&query(1, "localhost")).unwrap();
        let length = client.recv(&mut reply).unwrap();
        assert_eq!(&reply[..2], &[0, 1]);
        assert_eq!(&reply[length - 4..length], &[127, 0, 0, 1]);

        for (id, host) in [(4, "netpulse-dns-fixture.local"), (5, "netpulse-dns-fixture.home.arpa")] {
            client.send(&query(id, host)).unwrap();
            let length = client.recv(&mut reply).unwrap();
            assert!(length >= 12);
            assert_eq!(&reply[..2], &id.to_be_bytes());
            assert_eq!(&reply[6..8], &[0, 0]);
        }
        let expected_query = query(2, "before-vpn-loss.invalid");
        client.send(&expected_query).unwrap();
        let mut received = [0; 2048];
        let (length, source) = upstream.recv_from(&mut received).unwrap();
        assert!(length >= expected_query.len());
        assert_eq!(&received[12..expected_query.len()], &expected_query[12..]);
        let (_, connections) = crate::playground::sockets(relay.pid(), &engine.to_string_lossy()).unwrap();
        assert!(connections.iter().any(|connection| {
            connection.network == "udp" && connection.local.parse::<std::net::SocketAddr>().is_ok_and(|bound| {
                bound.port() == source.port() && (bound.ip() == source.ip() || bound.ip().is_unspecified())
            })
        }), "the DNS query must originate from the simulated VPN peer");
        let mut answer = vec![received[0], received[1], 0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0];
        answer.extend_from_slice(&expected_query[12..]);
        answer.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 192, 0, 2, 42]);
        upstream.send_to(&answer, source).unwrap();
        let length = client.recv(&mut reply).unwrap();
        assert_eq!(&reply[..2], &[0, 2]);
        assert_eq!(&reply[length - 4..length], &[192, 0, 2, 42]);

        relay.stop().unwrap();
        client.send(&query(3, "after-vpn-loss.invalid")).unwrap();
        match client.recv(&mut reply) {
            Ok(length) => {
                assert!(length >= 12);
                assert_eq!(&reply[..2], &[0, 3]);
                assert_ne!(reply[3] & 15, 0);
                assert_eq!(&reply[6..8], &[0, 0]);
            }
            Err(error) => assert!(matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock)),
        }
        upstream.set_nonblocking(true).unwrap();
        assert_eq!(upstream.recv_from(&mut received).unwrap_err().kind(), ErrorKind::WouldBlock,
            "the owned resolver received a direct query after VPN loss");
        front.stop().unwrap();
    }

    #[test]
    #[cfg(windows)]
    fn split_tun_preserves_on_link_lan_routes_on_their_own_interfaces() {
        use crate::routes::{Interface, NetworkView, Route};
        let interface = |index, alias: &str, description: &str, up| Interface {
            index, luid: u64::from(index), alias: alias.into(), description: description.into(),
            guid: String::new(), up, kind: 6,
        };
        let route = |index, destination: &str, prefix, gateway: &str| Route {
            index, luid: u64::from(index), destination: destination.into(), prefix,
            gateway: gateway.into(), ..Default::default()
        };
        let view = NetworkView {
            interfaces: vec![
                interface(10, "Primary Wi-Fi", "", true),
                interface(20, "Storage Ethernet", "", true),
                interface(30, "Other VPN", "Wintun adapter", true),
                interface(40, "Offline", "", false),
            ],
            routes: vec![
                route(10, "192.168.0.0", 16, "0.0.0.0"),
                route(10, "192.168.5.0", 24, "0.0.0.0"),
                route(20, "192.168.5.0", 24, "0.0.0.0"),
                route(20, "fd12:3456::", 64, "::"),
                route(20, "10.10.0.0", 16, "192.168.5.1"),
                route(20, "198.51.100.0", 24, "0.0.0.0"),
                route(30, "10.20.0.0", 16, "0.0.0.0"),
                route(40, "172.20.0.0", 16, "0.0.0.0"),
            ],
        };
        let profile = crate::imports::parse_uri("socks5://127.0.0.1:1080").unwrap();
        for mode in [RouteMode::Whitelist, RouteMode::Blacklist] {
            let prefs = Preferences {
                tun: true, route_mode: mode.clone(), fake_ip: true,
                bypass_domains: vec!["storage.home.arpa".into()],
                routing_rules: vec![crate::advanced_routing::Rule {
                    enabled: true, kind: "cidr".into(), value: "192.168.5.80/32".into(),
                    action: "reject".into(),
                }],
                ..Default::default()
            };
            let routes = split_tun_lan_routes(&prefs, Some(&view), |index, _| if index == 10 { 20 } else { 5 });
            let selected: Vec<_> = routes.iter().map(|route| (route.cidr.as_str(), route.interface_alias)).collect();
            assert_eq!(selected, [
                ("fd12:3456::/64", "Storage Ethernet"),
                ("192.168.5.0/24", "Storage Ethernet"),
                ("192.168.0.0/16", "Primary Wi-Fi"),
            ]);
            let config = engine::configuration_with_lan(&profile, &prefs, 25004, "api", "proxy", &routes).unwrap();
            if let Some(engine) = std::env::var_os("NETPULSE_TEST_ENGINE") {
                Engine::validate(Path::new(&engine), &config).unwrap();
            }
            let outbounds = config["outbounds"].as_array().unwrap();
            assert_eq!(outbounds[2], json!({"type":"direct","tag":"lan-20","bind_interface":"Storage Ethernet"}));
            assert_eq!(outbounds[3], json!({"type":"direct","tag":"lan-10","bind_interface":"Primary Wi-Fi"}));
            let rules = config["route"]["rules"].as_array().unwrap();
            let first_lan = rules.iter().position(|rule| rule["outbound"] == "lan-20").unwrap();
            assert!(rules[..first_lan].iter().any(|rule| rule["action"] == "reject"));
            assert_eq!(rules[first_lan]["rules"][1]["ip_cidr"], json!(["fd12:3456::/64"]));
            assert_eq!(rules[first_lan + 1]["rules"][1]["ip_cidr"], json!(["192.168.5.0/24"]));
            assert!(rules[first_lan]["rules"][0].to_string().contains(crate::advanced_routing::FAKE_IPV6_RANGE));
            assert_eq!(config["route"]["final"], if mode == RouteMode::Whitelist { "direct" } else { "proxy" });
        }
        let full = Preferences { tun: true, ..Default::default() };
        assert!(split_tun_lan_routes(&full, Some(&view), |_, _| 0).is_empty());
    }

    #[test]
    #[cfg(windows)]
    fn system_proxy_uses_windows_routes_unless_netpulse_tun_is_active() {
        use crate::routes::{Interface, NetworkView, Route};
        let prefs = Preferences { system_proxy: true, ..Default::default() };
        let mut view = NetworkView {
            interfaces: vec![
                Interface { index: 10, luid: 10, guid: String::new(), alias: "Fixture Ethernet".into(), up: true, description: String::new(), kind: 6 },
                Interface { index: 20, luid: 20, guid: String::new(), alias: "NetPulse".into(), up: false, description: "Wintun".into(), kind: 53 },
            ],
            routes: vec![Route { luid: 10, destination: "0.0.0.0".into(), ..Default::default() }],
        };
        for (tun, active, avoid_tun) in [(false, false, false), (true, false, true), (false, true, true)] {
            view.interfaces[1].up = active;
            let prefs = Preferences { tun, ..prefs.clone() };
            let mut config = config(&prefs);
            let mut bridge = json!({"outbounds":[{"streamSettings":{}}]});
            configure_windows_outbounds(&mut config, Some(&mut bridge), &prefs, "fixture.invalid", Some(&view));
            assert_eq!(config["route"]["auto_detect_interface"], avoid_tun);
            assert_eq!(config["outbounds"][1]["bind_interface"].as_str(), avoid_tun.then_some("Fixture Ethernet"));
            assert_eq!(bridge["outbounds"][0]["streamSettings"]["sockopt"]["interface"].as_str(), avoid_tun.then_some("Fixture Ethernet"));
            assert!(config["outbounds"][0]["bind_interface"].is_null());
        }
    }

    #[test]
    fn ipv6_auto_respects_direct_capability_and_explicit_choices() {
        for (mode,route,physical,only4) in [
            ("auto",RouteMode::Whitelist,Some(false),true),
            ("auto",RouteMode::Direct,Some(false),true),
            ("auto",RouteMode::Global,Some(false),false),
            ("auto",RouteMode::Blacklist,Some(false),false),
            ("auto",RouteMode::Whitelist,Some(true),false),
            ("auto",RouteMode::Whitelist,None,false),
            ("dual_stack",RouteMode::Whitelist,Some(false),false),
            ("ipv4_only",RouteMode::Global,Some(true),true),
        ] {
            let p=Preferences{tun:true,ipv6_mode:mode.into(),route_mode:route,..Default::default()};
            let mut c=config(&p);apply_ipv6_policy(&mut c,&p,physical);
            assert_eq!(c["inbounds"][1]["address"].as_array().unwrap().len()==1,only4,"{mode}: {physical:?}");
            assert_eq!(c["dns"]["strategy"]=="ipv4_only",only4);
            #[cfg(windows)] {
                let plan = RuntimePlan { config:c, bridge:None, probe_port:0, direct_probe_port:0, bridge_port:0, xray_path:PathBuf::new() };
                assert_eq!(plan.tun_route_families(),crate::routes::RouteFamilies{ipv4:true,ipv6:!only4});
            }
        }
        let mut p=Preferences{tun:true,ipv6_mode:"ipv4_only".into(),fake_ip:true,..Default::default()};
        let mut c=config(&p);apply_ipv6_policy(&mut c,&p,Some(false));
        assert!(c["dns"]["servers"].as_array().unwrap().iter().find(|s|s["type"]=="fakeip").unwrap()["inet6_range"].is_null());
        p.ipv6_mode="bad".into();assert!(p.validate().is_err());
        let old:Preferences=serde_json::from_value(json!({})).unwrap();assert_eq!(old.ipv6_mode,"auto");
    }
    #[test]
    fn auto_reality_keeps_the_tun_frontend_and_routes_its_transport_through_xray() {
        let profile=crate::imports::parse_uri("vless://15bc786a-b01b-4a8a-962e-cb52e089e500@127.0.0.1:443?security=reality&sni=cover.example.org&fp=firefox&pbk=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA&sid=0123456789abcdef&flow=xtls-rprx-vision").unwrap();
        for tun in [false,true] {
            let p=Preferences{tun,..Default::default()};
            let plan=RuntimePlan::new(Path::new("sing-box.exe"),&profile,&p,23450,"api","proxy",[23451,23452]).unwrap();
            let xray=plan.bridge.as_ref().expect("Auto REALITY uses the Xray bridge");
            assert_eq!(plan.config["outbounds"][0]["type"],"socks");
            assert_eq!(xray["outbounds"][0]["streamSettings"]["security"],"reality");
            assert_eq!(xray["outbounds"][0]["streamSettings"]["realitySettings"]["fingerprint"],"firefox");
            assert_eq!(plan.config["inbounds"].as_array().unwrap().iter().any(|v|v["type"]=="tun"),tun);
        }
    }
    #[test]
    fn both_engines_receive_selected_logging_levels() {
        let profile=crate::imports::parse_uri("socks5://127.0.0.1:1080").unwrap();
        for (level,sing,xray) in [("DEBUG","debug","debug"),("INFO","info","info"),("WARNING","warn","warning"),("ERROR","error","error")] {
            let p=Preferences{logging_level:level.into(),transport_engine:"xray".into(),..Default::default()};
            let plan=RuntimePlan::new(std::path::Path::new("sing-box.exe"),&profile,&p,23450,"api","proxy",[23451,23452]).unwrap();
            assert_eq!(plan.config["log"]["level"],sing);assert_eq!(plan.bridge.as_ref().unwrap()["log"]["loglevel"],xray);
        }
    }
    #[test]
    #[ignore="Requires pinned engine; config checks only, no TUN or routes"]
    fn real_core_accepts_ipv4_tun_and_fakeip_policy() {
        let path=std::path::PathBuf::from(std::env::var_os("NETPULSE_TEST_ENGINE").unwrap());
        for fake_ip in [false,true] {
            let p=Preferences{tun:true,ipv6_mode:"ipv4_only".into(),fake_ip,..Default::default()};
            let mut c=config(&p);apply_ipv6_policy(&mut c,&p,Some(false));
            engine::Engine::validate(&path,&c).unwrap();
        }
    }
}
