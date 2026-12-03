#![cfg(windows)]

use netpulse_core::wfp::{BlockRecovery, ConnectionBlock, TcpEndpoint};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::time::Duration;
use windows_sys::Win32::Networking::WinSock::WSAEACCES;

struct Fixture(tempfile::TempDir);

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Err(error) = BlockRecovery::remove_from(self.0.path()) {
            self.0.disable_cleanup(true);
            eprintln!(
                "WFP fixture cleanup failed: {error}. Recovery record: {}",
                self.0.path().display()
            );
        }
    }
}

#[test]
fn recovery_record_contains_only_owned_filter_identities() {
    let remote = "127.0.0.1:49152".parse().unwrap();
    let application = std::env::current_exe().unwrap();
    let block = ConnectionBlock::new(vec![TcpEndpoint {
        application,
        remote,
    }])
    .unwrap();
    let record = serde_json::to_value(block.recovery()).unwrap();
    let fields = record.as_object().unwrap();
    assert_eq!(fields.len(), 2);
    let sublayer = fields["id"].as_str().unwrap();
    let filters = fields["filters"].as_array().unwrap();
    assert_eq!(filters.len(), 1);
    let filter = filters[0]["id"].as_str().unwrap();
    assert_eq!(filters[0]["action"], "block");
    assert_ne!(sublayer, filter);
    assert!(uuid::Uuid::parse_str(sublayer).is_ok() && uuid::Uuid::parse_str(filter).is_ok());
    let previous: BlockRecovery =
        serde_json::from_value(serde_json::json!({"id":sublayer,"filters":[filter]})).unwrap();
    assert_eq!(serde_json::to_value(previous).unwrap(), record);
    let restored: BlockRecovery = serde_json::from_value(record.clone()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    BlockRecovery::remove_from(dir.path()).unwrap();
    restored.persist(dir.path()).unwrap();
    let path = dir.path().join("wfp-recovery.json");
    let written = std::fs::read(&path).unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&written).unwrap(),
        record
    );
    assert!(block.recovery().persist(dir.path()).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), written);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    std::fs::write(&path, b"invalid fixture").unwrap();
    assert_eq!(
        BlockRecovery::remove_from(dir.path()).unwrap_err().code,
        "InvalidWfpJournal"
    );
    assert!(path.exists());
    assert!(ConnectionBlock::new(Vec::new()).is_err());
}

#[test]
#[ignore = "Requires administrator rights on a disposable Windows machine. Filters only this executable and its owned loopback port."]
fn ipv4_block_outlives_temporary_permission_and_can_be_removed() {
    check_persistent_block(Ipv4Addr::LOCALHOST.into());
}

#[test]
#[ignore = "Requires administrator rights on a disposable Windows machine with IPv6 enabled. Filters only this executable and its owned loopback port."]
fn ipv6_block_outlives_temporary_permission_and_can_be_removed() {
    check_persistent_block(Ipv6Addr::LOCALHOST.into());
}

fn check_persistent_block(ip: IpAddr) {
    assert_eq!(std::env::var("NETPULSE_DISPOSABLE_WFP_LAB").as_deref(), Ok("1"));
    assert!(ip.is_loopback());
    let listener = TcpListener::bind((ip, 0)).unwrap();
    let address: SocketAddr = listener.local_addr().unwrap();
    let timeout = Duration::from_secs(2);
    let connect = || TcpStream::connect_timeout(&address, timeout);
    drop(connect().expect("fixture port must be reachable before installing the block"));
    drop(listener.accept().unwrap());
    let unrelated = TcpListener::bind((ip, 0)).unwrap();

    let block = ConnectionBlock::new(vec![TcpEndpoint {
        application: std::env::current_exe().unwrap(),
        remote: address,
    }])
    .unwrap();
    let fixture = Fixture(tempfile::tempdir().unwrap());
    block.recovery().persist(fixture.0.path()).unwrap();
    block.install().expect("install the persistent filter");
    let expect_blocked = || {
        let denied = connect().expect_err("the persistent filter must block this port");
        assert_eq!(denied.raw_os_error(), Some(WSAEACCES));
    };
    expect_blocked();

    let (mut client, mut peer) = {
        let _permission = block
            .permit()
            .expect("temporarily allow the test connection");
        assert!(
            BlockRecovery::remove_from(fixture.0.path()).is_err(),
            "live permissions still depend on this sublayer"
        );
        let mut client = connect().expect("the temporary permission must take precedence");
        let (mut peer, _) = listener.accept().unwrap();
        for socket in [&client, &peer] {
            socket.set_read_timeout(Some(timeout)).unwrap();
            socket.set_write_timeout(Some(timeout)).unwrap();
        }
        client.write_all(b"A").unwrap();
        let mut sample = [0];
        peer.read_exact(&mut sample).unwrap();
        assert_eq!(sample, *b"A");
        (client, peer)
    };

    drop(block);
    expect_blocked();
    let _ = client.write_all(b"B");
    assert!(
        !matches!(peer.read(&mut [0]), Ok(count) if count > 0),
        "an established connection delivered data after the permission disappeared"
    );
    TcpStream::connect_timeout(&unrelated.local_addr().unwrap(), timeout).unwrap();
    BlockRecovery::remove_from(fixture.0.path()).expect("remove the persistent block");
    BlockRecovery::remove_from(fixture.0.path()).expect("repeat removal safely");
    connect().expect("explicit removal must restore connectivity to the test port");
}
