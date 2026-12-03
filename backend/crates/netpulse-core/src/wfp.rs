//! Windows Filtering Platform ownership and lifetime for scoped connection rules.
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::os::windows::{ffi::OsStrExt, fs::{MetadataExt, OpenOptionsExt}};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use uuid::Uuid;
use windows_sys::Win32::Foundation::{FWP_E_FILTER_NOT_FOUND, FWP_E_SUBLAYER_NOT_FOUND, HANDLE};
use windows_sys::Win32::NetworkManagement::WindowsFilteringPlatform::*;
use windows_sys::Win32::Networking::WinSock::IPPROTO_TCP;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_DELETE_ON_CLOSE, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};
use windows_sys::Win32::System::Rpc::RPC_C_AUTHN_WINNT;
use windows_sys::core::GUID;

const RECOVERY_FILE: &str = "wfp-recovery.json";
const RECOVERY_LOCK: &str = "wfp-recovery.lock";
const MAX_RECOVERY_BYTES: u64 = 1024 * 1024;

pub struct TcpEndpoint {
    pub application: PathBuf,
    pub remote: SocketAddr,
}

/// A persistent block outlives the process and every temporary permission.
/// Removal is explicit, so losing a handle never turns protection off.
pub struct ConnectionBlock {
    rules: PersistentRules,
    permits: Vec<Rule>,
}

/// Store this record in protected storage before installing a persistent block.
/// It carries object identities only, allowing cleanup after the installer exits.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BlockRecovery {
    id: Uuid,
    filters: Vec<OwnedFilter>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Action {
    Block,
    Permit,
}

#[derive(Clone, Serialize, PartialEq, Eq)]
struct OwnedFilter {
    id: Uuid,
    action: Action,
}

impl<'de> Deserialize<'de> for OwnedFilter {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged, deny_unknown_fields)]
        enum Entry {
            Current { id: Uuid, action: Action },
            Previous(Uuid),
        }
        Ok(match Entry::deserialize(deserializer)? {
            Entry::Current { id, action } => Self { id, action },
            Entry::Previous(id) => Self {
                id,
                action: Action::Block,
            },
        })
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct Rule {
    pub ipv6: bool,
    pub inbound: bool,
    pub application: Option<PathBuf>,
    #[cfg(test)]
    pub(crate) application_suffix: Option<Vec<u16>>,
    pub remote: Option<(IpAddr, u8)>,
    pub protocol: Option<u8>,
    pub remote_port: Option<u16>,
    pub local_port: Option<u16>,
    pub loopback: bool,
    pub interface: Option<InterfaceMatch>,
    pub weight: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InterfaceMatch {
    NextHop(u64),
    Arrival(u64),
    ArrivalForReauthorization(u64),
    NextHopForReauthorization(u64),
}

pub(crate) struct PersistentRules {
    id: Uuid,
    rules: Vec<(OwnedFilter, Rule)>,
}

/// Dropping the WFP session removes its temporary permissions transactionally.
pub struct ConnectionPermit {
    _session: Session,
}

impl ConnectionBlock {
    pub fn new(endpoints: Vec<TcpEndpoint>) -> Result<Self> {
        if endpoints.is_empty()
            || endpoints.iter().any(|endpoint| {
                !endpoint.application.is_absolute()
                    || endpoint.remote.port() == 0
                    || endpoint.remote.ip().is_unspecified()
                    || matches!(endpoint.remote, SocketAddr::V6(v6) if v6.scope_id() != 0)
            })
        {
            return Err(Error::new(
                "InvalidWfpEndpoint",
                "wfp-prepare",
                "A WFP rule requires an absolute application path and an exact remote TCP endpoint",
            ));
        }
        let rules: Vec<_> = endpoints
            .into_iter()
            .map(|endpoint| Rule {
                ipv6: endpoint.remote.is_ipv6(),
                application: Some(endpoint.application),
                remote: Some((
                    endpoint.remote.ip(),
                    if endpoint.remote.is_ipv6() { 128 } else { 32 },
                )),
                protocol: Some(IPPROTO_TCP as u8),
                remote_port: Some(endpoint.remote.port()),
                ..Default::default()
            })
            .collect();
        Ok(Self {
            rules: PersistentRules::new(rules.iter().cloned().map(|rule| (Action::Block, rule))),
            permits: rules
                .into_iter()
                .map(|rule| Rule { weight: 15, ..rule })
                .collect(),
        })
    }

    pub fn install(&self) -> Result<()> {
        self.rules.install()
    }

    pub fn permit(&self) -> Result<ConnectionPermit> {
        self.rules.permit(&self.permits)
    }

    pub fn recovery(&self) -> BlockRecovery {
        self.rules.recovery()
    }
}

impl PersistentRules {
    pub(crate) fn new(rules: impl IntoIterator<Item = (Action, Rule)>) -> Self {
        Self {
            id: Uuid::new_v4(),
            rules: rules
                .into_iter()
                .map(|(action, rule)| {
                    (
                        OwnedFilter {
                            id: Uuid::new_v4(),
                            action,
                        },
                        rule,
                    )
                })
                .collect(),
        }
    }

    pub(crate) fn install(&self) -> Result<()> {
        let session = Session::open(0)?;
        session.transaction(|| {
            let mut name = name();
            let mut marker = marker(self.id);
            let layer = FWPM_SUBLAYER0 {
                subLayerKey: guid(self.id),
                displayData: display(&mut name),
                flags: FWPM_SUBLAYER_FLAG_PERSISTENT,
                providerData: blob(&mut marker),
                weight: u16::MAX,
                ..Default::default()
            };
            check("wfp-add-sublayer", unsafe {
                FwpmSubLayerAdd0(session.0, &layer, null_mut())
            })?;
            for (filter, rule) in &self.rules {
                session.add_filter(self.id, filter, rule, true)?;
            }
            Ok(())
        })
    }

    pub(crate) fn permit(&self, permits: &[Rule]) -> Result<ConnectionPermit> {
        let session = Session::open(FWPM_SESSION_FLAG_DYNAMIC)?;
        session.transaction(|| {
            let recovery = self.recovery();
            if !recovery.owns_sublayer(&session)? {
                return Err(ownership_error());
            }
            for (filter, _) in &self.rules {
                if !recovery.owns_filter(&session, filter, true)? {
                    return Err(ownership_error());
                }
            }
            for rule in permits {
                session.add_filter(
                    self.id,
                    &OwnedFilter {
                        id: Uuid::new_v4(),
                        action: Action::Permit,
                    },
                    rule,
                    false,
                )?;
            }
            Ok(())
        })?;
        Ok(ConnectionPermit { _session: session })
    }

    pub(crate) fn recovery(&self) -> BlockRecovery {
        BlockRecovery {
            id: self.id,
            filters: self
                .rules
                .iter()
                .map(|(filter, _)| filter.clone())
                .collect(),
        }
    }

    pub(crate) fn verify_recovery(&self, directory: &Path) -> Result<()> {
        let persisted = BlockRecovery::read_from(directory)?;
        if persisted.as_ref() != Some(&self.recovery()) {
            return Err(invalid_journal());
        }
        Ok(())
    }
}

impl BlockRecovery {
    /// Keep the returned handle open while changing which directory SCM uses.
    /// The journal writer takes the same lock before publishing its record.
    pub fn lock(directory: &Path) -> Result<std::fs::File> {
        crate::layout::local_directory(directory)?;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .open(directory.join(RECOVERY_LOCK))
            .map_err(|error| Error::io("wfp-recovery-lock", error))
    }

    pub fn pending(directory: &Path) -> Result<bool> {
        crate::layout::local_directory(directory)?;
        match directory.join(RECOVERY_FILE).symlink_metadata() {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(Error::io("wfp-journal", error)),
        }
    }

    /// The caller supplies the protected service directory. Publish without
    /// replacing any previous recovery record, even on a concurrent attempt.
    pub fn persist(&self, directory: &Path) -> Result<()> {
        let _lock = Self::lock(directory)?;
        let target = directory.join(RECOVERY_FILE);
        let stage = directory.join(format!("wfp-recovery-{}.tmp", Uuid::new_v4()));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&stage)
            .map_err(|error| Error::io("wfp-journal", error))?;
        let result = (|| {
            let bytes = serde_json::to_vec(self).map_err(|_| invalid_journal())?;
            if bytes.len() as u64 > MAX_RECOVERY_BYTES {
                return Err(invalid_journal());
            }
            file.write_all(&bytes)
                .and_then(|()| file.sync_all())
                .map_err(|error| Error::io("wfp-journal", error))?;
            drop(file);
            let from: Vec<_> = stage.as_os_str().encode_wide().chain([0]).collect();
            let to: Vec<_> = target.as_os_str().encode_wide().chain([0]).collect();
            if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
                return Err(Error::io("wfp-journal", std::io::Error::last_os_error()));
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(stage);
        }
        result
    }

    fn read_from(directory: &Path) -> Result<Option<Self>> {
        crate::layout::local_directory(directory)?;
        let path = directory.join(RECOVERY_FILE);
        let metadata = match path.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(Error::io("wfp-journal", error)),
        };
        if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(invalid_journal());
        }
        let bytes = crate::bounded_io::read(&path, MAX_RECOVERY_BYTES, invalid_journal())?;
        let recovery: Self = serde_json::from_slice(&bytes).map_err(|_| invalid_journal())?;
        if recovery.id.is_nil()
            || recovery.filters.is_empty()
            || recovery.filters.iter().any(|filter| filter.id.is_nil())
        {
            return Err(invalid_journal());
        }
        Ok(Some(recovery))
    }

    /// Called only on an explicit protected maintenance operation. Keep the
    /// journal if Windows cannot confirm that its filters have been removed.
    pub fn remove_from(directory: &Path) -> Result<()> {
        let Some(recovery) = Self::read_from(directory)? else {
            return Ok(());
        };
        recovery.remove()?;
        std::fs::remove_file(directory.join(RECOVERY_FILE))
            .map_err(|error| Error::io("wfp-journal-remove", error))
    }

    pub fn remove(&self) -> Result<()> {
        let session = Session::open(0)?;
        session.transaction(|| {
            if !self.owns_sublayer(&session)? {
                return Ok(());
            }
            for filter in &self.filters {
                if self.owns_filter(&session, filter, false)? {
                    check("wfp-delete-filter", unsafe {
                        FwpmFilterDeleteByKey0(session.0, &guid(filter.id))
                    })?;
                }
            }
            check("wfp-delete-sublayer", unsafe {
                FwpmSubLayerDeleteByKey0(session.0, &guid(self.id))
            })
        })
    }

    fn owns_sublayer(&self, session: &Session) -> Result<bool> {
        let mut layer = Allocation(null_mut());
        let code = unsafe { FwpmSubLayerGetByKey0(session.0, &guid(self.id), &mut layer.0) };
        if code == FWP_E_SUBLAYER_NOT_FOUND as u32 {
            return Ok(false);
        }
        check("wfp-read-sublayer", code)?;
        let layer = layer.get()?;
        if layer.flags & FWPM_SUBLAYER_FLAG_PERSISTENT == 0
            || !has_marker(&layer.providerData, self.id)
        {
            return Err(ownership_error());
        }
        Ok(true)
    }

    fn owns_filter(
        &self,
        session: &Session,
        owned: &OwnedFilter,
        require_active: bool,
    ) -> Result<bool> {
        let mut filter = Allocation(null_mut());
        let code = unsafe { FwpmFilterGetByKey0(session.0, &guid(owned.id), &mut filter.0) };
        if code == FWP_E_FILTER_NOT_FOUND as u32 {
            return Ok(false);
        }
        check("wfp-read-filter", code)?;
        let filter = filter.get()?;
        let expected = guid(self.id);
        let actual = &filter.subLayerKey;
        if (actual.data1, actual.data2, actual.data3, actual.data4)
            != (
                expected.data1,
                expected.data2,
                expected.data3,
                expected.data4,
            )
            || filter.flags & FWPM_FILTER_FLAG_PERSISTENT == 0
            || filter.action.r#type != native_action(owned.action)
            || (require_active && filter.flags & FWPM_FILTER_FLAG_DISABLED != 0)
            || !has_marker(&filter.providerData, self.id)
        {
            return Err(ownership_error());
        }
        Ok(true)
    }
}

struct Session(HANDLE);

// HANDLE is an opaque RPC context handle, never dereferenced by Rust. The
// service may move its exclusive permit to the next controller thread. It
// cannot share the session concurrently or close it while a call is borrowed.
unsafe impl Send for Session {}

impl Session {
    fn open(flags: u32) -> Result<Self> {
        let configuration = FWPM_SESSION0 {
            flags,
            txnWaitTimeoutInMSec: 3000,
            ..Default::default()
        };
        let mut handle = null_mut();
        check("wfp-open", unsafe {
            FwpmEngineOpen0(
                null(),
                RPC_C_AUTHN_WINNT,
                null(),
                &configuration,
                &mut handle,
            )
        })?;
        if handle.is_null() {
            return Err(ownership_error());
        }
        Ok(Self(handle))
    }

    fn transaction(&self, apply: impl FnOnce() -> Result<()>) -> Result<()> {
        check("wfp-begin", unsafe { FwpmTransactionBegin0(self.0, 0) })?;
        let result =
            apply().and_then(|()| check("wfp-commit", unsafe { FwpmTransactionCommit0(self.0) }));
        if result.is_err() {
            // Closing the session also aborts pending transactions on unwind.
            unsafe { FwpmTransactionAbort0(self.0) };
        }
        result
    }

    fn add_filter(
        &self,
        layer: Uuid,
        owned: &OwnedFilter,
        rule: &Rule,
        persistent: bool,
    ) -> Result<()> {
        let mut conditions = Vec::new();
        let app = rule.application.as_deref().map(application_id).transpose()?;
        if let Some(app) = &app {
            conditions.push(equals(
                FWPM_CONDITION_ALE_APP_ID,
                FWP_BYTE_BLOB_TYPE,
                FWP_CONDITION_VALUE0_0 { byteBlob: app.0 },
            ));
        }
        #[cfg(test)]
        let mut test_suffix = FWP_BYTE_BLOB::default();
        #[cfg(test)]
        if let Some(suffix) = &rule.application_suffix {
            assert!(app.is_none());
            test_suffix.size = std::mem::size_of_val(suffix.as_slice()).try_into().unwrap();
            test_suffix.data = suffix.as_ptr().cast_mut().cast();
            let mut condition = equals(
                FWPM_CONDITION_ALE_APP_ID,
                FWP_BYTE_BLOB_TYPE,
                FWP_CONDITION_VALUE0_0 { byteBlob: &mut test_suffix },
            );
            // WFP calls this a prefix match but compares the end of the app ID.
            condition.matchType = FWP_MATCH_PREFIX;
            conditions.push(condition);
        }

        let mut v4 = FWP_V4_ADDR_AND_MASK::default();
        let mut v6 = FWP_V6_ADDR_AND_MASK::default();
        if let Some((ip, prefix)) = rule.remote {
            let address = match ip {
                IpAddr::V4(ip) if !rule.ipv6 && prefix <= 32 => {
                    v4.mask = if prefix == 0 {
                        0
                    } else {
                        u32::MAX << (32 - prefix)
                    };
                    v4.addr = u32::from(ip) & v4.mask;
                    equals(
                        FWPM_CONDITION_IP_REMOTE_ADDRESS,
                        FWP_V4_ADDR_MASK,
                        FWP_CONDITION_VALUE0_0 {
                            v4AddrMask: &mut v4,
                        },
                    )
                }
                IpAddr::V6(ip) if rule.ipv6 && prefix <= 128 => {
                    let mask = if prefix == 0 {
                        0
                    } else {
                        u128::MAX << (128 - prefix)
                    };
                    v6.addr = (u128::from(ip) & mask).to_be_bytes();
                    v6.prefixLength = prefix;
                    equals(
                        FWPM_CONDITION_IP_REMOTE_ADDRESS,
                        FWP_V6_ADDR_MASK,
                        FWP_CONDITION_VALUE0_0 {
                            v6AddrMask: &mut v6,
                        },
                    )
                }
                _ => {
                    return Err(Error::new(
                        "InvalidWfpAddress",
                        "wfp-policy",
                        "Filter address family or prefix is invalid",
                    ));
                }
            };
            conditions.push(address);
        }

        if let Some(protocol) = rule.protocol {
            conditions.push(equals(
                FWPM_CONDITION_IP_PROTOCOL,
                FWP_UINT8,
                FWP_CONDITION_VALUE0_0 { uint8: protocol },
            ));
        }
        for (port, field) in [
            (rule.remote_port, FWPM_CONDITION_IP_REMOTE_PORT),
            (rule.local_port, FWPM_CONDITION_IP_LOCAL_PORT),
        ] {
            if let Some(port) = port {
                conditions.push(equals(
                    field,
                    FWP_UINT16,
                    FWP_CONDITION_VALUE0_0 { uint16: port },
                ));
            }
        }

        let mut required_flags = 0;
        if rule.loopback {
            required_flags |= FWP_CONDITION_FLAG_IS_LOOPBACK;
        }
        let mut interface_luid;
        if let Some(interface) = rule.interface {
            let next_hop = FWPM_CONDITION_IP_NEXTHOP_INTERFACE;
            let arrival = FWPM_CONDITION_IP_ARRIVAL_INTERFACE;
            let (field, luid, unknown) = match interface {
                InterfaceMatch::NextHop(luid) => (next_hop, luid, None),
                InterfaceMatch::Arrival(luid) => (arrival, luid, None),
                InterfaceMatch::ArrivalForReauthorization(luid) => (arrival, luid, Some(next_hop)),
                InterfaceMatch::NextHopForReauthorization(luid) => (next_hop, luid, Some(arrival)),
            };
            if let Some(unknown) = unknown {
                required_flags |= FWP_CONDITION_FLAG_IS_REAUTHORIZE;
                // Use the opposite interface field only when reauthorizing a
                // packet for which the normal field is unavailable.
                conditions.push(equals(
                    unknown,
                    FWP_EMPTY,
                    FWP_CONDITION_VALUE0_0::default(),
                ));
            }
            interface_luid = luid;
            conditions.push(equals(
                field,
                FWP_UINT64,
                FWP_CONDITION_VALUE0_0 {
                    uint64: &mut interface_luid,
                },
            ));
        }
        if required_flags != 0 {
            let mut flags = equals(
                FWPM_CONDITION_FLAGS,
                FWP_UINT32,
                FWP_CONDITION_VALUE0_0 {
                    uint32: required_flags,
                },
            );
            flags.matchType = FWP_MATCH_FLAGS_ALL_SET;
            conditions.push(flags);
        }

        let mut name = name();
        let mut marker = marker(layer);
        let filter = FWPM_FILTER0 {
            filterKey: guid(owned.id),
            displayData: display(&mut name),
            flags: if persistent {
                FWPM_FILTER_FLAG_PERSISTENT
            } else {
                0
            },
            providerData: blob(&mut marker),
            layerKey: match (rule.inbound, rule.ipv6) {
                (false, false) => FWPM_LAYER_ALE_AUTH_CONNECT_V4,
                (false, true) => FWPM_LAYER_ALE_AUTH_CONNECT_V6,
                (true, false) => FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V4,
                (true, true) => FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V6,
            },
            subLayerKey: guid(layer),
            weight: FWP_VALUE0 {
                r#type: FWP_UINT8,
                Anonymous: FWP_VALUE0_0 { uint8: rule.weight },
            },
            numFilterConditions: conditions.len() as u32,
            filterCondition: if conditions.is_empty() {
                null_mut()
            } else {
                conditions.as_mut_ptr()
            },
            action: FWPM_ACTION0 {
                r#type: native_action(owned.action),
                ..Default::default()
            },
            ..Default::default()
        };
        check("wfp-add-filter", unsafe {
            FwpmFilterAdd0(self.0, &filter, null_mut(), null_mut())
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        unsafe { FwpmEngineClose0(self.0) };
    }
}

struct Allocation<T>(*mut T);

fn application_id(application: &Path) -> Result<Allocation<FWP_BYTE_BLOB>> {
    let parent = application.parent().ok_or_else(ownership_error)?;
    crate::layout::local_directory(parent)?;
    if !crate::layout::local_executable(application) {
        return Err(Error::new(
            "InvalidWfpApplication",
            "wfp-application",
            "Use a local executable without filesystem redirection",
        ));
    }
    let path: Vec<_> = application.as_os_str().encode_wide().chain([0]).collect();
    let mut app = Allocation(null_mut());
    check("wfp-application", unsafe {
        FwpmGetAppIdFromFileName0(path.as_ptr(), &mut app.0)
    })?;
    app.get()?;
    Ok(app)
}

impl<T> Allocation<T> {
    fn get(&self) -> Result<&T> {
        // All pointers in this type are returned by successful WFP calls.
        unsafe { self.0.as_ref() }.ok_or_else(ownership_error)
    }
}

impl<T> Drop for Allocation<T> {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { FwpmFreeMemory0(std::ptr::from_mut(&mut self.0).cast()) };
        }
    }
}

fn equals(
    field: GUID,
    kind: FWP_DATA_TYPE,
    value: FWP_CONDITION_VALUE0_0,
) -> FWPM_FILTER_CONDITION0 {
    FWPM_FILTER_CONDITION0 {
        fieldKey: field,
        matchType: FWP_MATCH_EQUAL,
        conditionValue: FWP_CONDITION_VALUE0 {
            r#type: kind,
            Anonymous: value,
        },
    }
}

fn guid(id: Uuid) -> GUID {
    GUID::from_u128(id.as_u128())
}

fn native_action(action: Action) -> FWP_ACTION_TYPE {
    match action {
        Action::Block => FWP_ACTION_BLOCK,
        Action::Permit => FWP_ACTION_PERMIT,
    }
}

fn name() -> Vec<u16> {
    "NetPulse connection protection"
        .encode_utf16()
        .chain([0])
        .collect()
}

fn display(name: &mut [u16]) -> FWPM_DISPLAY_DATA0 {
    FWPM_DISPLAY_DATA0 {
        name: name.as_mut_ptr(),
        description: null_mut(),
    }
}

fn marker(id: Uuid) -> Vec<u8> {
    let mut tag = b"NetPulse WFP v1\0".to_vec();
    tag.extend_from_slice(id.as_bytes());
    tag
}

fn blob(bytes: &mut [u8]) -> FWP_BYTE_BLOB {
    FWP_BYTE_BLOB {
        size: bytes.len() as u32,
        data: bytes.as_mut_ptr(),
    }
}

fn has_marker(value: &FWP_BYTE_BLOB, id: Uuid) -> bool {
    let expected = marker(id);
    value.size as usize == expected.len()
        && !value.data.is_null()
        && unsafe { std::slice::from_raw_parts(value.data, expected.len()) } == expected
}

fn check(stage: &str, code: u32) -> Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(Error::new(
            "WindowsFilteringError",
            stage,
            format!("Windows Filtering Platform returned {code:#010x}"),
        ))
    }
}

fn ownership_error() -> Error {
    Error::new(
        "WfpOwnershipMismatch",
        "wfp-ownership",
        "Windows did not confirm NetPulse filter ownership",
    )
}

fn invalid_journal() -> Error {
    Error::new(
        "InvalidWfpJournal",
        "wfp-journal",
        "Invalid NetPulse filter recovery record",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::RouteMode;
    use std::io::ErrorKind;
    use std::net::{Ipv4Addr, Ipv6Addr, TcpListener, TcpStream, UdpSocket};
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    use std::time::Duration;
    use windows_sys::Win32::Networking::WinSock::IPPROTO_UDP;

    const APPLICATION_SCOPE: u8 = 2;

    fn native_application_suffix(application: &Path) -> Vec<u16> {
        let identity = application_id(application).unwrap();
        let blob = identity.get().unwrap();
        assert!(blob.size > 0 && blob.size % 2 == 0 && !blob.data.is_null());
        // Windows owns a byte blob of exactly this size. Keep its case and NUL
        // terminator so the suffix matches the application ID seen by WFP.
        let actual = unsafe { std::slice::from_raw_parts(blob.data, blob.size as usize) };
        let units: Vec<_> = actual
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        assert_eq!(units.last(), Some(&0));
        let start = units
            .iter()
            .rposition(|&unit| unit == u16::from(b'\\'))
            .expect("native device path");
        units[start..].to_vec()
    }

    fn application_scope_rules(
        mode: &RouteMode,
        applications: &std::collections::BTreeSet<Vec<u16>>,
        endpoint: &Rule,
    ) -> Vec<(Action, Rule)> {
        let mut rules = Vec::new();
        let action = match mode {
            RouteMode::Whitelist => Action::Block,
            RouteMode::Blacklist => {
                rules.push((Action::Block, endpoint.clone()));
                Action::Permit
            }
            _ => panic!("the fixture requires a selective route mode"),
        };
        rules.extend(applications.iter().map(|suffix| {
            (
                action,
                Rule {
                    application_suffix: Some(suffix.clone()),
                    weight: APPLICATION_SCOPE,
                    ..endpoint.clone()
                },
            )
        }));
        rules
    }

    #[test]
    fn windows_application_suffixes_preserve_native_case_and_filename_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let original = std::env::current_exe().unwrap();
        let suffix = |directory, filename| {
            let parent = dir.path().join(directory);
            std::fs::create_dir(&parent).unwrap();
            let path = parent.join(filename);
            std::fs::copy(&original, &path).unwrap();
            native_application_suffix(&path)
        };
        let ascii = suffix("first", "Scoped-Client.EXE");
        assert_eq!(ascii, suffix("second", "scoped-client.exe"));
        assert_ne!(ascii, suffix("third", "not-scoped-client.exe"));
        for (directory, filename) in [
            ("unicode-upper", "ПРОБА.EXE"),
            ("unicode-lower", "проба.exe"),
        ] {
            let native = String::from_utf16(&suffix(directory, filename)).unwrap();
            assert_eq!(native.to_lowercase(), "\\проба.exe\0");
        }
    }

    struct RecoveryFixture(tempfile::TempDir);

    impl Drop for RecoveryFixture {
        fn drop(&mut self) {
            if let Err(error) = BlockRecovery::remove_from(self.0.path()) {
                self.0.disable_cleanup(true);
                eprintln!(
                    "WFP cleanup failed: {error}. Journal: {}",
                    self.0.path().display()
                );
            }
        }
    }

    #[test]
    #[ignore = "Requires administrator rights on a disposable Windows machine. Filters only owned IPv4 TCP loopback ports."]
    fn application_suffix_scopes_persistent_ipv4_rules() {
        check_application_suffix_scope(Ipv4Addr::LOCALHOST.into(), 32);
    }

    #[test]
    #[ignore = "Requires administrator rights on a disposable Windows machine. Filters only owned IPv6 TCP loopback ports."]
    fn application_suffix_scopes_persistent_ipv6_rules() {
        check_application_suffix_scope(Ipv6Addr::LOCALHOST.into(), 128);
    }

    fn check_application_suffix_scope(ip: IpAddr, prefix: u8) {
        assert_eq!(std::env::var("NETPULSE_DISPOSABLE_WFP_LAB").as_deref(), Ok("1"));
        let fixture = RecoveryFixture(tempfile::tempdir().unwrap());
        let original = std::env::current_exe().unwrap();
        let clients = [
            ("first/Scoped-Client.EXE", true),
            ("updated/scoped-client.exe", true),
            ("first/ПРОБА.EXE", true),
            ("updated/проба.exe", true),
            ("other/not-scoped-client.exe", false),
            ("other/scoped-client-extra.exe", false),
        ].map(|(relative, selected)| {
            let executable = fixture.0.path().join(relative);
            std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
            std::fs::copy(&original, &executable).unwrap();
            (executable, selected)
        });
        let applications: std::collections::BTreeSet<_> = clients
            .iter()
            .filter(|(_, selected)| *selected)
            .map(|(executable, _)| native_application_suffix(executable))
            .collect();
        assert!((2..=3).contains(&applications.len()));
        for mode in [RouteMode::Whitelist, RouteMode::Blacklist] {
            let listener = TcpListener::bind((ip, 0)).unwrap();
            let dns_guard = TcpListener::bind((ip, 0)).unwrap();
            let fake_ip_guard = TcpListener::bind((ip, 0)).unwrap();
            let probe = |listener: &TcpListener, expect_block: &dyn Fn(bool) -> bool| {
                let target = listener.local_addr().unwrap();
                listener.set_nonblocking(true).unwrap();
                for (executable, selected) in &clients {
                    let blocked = expect_block(*selected);
                    let output = Command::new(executable)
                        .args(["--ignored", "--exact", "wfp::tests::owned_suffix_probe"])
                        .env("NETPULSE_WFP_SUFFIX_ENDPOINT", target.to_string())
                        .env("NETPULSE_WFP_SUFFIX_RESULT", if blocked { "blocked" } else { "allowed" })
                        .creation_flags(0x0800_0000)
                        .output().unwrap();
                    assert!(output.status.success(), "{}: {}",
                        executable.display(), String::from_utf8_lossy(&output.stdout));
                    if !blocked {
                        listener.accept().expect("allowed connection must reach the owned listener");
                    }
                }
            };
            probe(&listener, &|_| false);
            let target = listener.local_addr().unwrap();
            let endpoint = Rule {
                ipv6: target.is_ipv6(),
                remote: Some((ip, prefix)),
                protocol: Some(IPPROTO_TCP as u8),
                remote_port: Some(target.port()),
                loopback: true,
                ..Default::default()
            };
            let mut rules = application_scope_rules(&mode, &applications, &endpoint);
            assert_eq!(
                rules.len(),
                applications.len() + usize::from(mode == RouteMode::Blacklist)
            );
            // Both guards use unrelated owned ports, so the native test never
            // changes the real machine's DNS or benchmark/FakeIP ranges.
            for (listener, weight) in [
                (&dns_guard, crate::kill_switch::DNS_BLOCK),
                (&fake_ip_guard, crate::kill_switch::FAKE_ADDRESS_BLOCK),
            ] {
                let reserved = Rule {
                    remote_port: Some(listener.local_addr().unwrap().port()),
                    ..endpoint.clone()
                };
                rules.extend(application_scope_rules(&mode, &applications, &reserved));
                rules.push((Action::Block, Rule { weight, ..reserved }));
            }
            let persistent = PersistentRules::new(rules);
            persistent.recovery().persist(fixture.0.path()).unwrap();
            persistent.install().unwrap();
            let blocked_by_scope = |selected| selected == (mode == RouteMode::Whitelist);
            probe(&listener, &blocked_by_scope);
            probe(&dns_guard, &|_| true);
            probe(&fake_ip_guard, &|_| true);
            let tunnel = persistent.permit(&[Rule { weight: 15, ..endpoint }]).unwrap();
            probe(&listener, &|_| false);
            probe(&dns_guard, &|_| true);
            probe(&fake_ip_guard, &|_| true);
            drop(tunnel);
            drop(persistent);
            probe(&listener, &blocked_by_scope);
            BlockRecovery::remove_from(fixture.0.path()).unwrap();
            probe(&listener, &|_| false);
        }
    }

    #[test]
    #[ignore = "Child process of the owned WFP application suffix fixture."]
    fn owned_suffix_probe() {
        let target: SocketAddr = std::env::var("NETPULSE_WFP_SUFFIX_ENDPOINT").unwrap().parse().unwrap();
        assert!(target.ip().is_loopback() && target.port() >= 1024);
        let outcome = TcpStream::connect_timeout(&target, Duration::from_secs(2));
        match std::env::var("NETPULSE_WFP_SUFFIX_RESULT").as_deref() {
            Ok("allowed") => { outcome.expect("loopback connection should succeed"); }
            Ok("blocked") => assert_eq!(
                outcome.unwrap_err().raw_os_error(),
                Some(windows_sys::Win32::Networking::WinSock::WSAEACCES)
            ),
            other => panic!("Unknown test expectation {other:?}"),
        }
    }

    #[test]
    #[ignore = "Requires administrator rights on a disposable Windows machine. Filters only a test socket on IPv4 loopback."]
    fn inbound_ipv4_policy_revokes_existing_udp_permission() {
        check_inbound_policy(Ipv4Addr::LOCALHOST.into(), 32);
    }

    #[test]
    #[ignore = "Requires administrator rights on a disposable Windows machine. Filters only a test socket on IPv6 loopback."]
    fn inbound_ipv6_policy_revokes_existing_udp_permission() {
        check_inbound_policy(Ipv6Addr::LOCALHOST.into(), 128);
    }

    fn check_inbound_policy(ip: IpAddr, prefix: u8) {
        assert_eq!(std::env::var("NETPULSE_DISPOSABLE_WFP_LAB").as_deref(), Ok("1"));
        let receiver = UdpSocket::bind((ip, 0)).unwrap();
        let sender = UdpSocket::bind((ip, 0)).unwrap();
        for socket in [&receiver, &sender] {
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
        }
        let receiver_addr = receiver.local_addr().unwrap();
        let sender_addr = sender.local_addr().unwrap();
        let mut sample = [0];
        sender.send_to(b"A", receiver_addr).unwrap();
        assert_eq!(receiver.recv_from(&mut sample).unwrap(), (1, sender_addr));
        assert_eq!(sample, *b"A");

        let rule = Rule {
            ipv6: ip.is_ipv6(),
            inbound: true,
            application: Some(std::env::current_exe().unwrap()),
            remote: Some((ip, prefix)),
            protocol: Some(IPPROTO_UDP as u8),
            remote_port: Some(sender_addr.port()),
            local_port: Some(receiver_addr.port()),
            loopback: true,
            ..Default::default()
        };
        let block = PersistentRules::new([(Action::Block, rule.clone())]);
        let fixture = RecoveryFixture(tempfile::tempdir().unwrap());
        block.recovery().persist(fixture.0.path()).unwrap();
        let permit_rule = Rule { weight: 15, ..rule };
        block.install().unwrap();
        let permission = block.permit(&[permit_rule]).unwrap();
        sender.send_to(b"B", receiver_addr).unwrap();
        assert_eq!(receiver.recv_from(&mut sample).unwrap(), (1, sender_addr));
        assert_eq!(sample, *b"B");

        drop(permission);
        let _ = receiver.send_to(b"C", sender_addr);
        let error = sender
            .recv_from(&mut sample)
            .expect_err("the inbound flow still sent a reply");
        assert!(
            matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock),
            "{error}"
        );

        let _ = sender.send_to(b"D", receiver_addr);
        let error = receiver
            .recv_from(&mut sample)
            .expect_err("the blocked inbound flow delivered a datagram");
        assert!(
            matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock),
            "{error}"
        );

        BlockRecovery::remove_from(fixture.0.path()).unwrap();
        sender.send_to(b"E", receiver_addr).unwrap();
        assert_eq!(receiver.recv_from(&mut sample).unwrap(), (1, sender_addr));
        assert_eq!(sample, *b"E");
    }
}
