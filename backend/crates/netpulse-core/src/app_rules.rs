//! Windows application identities, independent of path casing and Discord versions.
use std::collections::BTreeSet;

fn quote_path(path: &str) -> String {
    let mut result = String::new();
    for ch in path.chars() {
        if ch == '\\' || ch == '/' {
            result.push_str(r"[\\/]");
        } else {
            if r".+*?()|[]{}^$".contains(ch) {
                result.push('\\');
            }
            result.push(ch);
        }
    }
    result
}

/// Windows EXE rules follow an executable name across installs and updates.
pub fn executable_name(path: &str) -> String {
    path.trim().trim_matches('"').rsplit(['\\', '/']).next().unwrap_or("").to_lowercase()
}
pub fn valid_executable(value: &str) -> bool {
    let name = executable_name(value);
    name.len() > 4 && name.len() <= 260 && name.ends_with(".exe")
        && !name.chars().any(|c| c.is_control() || "<>:\"/\\|?*".contains(c))
}
pub fn process_patterns(paths: &[String]) -> Vec<String> {
    paths.iter().map(|p|format!(r"(?i)(?:^|[\\/]){}$",quote_path(&executable_name(p))))
        .collect::<BTreeSet<_>>().into_iter().collect()
}

/// Internal runtime bypasses retain the full verified executable path.
pub fn exact_process_patterns(paths:&[String])->Vec<String> { paths.iter().map(|p|format!("(?i)^{}$",quote_path(p))).collect() }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn executable_rules_ignore_install_directory_and_escape_names() {
        assert_eq!(executable_name(r"C:\Apps\Steam.EXE"),"steam.exe");
        assert_eq!(process_patterns(&[r"C:\Apps (test)\a+.exe".into(),"A+.exe".into()]),[r"(?i)(?:^|[\\/])a\+\.exe$"]);
        assert!(valid_executable("steam.exe"));
        assert!(!valid_executable("*.exe"));
        assert!(!valid_executable("bad.exe:stream"));
        assert_eq!(exact_process_patterns(&[r"C:\Trusted\xray.exe".into()]),[r"(?i)^C:[\\/]Trusted[\\/]xray\.exe$"]);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "Uses pinned sing-box and the owned routing client. TCP/UDP loopback only, with no TUN or Windows proxy changes."]
    fn split_routes_use_the_expected_windows_socket_owners() {
        use crate::{
            engine::{Engine, configuration},
            model::{Preferences, RouteMode},
            runtime::free_port,
        };
        use serde_json::json;
        use std::{
            io::{BufRead, BufReader, ErrorKind, Read, Write},
            net::{SocketAddr, TcpListener, TcpStream, UdpSocket},
            os::windows::process::CommandExt,
            path::{Path, PathBuf},
            process::{Child, Command},
            time::{Duration, Instant},
        };

        fn wait_for_listener(port: u16) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while TcpStream::connect(("127.0.0.1", port)).is_err() {
                assert!(Instant::now() < deadline, "owned engine listener did not start");
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        fn accept_owned(listener: &TcpListener, expected_pid: u32, executable: &Path) -> TcpStream {
            let deadline = Instant::now() + Duration::from_secs(3);
            let socket = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(error) if error.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(15));
                    }
                    Err(error) => panic!("the owned destination did not receive its connection: {error}"),
                }
            };
            let local = socket.local_addr().unwrap().to_string();
            let peer = socket.peer_addr().unwrap().to_string();
            let (alive, connections) =
                crate::playground::sockets(expected_pid, &executable.to_string_lossy()).unwrap();
            assert!(alive, "the process must match the expected executable path");
            assert!(connections.iter().any(|connection| {
                connection.pid == Some(expected_pid) && connection.network == "tcp"
                    && connection.local == peer && connection.destination == local
                    && connection.state == "established"
            }), "Windows did not attribute the owned TCP socket to the expected engine");
            socket.set_nonblocking(false).unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            socket.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
            socket
        }

        fn start_client(client: &Path, port: u16, target: u16) -> Child {
            Command::new(client)
                .args([port.to_string(), target.to_string()])
                .stdout(std::process::Stdio::piped())
                .creation_flags(0x08000000)
                .spawn()
                .unwrap()
        }

        fn start_udp(client: &Path, front: u16, target: u16) -> Child {
            Command::new(client)
                .args(["--udp", &front.to_string(), &target.to_string()])
                .stdout(std::process::Stdio::piped())
                .creation_flags(0x08000000)
                .spawn()
                .unwrap()
        }

        fn udp_result(client: Child) -> String {
            let output = client.wait_with_output().unwrap();
            assert!(output.status.success());
            String::from_utf8(output.stdout).unwrap().trim().into()
        }

        fn http_status(client: Child) -> Option<u16> {
            let output = client.wait_with_output().unwrap();
            assert!(output.status.success());
            String::from_utf8_lossy(&output.stdout).lines()
                .find(|line| line.starts_with("HTTP/"))?
                .split_ascii_whitespace()
                .nth(1)?
                .parse()
                .ok()
        }

        let root = tempfile::tempdir().unwrap();
        let engine_path = PathBuf::from(std::env::var_os("NETPULSE_TEST_ENGINE").unwrap());
        crate::engine::verify_engine(&engine_path).unwrap();
        let client_binary = PathBuf::from(std::env::var_os("NETPULSE_ROUTING_CLIENT").unwrap());
        let direct_client = root.path().join("lab-direct.exe");
        let vpn_client = root.path().join("lab-vpn.exe");
        std::fs::copy(&client_binary, &direct_client).unwrap();
        std::fs::copy(&client_binary, &vpn_client).unwrap();
        let relay_dir = root.path().join("relay");
        std::fs::create_dir(&relay_dir).unwrap();
        let relay_path = relay_dir.join("sing-box.exe");
        // Use a distinct executable path for the relay. Windows WFP identifies
        // applications by device path, so merely using a different PID is insufficient.
        std::fs::copy(&engine_path, &relay_path).unwrap();
        std::fs::copy(engine_path.with_file_name("libcronet.dll"), relay_dir.join("libcronet.dll")).unwrap();
        let origin = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        origin.set_nonblocking(true).unwrap();
        let origin_port = origin.local_addr().unwrap().port();
        let udp_origin = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        udp_origin.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let udp_port = udp_origin.local_addr().unwrap().port();
        let vpn_peer = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        vpn_peer.set_nonblocking(true).unwrap();
        let vpn_port = vpn_peer.local_addr().unwrap().port();
        let profile = crate::imports::parse_uri(&format!("socks5://127.0.0.1:{vpn_port}")).unwrap();

        for mode in [RouteMode::Whitelist, RouteMode::Blacklist] {
            for isolated_relay in [false, true] {
                let relay_port = free_port().unwrap();
                let password = uuid::Uuid::new_v4().to_string();
                let mut relay = isolated_relay.then(|| {
                    let config = json!({
                        "inbounds":[{"type":"mixed","listen":"127.0.0.1","listen_port":relay_port,
                            "users":[{"username":"lab","password":password}]}],
                        "outbounds":[{"type":"direct","tag":"direct"}],
                        "route":{"final":"direct"}
                    });
                    Engine::validate(&relay_path, &config).unwrap();
                    let relay = Engine::spawn(&relay_path, &config, false).unwrap();
                    wait_for_listener(relay_port);
                    relay
                });
                let direct_name = executable_name(&direct_client.to_string_lossy());
                let vpn_name = executable_name(&vpn_client.to_string_lossy());
                let front_port = free_port().unwrap();
                let prefs = Preferences {
                    route_mode: mode.clone(),
                    applications: vec![if mode == RouteMode::Whitelist { vpn_name } else { direct_name }],
                    system_proxy: true,
                    proxy_port: front_port,
                    ..Default::default()
                };
                let mut config =
                    configuration(&profile, &prefs, free_port().unwrap(), "lab-api", "lab-proxy").unwrap();
                if isolated_relay {
                    config["outbounds"][1] = json!({"type":"socks","tag":"direct","server":"127.0.0.1",
                        "server_port":relay_port,"version":"5","username":"lab","password":password});
                }
                Engine::validate(&engine_path, &config).unwrap();
                let mut front = Engine::spawn(&engine_path, &config, false).unwrap();
                wait_for_listener(front_port);

                let client = start_client(&direct_client, front_port, origin_port);
                let (direct_pid, direct_path) = relay.as_ref().map_or(
                    (front.pid(), engine_path.as_path()),
                    |engine| (engine.pid(), relay_path.as_path()),
                );
                let mut socket = accept_owned(&origin, direct_pid, direct_path);
                let mut request = String::new();
                let mut reader = BufReader::new(&mut socket);
                loop {
                    assert!(reader.read_line(&mut request).unwrap() > 0);
                    if request.ends_with("\r\n\r\n") { break; }
                    assert!(request.len() < 8192);
                }
                socket.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n").unwrap();
                drop(socket);
                assert_eq!(http_status(client), Some(204), "the direct client did not reach the owned origin");

                let client = start_client(&vpn_client, front_port, origin_port);
                let mut socket = accept_owned(&vpn_peer, front.pid(), &engine_path);
                let mut greeting = [0; 2];
                socket.read_exact(&mut greeting).unwrap();
                assert_eq!(greeting[0], 5);
                let mut methods = vec![0; usize::from(greeting[1])];
                socket.read_exact(&mut methods).unwrap();
                socket.write_all(&[5, 0xff]).unwrap();
                drop(socket);
                assert_ne!(http_status(client), Some(204), "the VPN client unexpectedly reached the direct origin");
                assert_eq!(origin.accept().unwrap_err().kind(), ErrorKind::WouldBlock);

                let client = start_udp(&direct_client, front_port, udp_port);
                let mut data = [0; 64];
                let (length, peer) = udp_origin.recv_from(&mut data).unwrap();
                assert_eq!(&data[..length], b"NetPulse UDP fixture");
                let (alive, connections) =
                    crate::playground::sockets(direct_pid, &direct_path.to_string_lossy()).unwrap();
                assert!(alive && connections.iter().any(|connection| {
                    connection.pid == Some(direct_pid) && connection.network == "udp"
                        && connection.local.parse::<SocketAddr>().is_ok_and(|bound| {
                            bound.port() == peer.port() && (bound.ip() == peer.ip() || bound.ip().is_unspecified())
                        })
                }), "Windows did not attribute the owned UDP source to the expected engine");
                udp_origin.send_to(&data[..length], peer).unwrap();
                assert_eq!(udp_result(client), "UDP ECHO");

                if let Some(relay) = relay.as_mut() {
                    let unauthenticated = start_client(&direct_client, relay_port, origin_port);
                    assert_eq!(http_status(unauthenticated), Some(407));
                    assert_eq!(origin.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
                    relay.stop().unwrap();
                    assert_ne!(http_status(start_client(&direct_client, front_port, origin_port)), Some(204));
                    assert_eq!(origin.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
                    assert_eq!(udp_result(start_udp(&direct_client, front_port, udp_port)), "NO UDP RESPONSE");
                    udp_origin.set_nonblocking(true).unwrap();
                    assert_eq!(udp_origin.recv_from(&mut data).unwrap_err().kind(), ErrorKind::WouldBlock);
                    udp_origin.set_nonblocking(false).unwrap();
                }
                front.stop().unwrap();
            }
        }
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "Requires pinned engine and owned routing client; loopback only, no system proxy or TUN changes"]
    fn engine_routes_updated_discord_updater_helpers_and_case_insensitive_paths() {
        use crate::{
            engine::{Engine, configuration},
            model::{Preferences, RouteMode},
            runtime::free_port,
        };
        use std::{
            io::{Read, Write},
            net::TcpListener,
            sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            },
            time::{Duration, Instant},
        };
        let dir = tempfile::tempdir().unwrap();
        let clients = [
            (r"Discord\app-2.0.0\Discord.exe", true),
            (r"Discord\Update.exe", false),
            (
                r"Discord\app-2.0.0\modules\discord_utils-2\DiscordSystemHelper.exe",
                false,
            ),
            (r"Other\Update.exe", false),
            (r"Discord\app-2.0.0\unrelated.exe", false),
            (r"DiscordCopy\app-2.0.0\Discord.exe", true),
            (r"Apps (test)\Tool+.exe", true),
            (r"Apps (test)\Tool++.exe", false),
            (
                r"Roblox\Versions\version-abcdef12\RobloxPlayerBeta.exe",
                true,
            ),
            (
                r"Roblox\Versions\version-aabb1122\RobloxPlayerInstaller.exe",
                false,
            ),
            (r"Roblox\Versions\version-abcdef12\unrelated.exe", false),
            (
                r"RobloxCopy\Versions\version-abcdef12\RobloxPlayerBeta.exe",
                true,
            ),
        ];
        let template = std::env::var_os("NETPULSE_ROUTING_CLIENT").unwrap();
        for (relative, _) in &clients {
            let path = dir.path().join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::copy(&template, path).unwrap();
        }
        let origin = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin_port = origin.local_addr().unwrap().port();
        origin.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut requests = 0;
            while !stopping.load(Ordering::SeqCst) && Instant::now() < deadline {
                if let Ok((mut socket, _)) = origin.accept() {
                    // Winsock accepts inherit FIONBIO from the listening socket.
                    // Switch the accepted stream back before reading headers.
                    socket.set_nonblocking(false).unwrap();
                    socket
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    // TCP may split headers across reads. Closing before the
                    // complete request arrives resets the connection on Windows
                    // and falsely makes a correctly routed request look like 502.
                    let mut request = Vec::new();
                    let mut block = [0; 2048];
                    while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
                        match socket.read(&mut block) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => request.extend_from_slice(&block[..n]),
                        }
                    }
                    let _=socket.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    requests += 1;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            requests
        });
        let engine_path =
            std::path::PathBuf::from(std::env::var_os("NETPULSE_TEST_ENGINE").unwrap());
        let profile =
            crate::imports::parse_uri(&format!("socks5://127.0.0.1:{}", free_port().unwrap()))
                .unwrap();
        for mode in [RouteMode::Whitelist, RouteMode::Blacklist] {
            let port = free_port().unwrap();
            let prefs = Preferences {
                applications: vec![
                    dir.path()
                        .join(r"Roblox\Versions\version-00112233\RobloxPlayerBeta.exe")
                        .to_string_lossy()
                        .to_lowercase(),
                    dir.path()
                        .join(r"Discord\app-1.0.0\Discord.exe")
                        .to_string_lossy()
                        .to_lowercase(),
                    dir.path()
                        .join(r"Apps (test)\Tool+.exe")
                        .to_string_lossy()
                        .to_lowercase(),
                ],
                applications_migrated: true,
                route_mode: mode.clone(),
                proxy_port: port,
                system_proxy: true,
                ..Preferences::default()
            };
            let mut config =
                configuration(&profile, &prefs, free_port().unwrap(), "api", "fixture").unwrap();
            config["log"]["level"] = serde_json::json!("info");
            Engine::validate(&engine_path, &config).unwrap();
            let mut engine = Engine::spawn(&engine_path, &config, false).unwrap();
            for _ in 0..50 {
                if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            for (relative, selected) in &clients {
                let output = std::process::Command::new(dir.path().join(relative))
                    .args([port.to_string(), origin_port.to_string()])
                    .output()
                    .unwrap();
                assert!(output.status.success());
                let status = String::from_utf8_lossy(&output.stdout);
                let direct = if mode == RouteMode::Whitelist {
                    !selected
                } else {
                    *selected
                };
                assert_eq!(
                    status
                        .lines()
                        .any(|line| line.starts_with("HTTP/") && line.contains(" 204 ")),
                    direct,
                    "mode={mode:?}, client={relative}, response={status}, engine={}",
                    engine.diagnostic(&config)
                );
            }
            engine.stop().unwrap();
        }
        stop.store(true, Ordering::SeqCst);
        assert_eq!(server.join().unwrap(), clients.len());
    }
}
