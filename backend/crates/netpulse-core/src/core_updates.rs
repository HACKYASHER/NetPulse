//! Only runtimes verified for this client may be activated. Unknown releases
//! remain informational until a client compatibility catalog approves them.
use crate::{Error, Result, engine, runtime};
use serde::Serialize;
use std::{path::Path, time::Duration};
#[derive(Serialize)]
pub struct CoreVersion {
    pub name: String,
    pub installed: String,
    pub latest: Option<String>,
    pub compatible: bool,
    pub error: Option<Error>,
}
pub fn check() -> Vec<CoreVersion> {
    [
        ("sing-box", engine::ENGINE_VERSION, "SagerNet/sing-box"),
        ("Xray", runtime::XRAY_VERSION, "XTLS/Xray-core"),
    ]
    .into_iter()
    .map(|(name, installed, repo)| {
        let result = (|| {
            let response = crate::network::update_client(Duration::from_secs(10))?
                .get(format!(
                    "https://api.github.com/repos/{repo}/releases/latest"
                ))
                .header("User-Agent", "NetPulse/2.0")
                .send()
                .map_err(|_| {
                    Error::new(
                        "CoreUpdateUnavailable",
                        "core-update-check",
                        "Could not check official releases",
                    )
                })?;
            if !response.status().is_success() {
                return Err(Error::new(
                    "CoreUpdateUnavailable",
                    "core-update-check",
                    "Official release server rejected the request",
                ));
            }
            use std::io::Read;
            let mut bytes = vec![];
            response
                .take(1024 * 1024)
                .read_to_end(&mut bytes)
                .map_err(|e| Error::io("core-update-check", e))?;
            let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| {
                Error::new(
                    "CoreUpdateInvalid",
                    "core-update-check",
                    "Invalid official release metadata",
                )
            })?;
            value["tag_name"]
                .as_str()
                .map(|s| s.trim_start_matches('v').to_string())
                .ok_or_else(|| {
                    Error::new(
                        "CoreUpdateInvalid",
                        "core-update-check",
                        "Missing release version",
                    )
                })
        })();
        match result {
            Ok(latest) => CoreVersion {
                name: name.into(),
                installed: installed.into(),
                compatible: latest == installed,
                latest: Some(latest),
                error: None,
            },
            Err(error) => CoreVersion {
                name: name.into(),
                installed: installed.into(),
                latest: None,
                compatible: false,
                error: Some(error),
            },
        }
    })
    .collect()
}
pub fn ensure_bundled(resources: &Path, data: &Path) -> Result<()> {
    crate::layout::normal_directory(&data.join("engine"))?;
    let target = data.join("engine");
    if target.exists() {
        // A previously activated runtime can have been quarantined. Do not
        // silently recreate deleted or blocked executables on every startup.
        engine::verify_engine(&target.join("sing-box.exe"))?;
        runtime::verify_xray(&target.join("xray.exe"))?;
    }
    let sing_hash=if target.exists(){crate::core_releases::hash(&target.join("sing-box.exe"))?}else{String::new()};
    if target.exists()
        && !["d9165cec1cd167e589c40f3454e31c77c18066490e1ddd7117f83e929deeea5d","5c19bb3f8c12d4e85b3d47fe63123a7624b314b58dd7a8e32f51004f1c4d2faf"].contains(&sing_hash.as_str())
        && (crate::core_releases::approval(&target,"sing-box")?.is_some() || sing_hash==engine::ENGINE_SHA256)
        && (crate::core_releases::approval(&target, "xray")?.is_some()
            || crate::core_releases::hash(&target.join("xray.exe"))? == runtime::XRAY_SHA256)
    {
        return Ok(());
    }
    activate_runtime(resources, data,true)
}
pub fn activate_bundled(resources: &Path, data: &Path) -> Result<()> {
    activate_runtime(resources,data,false)
}
fn activate_runtime(resources:&Path,data:&Path,preserve_approved:bool)->Result<()> {
    let source = resources.join("cores");
    engine::verify_engine(&source.join("sing-box.exe"))?;
    runtime::verify_xray(&source.join("xray.exe"))?;
    let staged = data.join(format!("core-stage-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&staged).map_err(|e| Error::io("core-stage", e))?;
    let result = (|| {
        for name in ["sing-box.exe", "libcronet.dll", "xray.exe"] {
            let engine=if name=="xray.exe"{"xray"}else{"sing-box"};
            let previous=data.join("engine");
            let keep=preserve_approved&&crate::core_releases::approval(&previous,engine)?.is_some();
            std::fs::copy(if keep{previous.join(name)}else{source.join(name)}, staged.join(name))
                .map_err(|e| Error::io("core-stage", e))?;
            if keep{let manifest=crate::core_releases::manifest_name(engine);std::fs::copy(previous.join(&manifest),staged.join(manifest)).map_err(|e|Error::io("core-stage",e))?;}
        }
        engine::verify_engine(&staged.join("sing-box.exe"))?;
        runtime::verify_xray(&staged.join("xray.exe"))?;
        let profile = crate::imports::parse_uri("socks5://127.0.0.1:1080#RuntimeCheck")?;
        let config = engine::configuration(
            &profile,
            &crate::model::Preferences::default(),
            crate::runtime::free_port()?,
            "catalog-check",
            "catalog-check",
        )?;
        engine::Engine::validate(&staged.join("sing-box.exe"), &config)?;
        activate_staged(&staged, data)?;
        Ok(())
    })();
    if staged.exists() {
        for name in ["sing-box.exe", "libcronet.dll", "xray.exe","sing-box-release.json","xray-release.json"] {
            let _ = std::fs::remove_file(staged.join(name));
        }
        let _ = std::fs::remove_dir(staged);
    }
    result
}
pub fn activate_staged(staged: &Path, data: &Path) -> Result<()> {
    let target = data.join("engine");
    let backup = data.join(format!("core-previous-{}", uuid::Uuid::new_v4()));
    let had_previous = target.exists();
    if had_previous {
        move_directory(&target, &backup).map_err(|e| Error::io("core-backup", e))?;
    }
    if let Err(e) = move_directory(staged, &target) {
        if had_previous {
            let _ = move_directory(&backup, &target);
        }
        return Err(Error::io("core-activate", e));
    }
    if had_previous && let Err(error) = save_pointer(data, &backup) {
        move_directory(&target, staged).map_err(|e| Error::io("core-activate-rollback", e))?;
        move_directory(&backup, &target).map_err(|e| Error::io("core-activate-rollback", e))?;
        return Err(error);
    }
    Ok(())
}
fn move_directory(from: &Path, to: &Path) -> std::io::Result<()> {
    // Windows scanners can briefly retain executable handles after `check` exits.
    // Retry sharing/access races; never remove a destination or terminate a process.
    let until = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(error)
                if matches!(error.raw_os_error(), Some(5 | 32 | 33))
                    && std::time::Instant::now() < until =>
            {
                std::thread::sleep(Duration::from_millis(100))
            }
            Err(error) => return Err(error),
        }
    }
}
pub fn rollback(data: &Path) -> Result<()> {
    let raw = crate::bounded_io::read(&data.join("core-rollback.json"),4096,
        Error::new("CoreRollbackInvalid","core-rollback","Previous runtime record exceeds its limit"))?;
    let name: String = serde_json::from_slice(&raw).map_err(|_| {
        Error::new(
            "CoreRollbackInvalid",
            "core-rollback",
            "Invalid previous runtime record",
        )
    })?;
    if !previous_name(&name) {
        return Err(Error::new(
            "CoreRollbackInvalid",
            "core-rollback",
            "Invalid previous runtime directory",
        ));
    }
    let previous = data.join(name);
    engine::verify_engine(&previous.join("sing-box.exe"))?;
    runtime::verify_xray(&previous.join("xray.exe"))?;
    let target = data.join("engine");
    let current = data.join(format!("core-previous-{}", uuid::Uuid::new_v4()));
    move_directory(&target, &current).map_err(|e| Error::io("core-rollback", e))?;
    if let Err(e) = move_directory(&previous, &target) {
        let _ = move_directory(&current, &target);
        return Err(Error::io("core-rollback", e));
    }
    if let Err(error) = save_pointer(data, &current) {
        move_directory(&target, &previous).map_err(|e| Error::io("core-rollback-recover", e))?;
        move_directory(&current, &target).map_err(|e| Error::io("core-rollback-recover", e))?;
        return Err(error);
    }
    Ok(())
}
fn save_pointer(data: &Path, directory: &Path) -> Result<()> {
    use std::io::Write;
    let staged = data.join(format!("core-pointer-{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&staged)
            .map_err(|e| Error::io("core-rollback-save", e))?;
        file.write_all(
            &serde_json::to_vec(&directory.file_name().unwrap().to_string_lossy()).unwrap(),
        )
        .map_err(|e| Error::io("core-rollback-save", e))?;
        file.sync_all()
            .map_err(|e| Error::io("core-rollback-save", e))?;
        drop(file);
        #[cfg(windows)]
        {
            use windows_sys::Win32::Storage::FileSystem::{
                MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
            };
            let from = crate::service::wide(&staged.to_string_lossy());
            let to = crate::service::wide(&data.join("core-rollback.json").to_string_lossy());
            if unsafe {
                MoveFileExW(
                    from.as_ptr(),
                    to.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            } == 0
            {
                return Err(Error::io(
                    "core-rollback-save",
                    std::io::Error::last_os_error(),
                ));
            }
        }
        #[cfg(not(windows))]
        std::fs::rename(&staged, data.join("core-rollback.json"))
            .map_err(|e| Error::io("core-rollback-save", e))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(staged);
    }
    if result.is_ok(){let _=cleanup_previous(data);}
    result
}

fn previous_name(name:&str)->bool {name.strip_prefix("core-previous-").is_some_and(|s|uuid::Uuid::parse_str(s).is_ok())}
/// Keep the current rollback bundle. Retire only exact managed files in older
/// UUID directories, preserving unknown notes and rejecting linked folders.
fn cleanup_previous(data:&Path)->Result<usize> {
    use std::os::windows::fs::MetadataExt;
    crate::layout::normal_directory(data)?;
    let bytes=crate::bounded_io::read(&data.join("core-rollback.json"),4096,Error::new("CoreRollbackInvalid","core-cleanup","Rollback pointer exceeds its limit"))?;
    let keep:String=serde_json::from_slice(&bytes).map_err(|_|Error::new("CoreRollbackInvalid","core-cleanup","Invalid rollback pointer"))?;
    if !previous_name(&keep){return Err(Error::new("CoreRollbackInvalid","core-cleanup","Invalid rollback directory"));}
    let retained=data.join(&keep);crate::layout::normal_directory(&retained)?;
    if !retained.is_dir()||engine::verify_engine(&retained.join("sing-box.exe")).is_err()||runtime::verify_xray(&retained.join("xray.exe")).is_err(){return Ok(0);}
    let mut removed=0;
    for entry in std::fs::read_dir(data).map_err(|e|Error::io("core-cleanup",e))? {
        let entry=entry.map_err(|e|Error::io("core-cleanup",e))?;let name=entry.file_name().to_string_lossy().into_owned();
        if name==keep||!previous_name(&name)||crate::layout::normal_directory(&entry.path()).is_err(){continue;}
        for name in ["sing-box.exe","libcronet.dll","xray.exe","sing-box-release.json","xray-release.json"] {
            let path=entry.path().join(name);
            if path.symlink_metadata().is_ok_and(|m|m.is_file()&&m.file_attributes()&0x400==0){std::fs::remove_file(path).map_err(|e|Error::io("core-cleanup",e))?;removed+=1;}
        }
        let _=std::fs::remove_dir(entry.path());
    }Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_runtime_does_not_prevent_local_core_settings_or_subscription_access() {
        let data = tempfile::tempdir().unwrap();
        let resources = tempfile::tempdir().unwrap();
        let store = crate::store::Store::open(&data.path().join("state.db")).unwrap();
        store
            .add_subscription("Fixture", "https://example.org/fixture")
            .unwrap();
        let error = ensure_bundled(resources.path(), data.path()).unwrap_err();
        assert_eq!(error.code, "RuntimeComponentUnavailable");
        let mut core =
            crate::network::NetworkCore::new(store, engine::installed_engine(data.path())).unwrap();
        assert_eq!(core.store.subscriptions().unwrap().len(), 1);
        assert!(core.snapshot().engine_pid.is_none());
        assert!(
            core.store
                .save_preferences(&crate::model::Preferences::default())
                .is_ok()
        );
        let profile = crate::imports::parse("socks5://127.0.0.1:1080#Fixture").unwrap();
        core.store.import(profile, None).unwrap();
        assert!(core.connect(&core.store.profiles().unwrap()[0].id).is_err());
        assert!(core.disconnect().is_ok());
        assert_eq!(core.store.subscriptions().unwrap().len(), 1);
    }
    #[test]
    fn failed_activation_preserves_existing_files_and_rejects_traversal() {
        let data = tempfile::tempdir().unwrap();
        let resources = tempfile::tempdir().unwrap();
        std::fs::create_dir(data.path().join("engine")).unwrap();
        std::fs::write(data.path().join("engine/marker"), b"previous").unwrap();
        assert!(activate_bundled(resources.path(), data.path()).is_err());
        assert_eq!(
            std::fs::read(data.path().join("engine/marker")).unwrap(),
            b"previous"
        );
        std::fs::write(
            data.path().join("core-rollback.json"),
            br#""core-previous-../escape""#,
        )
        .unwrap();
        assert_eq!(
            rollback(data.path()).unwrap_err().code,
            "CoreRollbackInvalid"
        );
    }

    #[test]
    #[ignore = "Requires the official current and previous sing-box bundles; uses isolated data"]
    fn previous_official_sing_box_upgrades_and_rolls_back_as_a_pair() {
        let resources = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let current = std::path::PathBuf::from(std::env::var_os("NETPULSE_TEST_ENGINE").unwrap());
        let previous =
            std::path::PathBuf::from(std::env::var_os("NETPULSE_TEST_PREVIOUS_ENGINE").unwrap());
        let xray = std::path::PathBuf::from(std::env::var_os("NETPULSE_TEST_XRAY").unwrap());
        let runtime = data.path().join("engine");
        let bundle = resources.path().join("cores");
        for (executable, directory) in [(current.as_path(), &bundle), (previous.as_path(), &runtime)] {
            std::fs::create_dir(directory).unwrap();
            std::fs::copy(executable, directory.join("sing-box.exe")).unwrap();
            std::fs::copy(executable.with_file_name("libcronet.dll"), directory.join("libcronet.dll")).unwrap();
            std::fs::copy(&xray, directory.join("xray.exe")).unwrap();
        }

        assert_eq!(crate::core_releases::version(&runtime, "sing-box"), "1.14.4");
        ensure_bundled(resources.path(), data.path()).unwrap();
        assert_eq!(crate::core_releases::version(&runtime, "sing-box"), engine::ENGINE_VERSION);
        assert_eq!(crate::core_releases::hash(&runtime.join("libcronet.dll")).unwrap(), engine::CRONET_SHA256);
        rollback(data.path()).unwrap();
        assert_eq!(crate::core_releases::version(&runtime, "sing-box"), "1.14.4");
        assert_eq!(
            crate::core_releases::hash(&runtime.join("libcronet.dll")).unwrap(),
            engine::PREVIOUS_CRONET_SHA256
        );
        std::fs::copy(current.with_file_name("libcronet.dll"), runtime.join("libcronet.dll")).unwrap();
        assert_eq!(engine::verify_engine(&runtime.join("sing-box.exe")).unwrap_err().code, "EngineHashMismatch");
    }

    #[test]
    #[ignore = "Requires pinned runtime fixtures; offline installation only"]
    fn offline_bundle_repair_rollback_and_tamper_detection() {
        let resources = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let cores = resources.path().join("cores");
        std::fs::create_dir(&cores).unwrap();
        let sbox = std::path::PathBuf::from(std::env::var("NETPULSE_TEST_ENGINE").unwrap());
        let xray = std::path::PathBuf::from(std::env::var("NETPULSE_TEST_XRAY").unwrap());
        for (from, name) in [
            (sbox.clone(), "sing-box.exe"),
            (sbox.with_file_name("libcronet.dll"), "libcronet.dll"),
            (xray, "xray.exe"),
        ] {
            std::fs::copy(from, cores.join(name)).unwrap();
        }
        ensure_bundled(resources.path(), data.path()).unwrap();
        // An already active official bundle must not be replaced on every
        // startup, or require the installer resources again.
        ensure_bundled(&resources.path().join("absent-installer-resources"),data.path()).unwrap();
        let sbox_path=data.path().join("engine/sing-box.exe");
        std::fs::remove_file(&sbox_path).unwrap();
        assert_eq!(ensure_bundled(resources.path(),data.path()).unwrap_err().code,"RuntimeComponentUnavailable");
        assert!(!sbox_path.exists());
        activate_bundled(resources.path(),data.path()).unwrap();
        std::fs::write(data.path().join("engine/marker"), b"old").unwrap();
        activate_bundled(resources.path(), data.path()).unwrap();
        assert!(!data.path().join("engine/marker").exists());
        rollback(data.path()).unwrap();
        assert!(data.path().join("engine/marker").exists());
        std::fs::write(cores.join("xray.exe"), b"tampered").unwrap();
        assert!(activate_bundled(resources.path(), data.path()).is_err());
        assert!(data.path().join("engine/marker").exists());
    }
}
