use crate::{
    Error, Result,
    model::{Preferences, Profile, RouteMode},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

fn sensitive(v: &Value, key: &str, out: &mut Vec<String>) {
    match v {
        Value::Object(m) => {
            for (k, v) in m {
                sensitive(v, k, out);
            }
        }
        Value::Array(a) => {
            for v in a {
                sensitive(v, key, out);
            }
        }
        Value::String(s)
            if [
                "password",
                "id",
                "pass",
                "publickey",
                "shortid",
                "servername",
                "address",
                "host",
                "servicename",
                "uuid",
                "public_key",
                "short_id",
                "username",
                "secret",
                "server",
                "server_name",
                "path",
                "service_name",
                "spiderx",
                "spider_x",
                "authority",
            ]
            .contains(&key.to_ascii_lowercase().as_str())
                && !s.is_empty() =>
        {
            out.push(s.clone())
        }
        _ => (),
    }
}

pub const ENGINE_VERSION: &str = "1.14.7";
pub const ENGINE_SHA256: &str = "314ef85ceff7a847c8c44d99cbfabfb906b1c00e227655ad38b1dbbb2aa563a3";
pub const CRONET_SHA256: &str = "605af9efeb8daeab3926f6c3f34e0f075edf31645e2952be2e2a5dca13a97fc2";
pub(crate) const PREVIOUS_ENGINE_SHA256: &str =
    "8f30682ee198855440d2a7fe070d5d3653793b2d01bb8c85eea88f93bbe7c8b9";
pub(crate) const PREVIOUS_CRONET_SHA256: &str =
    "3217c6260fbca5f16072e0b79735742f40109a63bb0ff88fd6b96dd6b54a2928";

fn engine_component_hash(mut file: std::fs::File) -> Result<String> {
    let mut digest = Sha256::new();
    let mut block = [0u8; 65536];
    loop {
        let n = file.read(&mut block).map_err(|e| Error::io("engine-verify", e))?;
        if n == 0 {
            break;
        }
        digest.update(&block[..n]);
    }
    Ok(digest.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

pub fn verify_engine(path: &Path) -> Result<()> {
    let executable = std::fs::File::open(path)
        .map_err(|e| component_access_error(&path.to_string_lossy(), e))?;
    if crate::core_releases::verify_custom(path, "sing-box")? {
        return Ok(());
    }
    let mismatch = || Error::new(
        "EngineHashMismatch",
        "engine-verify",
        "Engine component differs from the pinned NetPulse runtime",
    );
    let expected_dll = match engine_component_hash(executable)?.as_str() {
        ENGINE_SHA256 => CRONET_SHA256,
        PREVIOUS_ENGINE_SHA256
        | "5c19bb3f8c12d4e85b3d47fe63123a7624b314b58dd7a8e32f51004f1c4d2faf"
        | "d9165cec1cd167e589c40f3454e31c77c18066490e1ddd7117f83e929deeea5d" => {
            PREVIOUS_CRONET_SHA256
        }
        _ => return Err(mismatch()),
    };
    let dll = path.with_file_name("libcronet.dll");
    let file = std::fs::File::open(&dll)
        .map_err(|e| component_access_error(&dll.to_string_lossy(), e))?;
    if engine_component_hash(file)? != expected_dll {
        return Err(mismatch());
    }
    Ok(())
}
pub(crate) fn component_access_error(component: &str, error: std::io::Error) -> Error {
    if matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
    ) || matches!(error.raw_os_error(), Some(225 | 226))
    {
        Error::new(
            "RuntimeComponentUnavailable",
            "engine-verify",
            format!(
                "{}: {component} (Windows {}). Проверьте указанный путь и отчёт защиты. Восстановление доступно через официальный установщик NetPulse; настройки и подписки сохраняются.",
                if error.kind()==std::io::ErrorKind::NotFound {"Файл не найден"} else if matches!(error.raw_os_error(),Some(225|226)) {"Файл заблокирован защитой Windows"} else {"Windows отказала в доступе к файлу"},
                error.raw_os_error().unwrap_or(0)
            ),
        )
    } else {
        Error::io("engine-verify", error)
    }
}
pub fn configuration(
    profile: &Profile,
    prefs: &Preferences,
    api_port: u16,
    api_secret: &str,
    proxy_secret: &str,
) -> Result<Value> {
    configuration_with_lan(profile, prefs, api_port, api_secret, proxy_secret, &[])
}

pub(crate) struct LanRoute<'a> {
    pub interface_index: u32,
    pub interface_alias: &'a str,
    pub cidr: String,
}

pub(crate) fn configuration_with_lan(
    profile: &Profile,
    prefs: &Preferences,
    api_port: u16,
    api_secret: &str,
    proxy_secret: &str,
    lan_routes: &[LanRoute<'_>],
) -> Result<Value> {
    profile.validate()?;
    let profile = profile.resolved_with(prefs)?;
    let normalized = prefs.clone().normalized();
    let prefs = &normalized;
    prefs.validate()?;
    let mut outbound = profile.outbound.clone();
    outbound["tag"] = json!("proxy");
    let mut outbounds = vec![outbound, json!({"type":"direct","tag":"direct"})];
    let mut rules = vec![
        json!({"port":53,"action":"sniff"}),
        json!({"protocol":"dns","action":"hijack-dns"}),
    ];
    if prefs.effective_tun() && prefs.sniffing.enabled {
        // TUN needs host discovery. Mixed/SOCKS/CONNECT already supplies
        // its target; sniffing it before CONNECT acknowledgement can stall
        // clients that wait for the acknowledgement before sending data.
        let mut sniff = json!({"inbound":["tun-in"],"action":"sniff","sniffer":prefs.sniffing.protocols(),"timeout":format!("{}ms",prefs.sniffing.timeout_ms)});
        if !prefs.sniff_excluded_apps.is_empty() {
            // Invert the process condition only. Inverting a basic rule also
            // inverts inbound=tun-in and accidentally sniffs every SOCKS/CONNECT.
            sniff.as_object_mut().unwrap().remove("inbound");
            sniff["type"] = json!("logical");
            sniff["mode"] = json!("and");
            sniff["rules"] = json!([
                {"inbound":["tun-in"]},
                {"process_path_regex":crate::app_rules::process_patterns(&prefs.sniff_excluded_apps),"invert":true}
            ]);
        }
        rules.push(sniff);
    }
    let first_custom_rule = rules.len();
    if !prefs.bypass_domains.is_empty() {
        rules.push(
            json!({"domain_suffix":prefs.bypass_domains,"action":"route","outbound":"direct"}),
        );
    }
    crate::advanced_routing::append_rules(&mut rules, prefs);
    if prefs.effective_tun() {
        let split = matches!(prefs.route_mode, RouteMode::Whitelist | RouteMode::Blacklist);
        let mut local_ip = json!({"ip_cidr":[
            "10.0.0.0/8","127.0.0.0/8","169.254.0.0/16","172.16.0.0/12",
            "192.168.0.0/16","224.0.0.0/24","255.255.255.255/32",
            "::1/128","fc00::/7","fe80::/10","ff02::/16"
        ]});
        if prefs.fake_ip {
            local_ip = json!({"type":"logical","mode":"and","rules":[
                local_ip, {"ip_cidr":[crate::advanced_routing::FAKE_IPV6_RANGE],"invert":true}
            ]});
        }
        let inbounds = if split { json!(["tun-in", "local-proxy"]) } else { json!(["tun-in"]) };
        let local = json!({"type":"logical","mode":"and","rules":[
            {"inbound":inbounds},
            {"type":"logical","mode":"or","rules":[
                {"domain":["localhost"],"domain_suffix":["local","home.arpa"]},
                local_ip
            ]}
        ]});
        if split {
            // Explicit reject rules still apply. A routing override that sends a
            // process through the proxy must respect the local destination guard.
            let mut non_local = local.clone();
            non_local["invert"] = json!(true);
            let non_lan = (!lan_routes.is_empty()).then(|| json!({
                "type":"logical", "mode":"and", "invert":true, "rules":[
                    local.clone(),
                    {"ip_cidr":lan_routes.iter().map(|route| &route.cidr).collect::<std::collections::BTreeSet<_>>()}
                ]
            }));
            for rule in &mut rules[first_custom_rule..] {
                let guard = match rule["outbound"].as_str() {
                    Some("proxy") => Some(&non_local),
                    Some("direct") => non_lan.as_ref(),
                    _ => None,
                };
                if let Some(guard) = guard {
                    let mut matcher = std::mem::take(rule);
                    let fields = matcher.as_object_mut().unwrap();
                    fields.remove("action");
                    let outbound = fields.remove("outbound").unwrap();
                    *rule = json!({"type":"logical","mode":"and","rules":[matcher,guard],
                        "action":"route","outbound":outbound});
                }
            }
            let mut configured_interfaces = std::collections::BTreeSet::new();
            for route in lan_routes {
                let tag = format!("lan-{}", route.interface_index);
                if configured_interfaces.insert(route.interface_index) {
                    outbounds.push(json!({"type":"direct","tag":tag,"bind_interface":route.interface_alias}));
                }
                rules.push(json!({"type":"logical","mode":"and","rules":[
                    local, {"ip_cidr":[route.cidr]}
                ],"action":"route","outbound":tag}));
            }
        }
        let mut local = local;
        local["action"] = json!("route");
        local["outbound"] = json!("direct");
        rules.push(local);
    }
    let final_ = match prefs.route_mode {
        RouteMode::Direct => "direct",
        RouteMode::Global => "proxy",
        RouteMode::Whitelist => {
            if !prefs.process_paths().is_empty() {
                rules.push(
                    json!({"process_path_regex":crate::app_rules::process_patterns(prefs.process_paths()),"action":"route","outbound":"proxy"}),
                );
            }
            "direct"
        }
        RouteMode::Blacklist => {
            if !prefs.process_paths().is_empty() {
                rules.push(
                    json!({"process_path_regex":crate::app_rules::process_patterns(prefs.process_paths()),"action":"route","outbound":"direct"}),
                );
            }
            "proxy"
        }
    };
    let mut inbounds = vec![
        json!({"type":"mixed","tag":"local-proxy","listen":"127.0.0.1","listen_port":prefs.proxy_port,"users":[{"username":"netpulse","password":proxy_secret}]}),
    ];
    if prefs.system_proxy || prefs.effective_tun() {
        // Never turn the public Windows proxy endpoint into an authenticated
        // diagnostic endpoint when switching to TUN. Apps can cache its address.
        // The dedicated diagnostic listeners retain their random credentials.
        inbounds[0]["users"] = json!([]);
    }
    if prefs.effective_tun() {
        inbounds.push(json!({"type":"tun","tag":"tun-in","interface_name":"NetPulse","address":["172.31.255.1/30","fdfe:dcba:9876::1/126"],"mtu":prefs.mtu,"auto_route":true,"strict_route":true,"stack":if prefs.network_preset == "compatibility" { "mixed" } else { "system" }}));
    }
    let mut config = json!({"log":{"level":match prefs.logging_level.as_str(){"DEBUG"=>"debug","WARNING"=>"warn","ERROR"=>"error",_=>"info"},"disabled":false,"timestamp":true},"dns":{"servers":[prefs.dns_server(),{"type":"local","tag":"bootstrap"}],"final":"resolver","strategy":"prefer_ipv4"},"inbounds":inbounds,"outbounds":outbounds,"route":{"rules":rules,"final":final_,"auto_detect_interface":true,"default_domain_resolver":"bootstrap"},"experimental":{"clash_api":{"external_controller":format!("127.0.0.1:{api_port}"),"secret":api_secret}}});
    if !prefs.bypass_domains.is_empty() {
        config["dns"]["reverse_mapping"] = json!(true);
        config["dns"]["rules"] =
            json!([{"domain_suffix":prefs.bypass_domains,"action":"route","server":"bootstrap"}]);
    }
    crate::advanced_routing::apply(&mut config, prefs);
    Ok(config)
}

#[cfg(windows)]
struct Job(windows_sys::Win32::Foundation::HANDLE);
#[cfg(windows)]
unsafe impl Send for Job {}
#[cfg(windows)]
impl Job {
    fn attach(child: &Child) -> Result<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::{Foundation::CloseHandle, System::JobObjects::*};
        let h = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if h.is_null() {
            return Err(Error::io("engine-job", std::io::Error::last_os_error()));
        }
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = unsafe {
            SetInformationJobObject(
                h,
                JobObjectExtendedLimitInformation,
                &limits as *const _ as _,
                std::mem::size_of_val(&limits) as u32,
            )
        };
        if ok == 0 || unsafe { AssignProcessToJobObject(h, child.as_raw_handle()) } == 0 {
            let e = std::io::Error::last_os_error();
            unsafe { CloseHandle(h) };
            return Err(Error::io("engine-job", e));
        }
        Ok(Self(h))
    }
}
#[cfg(windows)]
impl Drop for Job {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

pub struct Engine {
    child: Child,
    #[cfg(windows)]
    job: Option<Job>,
    diagnostics: Arc<Mutex<Zeroizing<Vec<u8>>>>,
    secrets: Zeroizing<Vec<String>>,
    readers: Vec<std::thread::JoinHandle<()>>,
}
impl Engine {
    pub fn spawn(path: &Path, config: &Value, check: bool) -> Result<Self> {
        Self::spawn_arguments(
            path,
            config,
            &[
                if check { "check" } else { "run" },
                "--disable-color",
                "-c",
                "stdin",
            ],
        )
    }
    pub fn spawn_arguments(path: &Path, config: &Value, args: &[&str]) -> Result<Self> {
        let mut cmd = Command::new(path);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd.current_dir(path.parent().unwrap_or(Path::new(".")));
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000);
        }
        let until = Instant::now() + Duration::from_secs(3);
        let mut child = loop {
            match cmd.spawn() {
                Ok(child) => break child,
                Err(e) if e.raw_os_error() == Some(32) && Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(60))
                }
                Err(e) => return Err(component_access_error(&path.to_string_lossy(), e)),
            }
        };
        // The engine cannot parse a config/open sockets until stdin is supplied.
        // Attach its job first; death before attachment closes stdin and exits parsing.
        #[cfg(windows)]
        let job = match Job::attach(&child) {
            Ok(job) => Some(job),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };
        let diagnostics = Arc::new(Mutex::new(Zeroizing::new(Vec::new())));
        fn capture(
            mut stream: impl Read + Send + 'static,
            captured: Arc<Mutex<Zeroizing<Vec<u8>>>>,
        ) -> std::thread::JoinHandle<()> {
            std::thread::spawn(move || {
                let mut buf = Zeroizing::new([0u8; 4096]);
                while let Ok(n) = stream.read(&mut *buf) {
                    if n == 0 {
                        break;
                    }
                    if let Ok(mut bytes) = captured.lock() {
                        bytes.extend_from_slice(&buf[..n]);
                        let excess = bytes.len().saturating_sub(16384);
                        if excess > 0 {
                            // Discard the remainder of the first truncated line too.
                            let end = bytes[excess..]
                                .iter()
                                .position(|b| *b == b'\n')
                                .map_or(bytes.len(), |n| excess + n + 1);
                            bytes.drain(..end);
                        }
                    }
                }
            })
        }
        let mut readers = vec![];
        if let Some(stderr) = child.stderr.take() {
            readers.push(capture(stderr, diagnostics.clone()));
        }
        if let Some(stdout) = child.stdout.take() {
            readers.push(capture(stdout, diagnostics.clone()));
        }
        let payload = Zeroizing::new(serde_json::to_vec(config).map_err(|_| {
            Error::new(
                "ConfigError",
                "engine-config",
                "Could not serialize engine configuration",
            )
        })?);
        let mut managed = Self {
            child,
            #[cfg(windows)]
            job,
            diagnostics,
            secrets: {
                let mut values = Vec::new();
                sensitive(config, "", &mut values);
                Zeroizing::new(values)
            },
            readers,
        };
        let write = managed
            .child
            .stdin
            .take()
            .ok_or_else(|| Error::new("EngineError", "engine-stdin", "Engine stdin unavailable"))?
            .write_all(&payload);
        write.map_err(|e| Error::io("engine-config-pipe", e))?;
        Ok(managed)
    }
    pub fn validate(path: &Path, config: &Value) -> Result<()> {
        let mut process = Self::spawn(path, config, true)?;
        process.wait_checked(config)
    }
    pub fn wait_checked(&mut self, config: &Value) -> Result<()> {
        let process = self;
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if let Some(code) = process
                .child
                .try_wait()
                .map_err(|e| Error::io("engine-check", e))?
            {
                process.stop()?;
                return if code.success() {
                    Ok(())
                } else {
                    Err(Error::new(
                        "EngineConfigRejected",
                        "engine-check",
                        format!(
                            "sing-box rejected configuration (exit {:?}): {}",
                            code.code(),
                            process.diagnostic(config)
                        ),
                    ))
                };
            }
            if Instant::now() > deadline {
                return Err(Error::new(
                    "EngineTimeout",
                    "engine-check",
                    "Engine configuration check exceeded 8 seconds",
                ));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    pub fn alive(&mut self) -> Result<bool> {
        Ok(self
            .child
            .try_wait()
            .map_err(|e| Error::io("engine-status", e))?
            .is_none())
    }
    pub fn pid(&self) -> u32 {
        self.child.id()
    }
    pub fn diagnostic(&self, config: &Value) -> String {
        let mut secrets = Zeroizing::new(self.secrets.to_vec());
        sensitive(config, "", &mut secrets);
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        let mut text = self
            .diagnostics
            .lock()
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();
        for s in secrets.iter() {
            text = text.replace(s, "[redacted]");
        }
        // Keep complete lines only. A rolling byte tail used to turn the same
        // old error into a different INFO fragment on every snapshot.
        // Each engine contributes at most 6 KB, leaving headroom in the 64 KB
        // authenticated IPC response even after JSON escaping.
        crate::runtime_log::complete_tail(&text, 6000).replace("://", "[:]//")
    }
    pub fn stop(&mut self) -> Result<()> {
        if self.alive()? {
            self.child.kill().map_err(|e| Error::io("engine-stop", e))?;
        }
        #[cfg(windows)]
        {
            self.job.take();
        }
        let deadline = Instant::now() + Duration::from_secs(4);
        while self.alive()? {
            if Instant::now() >= deadline {
                return Err(Error::new(
                    "EngineStopTimeout",
                    "engine-stop",
                    "Owned engine did not exit within 4 seconds",
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        // A delayed pipe reader must never hold the TUN controller mutex forever.
        // Dropping an unfinished JoinHandle detaches it; no process is abandoned.
        let deadline = Instant::now() + Duration::from_millis(250);
        while self.readers.iter().any(|r| !r.is_finished()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        for reader in self.readers.drain(..) {
            if reader.is_finished() {
                let _ = reader.join();
            }
        }
        Ok(())
    }
}
impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
pub fn installed_engine(data_dir: &Path) -> PathBuf {
    data_dir.join("engine/sing-box.exe")
}

pub fn install(data_dir: &Path) -> Result<()> {
    let executable=std::env::current_exe().map_err(|e|Error::io("engine-install",e))?;
    crate::core_updates::activate_bundled(executable.parent().ok_or_else(||Error::new("ResourceMissing","engine-install","Bundled runtimes missing"))?,data_dir)
}

#[cfg(test)]
mod tests {
    #[test]
    fn lan_bypasses_all_tun_modes_without_bypassing_dns_or_fakeip() {
        use super::*;
        let profile = crate::imports::parse_uri("socks5://example.org:1080").unwrap();
        for route_mode in [RouteMode::Global, RouteMode::Whitelist, RouteMode::Blacklist] {
            let split = route_mode != RouteMode::Global;
            let prefs = Preferences {
                tun: true, fake_ip: true, route_mode,
                routing_rules: vec![
                    crate::advanced_routing::Rule {enabled: true, kind:"domain".into(), value:"localhost".into(), action:"proxy".into()},
                    crate::advanced_routing::Rule {enabled: true, kind:"cidr".into(), value:"192.168.10.2/32".into(), action:"reject".into()},
                ],
                ..Default::default()
            };
            let config = configuration(&profile, &prefs, 2081, "api", "proxy").unwrap();
            let rules = config["route"]["rules"].as_array().unwrap();
            assert_eq!(rules[1]["action"], "hijack-dns");
            let local = rules.iter().find(|r| r["outbound"] == "direct" && r["type"] == "logical").unwrap();
            assert_eq!(local["outbound"], "direct");
            assert_eq!(local["rules"][0]["inbound"], if split { json!(["tun-in","local-proxy"]) } else { json!(["tun-in"]) });
            let local_ip = &local["rules"][1]["rules"][1]["rules"];
            assert!(local_ip[0]["ip_cidr"].as_array().unwrap().contains(&json!("192.168.0.0/16")));
            assert_eq!(local_ip[1]["ip_cidr"], json!([crate::advanced_routing::FAKE_IPV6_RANGE]));
            assert_eq!(local_ip[1]["invert"], true);
            let proxy = rules.iter().find(|r| r["outbound"] == "proxy").unwrap();
            if split {
                assert_eq!(proxy["rules"][1]["invert"], true);
                assert_eq!(proxy["rules"][1]["rules"], local["rules"]);
            } else {
                assert_eq!(proxy["domain_suffix"], json!(["localhost"]));
            }
            assert!(rules.iter().any(|r| r["action"] == "reject" && r["ip_cidr"] == json!(["192.168.10.2/32"])));
        }
    }
    #[test]
    fn missing_and_denied_components_report_the_actual_file_and_distinct_reason() {
        let missing=super::component_access_error(r"C:\NetPulse\data\engine\sing-box.exe",std::io::Error::from_raw_os_error(2));
        let denied=super::component_access_error(r"C:\NetPulse\cores\libcronet.dll",std::io::Error::from_raw_os_error(5));
        assert!(missing.message.contains("Файл не найден") && missing.message.contains("sing-box.exe"));
        assert!(denied.message.contains("отказала в доступе") && denied.message.contains("libcronet.dll"));
    }
    #[test]
    #[cfg(windows)]
    #[ignore = "Pinned core, owned loopback HTTP only; never creates TUN or changes Windows proxy"]
    fn split_tun_public_proxy_keeps_lan_direct_and_diagnostics_private() {
        use std::{
            io::{Read, Write},
            net::{TcpListener, TcpStream},
            time::Duration,
        };
        let path = std::path::PathBuf::from(std::env::var_os("NETPULSE_TEST_ENGINE").unwrap());
        let profile = crate::imports::parse_uri("socks5://127.0.0.1:9").unwrap();
        let public = crate::runtime::free_port().unwrap();
        let diag = crate::runtime::free_port().unwrap();
        let mut config = configuration(
            &profile,
            &Preferences {
                tun: true,
                system_proxy: false,
                proxy_port: public,
                route_mode: RouteMode::Blacklist,
                routing_rules: vec![crate::advanced_routing::Rule {
                    enabled: true,
                    kind: "cidr".into(),
                    value: "127.0.0.0/8".into(),
                    action: "proxy".into(),
                }],
                ..Default::default()
            },
            crate::runtime::free_port().unwrap(),
            "fixture",
            "private-fixture",
        )
        .unwrap();
        assert_eq!(config["inbounds"][0]["listen"], "127.0.0.1");
        assert_eq!(config["inbounds"][0]["users"], json!([]));
        // Exercise the generated public listener without ever opening a TUN.
        config["inbounds"]
            .as_array_mut()
            .unwrap()
            .retain(|i| i["type"] != "tun");
        config["inbounds"].as_array_mut().unwrap().push(json!({"type":"mixed","tag":"diagnostic","listen":"127.0.0.1","listen_port":diag,"users":[{"username":"netpulse","password":"private-fixture"}]}));
        assert_eq!(config["route"]["final"], "proxy");
        let origin = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/fixture", origin.local_addr().unwrap());
        origin.set_nonblocking(true).unwrap();
        let responder = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(8);
            loop {
                match origin.accept() {
                    Ok((mut socket, _)) => {
                        socket.set_nonblocking(false).unwrap();
                        socket
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        let mut request=Vec::new();let mut buf=[0;1024];
                        while request.len()<4096&&!request.windows(4).any(|s|s==b"\r\n\r\n") {
                            let n=socket.read(&mut buf).unwrap();assert!(n>0);request.extend_from_slice(&buf[..n]);
                        }
                        assert!(request.windows(4).any(|s|s==b"\r\n\r\n"));
                        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nfixture").unwrap();
                        break;
                    }
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            && std::time::Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(20))
                    }
                    Err(e) => panic!("Owned fixture: {e}"),
                }
            }
        });
        let mut engine = Engine::spawn(&path, &config, false).unwrap();
        for _ in 0..100 {
            if TcpStream::connect(("127.0.0.1", public)).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let client = |port| {
            reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(3))
                .proxy(reqwest::Proxy::http(format!("http://127.0.0.1:{port}")).unwrap())
                .build()
                .unwrap()
        };
        let response = client(public).get(&url).send().unwrap_or_else(|error|panic!("Public proxy {public}, private {diag}, alive {:?}: {error}; {}",engine.alive(),engine.diagnostic(&config)));
        assert_eq!(response.status(), 200);
        assert_eq!(response.text().unwrap(), "fixture");
        assert_eq!(client(diag).get(&url).send().unwrap().status(), 407);
        engine.stop().unwrap();
        responder.join().unwrap();
        let standalone = configuration(
            &profile,
            &Preferences::default(),
            28000,
            "fixture",
            "private-fixture",
        )
        .unwrap();
        assert_eq!(
            standalone["inbounds"][0]["users"][0]["password"],
            "private-fixture"
        );
    }
    #[test]
    fn stop_does_not_wait_forever_for_a_stalled_log_reader() {
        use std::os::windows::process::CommandExt;
        let mut child = Command::new(r"C:\Windows\System32\cmd.exe")
            .args(["/d", "/c", "exit 0"])
            .creation_flags(0x08000000)
            .spawn()
            .unwrap();
        child.wait().unwrap();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let reader = std::thread::spawn(move || {
            let _ = wait.recv();
        });
        let mut engine = Engine {
            child,
            job: None,
            diagnostics: Arc::new(Mutex::new(Zeroizing::new(vec![]))),
            secrets: Zeroizing::new(vec![]),
            readers: vec![reader],
        };
        let started = Instant::now();
        engine.stop().unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        release.send(()).unwrap();
        assert!(!engine.alive().unwrap());
    }

    use super::*;
    #[cfg(windows)]
    #[test]
    #[ignore = "Requires owned job_owner fixture and pinned sing-box"]
    fn job_kills_engine_when_owner_crashes() {
        use std::io::{BufRead, BufReader};
        use windows_sys::Win32::{Foundation::CloseHandle, System::Threading::*};
        let fixture = std::env::var_os("NETPULSE_JOB_OWNER").expect("Set NETPULSE_JOB_OWNER");
        let mut owner = Command::new(fixture)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(owner.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        let pid = v["pid"].as_u64().unwrap() as u32;
        let handle = unsafe {
            OpenProcess(
                PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                pid,
            )
        };
        assert!(!handle.is_null());
        owner.kill().unwrap();
        owner.wait().unwrap();
        assert_eq!(
            unsafe { WaitForSingleObject(handle, 5000) },
            0,
            "Owned engine survived a hard parent crash"
        );
        unsafe { CloseHandle(handle) };
    }
    #[test]
    fn rules_use_executable_names_and_no_plain_config() {
        let p = crate::imports::parse_uri("socks5://127.0.0.1:1080").unwrap();
        let prefs = Preferences {
            route_mode: RouteMode::Whitelist,
            tun: true,
            whitelist: vec![r"C:\Apps\Telegram.exe".into()],
            ..Preferences::default()
        };
        let c = configuration(&p, &prefs, 9999, "API-SECRET", "PROXY-SECRET").unwrap();
        assert_eq!(c["route"]["final"], "direct");
        assert_eq!(
            c["route"]["rules"].as_array().unwrap().iter().find(|rule|rule["outbound"]=="proxy").unwrap()["process_path_regex"][0],
            r"(?i)(?:^|[\\/])telegram\.exe$"
        );
        assert_eq!(c["inbounds"][1]["type"], "tun");
    }
}
