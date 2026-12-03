use crate::{Error, Result, model::Profile};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

pub const MAX_IMPORT: usize = 8 * 1024 * 1024;
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ImportIssue {
    pub index: usize,
    pub code: String,
    pub message: String,
}
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ImportReport {
    pub format: String,
    pub imported: usize,
    pub issues: Vec<ImportIssue>,
}
pub struct Parsed {
    pub profiles: Vec<Profile>,
    pub report: ImportReport,
    pub usage: Option<crate::store::SubscriptionUsage>,
}
fn error(s: impl Into<String>) -> Error {
    Error::new("ImportError", "profile-parse", s)
}
fn decode(s: &str) -> Result<Vec<u8>> {
    for engine in [&STANDARD, &STANDARD_NO_PAD, &URL_SAFE, &URL_SAFE_NO_PAD] {
        if let Ok(v) = engine.decode(s.trim()) {
            return Ok(v);
        }
    }
    Err(error("Invalid Base64 encoding"))
}
fn unescape(s: &str) -> Result<String> {
    percent_encoding::percent_decode_str(s)
        .decode_utf8()
        .map(|s| s.into_owned())
        .map_err(|_| error("Invalid UTF-8 in URI"))
}
fn ensure_keys(v: &Value, allowed: &[&str], where_: &str) -> Result<()> {
    let object = v
        .as_object()
        .ok_or_else(|| error(format!("{where_}: object required")))?;
    if object.keys().any(|k| !allowed.contains(&k.as_str())) {
        return Err(error(format!(
            "{where_}: unsupported fields; review format compatibility"
        )));
    }
    Ok(())
}
fn finalmask(q: &mut BTreeMap<String, String>, hy2: bool) -> Result<()> {
    let Some(raw) = q.remove("fm") else {
        return Ok(());
    };
    if raw.is_empty() {
        return Ok(());
    }
    if !hy2 {
        return Err(error(
            "fm: configured Finalmask is supported only for Hysteria2 Salamander",
        ));
    }
    if raw.len() > 16384 {
        return Err(error("fm: exceeds 16 KiB"));
    }
    let v: Value = crate::strict_json::parse(&raw)
        .map_err(|_| error("fm: expected a JSON Finalmask object without duplicate fields"))?;
    ensure_keys(&v, &["udp", "tcp", "quicParams"], "fm")?;
    if let Some(quic) = v.get("quicParams") {
        ensure_keys(quic, &["debug", "congestion"], "fm.quicParams")?;
        if quic.get("debug").is_some_and(|v| v != false) {
            return Err(error(
                "fm.quicParams.debug: only false is supported; network debugging may expose sensitive data",
            ));
        }
        if quic.get("congestion").is_some_and(|v| v != "bbr") {
            return Err(error(
                "fm.quicParams.congestion: sing-box 1.14.3 supports BBR for this import; other algorithms require a compatible runtime",
            ));
        }
        q.insert("netpulse-bbr".into(), "standard".into());
    }
    if let Some(tcp) = v.get("tcp")
        && !tcp.is_null()
        && tcp != &json!([])
    {
        return Err(error("fm: TCP masks are unsupported for Hysteria2"));
    }
    let Some(udp) = v.get("udp") else {
        return Ok(());
    };
    let masks = udp
        .as_array()
        .ok_or_else(|| error("fm: UDP masks must be an array"))?;
    if masks.len() > 1 {
        return Err(error("fm: only a single Salamander UDP mask is supported"));
    }
    if let Some(mask) = masks.first() {
        ensure_keys(mask, &["type", "settings"], "fm UDP")?;
        if mask["type"] != "salamander" {
            return Err(error(
                "fm: unsupported UDP mask; supported type is Salamander",
            ));
        }
        ensure_keys(&mask["settings"], &["password"], "fm Salamander")?;
        let password = mask["settings"]["password"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 1000)
            .ok_or_else(|| error("fm: Salamander password is required"))?;
        if q.get("obfs")
            .is_some_and(|v| !v.is_empty() && v != "salamander")
            || q.get("obfs-password")
                .is_some_and(|v| !v.is_empty() && v != password)
        {
            return Err(error("fm: conflicts with obfs parameters"));
        }
        q.insert("obfs".into(), "salamander".into());
        q.insert("obfs-password".into(), password.into());
    }
    Ok(())
}
fn hy2_port_ranges(value: &str, separator: char) -> Result<Vec<String>> {
    let invalid = || error("Invalid Hysteria2 port range");
    let ranges = value.split(',').map(|range| {
        let (start, end) = range.split_once(separator).unwrap_or((range, range));
        let start = start.parse::<u16>().map_err(|_| invalid())?;
        let end = end.parse::<u16>().map_err(|_| invalid())?;
        if start == 0 || end < start { return Err(invalid()); }
        Ok(format!("{start}:{end}"))
    }).collect::<Result<Vec<_>>>()?;
    if ranges.len() > 64 { return Err(invalid()); }
    Ok(ranges)
}

fn hy2_uri(raw: &str) -> Result<(std::borrow::Cow<'_, str>, Option<Vec<String>>)> {
    if let Some((scheme, rest)) = raw.split_once("://")
        && ["hy2", "hysteria2"].iter().any(|name| scheme.eq_ignore_ascii_case(name))
    {
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, suffix) = rest.split_at(end);
        if let Some((host, ports)) = authority.rsplit_once(':')
            && ports.contains([',', '-'])
            && !ports.contains(['@', ']'])
        {
            let ranges = hy2_port_ranges(ports, '-')?;
            let port = ranges[0].split_once(':').unwrap().0;
            return Ok((format!("{scheme}://{host}:{port}{suffix}").into(), Some(ranges)));
        }
    }
    Ok((raw.into(), None))
}

pub fn parse_uri(raw: &str) -> Result<Profile> {
    if raw.len() > 65536 {
        return Err(error("URI exceeds 64 KiB"));
    }
    let (normalized_uri, ports) = hy2_uri(raw)?;
    let u = url::Url::parse(&normalized_uri).map_err(|_| error("Malformed connection URI"))?;
    let scheme = u.scheme();
    if ![
        "vless",
        "trojan",
        "hy2",
        "hysteria2",
        "ss",
        "socks",
        "socks5",
        "http",
        "https",
    ]
    .contains(&scheme)
    {
        return Err(error("Unsupported URI protocol"));
    }
    let mut q = BTreeMap::new();
    for (k, v) in u.query_pairs() {
        if q.insert(k.into_owned(), v.into_owned()).is_some() {
            return Err(error("Duplicate URI parameter"));
        }
    }
    finalmask(&mut q, ["hy2", "hysteria2"].contains(&scheme))?;
    let common = [
        "sni",
        "alpn",
        "fp",
        "type",
        "path",
        "serviceName",
        "host",
        "security",
        "mode",
        "authority",
        "extra",
    ];
    for key in q.keys() {
        let allowed = match scheme {
            "vless" => {
                common.contains(&key.as_str())
                    || ["pbk", "sid", "spx", "flow", "encryption"].contains(&key.as_str())
            }
            "trojan" => common.contains(&key.as_str()),
            "hy2" | "hysteria2" => [
                "sni",
                "alpn",
                "obfs",
                "obfs-password",
                "insecure",
                "security",
                "netpulse-bbr",
                "mport",
                "pinSHA256",
            ]
            .contains(&key.as_str()),
            _ => false,
        };
        if !allowed {
            return Err(error("Unsupported URI parameter; its value was not logged"));
        }
    }
    let get = |k: &str, default: &str| {
        q.get(k)
            .filter(|v| !v.is_empty())
            .cloned()
            .unwrap_or_else(|| default.into())
    };
    let host = u
        .host_str()
        .ok_or_else(|| error("Server host is missing"))?
        .trim_matches(['[', ']']);
    let default_port = match scheme {
        "socks" | "socks5" => 1080,
        "http" => 8080,
        _ => 443,
    };
    let kind = match scheme {
        "hy2" => "hysteria2",
        "ss" => "shadowsocks",
        "socks5" => "socks",
        "https" => "http",
        _ => scheme,
    };
    let mut o = json!({"type":kind,"server":host,"server_port":u.port().unwrap_or(default_port)});
    let user = unescape(u.username())?;
    let password = unescape(u.password().unwrap_or(""))?;
    if !u.path().is_empty() && u.path() != "/" {
        return Err(error(
            "URI path is unsupported; use the transport path parameter",
        ));
    }
    match kind {
        "socks" | "http" => {
            if !user.is_empty() {
                o["username"] = json!(user);
                o["password"] = json!(password);
            }
        }
        "shadowsocks" => {
            let creds = if u.password().is_some() {
                format!("{user}:{password}")
            } else {
                String::from_utf8(decode(&user)?)
                    .map_err(|_| error("Shadowsocks credentials must be UTF-8"))?
            };
            let (method, pass) = creds
                .split_once(':')
                .ok_or_else(|| error("Shadowsocks cipher/password is missing"))?;
            o["method"] = json!(method);
            o["password"] = json!(pass);
        }
        "hysteria2" => {
            if !get("pinSHA256", "").is_empty() {
                return Err(error("Hysteria2 certificate fingerprint pinning requires a newer compatible engine"));
            }
            if !["0", "false"].contains(&get("insecure", "0").as_str()) {
                return Err(error("Hysteria2 requires TLS certificate verification (insecure=0)"));
            }
            let ports = match (ports, q.get("mport")) {
                (Some(_), Some(_)) => return Err(error("Conflicting Hysteria2 port ranges")),
                (Some(ranges), None) => Some(ranges),
                (None, Some(ranges)) => Some(hy2_port_ranges(ranges, '-')?),
                (None, None) => None,
            };
            if let Some(ports) = ports { o["server_ports"] = json!(ports); }
            if q.contains_key("netpulse-bbr") {
                o["bbr_profile"] = json!("standard");
                o["brutal_debug"] = json!(false);
            }
            o["password"] = json!(if u.password().is_some() {
                format!("{user}:{password}")
            } else {
                user
            });
            let obfs = get("obfs", "");
            let pass = get("obfs-password", "");
            if !obfs.is_empty() || !pass.is_empty() {
                if !["salamander", "gecko"].contains(&obfs.as_str()) || pass.is_empty() {
                    return Err(error(
                        "Hysteria2 requires Salamander or Gecko with an obfuscation password",
                    ));
                }
                o["obfs"] = json!({"type":obfs,"password":pass});
            }
        }
        "vless" => {
            if u.password().is_some() || get("encryption", "none") != "none" {
                return Err(error("Unsupported VLESS encryption or userinfo"));
            }
            o["uuid"] = json!(user);
            let flow = get("flow", "");
            if !flow.is_empty() {
                o["flow"] = json!(flow);
            }
        }
        "trojan" => {
            if u.password().is_some() {
                return Err(error("Trojan password belongs in URI userinfo"));
            }
            o["password"] = json!(user);
        }
        _ => unreachable!(),
    }
    if ["vless", "trojan", "hysteria2"].contains(&kind) || scheme == "https" {
        let security = get("security", "tls");
        if !["tls", "reality"].contains(&security.as_str())
            || (security == "reality" && kind != "vless")
        {
            return Err(error("Unsupported TLS security mode"));
        }
        let mut tls = json!({"enabled":true});
        let sni = get("sni", "");
        if !sni.is_empty() {
            tls["server_name"] = json!(sni);
        }
        let alpn = get("alpn", "");
        if !alpn.is_empty() {
            tls["alpn"] = json!(alpn.split(',').collect::<Vec<_>>());
        }
        let fingerprint = get("fp", "");
        if !fingerprint.is_empty() || security == "reality" {
            tls["utls"] = json!({"enabled":true,"fingerprint":if fingerprint.is_empty(){"chrome"}else{&fingerprint}});
        }
        let pbk = get("pbk", "");
        let spider_x = get("spx", "/");
        if security == "reality" {
            tls["reality"] = json!({"enabled":true,"public_key":pbk,"short_id":get("sid","")});
            if spider_x != "/" {
                tls["reality"]["spider_x"] = json!(spider_x);
            }
        } else if !pbk.is_empty() || !get("sid", "").is_empty() || !get("spx", "").is_empty() {
            return Err(error("Reality parameters require security=reality"));
        }
        o["tls"] = tls;
    }
    let transport = get("type", "tcp");
    let transport = if transport == "splithttp" { "xhttp" } else { transport.as_str() };
    let authority = get("authority", "");
    let extra = get("extra", "");
    if (!authority.is_empty() && transport != "grpc") || (!extra.is_empty() && transport != "xhttp") {
        return Err(error("authority requires gRPC and extra requires XHTTP"));
    }
    match transport {
        "tcp" => {
            if q.contains_key("path") || q.contains_key("serviceName") || q.contains_key("host") {
                return Err(error("TCP does not use transport path/host/serviceName"));
            }
        }
        "ws" => {
            if q.contains_key("serviceName") {
                return Err(error("WebSocket does not use serviceName"));
            }
            let mut t = json!({"type":"ws","path":get("path","/")});
            let host = get("host", "");
            if !host.is_empty() {
                t["headers"] = json!({"Host":host});
            }
            o["transport"] = t;
        }
        "grpc" => {
            if !get("path", "").is_empty() || !get("host", "").is_empty() {
                return Err(error("gRPC requires serviceName, not path/host"));
            }
            let mode = get("mode", "gun");
            if !["gun", "multi"].contains(&mode.as_str()) {
                return Err(error("gRPC mode must be gun or multi"));
            }
            o["transport"] = json!({"type":"grpc","service_name":get("serviceName","")});
            if !authority.is_empty() {
                o["transport"]["authority"] = json!(authority);
            }
            if mode == "multi" {
                o["transport"]["mode"] = json!(mode);
            }
        }
        "xhttp" => {
            if kind != "vless" {
                return Err(error("XHTTP currently requires VLESS and Xray-core"));
            }
            let mode = get("mode", "auto");
            if !["auto", "packet-up", "stream-up", "stream-one"].contains(&mode.as_str()) {
                return Err(error("Unsupported XHTTP mode"));
            }
            let mut extra = if extra.is_empty() {
                Map::new()
            } else {
                if extra.len() > 16 * 1024 {
                    return Err(error("XHTTP extra exceeds 16 KiB"));
                }
                let extra = crate::strict_json::parse(&extra)
                    .map_err(|_| error("XHTTP extra must be JSON without duplicate fields"))?;
                normalize_xhttp_extra(&extra, &mode)?
            };
            let extra_path = extra.remove("path");
            let path = get("path", extra_path.as_ref().and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("/"));
            o["transport"] = json!({"type":"xhttp","path":path,"host":get("host",""),"mode":mode});
            if !extra.is_empty() {
                o["transport"]["extra"] = Value::Object(extra);
            }
        }
        _ => {
            return Err(error(
                "Unsupported transport; supported: TCP, WebSocket, gRPC, XHTTP (Xray-core)",
            ));
        }
    }
    let name = unescape(u.fragment().filter(|v| !v.is_empty()).unwrap_or(kind))?;
    if q.contains_key("mode") && !["grpc", "xhttp"].contains(&transport) {
        return Err(error("mode is supported only for gRPC/XHTTP"));
    }
    let profile = Profile {
        id: uuid::Uuid::new_v4().to_string(),
        name,
        outbound: o,
        subscription_id: None,
        transport_override: None,
        outbound_override: None,
    };
    profile.validate()?;
    Ok(profile)
}

fn validate_spider_path(value: &Value) -> Result<()> {
    let path = value.as_str().unwrap_or_default();
    let valid = path.len() <= 2048
        && path.starts_with('/')
        && !path.starts_with("//")
        && !path.contains(['\\', '#'])
        && !path.chars().any(|c| c.is_control() || c.is_whitespace())
        && path.match_indices('%').all(|(i, _)| {
            path.as_bytes().get(i + 1..i + 3)
                .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
        })
        && url::Url::parse(&format!("https://example.invalid{path}"))
            .is_ok_and(|u| !u.query_pairs().any(|(key, _)| ["p", "c", "t", "i", "r"].contains(&key.as_ref())));
    if !valid {
        return Err(error("Invalid REALITY spiderX path or unsupported crawler options"));
    }
    Ok(())
}

fn validate_grpc_authority(value: &Value) -> Result<()> {
    let authority = value.as_str().unwrap_or_default();
    if authority.is_empty()
        || authority.len() > 260
        || authority.contains(['/', '\\', '@', '?', '#', '%'])
        || authority.chars().any(|c| c.is_control() || c.is_whitespace())
        || !url::Url::parse(&format!("https://{authority}")).is_ok_and(|u| u.host().is_some())
    {
        return Err(error("gRPC authority must be a host with an optional port"));
    }
    Ok(())
}

fn normalize_xhttp_integer(value: &mut Value, min: i64, max: i64) -> Option<i64> {
    let n = value.as_f64().filter(|n| n.fract() == 0.0 && *n >= min as f64 && *n <= max as f64)? as i64;
    *value = json!(n);
    Some(n)
}

fn normalize_xhttp_ranges(
    object: &mut Map<String, Value>,
    ranges: &[(&str, i64)],
) -> Result<()> {
    for &(key, max) in ranges {
        let Some(value) = object.get_mut(key) else { continue };
        let valid = if let Some(range) = value.as_str() {
            range.split_once('-').is_some_and(|(first, last)| {
                first.parse::<i64>().ok().zip(last.parse::<i64>().ok())
                    .is_some_and(|(first, last)| {
                        first >= 0 && first <= last && last <= max
                            && (first > 0 || last == 0 || !["xPaddingBytes", "scMaxEachPostBytes"].contains(&key))
                    })
            })
        } else {
            normalize_xhttp_integer(value, 0, max).is_some()
        };
        if !valid {
            return Err(error(format!("Invalid XHTTP range: {key}")));
        }
    }
    Ok(())
}

fn valid_xhttp_metadata_key(value: &Value) -> bool {
    value.as_str().is_some_and(|key| {
        key.is_empty() || (key.len() <= 128 && reqwest::header::HeaderName::from_bytes(key.as_bytes())
            .is_ok_and(|name| ![
                "host", "content-length", "transfer-encoding", "connection",
                "upgrade", "authorization", "proxy-authorization", "cookie", "set-cookie",
            ].contains(&name.as_str())))
    })
}

pub(crate) fn normalize_xhttp_extra(extra: &Value, mode: &str) -> Result<Map<String, Value>> {
    // Only transport options. Nested stream configurations can change the destination or TLS policy.
    let ranges = [
        ("xPaddingBytes", 8192),
        ("scMaxEachPostBytes", 16 * 1024 * 1024),
        ("scMinPostsIntervalMs", 60_000),
        ("scStreamUpServerSecs", 3600),
        ("uplinkChunkSize", 65_536),
    ];
    let flags = ["noGRPCHeader", "noSSEHeader", "xPaddingObfsMode"];
    let metadata_keys = ["xPaddingKey", "xPaddingHeader", "sessionIDKey", "seqKey", "uplinkDataKey"];
    let aliases = [("sessionPlacement", "sessionIDPlacement"), ("sessionKey", "sessionIDKey")];
    let placements = ["path", "cookie", "header", "query"];
    let choices: &[(&str, &[&str])] = &[
        ("xPaddingPlacement", &["cookie", "header", "query", "queryInHeader"]),
        ("xPaddingMethod", &["repeat-x", "tokenish"]),
        ("sessionIDPlacement", &placements),
        ("seqPlacement", &placements),
        ("uplinkDataPlacement", &["auto", "body", "cookie", "header"]),
        ("uplinkHTTPMethod", &["POST", "GET", "PUT", "PATCH"]),
    ];
    let fields = ranges.map(|(key, _)| key).into_iter()
        .chain(flags).chain(metadata_keys).chain(aliases.map(|(key, _)| key))
        .chain(choices.iter().map(|(key, _)| *key))
        .chain(["path", "xmux", "serverMaxHeaderBytes"]).collect::<Vec<_>>();
    ensure_keys(extra, &fields, "XHTTP extra")?;
    let mut extra = extra.as_object().cloned().unwrap();
    for (alias, key) in aliases {
        if let Some(value) = extra.remove(alias) {
            if extra.get(key).is_some_and(|canonical| *canonical != value) {
                return Err(error(format!("Conflicting XHTTP fields: {alias} and {key}")));
            }
            extra.entry(key).or_insert(value);
        }
    }
    normalize_xhttp_ranges(&mut extra, &ranges)?;
    if flags.iter().any(|key| extra.get(*key).is_some_and(|v| !v.is_boolean()))
        || metadata_keys.iter().any(|key| extra.get(*key).is_some_and(|v| !valid_xhttp_metadata_key(v)))
        || choices.iter().any(|(key, values)| {
            extra.get(*key).is_some_and(|v| !v.as_str().is_some_and(|s| s.is_empty() || values.contains(&s)))
        })
    {
        return Err(error("Invalid XHTTP extra value"));
    }
    if extra.get("path").is_some_and(|v| {
        !v.as_str().is_some_and(|s| s.len() <= 2048 && (s.is_empty() || s.starts_with('/'))
            && !s.starts_with("//") && !s.contains(['\\', '#']) && !s.chars().any(char::is_control))
    }) {
        return Err(error("Invalid XHTTP extra path"));
    }
    if mode != "packet-up"
        && (extra.get("uplinkHTTPMethod").is_some_and(|v| v == "GET")
            || extra.get("uplinkDataPlacement").and_then(Value::as_str)
                .is_some_and(|s| ["header", "cookie"].contains(&s)))
    {
        return Err(error("XHTTP GET or header/cookie uplink requires packet-up mode"));
    }
    if let Some(value) = extra.get_mut("serverMaxHeaderBytes")
        && normalize_xhttp_integer(value, 0, 1024 * 1024).is_none()
    {
        return Err(error("Invalid XHTTP serverMaxHeaderBytes"));
    }
    if let Some(xmux) = extra.get_mut("xmux") {
        let ranges = [
            ("maxConcurrency", 1024),
            ("maxConnections", 1024),
            ("cMaxReuseTimes", 100_000),
            ("hMaxRequestTimes", 100_000),
            ("hMaxReusableSecs", 86_400),
        ];
        let mut fields = ranges.map(|(key, _)| key).to_vec();
        fields.push("hKeepAlivePeriod");
        ensure_keys(xmux, &fields, "XHTTP xmux")?;
        let xmux = xmux.as_object_mut().unwrap();
        normalize_xhttp_ranges(xmux, &ranges)?;
        if let Some(value) = xmux.get_mut("hKeepAlivePeriod")
            && normalize_xhttp_integer(value, -1, 86_400).is_none()
        {
            return Err(error("Invalid XHTTP hKeepAlivePeriod"));
        }
    }
    Ok(extra)
}

pub(crate) fn validate_outbound_schema(v: &Value) -> Result<()> {
    ensure_keys(
        v,
        &[
            "type",
            "tag",
            "server",
            "server_port",
            "server_ports",
            "username",
            "password",
            "uuid",
            "flow",
            "method",
            "version",
            "tls",
            "transport",
            "obfs",
            "bbr_profile",
            "brutal_debug",
        ],
        "sing-box outbound",
    )?;
    if let Some(ports) = v.get("server_ports") {
        let valid = ports.as_array().is_some_and(|ranges| {
            !ranges.is_empty() && ranges.len() <= 64 && ranges.iter().all(|range| {
                range.as_str().is_some_and(|s| {
                    s.contains(':') && !s.contains(',') && hy2_port_ranges(s, ':').is_ok()
                })
            })
        });
        if v["type"] != "hysteria2" || !valid {
            return Err(error("Invalid Hysteria2 port ranges"));
        }
    }
    if let Some(tls) = v.get("tls") {
        ensure_keys(
            tls,
            &[
                "enabled",
                "server_name",
                "disable_sni",
                "alpn",
                "insecure",
                "utls",
                "reality",
            ],
            "TLS",
        )?;
        if let Some(utls) = tls.get("utls") {
            ensure_keys(utls, &["enabled", "fingerprint"], "uTLS")?;
        }
        if let Some(r) = tls.get("reality") {
            ensure_keys(r, &["enabled", "public_key", "short_id", "spider_x"], "Reality")?;
            if let Some(path) = r.get("spider_x") {
                if r["enabled"] != true {
                    return Err(error("spiderX requires REALITY"));
                }
                validate_spider_path(path)?;
            }
        }
    }
    if let Some(t) = v.get("transport") {
        ensure_keys(
            t,
            &["type", "path", "headers", "service_name", "mode", "host", "authority", "extra"],
            "Transport",
        )?;
        if !["ws", "grpc", "xhttp"].contains(&t["type"].as_str().unwrap_or("")) {
            return Err(error("Unsupported transport"));
        }
        if let Some(h) = t.get("headers") {
            ensure_keys(h, &["Host"], "WebSocket headers")?;
        }
        if let Some(authority) = t.get("authority") {
            if t["type"] != "grpc" {
                return Err(error("authority requires gRPC"));
            }
            validate_grpc_authority(authority)?;
        }
        if let Some(extra) = t.get("extra") {
            if t["type"] != "xhttp" {
                return Err(error("extra requires XHTTP"));
            }
            normalize_xhttp_extra(extra, t["mode"].as_str().unwrap_or("auto"))?;
        }
    }
    if let Some(o) = v.get("obfs") {
        ensure_keys(o, &["type", "password"], "Obfuscation")?;
        if !matches!(o["type"].as_str(), Some("salamander" | "gecko")) || v["type"] != "hysteria2" {
            return Err(error("Unsupported obfuscation"));
        }
    }
    if v.get("version").is_some_and(|x| x != "5") {
        return Err(error("Only SOCKS5 is supported"));
    }
    Ok(())
}
pub(crate) fn parse_outbound(v: &Value) -> Result<Profile> {
    validate_outbound_schema(v)?;
    let mut outbound = v.clone();
    outbound.as_object_mut().unwrap().remove("tag");
    let profile = Profile {
        id: uuid::Uuid::new_v4().to_string(),
        name: v["tag"].as_str().unwrap_or("Imported server").into(),
        outbound,
        subscription_id: None,
        transport_override: None,
        outbound_override: None,
    };
    profile.validate()?;
    Ok(profile)
}
fn parse_clash(v: &Value) -> Result<Profile> {
    ensure_keys(
        v,
        &[
            "name",
            "type",
            "server",
            "port",
            "ports",
            "username",
            "password",
            "uuid",
            "cipher",
            "tls",
            "servername",
            "sni",
            "alpn",
            "client-fingerprint",
            "flow",
            "network",
            "ws-opts",
            "grpc-opts",
            "reality-opts",
            "obfs",
            "obfs-password",
            "udp",
            "skip-cert-verify",
        ],
        "Clash profile",
    )?;
    if v["skip-cert-verify"] == true {
        return Err(error("TLS certificate verification must remain enabled"));
    }
    let kind = match v["type"].as_str().unwrap_or("") {
        "ss" => "shadowsocks",
        "socks5" => "socks",
        "hy2" => "hysteria2",
        v => v,
    };
    let mut o = json!({"type":kind,"server":v["server"],"server_port":v["port"]});
    if let Some(ports) = v.get("ports") {
        if kind != "hysteria2" {
            return Err(error("Port ranges require Hysteria2"));
        }
        let value = ports.as_str().ok_or_else(|| error("Invalid Hysteria2 port range"))?;
        o["server_ports"] = json!(hy2_port_ranges(value, '-')?);
    }
    for k in ["username", "password", "uuid", "flow"] {
        if let Some(value) = v.get(k) {
            o[k] = value.clone();
        }
    }
    if let Some(cipher) = v.get("cipher") {
        o["method"] = cipher.clone();
    }
    if v["tls"] == true || ["vless", "trojan", "hysteria2"].contains(&kind) {
        let mut tls = json!({"enabled":true});
        if let Some(sni) = v.get("sni").or_else(|| v.get("servername")) {
            tls["server_name"] = sni.clone();
        }
        if let Some(alpn) = v.get("alpn") {
            tls["alpn"] = alpn.clone();
        }
        if let Some(fp) = v.get("client-fingerprint") {
            tls["utls"] = json!({"enabled":true,"fingerprint":fp});
        }
        if let Some(r) = v.get("reality-opts") {
            ensure_keys(r, &["public-key", "short-id"], "Clash Reality")?;
            tls["reality"] = json!({"enabled":true,"public_key":r["public-key"],"short_id":r.get("short-id").unwrap_or(&json!(""))});
            if tls.get("utls").is_none() {
                tls["utls"] = json!({"enabled":true,"fingerprint":"chrome"});
            }
        }
        o["tls"] = tls;
    }
    match v["network"].as_str().unwrap_or("tcp") {
        "tcp" => {
            if v.get("ws-opts").is_some() || v.get("grpc-opts").is_some() {
                return Err(error("Transport options do not match TCP"));
            }
        }
        "ws" => {
            let opts = v.get("ws-opts").cloned().unwrap_or(json!({}));
            ensure_keys(&opts, &["path", "headers"], "Clash WebSocket")?;
            o["transport"] =
                json!({"type":"ws","path":opts.get("path").cloned().unwrap_or(json!("/"))});
            if let Some(h) = opts.get("headers") {
                ensure_keys(h, &["Host"], "WebSocket headers")?;
                o["transport"]["headers"] = h.clone();
            }
        }
        "grpc" => {
            let opts = v.get("grpc-opts").cloned().unwrap_or(json!({}));
            ensure_keys(&opts, &["grpc-service-name"], "Clash gRPC")?;
            o["transport"] = json!({"type":"grpc","service_name":opts.get("grpc-service-name").cloned().unwrap_or(json!(""))});
        }
        _ => return Err(error("Unsupported Clash transport")),
    }
    if v.get("obfs").is_some() || v.get("obfs-password").is_some() {
        if !matches!(v["obfs"].as_str(), Some("salamander" | "gecko"))
            || kind != "hysteria2"
            || v["obfs-password"].as_str().unwrap_or("").is_empty()
        {
            return Err(error(
                "Hysteria2 requires Salamander or Gecko with an obfuscation password",
            ));
        }
        o["obfs"] = json!({"type":v["obfs"],"password":v["obfs-password"]});
    }
    let p = Profile {
        id: uuid::Uuid::new_v4().to_string(),
        name: v["name"].as_str().unwrap_or("Imported server").into(),
        outbound: o,
        subscription_id: None,
        transport_override: None,
        outbound_override: None,
    };
    p.validate()?;
    Ok(p)
}
pub fn parse(raw: &str) -> Result<Parsed> {
    if raw.len() > MAX_IMPORT {
        return Err(error("Import exceeds 8 MiB"));
    }
    let mut text = raw.trim().trim_start_matches('\u{feff}').to_string();
    if text.is_empty() {
        return Err(error("Import is empty"));
    }
    let mut format = "uri";
    let yaml = text.starts_with("---") || text.lines().any(|line| line.starts_with("proxies:"));
    if !yaml && !text.contains("://") && !text.starts_with(['{', '[']) {
        text = String::from_utf8(decode(&text.split_whitespace().collect::<String>())?)
            .map_err(|_| error("Decoded subscription must be UTF-8"))?;
        format = "base64";
    }
    let mut profiles = vec![];
    let mut issues = vec![];
    if yaml || text.trim_start().starts_with(['{', '[']) {
        let v: Value = if yaml {
            if text.lines().any(|s| {
                s.contains(": &")
                    || s.contains(": *")
                    || s.contains("- &")
                    || s.contains("- *")
                    || s.contains("<<:")
                    || s.contains("!!")
                    || s.starts_with("%")
            }) {
                return Err(error(
                    "YAML aliases, anchors, merge keys and tags are unsupported",
                ));
            }
            let options=serde_saphyr::options!{budget:serde_saphyr::budget!{
                max_depth:32,max_documents:1,max_events:200_000,max_nodes:100_000,
                max_total_scalar_bytes:8*1024*1024,max_aliases:0,max_anchors:0,max_merge_keys:0,
            }};
            serde_saphyr::from_str_with_options(&text,options).map_err(|_| error("Malformed YAML subscription or parsing limit exceeded"))?
        } else {
            crate::strict_json::parse(&text)
                .map_err(|_| error("Malformed JSON subscription or duplicate fields"))?
        };
        let clash = v.get("proxies").is_some();
        let nodes = if let Some(a) = v.as_array() {
            a.clone()
        } else if v.get("outbounds").is_some() {
            ensure_keys(&v, &["outbounds"], "Subscription")?;
            v["outbounds"]
                .as_array()
                .ok_or_else(|| error("outbounds must be an array"))?
                .clone()
        } else if clash {
            // Clash exports can also contain routing and DNS policy. Import
            // only the profiles, using our own routing and TLS enforcement.
            v["proxies"]
                .as_array()
                .ok_or_else(|| error("proxies must be an array"))?
                .clone()
        } else {
            vec![v]
        };
        if nodes.len() > 2000 {
            return Err(error("Maximum 2000 profiles per import"));
        }
        for (i, v) in nodes.iter().enumerate() {
            match if clash {
                parse_clash(v)
            } else {
                parse_outbound(v)
            } {
                Ok(p) => profiles.push(p),
                Err(e) => issues.push(ImportIssue {
                    index: i + 1,
                    code: e.code,
                    message: e.message,
                }),
            }
        }
        format = if clash {
            if yaml { "clash_yaml" } else { "clash_json" }
        } else {
            "sing_box_json"
        };
    } else {
        let lines: Vec<_> = text
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if lines.len() > 2000 {
            return Err(error("Maximum 2000 profiles per import"));
        }
        for (i, line) in lines.iter().enumerate() {
            match parse_uri(line) {
                Ok(p) => profiles.push(p),
                Err(e) => issues.push(ImportIssue {
                    index: i + 1,
                    code: e.code,
                    message: e.message,
                }),
            }
        }
    }
    if profiles.is_empty() {
        return Err(error(
            issues
                .first()
                .map(|i| format!("Profile {}: {}", i.index, i.message))
                .unwrap_or_else(|| "No compatible profiles found".into()),
        ));
    }
    let imported = profiles.len();
    Ok(Parsed {
        usage: None,
        profiles,
        report: ImportReport {
            format: format.into(),
            imported,
            issues,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    const VLESS: &str =
        "vless://15bc786a-b01b-4a8a-962e-cb52e089e500@example.org:443?security=tls&fm=#Test";
    #[test]
    fn empty_fm_across_protocols() {
        for uri in [
            VLESS,
            "hy2://pass@example.org:443?fm=",
            "trojan://pass@example.org:443?fm=",
            "ss://YWVzLTEyOC1nY206cGFzcw@example.org:443?fm=",
            "socks5://user:pass@example.org:1080?fm=",
            "https://user:pass@example.org:443?fm=",
            "http://user:pass@example.org:8080?fm=",
        ] {
            assert!(parse_uri(uri).is_ok(), "{uri}");
        }
    }
    #[test]
    fn hysteria2_accepts_an_explicit_secure_tls_flag() {
        for scheme in ["hy2", "hysteria2"] {
            let uri = format!("{scheme}://fixture@example.org:443?sni=example.org");
            let implicit = parse_uri(&uri).unwrap();
            let explicit = parse_uri(&format!("{uri}&insecure=0")).unwrap();
            assert_eq!(explicit.outbound, implicit.outbound);
            assert_eq!(explicit.outbound["tls"]["enabled"], true);
            assert!(parse_uri(&format!("{uri}&insecure=1")).is_err());
        }
    }

    #[test]
    fn subscription_accepts_hysteria2_hopping_and_gecko() {
        let body = concat!(
            "hy2://fixture@[2001:db8::4]:443,2000-2100/?insecure=false&obfs=gecko&obfs-password=fixture\n",
            "hysteria2://user:fixture@example.org:443/?mport=9000-9050,9443&sni=example.org",
        );
        let parsed = parse(body).unwrap();
        assert_eq!(parsed.profiles.len(), 2);
        assert_eq!(parsed.profiles[0].outbound["server_ports"], json!(["443:443", "2000:2100"]));
        assert_eq!(parsed.profiles[0].outbound["obfs"]["type"], "gecko");
        assert_eq!(parsed.profiles[1].outbound["server_ports"], json!(["9000:9050", "9443:9443"]));
        let clash = parse(concat!(
            "mixed-port: 7890\n",
            "proxies:\n  - {name: fixture, type: hysteria2, server: example.org, port: 443, ports: '2000-3000', password: fixture, obfs: gecko, obfs-password: fixture}\n",
            "proxy-groups: []\nrules: []\n",
        )).unwrap();
        assert_eq!(clash.profiles[0].outbound["server_ports"], json!(["2000:3000"]));
        assert!(parse_uri("hy2://fixture@example.org:4000-3000").is_err());
        assert!(parse_uri("hy2://fixture@example.org:443,8443?mport=9443").is_err());
        assert!(parse_uri("hy2://fixture@example.org:443?insecure=true").is_err());
        assert!(parse_uri("hy2://fixture@example.org:443?pinSHA256=fixture").is_err());
    }
    #[test]
    fn provider_quic_bbr_and_reality_transports() {
        let fm = percent_encoding::utf8_percent_encode(
            r#"{"quicParams":{"debug":false,"congestion":"bbr"}}"#,
            percent_encoding::NON_ALPHANUMERIC,
        )
        .to_string();
        let p = parse_uri(&format!(
            "hysteria2://fixture@example.org:443/?sni=example.org&fm={fm}#HY2"
        ))
        .unwrap();
        assert_eq!(p.outbound["bbr_profile"], "standard");
        assert_eq!(p.outbound["brutal_debug"], false);
        assert!(p.outbound.get("up_mbps").is_none());
        let reality = "encryption=none&security=reality&sni=example.org&fp=firefox&pbk=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA&sid=0123456789abcdef";
        let base = "vless://15bc786a-b01b-4a8a-962e-cb52e089e500@example.org:443";
        let grpc = parse_uri(&format!(
            "{base}?{reality}&type=grpc&serviceName=fixture_grpc&mode=gun"
        ))
        .unwrap();
        assert_eq!(grpc.outbound["transport"]["service_name"], "fixture_grpc");
        assert!(!grpc.requires_xray());
        let xhttp = parse_uri(&format!("{base}?{reality}&type=xhttp&path=%2F&mode=auto")).unwrap();
        assert_eq!(xhttp.outbound["transport"]["path"], "/");
        assert_eq!(xhttp.outbound["transport"]["mode"], "auto");
        assert!(xhttp.requires_xray());
        assert!(parse_uri(&format!("{base}?{reality}&type=xhttp&mode=unknown")).is_err());
        let bad_fm = fm.replace("bbr", "unknown");
        assert!(parse_uri(&format!("hy2://fixture@example.org:443?fm={bad_fm}")).is_err());
    }
    #[test]
    fn encoded_subscription_preserves_reality_grpc_and_xhttp_options() {
        let reality = "vless://15bc786a-b01b-4a8a-962e-cb52e089e500@example.org:443?security=reality&sni=example.org&pbk=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let tcp = format!("{reality}&type=tcp&flow=xtls-rprx-vision");
        let grpc = format!("{reality}&type=grpc&spx=%2Fdocs&serviceName=fixture&authority=edge.example.org%3A443&host=&path=");
        let extra = r#"{"xPaddingBytes":"100-200","noGRPCHeader":true,"xmux":{"maxConcurrency":"8-16"}}"#;
        let encoded = percent_encoding::utf8_percent_encode(extra, percent_encoding::NON_ALPHANUMERIC);
        let xhttp = format!("{reality}&type=xhttp&spx=%2F&path=%2Fstream&extra={encoded}");
        let parsed = parse(&STANDARD.encode(format!("{tcp}&spx=%2F\n{grpc}\n{xhttp}"))).unwrap();
        assert_eq!(parsed.report.imported, 3);
        assert!(parsed.report.issues.is_empty());
        assert_eq!(parsed.profiles[0].outbound, parse_uri(&tcp).unwrap().outbound);
        assert!(parsed.profiles[1].requires_xray());
        let grpc_config = crate::runtime::xray_config(&parsed.profiles[1], 1080, "fixture").unwrap();
        let stream = &grpc_config["outbounds"][0]["streamSettings"];
        assert_eq!(stream["grpcSettings"]["authority"], "edge.example.org:443");
        assert_eq!(stream["realitySettings"]["spiderX"], "/docs");
        let xhttp_config = crate::runtime::xray_config(&parsed.profiles[2], 1080, "fixture").unwrap();
        assert_eq!(xhttp_config["outbounds"][0]["streamSettings"]["xhttpSettings"]["extra"], serde_json::from_str::<Value>(extra).unwrap());

        for parameters in [
            "type=grpc&authority=example.org%2Fpath",
            "type=xhttp&extra=%7B%22downloadSettings%22%3A%7B%7D%7D",
            "type=xhttp&extra=%7B%22xPaddingBytes%22%3A999999%7D",
            "spx=%2F%3Fc%3D999999",
            "spx=%2F%25ZZ",
        ] {
            assert!(parse_uri(&format!("{reality}&{parameters}")).is_err(), "{parameters}");
        }
    }
    #[test]
    fn provider_packet_up_options_reach_xray_without_changing_wire_parameters() {
        let raw = include_str!("../tests/fixtures/xhttp-packet-up-extra.json");
        let encoded = percent_encoding::utf8_percent_encode(raw, percent_encoding::NON_ALPHANUMERIC);
        let base = "vless://15bc786a-b01b-4a8a-962e-cb52e089e500@example.org:443?security=tls&type=xhttp&mode=packet-up";
        let profile = parse_uri(&format!("{base}&extra={encoded}")).unwrap();
        let config = crate::runtime::xray_config(&profile, 1080, "fixture").unwrap();
        let settings = &config["outbounds"][0]["streamSettings"]["xhttpSettings"];
        assert_eq!(settings["path"], "/fixture/upload/");
        let extra = &settings["extra"];
        assert_eq!(extra["sessionIDPlacement"], "header");
        assert_eq!(extra["sessionIDKey"], "X-Upload-Token");
        assert_eq!(extra["seqKey"], "chunk_id");
        assert_eq!(extra["uplinkHTTPMethod"], "GET");
        assert_eq!(extra["uplinkDataPlacement"], "header");
        assert_eq!(extra["xPaddingMethod"], "tokenish");
        assert_eq!(extra["scMaxEachPostBytes"].as_u64(), Some(1_000_000));
        assert_eq!(extra["serverMaxHeaderBytes"].as_u64(), Some(262_144));
        assert_eq!(extra["xmux"]["hKeepAlivePeriod"].as_u64(), Some(20_000));
        assert_eq!(extra["xmux"]["cMaxReuseTimes"].as_u64(), Some(1_000));
        assert_eq!(extra["xmux"]["maxConnections"].as_u64(), Some(0));
        assert!(extra.get("sessionPlacement").is_none() && extra.get("sessionKey").is_none());
        assert!(extra.get("path").is_none());
        let explicit = parse_uri(&format!("{base}&path=%2Fexplicit%2F&extra={encoded}")).unwrap();
        assert_eq!(explicit.outbound["transport"]["path"], "/explicit/");
        let legacy = json!({"sessionPlacement":"header","sessionKey":"X-Upload-Token"});
        let extra = normalize_xhttp_extra(&legacy, "packet-up").unwrap();
        assert_eq!(extra["sessionIDPlacement"], "header");
        assert_eq!(extra["sessionIDKey"], "X-Upload-Token");
        for invalid in [
            json!({"sessionIDPlacement":"header","sessionPlacement":"query"}),
            json!({"uplinkDataKey":"X-Fixture\r\nInjected"}),
            json!({"xPaddingHeader":"Content-Length"}),
            json!({"scMaxEachPostBytes":"0-1000"}),
            json!({"xmux":{"cMaxReuseTimes":1000.5}}),
            json!({"downloadSettings":{"address":"example.org"}}),
        ] {
            assert!(normalize_xhttp_extra(&invalid, "packet-up").is_err());
        }
        assert!(normalize_xhttp_extra(&json!({"uplinkHTTPMethod":"GET"}), "stream-up").is_err());
    }
    #[test]
    fn partial_and_no_secret_errors() {
        let p = parse(&format!(
            "{VLESS}\nhy2://SENSITIVE@example.org:443?fm=OPAQUE_SECRET"
        ))
        .unwrap();
        assert_eq!(p.report.imported, 1);
        assert_eq!(p.report.issues[0].index, 2);
        let s = serde_json::to_string(&p.report).unwrap();
        assert!(!s.contains("SENSITIVE"));
        assert!(!s.contains("OPAQUE_SECRET"));
    }
    #[test]
    fn duplicate_rejected() {
        assert!(parse_uri(&format!("{VLESS}&sni=a&sni=b")).is_ok());
        assert!(parse_uri("hy2://pass@example.org:443?sni=a&sni=b").is_err());
    }
    #[test]
    fn salamander_mapping() {
        let fm = percent_encoding::utf8_percent_encode(
            r#"{"udp":[{"type":"salamander","settings":{"password":"secret"}}]}"#,
            percent_encoding::NON_ALPHANUMERIC,
        )
        .to_string();
        let p = parse_uri(&format!("hy2://pass@example.org:443?fm={fm}")).unwrap();
        assert_eq!(p.outbound["obfs"]["password"], "secret");
    }
    #[test]
    fn rejects_insecure_and_script() {
        assert!(parse_uri(&VLESS.replace("security=tls", "allowInsecure=1")).is_err());
        assert!(parse(r#"{"outbounds":[],"route":{"final":"direct"}}"#).is_err());
    }
    #[test]
    fn base64_and_json() {
        let p = parse(&STANDARD.encode(VLESS)).unwrap();
        assert_eq!(p.report.format, "base64");
        assert_eq!(
            parse(r#"[{"type":"socks","server":"127.0.0.1","server_port":1080}]"#)
                .unwrap()
                .profiles
                .len(),
            1
        );
    }
    #[test]
    fn clash_yaml_and_duplicate_json() {
        let p=parse("proxies:\n  - name: Owned\n    type: trojan\n    server: example.org\n    port: 443\n    password: fixture\n").unwrap();
        assert_eq!(p.report.format, "clash_yaml");
        assert_eq!(p.profiles[0].outbound["type"], "trojan");
        assert!(
            parse(
                r#"{"type":"socks","server":"example.org","server":"evil.org","server_port":1080}"#
            )
            .is_err()
        );
        assert!(parse("proxies:\n  - &a {name: test, type: socks5}\n  - *a").is_err());
    }
    #[test]
    fn yaml_resource_limits_reject_deep_structures_and_alias_expansion() {
        let deep=format!("proxies: {}0{}","[".repeat(1000),"]".repeat(1000));
        assert!(parse(&deep).is_err());
        for yaml in ["---\nproxies: [&a {type: socks5, name: x, server: localhost, port: 1080}, *a]", "---\nproxies: !include file.yaml", "---\nproxies: []\n---\nproxies: []"]{assert!(parse(yaml).is_err(),"unsupported YAML was accepted");}
        let valid="proxies:\n  - name: Saved server\n    type: socks5\n    server: 127.0.0.1\n    port: 1080\n";
        assert_eq!(parse(valid).unwrap().profiles.len(),1);
    }
}
