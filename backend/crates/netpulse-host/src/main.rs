//! NetPulse's retained Rust controller, hosted by the native Qt application.
//! Credentials stay in the controller; profile summaries cross the UI boundary.
include!("commands.rs");
include!("dispatch.rs");
use std::io::BufRead;

const MAX_REQUEST: u64 = 12 * 1024 * 1024;
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Request { id: u64, method: String, #[serde(default)] params: serde_json::Value }

fn prepare(directory: &Path, resources: &Path, isolated: bool) -> Result<AppState> {
    std::fs::create_dir_all(directory).map_err(|e| Error::io("data-directory",e))?;
    if !isolated {
        let _ = netpulse_core::proxy_recovery::recover_stale(&directory.join("recovery"));
    }
    let _=netpulse_core::core_releases::cleanup_stages(directory);
    let _=netpulse_core::core_releases::cleanup_downloads(&directory.join("core-downloads"));
    let _=netpulse_core::client_updates::cleanup(directory,env!("CARGO_PKG_VERSION"));
    let store=Store::open(&directory.join("netpulse.db"))?;
    if let Err(e)=netpulse_core::mtu_tuning::recover(&store){let _=store.log("WARNING","Network",&e.stage,&e.code,&e.message);}
    let preferences=store.preferences()?.for_startup();
    if !isolated && preferences.autostart {
        if let Err(e)=desktop::autostart(true) {let _=store.log("WARNING","Application",&e.stage,&e.code,&e.message);}
    }
    store.save_preferences(&preferences)?;
    let core=Arc::new(Mutex::new(NetworkCore::new(store,engine::installed_engine(directory))?));
    let preparing=Arc::new(std::sync::atomic::AtomicBool::new(true));
    let flag=preparing.clone(); let target=directory.to_path_buf(); let bundle=resources.to_path_buf();
    std::thread::spawn(move || {
        let result=netpulse_core::core_updates::ensure_bundled(&bundle,&target);
        flag.store(false,std::sync::atomic::Ordering::Release);
        let _=host::AppHandle.emit("runtime-prepared",result.err());
    });
    let state=AppState {
        core, data_dir:directory.to_path_buf(), diagnostics:Arc::new(netpulse_core::diagnostics::Jobs::default()),
        runtime_preparing:preparing,startup_smoke:isolated,closing:Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    if let Ok(mut c)=state.core.lock() {
        c.observe(|state| { let _=host::AppHandle.emit("connection-state",state); });
    }
    if !isolated {
        actions::subscription_monitor(host::AppHandle,state.core.clone(),state.runtime_preparing.clone(),state.closing.clone());
        actions::selection_monitor(host::AppHandle,state.core.clone(),state.diagnostics.clone(),state.runtime_preparing.clone(),state.closing.clone());
        let core=state.core.clone();let preparing=state.runtime_preparing.clone();let closing=state.closing.clone();
        std::thread::spawn(move || {
            while preparing.load(std::sync::atomic::Ordering::Acquire) {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            if let Ok(mut c)=core.lock() {
                let _=c.guarded(|c| {
                    let p=c.store.preferences()?;
                    if !closing.load(std::sync::atomic::Ordering::Acquire) && !preparing.load(std::sync::atomic::Ordering::Acquire) && p.auto_reconnect && (p.tun || p.system_proxy) && c.snapshot().engine_pid.is_none()
                        && let Some(id)=p.selected_profile { c.connect(&id)?; }
                    Ok(())
                });
            }
        });
    }
    // Statistics are observed separately, as in the original release. Polling a
    // snapshot must never restart, close, or otherwise alter live connections.
    let monitor=state.core.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_secs(5));
        if let Ok(mut c)=monitor.try_lock() { let _=c.guarded(|c|c.refresh_metrics()); }
    });
    Ok(state)
}

fn run() -> Result<()> {
    let args=std::env::args_os().collect::<Vec<_>>();
    if args.get(1).is_some_and(|v|v=="--installer-check-client") {
        std::process::exit(if netpulse_core::layout::client_running()? {10} else {0});
    }
    if args.get(1).is_some_and(|v|v=="--installer-cleanup-previous") {
        let exe=std::env::current_exe().map_err(|e|Error::io("layout",e))?;
        let root=exe.parent().unwrap();
        if !netpulse_core::install_paths::registered_root().is_some_and(|p|p.to_string_lossy().eq_ignore_ascii_case(&root.to_string_lossy())){return Err(Error::new("InstallIdentityMismatch","previous-installation","Installation identity differs"));}
        netpulse_core::install_paths::cleanup_previous_payload(root)?;return Ok(());
    }
    if args.get(1).is_some_and(|v|v=="--profile-paths") {
        let exe=std::env::current_exe().map_err(|e|Error::io("layout",e))?;
        let root = exe.parent().unwrap();
        let sources = if netpulse_core::layout::is_portable(root) {
            Vec::new()
        } else {
            netpulse_core::install_paths::profile_sources(root)?
        };
        println!("{}", serde_json::json!({"sources": sources}));
        return Ok(());
    }
    if args.get(1).is_some_and(|v|v=="--installer-cache") {
        if args.len()!=4{return Err(Error::new("InstallArguments","installer-cache","Expected installation directory and running installer"));}
        return netpulse_core::installer_cache::save(Path::new(&args[2]),Path::new(&args[3]));
    }
    if args.get(1).is_some_and(|v|v=="--resolve-data") {
        let exe=std::env::current_exe().map_err(|e|Error::io("layout",e))?;
        let root = exe.parent().unwrap();
        if netpulse_core::layout::is_portable(root) {
            let profile = netpulse_core::layout::resolve_profile(root, None)?;
            println!("{}", serde_json::json!({"directory": profile}));
            return Ok(());
        }
        let sources=if args.iter().any(|a|a=="--isolated") {std::env::var_os("LOCALAPPDATA").map(|p|vec![PathBuf::from(p).join("NetPulseQt")]).unwrap_or_default()} else {netpulse_core::install_paths::profile_sources(exe.parent().unwrap())?};
        let legacy=sources.into_iter().find(|p|p.join("netpulse.db").is_file());
        let profile=netpulse_core::layout::resolve_profile(exe.parent().unwrap(),legacy.as_deref())?;
        if let Some(local)=std::env::var_os("LOCALAPPDATA") {let _=netpulse_core::layout::cleanup_legacy_application(exe.parent().unwrap(),&PathBuf::from(local).join("Programs"));}
        println!("{}",serde_json::json!({"directory":profile}));return Ok(());
    }
    if args.get(1).is_some_and(|v|v=="--installer-prepare-layout"||v=="--installer-finalize-layout"||v=="--installer-check-location") {
        let root=PathBuf::from(args.get(2).ok_or_else(||Error::new("InstallDirectory","layout","Expected install directory"))?);
        if args[1]=="--installer-finalize-layout"{netpulse_core::install_paths::validate_prepared_root(&root)?;}else{netpulse_core::install_paths::validate_root(&root)?;}
        return if args[1]=="--installer-finalize-layout" {netpulse_core::layout::finalize_install_root(&root)?;netpulse_core::install_paths::record_root(&root)} else if args[1]=="--installer-check-location" {Ok(())} else {netpulse_core::layout::prepare_install_root(&root)};
    }
    if args.get(1).is_some_and(|v|v=="--installer-service-install") {
        let executable=std::env::current_exe().map_err(|e|Error::io("installer",e))?;
        let root=executable.parent().unwrap();
        let installed=netpulse_core::service::installation_status()?.installed;
        let repair=installed && netpulse_core::service::validate_service_files(&netpulse_core::service::protected_directory()?).is_err_and(|e|e.code=="ServiceComponentsMissing");
        return if repair {netpulse_core::service::elevated_repair(&root.join("NetPulseService.exe"),&root.join("cores"))} else {netpulse_core::service::elevated_install(&root.join("NetPulseService.exe"),&root.join("cores"),true,installed)};
    }
    if args.get(1).is_some_and(|v|v=="--installer-service-remove") {
        if netpulse_core::service::installation_status()?.installed {
            let executable=std::env::current_exe().map_err(|e|Error::io("installer",e))?;
            let root=executable.parent().unwrap();
            netpulse_core::service::elevated_install(&root.join("NetPulseService.exe"),&root.join("cores"),false,false)?;
        }
        return Ok(());
    }
    if args.get(1).is_some_and(|v|v=="--proxy-recover") {
        return netpulse_core::proxy_recovery::run(Path::new(args.get(2).ok_or_else(||Error::new("Argument","recovery","Missing journal"))?));
    }
    if !args.get(1).is_some_and(|v|v=="--stdio") {
        return Err(Error::new("PrivateHost","startup","Start NetPulse.exe to use this application"));
    }
    let directory=args.get(2).map(PathBuf::from).filter(|p|p.is_absolute())
        .ok_or_else(||Error::new("DataDirectory","startup","Absolute data directory required"))?;
    let resources=std::env::current_exe().map_err(|e|Error::io("startup",e))?.parent().unwrap().to_path_buf();
    let isolated=args.iter().any(|v|v=="--isolated");
    let state=Arc::new(prepare(&directory,&resources,isolated)?);
    let runtime=tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()
        .map_err(|e|Error::io("async-runtime",e))?;
    let semaphore=Arc::new(tokio::sync::Semaphore::new(8));
    let mut stdin=std::io::stdin().lock();
    let input_result=(|| -> Result<()> {loop {
        let mut line=Vec::new();
        let count=(&mut stdin).take(MAX_REQUEST+1).read_until(b'\n',&mut line).map_err(|e|Error::io("ipc-read",e))?;
        if count==0 { break; }
        if count as u64>MAX_REQUEST {
            return Err(Error::new("FrameLimit","ipc","Request exceeds size limit"));
        }
        let request=match serde_json::from_slice::<Request>(&line) {
            Ok(v)=>v,
            Err(_)=> { let _=host::send(&serde_json::json!({"id":null,"error":{"code":"InvalidRequest","stage":"ipc","message":"Invalid request"}}));continue; }
        };
        let Request{id,method,params}=request;
        if method=="quit_application" {
            let result=runtime.block_on(guarded_dispatch(state.clone(),method,params));
            let ready=result.is_ok();
            respond(id,result);
            if ready { break; } else { continue; }
        }
        let permit=runtime.block_on(semaphore.clone().acquire_owned())
            .map_err(|_|Error::new("HostClosing","ipc","Controller is closing"))?;
        let state=state.clone();
        runtime.spawn(async move {
            let _permit=permit;
            let result=guarded_dispatch(state,method,params).await;
            respond(id,result);
        });
    } Ok(())})();
    // Always stop accepting work and disconnect, even if the core mutex was poisoned
    // or the input loop failed; a failed disconnect must not skip runtime shutdown.
    state.closing.store(true,std::sync::atomic::Ordering::Release);
    state.diagnostics.cancel_all();
    let disconnect=match state.core.lock() {
        Ok(mut c)=>c.disconnect().map(|_|()),
        Err(poisoned)=>poisoned.into_inner().disconnect().map(|_|()),
    };
    runtime.shutdown_timeout(std::time::Duration::from_secs(10));
    input_result.and(disconnect)
}
/// Runs a command in its own task so that a panic is converted into an error
/// response. Without this, a panicking command never answers and the UI keeps
/// the request pending forever (which also stops snapshot polling).
async fn guarded_dispatch(state:Arc<AppState>,method:String,params:serde_json::Value)->Result<serde_json::Value> {
    match tokio::spawn(async move { dispatch(&state,&method,params).await }).await {
        Ok(result)=>result,
        Err(_)=>Err(Error::new("CommandFailed","ipc","Команда завершилась с внутренней ошибкой; подробности в журнале")),
    }
}
fn respond(id:u64,result:Result<serde_json::Value>) {
    let value=match result {
        Ok(result)=>serde_json::json!({"id":id,"result":result}),
        Err(error)=>serde_json::json!({"id":id,"error":error}),
    };
    let _=host::send(&value);
}
fn main() {
    // Panic details can contain private data. Return a fixed message to stderr.
    std::panic::set_hook(Box::new(|_|eprintln!("NetPulse controller operation failed")));
    if let Err(error)=run() {
        let installer=std::env::args_os().nth(1).is_some_and(|a|a=="--installer-service-install"||a=="--installer-service-remove");
        let exit_code=if installer {netpulse_core::service::maintenance_exit_code(&error)} else {1};
        let _=host::send(&serde_json::json!({"event":"host-error","data":error}));
        std::process::exit(exit_code);
    }
}
