#![cfg(windows)]

use netpulse_core::model::{Dns, Preferences, Profile};
use netpulse_core::service::{self, ProtectionStatus, Request};
use netpulse_core::wfp::BlockRecovery;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use uuid::Uuid;

const IPC_TIMEOUT: Duration = Duration::from_secs(60);
static LAB: Mutex<()> = Mutex::new(());

struct Cleanup {
    sessions: Vec<String>,
    release_protection: bool,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        // The separate lab is disposable, but leave its network usable after
        // an assertion or an uncertain response from the service.
        for session in self.sessions.iter().rev() {
            let _ = service::call(
                &Request::Stop {
                    session: session.clone(),
                },
                IPC_TIMEOUT,
            );
        }
        if self.release_protection
            && let Err(error) = service::call(&Request::ReleaseProtection {}, IPC_TIMEOUT)
        {
            eprintln!("Protected TUN fixture cleanup failed: {error}");
        }
    }
}

fn reserved_ports() -> [u16; 4] {
    let slots: [TcpListener; 4] =
        std::array::from_fn(|_| TcpListener::bind(("127.0.0.1", 0)).unwrap());
    slots
        .each_ref()
        .map(|slot| slot.local_addr().unwrap().port())
}

fn begin_lab() -> (MutexGuard<'static, ()>, PathBuf, [String; 3]) {
    assert_eq!(
        std::env::var("NETPULSE_DISPOSABLE_WFP_LAB").as_deref(),
        Ok("1")
    );
    let guard = LAB.lock().unwrap_or_else(|error| error.into_inner());
    service::ensure_started().unwrap();
    let status = service::status().unwrap();
    assert_eq!(status.version, env!("CARGO_PKG_VERSION"));
    assert!(status.running && status.error.is_none() && !status.tun_ready);
    let root = service::protected_directory().unwrap();
    assert!(!BlockRecovery::pending(&root).unwrap());
    let hashes = ["sing-box.exe", "libcronet.dll", "xray.exe"]
        .map(|name| netpulse_core::core_releases::hash(&root.join(name)).unwrap());
    (guard, root, hashes)
}

fn start_request(
    hashes: &[String; 3],
    protected: bool,
    replaces: Option<&str>,
    session: &str,
    profile: &Profile,
    mut prefs: Preferences,
) -> Request {
    let [proxy_port, api_port, vpn_probe, direct_probe] = reserved_ports();
    prefs.proxy_port = proxy_port;
    Request::Start {
        protected,
        replaces: replaces.map(str::to_owned),
        runtime_hashes: hashes.clone(),
        profile: Box::new(profile.clone()),
        preferences: Box::new(prefs),
        session: session.into(),
        api_port,
        probe_ports: [vpn_probe, direct_probe],
        api_secret: Uuid::new_v4().to_string(),
        proxy_secret: Uuid::new_v4().to_string(),
    }
}

#[test]
#[ignore = "Requires an elevated installation owner and a disposable Windows VM with the matching service installed. Installs the full WFP policy in the guest."]
fn protected_service_keeps_the_block_during_replacement_and_after_stop() {
    let (_lab, root, hashes) = begin_lab();

    // The test endpoint is an owned local listener. The service start only
    // waits for routes; it does not fetch a subscription or probe the internet.
    let peer = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let peer_port = peer.local_addr().unwrap().port();
    let preferences = Preferences {
        tun: true,
        dns: Dns::Udp {
            server: "192.0.2.53".into(),
        },
        dns_route: "vpn".into(),
        ..Default::default()
    };
    let profile =
        netpulse_core::imports::parse_uri(&format!("socks5://127.0.0.1:{peer_port}#WFP-lab"))
            .unwrap();
    let session = Uuid::new_v4().to_string();
    let next_session = Uuid::new_v4().to_string();
    let failed_session = Uuid::new_v4().to_string();
    let start = |protected, replaces, session: &str, profile: &Profile, prefs| {
        start_request(&hashes, protected, replaces, session, profile, prefs)
    };
    let _cleanup = Cleanup {
        sessions: vec![session.clone(), next_session.clone(), failed_session.clone()],
        release_protection: true,
    };
    let running = service::call(
        &start(true, None, &session, &profile, preferences.clone()),
        IPC_TIMEOUT,
    )
    .unwrap();
    assert!(running.owned_by_caller && running.tun_ready);
    assert_eq!(running.protection, ProtectionStatus::Armed);
    assert!(BlockRecovery::pending(&root).unwrap());
    let journal = root.join("wfp-recovery.json");
    let original_journal = std::fs::read(&journal).unwrap();
    let active_release = service::call(&Request::ReleaseProtection {}, IPC_TIMEOUT).unwrap_err();
    assert_eq!(active_release.code, "ConnectionInUse");

    let next_peer = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let next_profile = netpulse_core::imports::parse_uri(&format!(
        "socks5://{}#WFP-lab-replacement",
        next_peer.local_addr().unwrap()
    ))
    .unwrap();
    let stale = service::call(
        &start(true, Some(&next_session), &next_session, &next_profile, preferences.clone()),
        IPC_TIMEOUT,
    )
    .unwrap_err();
    assert_eq!(stale.code, "LeaseMismatch");
    let mut incompatible = preferences.clone();
    incompatible.fake_ip = !incompatible.fake_ip;
    let invalid = service::call(
        &start(true, Some(&session), &next_session, &next_profile, incompatible),
        IPC_TIMEOUT,
    )
    .unwrap_err();
    assert_eq!(invalid.code, "KillSwitchPolicyChanged");
    let unchanged = service::call(&Request::Status {}, IPC_TIMEOUT).unwrap();
    assert!(unchanged.tun_ready && unchanged.engine_pid == running.engine_pid);
    assert_eq!(std::fs::read(&journal).unwrap(), original_journal);

    // Reserve the candidate's actual proxy port through runtime launch. Configuration
    // validation succeeds, but sing-box cannot bind its inbound and must be rolled back.
    let unavailable = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let mut broken = start(true, Some(&session), &failed_session, &next_profile, preferences.clone());
    if let Request::Start { preferences, .. } = &mut broken {
        preferences.proxy_port = unavailable.local_addr().unwrap().port();
    }
    let failed = service::call(&broken, IPC_TIMEOUT).unwrap_err();
    assert_eq!(failed.stage, "runtime-ready");
    let rolled_back = service::call(&Request::Diagnostic { session: session.clone() }, IPC_TIMEOUT).unwrap();
    assert!(rolled_back.owned_by_caller && rolled_back.tun_ready);
    assert_eq!(rolled_back.protection, ProtectionStatus::Armed);
    assert_eq!(std::fs::read(&journal).unwrap(), original_journal);
    drop(unavailable);

    let replaced = service::call(
        &start(true, Some(&session), &next_session, &next_profile, preferences.clone()),
        IPC_TIMEOUT,
    )
    .unwrap();
    assert!(replaced.owned_by_caller && replaced.tun_ready);
    assert_eq!(std::fs::read(&journal).unwrap(), original_journal);
    let previous_stop = service::call(
        &Request::Stop {
            session: session.clone(),
        },
        IPC_TIMEOUT,
    )
    .unwrap_err();
    assert_eq!(previous_stop.code, "LeaseMismatch");

    let stopped = service::call(
        &Request::Stop {
            session: next_session.clone(),
        },
        IPC_TIMEOUT,
    )
    .unwrap();
    assert!(!stopped.tun_ready && stopped.engine_pid.is_none());
    assert_eq!(stopped.protection, ProtectionStatus::RecoveryPending);
    assert!(BlockRecovery::pending(&root).unwrap());
    let refused = service::call(
        &start(false, None, &next_session, &next_profile, preferences),
        IPC_TIMEOUT,
    )
    .unwrap_err();
    assert_eq!(refused.code, "KillSwitchRecoveryPending");

    let restored = service::call(&Request::ReleaseProtection {}, IPC_TIMEOUT).unwrap();
    assert_eq!(restored.protection, ProtectionStatus::Inactive);
    assert!(!BlockRecovery::pending(&root).unwrap());
}

#[test]
#[ignore = "Requires a disposable Windows VM with IPv6 loopback and the matching TUN service. Starts and stops ordinary TUN in the guest."]
fn strict_ipv4_only_tun_denies_ipv6_loopback_without_a_kill_switch_journal() {
    let (_lab, root, hashes) = begin_lab();
    let ipv4 = Ipv4Addr::LOCALHOST.into();
    let ipv6 = Ipv6Addr::LOCALHOST.into();
    let probe = |address: IpAddr| {
        let listener = TcpListener::bind((address, 0)).expect("the owned loopback listener must bind");
        TcpStream::connect_timeout(&listener.local_addr().unwrap(), Duration::from_secs(2))
    };
    probe(ipv4).expect("IPv4 loopback must work before TUN");
    probe(ipv6).expect("IPv6 loopback must work before TUN");
    let peer = TcpListener::bind((ipv4, 0)).unwrap();
    let profile = netpulse_core::imports::parse_uri(&format!(
        "socks5://{}#IPv6-loopback-lab", peer.local_addr().unwrap()
    )).unwrap();
    let sessions = [Uuid::new_v4().to_string(), Uuid::new_v4().to_string()];
    let _cleanup = Cleanup { sessions: sessions.to_vec(), release_protection: false };
    for (mode, session) in ["ipv4_only", "dual_stack"].into_iter().zip(&sessions) {
        let prefs = Preferences { tun: true, ipv6_mode: mode.into(), ..Default::default() };
        let started = service::call(&start_request(&hashes, false, None, session, &profile, prefs), IPC_TIMEOUT).unwrap();
        assert!(started.owned_by_caller && started.tun_ready);
        assert_eq!(started.protection, ProtectionStatus::Inactive);
        probe(ipv4).expect("IPv4 loopback must work in both TUN modes");
        if mode == "ipv4_only" {
            let denied = probe(ipv6).expect_err("strict IPv4-only TUN must deny the IPv6 handshake");
            assert_eq!(denied.raw_os_error(), Some(windows_sys::Win32::Networking::WinSock::WSAEACCES));
        } else {
            probe(ipv6).expect("dual-stack TUN must keep IPv6 loopback available");
        }
        let stopped = service::call(&Request::Stop { session: session.clone() }, IPC_TIMEOUT).unwrap();
        assert!(!stopped.tun_ready && !BlockRecovery::pending(&root).unwrap());
        probe(ipv6).expect("IPv6 loopback must recover after ordinary TUN stops");
    }
}
