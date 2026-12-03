use crate::{
    Error, Result,
    imports::ImportReport,
    model::{Preferences, Profile, ProfileSummary},
    proxy::ProxyLease,
    runtime::{EngineGroup, RuntimePlan},
    store::Store,
};
use serde::{Deserialize, Serialize};
use std::{
    io::Read,
    path::PathBuf,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionState {
    Disconnected,
    Validating,
    Connecting,
    Connected,
    Switching,
    Disconnecting,
    Error,
}
#[derive(Serialize, Clone, Debug, Default)]
pub struct Metrics {
    pub upload_total: u64,
    pub download_total: u64,
    pub upload_bps: u64,
    pub download_bps: u64,
    pub connections: usize,
}
#[derive(Serialize, Clone)]
pub struct Snapshot {
    pub state: ConnectionState,
    pub active: Option<ProfileSummary>,
    pub engine_pid: Option<u32>,
    pub metrics: Option<Metrics>,
    pub metrics_error: Option<ErrorView>,
    pub error: Option<ErrorView>,
    pub probe_ms: Option<u64>,
    pub system_proxy_active: bool,
    pub tun_active: bool,
    pub applied_preferences: Option<Preferences>,
    pub recovery_pid: Option<u32>,
}
#[derive(Serialize, Clone, Debug)]
pub struct ErrorView {
    pub code: String,
    pub stage: String,
    pub message: String,
}
impl From<&Error> for ErrorView {
    fn from(e: &Error) -> Self {
        Self {
            code: e.code.clone(),
            stage: e.stage.clone(),
            message: e.message.clone(),
        }
    }
}
pub struct NetworkCore {
    pub store: Store,
    pub engine_path: PathBuf,
    state: ConnectionState,
    active: Option<Profile>,
    engine: Option<ManagedEngine>,
    proxy: Option<ProxyLease>,
    prefs: Preferences,
    api_port: u16,
    probe_port: u16,
    direct_probe_port: u16,
    api_secret: Zeroizing<String>,
    proxy_secret: Zeroizing<String>,
    error: Option<ErrorView>,
    probe_ms: Option<u64>,
    metrics: Option<Metrics>,
    connection_monitor: Option<crate::connection_monitor::Monitor>,
    metrics_error: Option<ErrorView>,
    recent_runtime_lines: std::collections::VecDeque<String>,
    #[cfg(test)]
    probe_certificate: Option<reqwest::Certificate>,
    observer: Option<Box<dyn Fn(ConnectionState) + Send + Sync>>,
}
enum ManagedEngine {
    #[cfg(test)]
    FaultFixture {
        monitor_error: bool,
        stop_error: bool,
    },
    Local(Box<EngineGroup>),
    #[cfg(windows)]
    Service(crate::service::ServiceEngine),
}

#[cfg(windows)]
enum ProtectedReplacementError {
    Start(Error),
    Verify(Error),
}

impl ManagedEngine {
    fn pid(&self) -> u32 {
        match self {
            Self::Local(e) => e.pid(),
            #[cfg(test)]
            Self::FaultFixture { .. } => 12345,
            #[cfg(windows)]
            Self::Service(e) => e.pid(),
        }
    }
    fn alive(&mut self) -> Result<bool> {
        match self {
            Self::Local(e) => e.alive(),
            #[cfg(test)]
            Self::FaultFixture { monitor_error, .. } => {
                if *monitor_error {
                    Err(Error::new("IpcTimeout", "service-read", "Fixture timeout"))
                } else {
                    Ok(true)
                }
            }
            #[cfg(windows)]
            Self::Service(e) => e.alive(),
        }
    }
    fn stop(&mut self) -> Result<()> {
        match self {
            Self::Local(e) => e.stop(),
            #[cfg(test)]
            Self::FaultFixture { stop_error, .. } => {
                if *stop_error {
                    Err(Error::new("IpcTimeout", "service-stop", "Fixture timeout"))
                } else {
                    Ok(())
                }
            }
            #[cfg(windows)]
            Self::Service(e) => e.stop(),
        }
    }
    fn recent_diagnostic(&self) -> String {
        match self {
            Self::Local(e) => e.recent_diagnostic(),
            #[cfg(windows)]
            Self::Service(e) => e.diagnostic(),
            #[cfg(test)]
            Self::FaultFixture { .. } => String::new(),
        }
    }
    fn diagnostic(&self, p: &RuntimePlan) -> String {
        match self {
            Self::Local(e) => e.diagnostic(p),
            #[cfg(test)]
            Self::FaultFixture { .. } => String::new(),
            #[cfg(windows)]
            Self::Service(e) => e.diagnostic(),
        }
    }
}
impl NetworkCore {
    /// Catch command panics while the caller still owns the mutex guard. This
    /// allows cleanup and a later disconnect/quit instead of poisoning the core.
    pub fn guarded<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(self))) {
            Ok(result) => result,
            Err(_) => {
                let cleaned =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.disconnect()))
                        .is_ok_and(|r| r.is_ok());
                let e = Error::new(
                    "CoreOperationFailed",
                    "command",
                    if cleaned {
                        "Внутренняя операция прервана; подключение остановлено. Повторите действие."
                    } else {
                        "Внутренняя операция прервана; очистка соединения не завершена. Повторите отключение."
                    },
                );
                self.log_error(&e);
                Err(e)
            }
        }
    }
    pub fn new(store: Store, engine_path: PathBuf) -> Result<Self> {
        let prefs = store.preferences()?;
        let _ = store.log(
            "INFO",
            "Core",
            "core-ready",
            "Idle",
            "Core controller ready; runtime starts on connection",
        );
        #[cfg(windows)]
        if let Ok(status) = crate::service::installation_status() {
            let _ = store.log(
                "INFO",
                "Service",
                "service-state",
                "StartupStatus",
                &format!(
                    "Windows service installed={} running={}",
                    status.installed, status.running
                ),
            );
        }
        Ok(Self {
            store,
            engine_path,
            state: ConnectionState::Disconnected,
            active: None,
            engine: None,
            proxy: None,
            prefs,
            api_port: 0,
            probe_port: 0,
            direct_probe_port: 0,
            api_secret: Zeroizing::new(String::new()),
            proxy_secret: Zeroizing::new(String::new()),
            error: None,
            probe_ms: None,
            metrics: None,
            recent_runtime_lines: Default::default(),
            connection_monitor: None,
            metrics_error: None,
            observer: None,
            #[cfg(test)]
            probe_certificate: None,
        })
    }
    pub fn observe(&mut self, callback: impl Fn(ConnectionState) + Send + Sync + 'static) {
        self.observer = Some(Box::new(callback));
    }
    pub fn diagnostic_route(&mut self) -> crate::diagnostics::DiagnosticRoute {
        let pid = self.snapshot().engine_pid;
        self.diagnostic_route_for(pid)
    }
    pub fn diagnostic_route_for(&self, engine_pid: Option<u32>) -> crate::diagnostics::DiagnosticRoute {
        crate::diagnostics::DiagnosticRoute {
            direct_port: engine_pid.map(|_| self.direct_probe_port),
            vpn_port: engine_pid.map(|_| self.probe_port),
            password: Zeroizing::new(self.proxy_secret.to_string()),
            engine_pid,
        }
    }
    fn transition(&mut self, state: ConnectionState) {
        let _ = self.store.log(
            "INFO",
            "Connection",
            "state",
            "Transition",
            &format!("{:?}", state),
        );
        self.state = state.clone();
        if let Some(observer) = &self.observer {
            observer(state);
        }
    }
    fn log_error(&mut self, e: &Error) {
        self.error = Some(e.into());
        let _ = self
            .store
            .log("ERROR", "Connection", &e.stage, &e.code, &e.message);
    }
    pub fn snapshot(&mut self) -> Snapshot {
        if let Some(engine) = &self.engine {
            let text = engine.recent_diagnostic();
            for line in text.lines().filter(|s| !s.trim().is_empty()) {
                let line = line.chars().take(500).collect::<String>();
                if !self.recent_runtime_lines.contains(&line) {
                    let level = crate::runtime_log::level(&line);
                    let _ = self
                        .store
                        .log(level, "Core", "runtime-output", "RuntimeOutput", &line);
                    self.recent_runtime_lines.push_back(line);
                    if self.recent_runtime_lines.len() > 64 {
                        self.recent_runtime_lines.pop_front();
                    }
                }
            }
        }
        let status = self.engine.as_mut().map(ManagedEngine::alive);
        if let Some(Err(e)) = &status
            && self.error.as_ref().is_none_or(|old| old.code != e.code)
        {
            self.log_error(e);
        } else if matches!(status, Some(Ok(true)))
            && self.error.as_ref().is_some_and(|e| {
                matches!(
                    e.code.as_str(),
                    "IpcTimeout"
                        | "IoError"
                        | "ServiceTimeout"
                        | "ServiceBusy"
                        | "ServiceMonitorUnavailable"
                )
            })
        {
            self.error = None;
        }

        if matches!(status, Some(Ok(false))) {
            let e = Error::new(
                "EngineExited",
                "engine-monitor",
                "Network engine exited unexpectedly; local proxy has been stopped",
            );
            let _ = self.disconnect();
            self.transition(ConnectionState::Error);
            self.log_error(&e);
        }
        Snapshot {
            state: self.state.clone(),
            active: self.active.as_ref().map(Profile::summary),
            engine_pid: self.engine.as_ref().map(ManagedEngine::pid),
            metrics: self.metrics.clone(),
            metrics_error: self.metrics_error.clone(),
            error: self.error.clone(),
            probe_ms: self.probe_ms,
            system_proxy_active: self
                .proxy
                .as_ref()
                .is_some_and(|p| p.is_applied().unwrap_or(false)),
            tun_active: self.engine.is_some() && self.prefs.effective_tun(),
            applied_preferences: self.engine.as_ref().map(|_| self.prefs.clone()),
            recovery_pid: self.proxy.as_ref().and_then(ProxyLease::recovery_pid),
        }
    }
    pub fn select_profile(&mut self, id: &str) -> Result<()> {
        self.store.profile(id)?;
        // Selection is an immediate switch while connected. connect() verifies
        // the new route before committing the selection and rolls back failures.
        if self.engine.is_some() && self.active.as_ref().is_some_and(|p| p.id != id) {
            self.connect(id)?;
            return Ok(());
        }
        let mut p = self.store.preferences()?;
        p.selected_profile = Some(id.into());
        self.store.save_preferences(&p)
    }
    pub fn connect(&mut self, id: &str) -> Result<Snapshot> {
        self.connect_profile(id, false)
    }

    pub fn connect_protected(&mut self, id: &str) -> Result<Snapshot> {
        self.connect_profile(id, true)
    }

    pub fn protected_connection(&self) -> bool {
        #[cfg(windows)]
        if let Some(ManagedEngine::Service(engine)) = self.engine.as_ref() {
            return engine.is_protected();
        }
        false
    }

    fn connect_profile(&mut self, id: &str, protected: bool) -> Result<Snapshot> {
        let previous = self.active.clone();
        let applied = self.prefs.clone();
        let next = self.store.profile(id)?;
        let mut prefs = self.store.preferences()?.normalized();
        prefs.selected_profile = Some(id.into());
        #[cfg(windows)]
        if self.protected_connection() && !protected {
            if let Some(previous) = previous {
                if previous.id != next.id {
                    self.switch_protected(previous, next, &applied, &prefs)?;
                }
                return Ok(self.snapshot());
            }
        }
        self.connect_with_protection(next, &prefs, protected)?;
        if let Err(e) = self.store.save_preferences(&prefs) {
            let _ = self.disconnect();
            if let Some(previous) = previous {
                let _ = self.connect_with(previous, &applied);
            }
            return Err(e);
        }
        Ok(self.snapshot())
    }

    #[cfg(windows)]
    fn switch_protected(
        &mut self,
        previous: Profile,
        next: Profile,
        applied: &Preferences,
        saved: &Preferences,
    ) -> Result<()> {
        self.transition(ConnectionState::Switching);
        self.error = None;
        // Carry over the running routing policy and its existing Windows proxy lease.
        let mut next_applied = applied.clone();
        next_applied.selected_profile.clone_from(&saved.selected_profile);
        match self.replace_protected_runtime(&next, &next_applied) {
            Ok(()) => (),
            Err(ProtectedReplacementError::Start(error)) => {
                if self.protected_session_ready().unwrap_or(false) {
                    self.transition(ConnectionState::Connected);
                    self.log_error(&error);
                    return Err(error);
                }
                return Err(self.fail_protected_switch(&error));
            }
            Err(ProtectedReplacementError::Verify(error)) => {
                return Err(self.restore_protected_runtime(&previous, applied, &error));
            }
        }
        match self.store.save_preferences(saved) {
            Ok(()) => {
                self.active = Some(next);
                self.prefs = next_applied;
                self.transition(ConnectionState::Connected);
                Ok(())
            }
            Err(error) => Err(self.restore_protected_runtime(&previous, applied, &error)),
        }
    }

    #[cfg(windows)]
    fn replace_protected_runtime(
        &mut self,
        profile: &Profile,
        prefs: &Preferences,
    ) -> std::result::Result<(), ProtectedReplacementError> {
        use ProtectedReplacementError::{Start, Verify};
        let port = free_port().map_err(Start)?;
        let a = Zeroizing::new(uuid::Uuid::new_v4().to_string());
        let b = Zeroizing::new(uuid::Uuid::new_v4().to_string());
        let mut plan = RuntimePlan::new(
            &self.engine_path, profile, prefs, port, &a, &b,
            [free_port().map_err(Start)?, free_port().map_err(Start)?],
        ).map_err(Start)?;
        plan.protect_dns(profile, prefs).map_err(Start)?;
        let connection_monitor = crate::connection_monitor::Monitor::new(port, a.clone()).map_err(Start)?;
        let Some(ManagedEngine::Service(engine)) = self.engine.as_mut() else {
            return Err(Start(Error::new("LeaseMismatch", "kill-switch-replace", "Защищённый сеанс завершился")));
        };
        engine.replace(&self.engine_path, profile, prefs, port, &plan, &a, &b).map_err(Start)?;
        // A new lease is live. If its probe fails, the caller can replace that
        // lease with the previous profile while the persistent block remains.
        let Some(engine) = self.engine.as_ref() else {
            return Err(Verify(Error::new("LeaseMismatch", "kill-switch-replace", "Защищённый сеанс завершился")));
        };
        let elapsed = self.probe_started_runtime(engine, profile, prefs, &plan, &b).map_err(Verify)?;
        if !self.protected_session_ready().map_err(Verify)? {
            return Err(Verify(Error::new("TunNotReady", "kill-switch-replace", "Защищённое подключение изменилось при проверке")));
        }
        self.install_runtime_monitor(connection_monitor, port, &plan, a, b, elapsed);
        Ok(())
    }

    #[cfg(windows)]
    fn protected_session_ready(&mut self) -> Result<bool> {
        match self.engine.as_mut() {
            Some(ManagedEngine::Service(engine)) => engine.protected_session_ready(),
            _ => Ok(false),
        }
    }

    #[cfg(windows)]
    fn restore_protected_runtime(&mut self, previous: &Profile, prefs: &Preferences, error: &Error) -> Error {
        match self.replace_protected_runtime(previous, prefs) {
            Ok(()) => {
                self.transition(ConnectionState::Connected);
                self.log_error(error);
                error.clone()
            }
            Err(ProtectedReplacementError::Start(rollback) | ProtectedReplacementError::Verify(rollback)) => {
                self.log_error(&rollback);
                self.fail_protected_switch(error)
            }
        }
    }

    #[cfg(windows)]
    fn fail_protected_switch(&mut self, cause: &Error) -> Error {
        self.log_error(cause);
        // Stop an unverified runtime even if restoring Windows proxy fails.
        if let Some(engine) = self.engine.as_mut()
            && let Err(error) = engine.stop()
        {
            self.log_error(&error);
        }
        let _ = self.stop_current_connection();
        self.transition(ConnectionState::Error);
        let error = Error::new("ProtectedSwitchInterrupted", "kill-switch-replace",
            "Не удалось подтвердить защищённое подключение. Блокировка Kill Switch не снималась. Проверьте состояние службы TUN в настройках.");
        self.log_error(&error);
        error
    }
    /// Change only the owned runtime for a diagnostic. Candidate MTUs must never
    /// become saved preferences; a crash therefore keeps the user's real MTU.
    pub fn set_session_mtu(&mut self, mtu: u16) -> Result<()> {
        if !(1280..=9000).contains(&mtu) {
            return Err(Error::new("InvalidMtu", "mtu-tuning", "MTU must be 1280–9000"));
        }
        if !self.prefs.effective_tun(){return Err(Error::new("TunRequired","mtu-tuning","Подключитесь в режиме TUN"));}
        let Some(ManagedEngine::Service(engine))=self.engine.as_mut() else{return Err(Error::new("TunRequired","mtu-tuning","Подключитесь в режиме TUN"));};
        engine.set_mtu(mtu)?;
        self.prefs.mtu=mtu;
        Ok(())
    }
    pub fn apply_preferences(&mut self, prefs: Preferences) -> Result<()> {
        let mut prefs = prefs.normalized();
        // Window geometry is saved by the native window, not by stale form drafts.
        prefs.window = self.store.preferences()?.window;
        prefs.selected_profile = self.store.preferences()?.selected_profile;
        prefs.validate()?;
        let previous = self.store.preferences()?;
        let routing_changed = prefs.tun != self.prefs.tun
            || prefs.system_proxy != self.prefs.system_proxy
            || prefs.route_mode != self.prefs.route_mode
            || prefs.process_paths() != self.prefs.process_paths()
            || prefs.bypass_domains != self.prefs.bypass_domains
            || prefs.dns != self.prefs.dns
            || prefs.dns_route != self.prefs.dns_route
            || prefs.mtu != self.prefs.mtu
            || prefs.network_preset != self.prefs.network_preset
            || prefs.fake_ip != self.prefs.fake_ip
            || prefs.ipv6_mode != self.prefs.ipv6_mode
            || prefs.routing_rules != self.prefs.routing_rules
            || ((prefs.effective_tun() || self.prefs.effective_tun())
                && (prefs.sniff_excluded_apps != self.prefs.sniff_excluded_apps
                    || prefs.sniffing != self.prefs.sniffing))
            || prefs.fragmentation != self.prefs.fragmentation
            || prefs.multiplex != self.prefs.multiplex
            || prefs.tls_defaults != self.prefs.tls_defaults
            || prefs.transport_engine != self.prefs.transport_engine
            || prefs.proxy_port != self.prefs.proxy_port
            || prefs.probe_url != self.prefs.probe_url
            || prefs.logging_level != self.prefs.logging_level;
        let active = self.active.clone();
        let applied = self.prefs.clone();
        if routing_changed && let Some(p) = &active {
            self.connect_with(p.clone(), &prefs)?;
        }
        if let Err(e) = self.store.save_preferences(&prefs) {
            if routing_changed && let Some(p) = active {
                let _ = self.connect_with(p, &applied);
            }
            return Err(e);
        }
        if self.engine.is_none() || !routing_changed {
            self.prefs = prefs;
        }
        let _ = self.store.log(
            "INFO",
            "Settings",
            "settings-save",
            "Saved",
            if routing_changed && self.engine.is_some() {
                "Settings saved and applied after verified runtime restart"
            } else if prefs_network_equal(&previous, &self.prefs) {
                "Settings saved"
            } else {
                "Settings saved; apply on next connection"
            },
        );
        Ok(())
    }
    fn connect_with(&mut self, next: Profile, prefs: &Preferences) -> Result<()> {
        self.connect_with_protection(next, prefs, false)
    }

    fn connect_with_protection(&mut self, next: Profile, prefs: &Preferences, protected: bool) -> Result<()> {
        if self.protected_connection() || (protected && (self.engine.is_some() || self.proxy.is_some())) {
            return Err(Error::new(
                "ProtectedConnectionInUse", "kill-switch-start",
                "Завершите текущее подключение перед сменой режима Kill Switch или сервера.",
            ));
        }
        if protected {
            #[cfg(windows)]
            crate::kill_switch::FullTunProtection::validate_preferences(prefs)?;
            #[cfg(not(windows))]
            return Err(Error::new("PlatformUnsupported", "kill-switch-start", "Windows TUN service is required"));
        }
        let previous = self.active.clone();
        let old_prefs = self.prefs.clone();
        let starting_state = if previous.is_some() {
            ConnectionState::Switching
        } else {
            ConnectionState::Validating
        };
        self.transition(starting_state);
        self.error = None;
        let result = (|| {
            // RuntimePlan::validate verifies both pinned executables and config.
            // Hashing sing-box/cronet again here and in preflight adds disk I/O
            // to every switch without a new trust boundary.
            if prefs.system_proxy && self.proxy.is_none() {
                ProxyLease::check_conflict()?;
            }
            #[cfg(windows)]
            if prefs.effective_tun() {
                crate::service::ensure_started()?;
                if crate::service::status()?.version!=env!("CARGO_PKG_VERSION") {
                    return Err(Error::new("ServiceUpgradeRequired","tun-prepare","Обновите службу TUN в разделе Настройки → Служба TUN (UAC). Текущее подключение сохранено."));
                }
            }
            #[cfg(not(windows))]
            if prefs.effective_tun() {
                return Err(Error::new(
                    "PlatformUnsupported",
                    "tun-prepare",
                    "Windows service is required",
                ));
            }
            let port = free_port()?;
            let probe_port = free_port()?;
            let a = uuid::Uuid::new_v4().to_string();
            let b = uuid::Uuid::new_v4().to_string();
            let plan = RuntimePlan::new(
                &self.engine_path,
                &next,
                prefs,
                port,
                &a,
                &b,
                [probe_port, free_port()?],
            )?;
            #[cfg(windows)]
            let plan = {
                let mut plan = plan;
                if protected { plan.protect_dns(&next, prefs)?; }
                plan
            };
            plan.validate(&self.engine_path)?;
            if self.engine.is_none() || prefs.proxy_port != self.prefs.proxy_port {
                std::net::TcpListener::bind(("127.0.0.1",prefs.proxy_port)).map_err(|_|Error::new(
                    "ProxyPortInUse","connection-prepare",
                    format!("Локальный порт {} занят или недоступен. Выберите другой порт в Сети → Подключение либо завершите использующее его приложение. Текущее подключение сохранено.",prefs.proxy_port)))?;
            }
            if previous.is_some() && self.engine.is_some() {
                self.preflight(&next, prefs)?;
            }
            if self.engine.is_some() || self.proxy.is_some() {
                self.stop_current_connection()?;
            }
            self.start(next, prefs, port, a, b, &plan, protected)
        })();
        if let Err(e) = result {
            if self.engine.is_none()
                && let Some(old) = previous
            {
                let rollback = (|| {
                    let port = free_port()?;
                    let probe_port = free_port()?;
                    let a = uuid::Uuid::new_v4().to_string();
                    let b = uuid::Uuid::new_v4().to_string();
                    let plan = RuntimePlan::new(
                        &self.engine_path,
                        &old,
                        &old_prefs,
                        port,
                        &a,
                        &b,
                        [probe_port, free_port()?],
                    )?;
                    self.start(old, &old_prefs, port, a, b, &plan, false)
                })();
                if let Err(rollback) = rollback {
                    let _ = self.store.log(
                        "ERROR",
                        "Connection",
                        &rollback.stage,
                        &rollback.code,
                        "Previous connection could not be restored; connection is stopped",
                    );
                }
            }
            self.transition(if self.engine.is_some() {
                ConnectionState::Connected
            } else {
                ConnectionState::Error
            });
            self.log_error(&e);
            return Err(e);
        }
        Ok(())
    }
    fn log_start_diagnostic(&self, text: &str) {
        for line in text.lines().filter(|line| !line.trim().is_empty()).take(24) {
            let safe: String = line.chars().take(500).collect();
            let _ = self.store.log(
                crate::runtime_log::level(&safe),
                "Core",
                "candidate-probe",
                "RuntimeOutput",
                &safe,
            );
        }
    }
    /// Test a candidate with private ports while the current session stays alive.
    /// Failed candidates never tear down a healthy TUN just to roll it back.
    fn preflight(&self, profile: &Profile, prefs: &Preferences) -> Result<()> {
        let mut isolated = prefs.clone();
        isolated.tun = false;
        isolated.system_proxy = false;
        isolated.route_mode = crate::model::RouteMode::Global;
        isolated.proxy_port = free_port()?;
        let secret = uuid::Uuid::new_v4().to_string();
        let plan = RuntimePlan::new(
            &self.engine_path,
            profile,
            &isolated,
            free_port()?,
            &uuid::Uuid::new_v4().to_string(),
            &secret,
            [free_port()?, free_port()?],
        )?;
        // The final plan was already hash/config checked. Starting this isolated
        // candidate validates its own config too, while the old session is alive.
        let mut candidate = plan.start(&self.engine_path)?;
        #[cfg(not(test))]
        let certificate = None;
        #[cfg(test)]
        let certificate = self.probe_certificate.as_ref();
        let checked = probe(plan.probe_port, &secret, &prefs.probe_url, certificate, Duration::from_secs(12));
        if checked.is_err() {
            self.log_start_diagnostic(&candidate.diagnostic(&plan));
        }
        candidate.stop()?;
        checked.map(|_|()).map_err(|mut e| {
            e.message="Проверка нового сервера или ядра не прошла. Текущее подключение сохранено; подробности в журнале ядра.".into();e
        })
    }
    fn start(
        &mut self,
        profile: Profile,
        prefs: &Preferences,
        port: u16,
        a: String,
        b: String,
        plan: &RuntimePlan,
        protected: bool,
    ) -> Result<()> {
        self.transition(ConnectionState::Connecting);
        let mut engine = if prefs.effective_tun() {
            #[cfg(windows)]
            {
                ManagedEngine::Service(crate::service::ServiceEngine::start(
                    &self.engine_path,
                    &profile,
                    prefs,
                    port,
                    [plan.probe_port, plan.direct_probe_port],
                    &a,
                    &b,
                    protected,
                )?)
            }
            #[cfg(not(windows))]
            {
                return Err(Error::new(
                    "PlatformUnsupported",
                    "tun-start",
                    "Windows service is required",
                ));
            }
        } else {
            ManagedEngine::Local(Box::new(plan.start(&self.engine_path)?))
        };
        let elapsed = self.probe_started_runtime(&engine, &profile, prefs, plan, &b)?;
        if !engine.alive()? {
            return Err(Error::new(
                "EngineExited",
                "connection-probe",
                "Engine exited during the selected outbound HTTPS probe",
            ));
        }
        let connection_monitor =
            crate::connection_monitor::Monitor::new(port, Zeroizing::new(a.clone()))?;
        let proxy = if prefs.system_proxy {
            Some(ProxyLease::acquire(
                prefs.proxy_port,
                &self.store.data_directory().join("recovery"),
            )?)
        } else {
            None
        };
        self.proxy = proxy;
        self.engine = Some(engine);
        self.active = Some(profile);
        self.prefs = prefs.clone();
        self.install_runtime_monitor(connection_monitor, port, plan, Zeroizing::new(a), Zeroizing::new(b), elapsed);
        self.transition(ConnectionState::Connected);
        Ok(())
    }

    fn probe_started_runtime(
        &self,
        engine: &ManagedEngine,
        profile: &Profile,
        prefs: &Preferences,
        plan: &RuntimePlan,
        secret: &str,
    ) -> Result<u64> {
        #[cfg(not(test))]
        let certificate = None;
        #[cfg(test)]
        let certificate = self.probe_certificate.as_ref();
        probe(plan.probe_port, secret, &prefs.probe_url, certificate, Duration::from_secs(12)).map_err(|mut error| {
            self.log_start_diagnostic(&engine.diagnostic(plan));
            if profile.outbound["type"]=="vless" && profile.outbound["tls"]["reality"]["enabled"]==true && prefs.transport_engine=="sing-box" {
                error.message="Не прошла HTTPS-проверка VLESS REALITY через sing-box. Попробуйте ядро «Авто» или Xray; подробности доступны в журнале ядра.".into();
            }
            error
        })
    }

    fn install_runtime_monitor(
        &mut self,
        connection_monitor: crate::connection_monitor::Monitor,
        port: u16,
        plan: &RuntimePlan,
        api_secret: Zeroizing<String>,
        proxy_secret: Zeroizing<String>,
        elapsed: u64,
    ) {
        self.connection_monitor = Some(connection_monitor);
        self.api_port = port;
        self.probe_port = plan.probe_port;
        self.direct_probe_port = plan.direct_probe_port;
        self.api_secret = api_secret;
        self.proxy_secret = proxy_secret;
        self.probe_ms = Some(elapsed);
        let _ = self.store.log(
            "INFO",
            "Core",
            "core-start",
            "Started",
            &format!(
                "Verified network runtime ready (transport: {})",
                self.prefs.transport_engine
            ),
        );
        if self.prefs.effective_tun() {
            let _ = self.store.log(
                "INFO",
                "Service",
                "service-start",
                "SessionReady",
                "Windows service owns the TUN session; IPC monitoring enabled",
            );
        }
        self.metrics = None;
        self.metrics_error = None;
        let _ = self.store.log(
            "INFO",
            "Connection",
            "connected",
            "Connected",
            "Selected outbound HTTPS probe succeeded; runtime is ready",
        );
    }
    pub fn disconnect(&mut self) -> Result<Snapshot> {
        if self.engine.is_none() && self.proxy.is_none() && self.state == ConnectionState::Disconnected {
            return Ok(self.snapshot());
        }
        self.transition(ConnectionState::Disconnecting);
        self.stop_current_connection()?;
        self.transition(ConnectionState::Disconnected);
        Ok(self.snapshot())
    }

    fn stop_current_connection(&mut self) -> Result<()> {
        let mut failure = None;
        // Keep the recovery lease until Windows confirms restoration. A transient
        // WinINET failure must not strand the user on a stopped local proxy.
        if let Some(proxy) = self.proxy.as_mut() {
            for attempt in 0..4 {
                match proxy.restore() {
                    Ok(()) => {
                        failure = None;
                        break;
                    }
                    Err(e) if e.code == "ProxyOwnershipLost" => {
                        failure = Some(e);
                        break;
                    }
                    Err(e) => failure = Some(e),
                }
                if attempt < 3 {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            if failure
                .as_ref()
                .is_some_and(|e| e.code != "ProxyOwnershipLost")
            {
                match proxy.recover_now() {
                    Ok(()) => failure = None,
                    Err(e) => failure = Some(e),
                }
            }
            if failure.is_none()
                || failure
                    .as_ref()
                    .is_some_and(|e| e.code == "ProxyOwnershipLost")
            {
                self.proxy = None;
            }
        }
        if let Some(e) = failure.as_ref().filter(|e| e.code != "ProxyOwnershipLost") {
            // Keep the listening engine available while restoration is retried.
            let e = Error::new(&e.code, &e.stage, &e.message);
            self.transition(ConnectionState::Error);
            self.log_error(&e);
            return Err(e);
        }
        if let Some(engine) = self.engine.as_mut()
            && let Err(e) = engine.stop()
        {
            self.transition(ConnectionState::Error);
            self.log_error(&e);
            return Err(e);
        }
        if self.engine.is_some() {
            let _ = self.store.log(
                "INFO",
                "Core",
                "core-stop",
                "Stopped",
                "Owned network runtime stopped",
            );
            if self.prefs.effective_tun() {
                let _ = self.store.log(
                    "INFO",
                    "Service",
                    "service-stop",
                    "SessionReleased",
                    "Windows service confirmed session cleanup",
                );
            }
        }
        self.engine = None;
        self.recent_runtime_lines.clear();
        self.active = None;
        self.metrics = None;
        self.probe_ms = None;
        self.connection_monitor = None;
        self.metrics_error = None;
        self.error = None;
        if let Some(e) = failure {
            // Another proxy client's settings are deliberately preserved. This
            // is not a failed VPN disconnect and must not trigger reconnect.
            let _ = self
                .store
                .log("WARNING", "Connection", &e.stage, &e.code, &e.message);
        }
        Ok(())
    }
    pub fn set_profile_transport(
        &mut self,
        id: &str,
        value: Option<crate::transport_options::ProfileTransport>,
    ) -> Result<()> {
        self.store.ensure_profile_editable(id)?;
        let previous = self.store.profile(id)?;
        let mut next = previous.clone();
        next.transport_override = value;
        self.commit_profile_change(previous, next)
    }
    pub fn set_profile_json(&mut self, id: &str, json: &str) -> Result<()> {
        self.store.ensure_profile_editable(id)?;
        if json.len() > 65536 {
            return Err(Error::new(
                "ProfileLimit",
                "profile-json",
                "Конфигурация превышает 64 КиБ",
            ));
        }
        let outbound = serde_json::from_str(json).map_err(|_| {
            Error::new(
                "InvalidJson",
                "profile-json",
                "Некорректный JSON. Проверьте запятые, кавычки и скобки.",
            )
        })?;
        let previous = self.store.profile(id)?;
        let mut next = previous.clone();
        next.outbound_override = Some(outbound);
        self.commit_profile_change(previous, next)
    }
    fn commit_profile_change(&mut self, previous: Profile, next: Profile) -> Result<()> {
        let id = next.id.clone();
        next.validate()?;
        let prefs = self.store.preferences()?;
        let plan = RuntimePlan::new(
            &self.engine_path,
            &next,
            &prefs,
            self.api_port,
            "validation",
            "validation",
            [self.probe_port, self.direct_probe_port],
        )?;
        plan.validate(&self.engine_path)?;
        let active = self.active.as_ref().is_some_and(|p| p.id == id);
        if active {
            self.connect_with(next.clone(), &prefs)?;
        }
        if let Err(error) = self.store.save_profile_transport(&next) {
            if active {
                let _ = self.connect_with(previous, &prefs);
            }
            return Err(error);
        }
        let _ = self.store.log(
            "INFO",
            "Profile",
            "profile-transport",
            "TransportChanged",
            "Profile SNI / Host settings updated",
        );
        Ok(())
    }
    pub fn analysis_request(&self, pid: Option<u32>, path: String) -> Result<AnalysisRequest> {
        if path.len() > 32768 {
            return Err(Error::new(
                "InvalidProcess",
                "playground",
                "Invalid process path",
            ));
        }
        Ok(AnalysisRequest {
            reader: self.connection_monitor.as_ref().map(|m| m.reader.clone()),
            diagnostic: self
                .engine
                .as_ref()
                .map(ManagedEngine::recent_diagnostic)
                .unwrap_or_default(),
            pid,
            path,
        })
    }
    pub fn refresh_metrics(&mut self) -> Result<Snapshot> {
        if let Some(monitor) = &self.connection_monitor {
            monitor.reader.request();
            let (metrics, error) = monitor.reader.cached_metrics();
            if let Some(metrics) = metrics {
                self.metrics = Some(metrics);
            }
            self.metrics_error = error.as_ref().map(ErrorView::from);
        }
        Ok(self.snapshot())
    }
    pub fn add_subscription(
        &mut self,
        name: &str,
        url: &str,
        protected: bool,
        parsed: crate::imports::Parsed,
    ) -> Result<ImportReport> {
        let report = self.store.import_new_subscription(name, url, protected, parsed)?;
        self.log_subscription_import(&report);
        Ok(report)
    }
    pub fn apply_subscription(&mut self, id: &str, parsed: crate::imports::Parsed) -> Result<ImportReport> {
        let report = self.store.import(parsed, Some(id))?;
        self.log_subscription_import(&report);
        Ok(report)
    }
    fn log_subscription_import(&self, report: &ImportReport) {
        let _ = self.store.log(
            "INFO",
            "Subscriptions",
            "subscription-update",
            "Imported",
            &format!(
                "Imported {} profiles; {} incompatible entries",
                report.imported,
                report.issues.len()
            ),
        );
    }
    pub fn public_ip(&self) -> Result<String> {
        if self.engine.is_none() {
            return Err(Error::new(
                "NotConnected",
                "public-ip",
                "Connect before checking the routed public IP",
            ));
        }
        let proxy = reqwest::Proxy::all(format!("http://127.0.0.1:{}", self.probe_port))
            .map_err(|_| Error::new("ProxyError", "public-ip", "Invalid local endpoint"))?
            .basic_auth("netpulse", &self.proxy_secret);
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .proxy(proxy)
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| Error::new("TlsError", "public-ip", "Could not initialize TLS client"))?;
        let response = client.get("https://api.ipify.org").send().map_err(|_| {
            Error::new(
                "PublicIpFailed",
                "public-ip",
                "Public IP check failed through the active route",
            )
        })?;
        let mut text = String::new();
        response
            .take(128)
            .read_to_string(&mut text)
            .map_err(|e| Error::io("public-ip", e))?;
        text.trim()
            .parse::<std::net::IpAddr>()
            .map(|ip| ip.to_string())
            .map_err(|_| {
                Error::new(
                    "PublicIpInvalid",
                    "public-ip",
                    "Public IP service returned an invalid address",
                )
            })
    }
    pub fn local_proxy_uri(&self) -> Result<Zeroizing<String>> {
        if self.engine.is_none() {
            return Err(Error::new(
                "NotConnected",
                "proxy-copy",
                "Connect before copying the local proxy endpoint",
            ));
        }
        if self.prefs.system_proxy {
            return Ok(Zeroizing::new(format!(
                "http://127.0.0.1:{}",
                self.prefs.proxy_port
            )));
        }
        Ok(Zeroizing::new(format!(
            "http://netpulse:{}@127.0.0.1:{}",
            self.proxy_secret.as_str(),
            self.prefs.proxy_port
        )))
    }
}
/// Prepared under the controller lock, executed on a worker without that lock.
pub struct AnalysisRequest {
    reader: Option<crate::connection_monitor::Reader>,
    diagnostic: String,
    pid: Option<u32>,
    path: String,
}
impl AnalysisRequest {
    pub fn run(self) -> Result<crate::playground::Analysis> {
        let mut rows = Vec::new();
        let mut errors = Vec::new();
        let mut alive = true;
        if let Some(pid) = self.pid {
            let result = crate::playground::sockets(pid, &self.path)?;
            alive = result.0;
            rows = result.1;
        }
        // A collapsed EXE group has no single PID: inspect every live instance.
        if self.pid.is_none() && !self.path.is_empty() {
            let name=crate::app_rules::executable_name(&self.path);
            alive=false;
            for p in crate::playground::processes()?.into_iter().filter(|p|crate::app_rules::executable_name(&p.path)==name).take(128) {
                if let Ok((running,mut sockets))=crate::playground::sockets(p.pid,&p.path){alive|=running;rows.append(&mut sockets);}
                if rows.len()>=300{rows.truncate(300);break;}
            }
        }
        let mut truncated = rows.len() >= 300;
        let mut core_available = false;
        if let Some(reader) = self.reader {
            match reader.fresh() {
                Ok(sample) => {
                    core_available = true;
                    truncated |= sample.metrics.connections > sample.rows.len();
                    let mut core_rows = sample.rows.clone();
                    if let Some(pid) = self.pid {
                        core_rows.retain(|c| {
                            rows.iter()
                                .any(|os| os.network == c.network && os.local == c.local)
                        });
                        for c in &mut core_rows {
                            c.pid = Some(pid);
                            c.process = self.path.clone();
                        }
                    }
                    if self.pid.is_none() && !self.path.is_empty() {
                        let name=crate::app_rules::executable_name(&self.path);
                        core_rows.retain(|c|crate::app_rules::executable_name(&c.process)==name || rows.iter().any(|os|os.network==c.network&&os.local==c.local));
                    }
                    // A matched Windows socket and core row describe the same flow.
                    rows.retain(|os|!core_rows.iter().any(|c|os.network==c.network&&os.local==c.local));
                    rows.splice(0..0, core_rows);
                }
                Err(e) => errors.push(format!("{}: {}", e.code, e.message)),
            }
        }
        errors.extend(
            self.diagnostic
                .lines()
                .filter(|line| matches!(crate::runtime_log::level(line), "ERROR" | "WARNING"))
                .take(20)
                .map(str::to_owned),
        );
        rows.truncate(600);
        Ok(crate::playground::Analysis {
            connections: rows,
            process_alive: alive,
            errors,
            core_available,
            truncated,
        })
    }
}
fn prefs_network_equal(a: &Preferences, b: &Preferences) -> bool {
    a.tun == b.tun
        && a.system_proxy == b.system_proxy
        && a.route_mode == b.route_mode
        && a.process_paths() == b.process_paths()
        && a.bypass_domains == b.bypass_domains
        && a.proxy_port == b.proxy_port
        && a.dns == b.dns
        && a.dns_route == b.dns_route
        && a.mtu == b.mtu
        && a.network_preset == b.network_preset
        && a.fake_ip == b.fake_ip
        && a.routing_rules == b.routing_rules
        && a.sniff_excluded_apps == b.sniff_excluded_apps
        && a.sniffing == b.sniffing
        && a.fragmentation == b.fragmentation
        && a.multiplex == b.multiplex
        && a.transport_engine == b.transport_engine
        && a.probe_url == b.probe_url
}
#[derive(serde::Serialize)]
pub struct PublicIps {
    pub vpn: Option<String>,
    pub direct: Option<String>,
    pub vpn_location: Option<IpLocation>,
    pub direct_location: Option<IpLocation>,
    pub vpn_error: Option<Error>,
    pub direct_error: Option<Error>,
}
#[derive(serde::Serialize)]
pub struct IpLocation {
    country: Option<String>,
    region: Option<String>,
    city: Option<String>,
    timezone: Option<String>,
    organization: Option<String>,
    asn: Option<String>,
    accuracy_km: Option<u32>,
}

fn parse_ip_location(raw: &str) -> Option<(String, IpLocation)> {
    let response: serde_json::Value = serde_json::from_str(raw).ok()?;
    if response["error"] == true {
        return None;
    }
    let ip = response["ip"].as_str()?.parse::<std::net::IpAddr>().ok()?;
    let field = |key: &str| {
        let value = response[key].as_str()?.trim();
        (!value.is_empty() && value.len() <= 160 && !value.chars().any(char::is_control))
            .then(|| value.to_owned())
    };
    Some((ip.to_string(), IpLocation {
        country: field("country"),
        region: field("region"),
        city: field("city"),
        timezone: field("timezone"),
        organization: field("organization_name").filter(|name| !name.eq_ignore_ascii_case("unknown")),
        asn: response["asn"].as_u64().and_then(|asn| u32::try_from(asn).ok())
            .filter(|asn| *asn != 0 && *asn != 64512).map(|asn| format!("AS{asn}")),
        accuracy_km: response["accuracy"].as_u64().and_then(|km| u32::try_from(km).ok())
            .filter(|km| (1..=20000).contains(km)),
    }))
}

pub fn public_ips(route: crate::diagnostics::DiagnosticRoute, include_direct: bool) -> PublicIps {
    fn fetch(port: Option<u16>, password: &str) -> Result<(String, Option<IpLocation>)> {
        let mut builder = reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none());
        if let Some(port) = port {
            builder = builder.proxy(
                reqwest::Proxy::all(format!("http://127.0.0.1:{port}"))
                    .map_err(|_| Error::new("ProxyError", "public-ip", "Неверный endpoint"))?
                    .basic_auth("netpulse", password),
            );
        }
        let client = builder
            .build()
            .map_err(|_| Error::new("TlsError", "public-ip", "Не удалось создать TLS клиент"))?;
        if let Ok(response) = client.get("https://get.geojs.io/v1/ip/geo.json").timeout(Duration::from_secs(4)).send()
            && response.status().is_success()
        {
            const LIMIT: u64 = 8192;
            let mut raw = String::new();
            if response.take(LIMIT + 1).read_to_string(&mut raw).is_ok()
                && raw.len() as u64 <= LIMIT
                && let Some((ip, location)) = parse_ip_location(&raw)
            {
                return Ok((ip, Some(location)));
            }
        }
        let response = client
            .get("https://api.ipify.org")
            .send()
            .map_err(|_| {
                Error::new(
                    "PublicIpFailed",
                    "public-ip",
                    "Сервис IP не отвечает по выбранному маршруту",
                )
            })?;
        if !response.status().is_success() {
            return Err(Error::new(
                "PublicIpFailed",
                "public-ip",
                "Сервис IP вернул ошибку",
            ));
        }
        let mut text = String::new();
        response
            .take(128)
            .read_to_string(&mut text)
            .map_err(|e| Error::io("public-ip", e))?;
        text.trim()
            .parse::<std::net::IpAddr>()
            .map(|p| (p.to_string(), None))
            .map_err(|_| {
                Error::new(
                    "PublicIpInvalid",
                    "public-ip",
                    "Сервис вернул неверный IP адрес",
                )
            })
    }
    let (direct, vpn) = std::thread::scope(|scope| {
        let direct = include_direct.then(|| scope.spawn(|| fetch(route.direct_port, &route.password)));
        let vpn = route.vpn_port.map(|port| fetch(Some(port), &route.password));
        let direct = direct.map(|worker| worker.join().unwrap_or_else(|_| {
            Err(Error::new("PublicIpFailed", "public-ip", "Direct IP check failed"))
        }));
        (direct, vpn)
    });
    let split = |result| match result {
        Some(Ok((ip, location))) => (Some(ip), location, None),
        Some(Err(error)) => (None, None, Some(error)),
        None => (None, None, None),
    };
    let (vpn, vpn_location, vpn_error) = split(vpn);
    let (direct, direct_location, direct_error) = split(direct);
    PublicIps {
        vpn, direct, vpn_location, direct_location, vpn_error, direct_error,
    }
}
fn free_port() -> Result<u16> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")
        .map_err(|e| Error::io("api-port", e))?
        .local_addr()
        .map_err(|e| Error::io("api-port", e))?
        .port())
}
#[cfg(test)]
mod public_ip_tests {
    use super::*;

    #[test]
    fn location_uses_only_valid_ip_and_display_fields() {
        let response = r#"{"ip":"2001:db8::2","country":"Finland","city":"Helsinki","region":"Uusimaa","organization_name":"Example","asn":64500,"timezone":"Europe/Helsinki","accuracy":100,"latitude":"60.1"}"#;
        let (ip, location) = parse_ip_location(response).unwrap();
        assert_eq!(ip, "2001:db8::2");
        assert_eq!(location.city.as_deref(), Some("Helsinki"));
        assert_eq!(location.asn.as_deref(), Some("AS64500"));
        assert_eq!(location.accuracy_km, Some(100));
        assert!(serde_json::to_value(location).unwrap().get("latitude").is_none());
        assert!(parse_ip_location(r#"{"ip":"invalid","city":"Helsinki"}"#).is_none());
        assert!(parse_ip_location(r#"{"error":true,"ip":"203.0.113.1"}"#).is_none());
    }

    #[test]
    fn vpn_only_query_without_a_vpn_does_not_make_a_direct_request() {
        let result = public_ips(crate::diagnostics::DiagnosticRoute {
            direct_port: None, vpn_port: None, password: Zeroizing::new(String::new()), engine_pid: None
        }, false);
        assert!(result.vpn.is_none() && result.direct.is_none());
        assert!(result.vpn_error.is_none() && result.direct_error.is_none());
    }
}
pub fn client(timeout: Duration) -> Result<reqwest::blocking::Client> {
    cached_client(timeout,false)
}
/// Compression is limited to the official update endpoints. Subscription and
/// diagnostic clients retain their existing uncompressed, bounded payloads.
pub fn update_client(timeout:Duration)->Result<reqwest::blocking::Client>{cached_client(timeout,true)}
fn cached_client(timeout:Duration,gzip:bool)->Result<reqwest::blocking::Client>{
    // Keep each fixed-timeout client alive: dropping the last blocking client
    // can wait for an OS resolver/TLS task even after a request has timed out.
    // Idle pooling is disabled so a VPN switch always uses a fresh socket.
    use std::{collections::HashMap,sync::{Mutex,OnceLock}};
    static CLIENTS:OnceLock<Mutex<HashMap<(Duration,bool),reqwest::blocking::Client>>>=OnceLock::new();
    let clients=CLIENTS.get_or_init(||Mutex::new(HashMap::new()));
    if let Ok(saved)=clients.lock(){if let Some(client)=saved.get(&(timeout,gzip)){return Ok(client.clone());}}
    let client=reqwest::blocking::Client::builder()
        .no_proxy()
        .pool_max_idle_per_host(0)
        .gzip(gzip)
        .timeout(timeout)
        .connect_timeout(timeout.min(Duration::from_secs(5)))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() > 5 || attempt.url().scheme() != "https" {
                attempt.stop()
            } else {
                attempt.follow()
            }
        }))
        .build()
        .map_err(|_| {
            Error::new(
                "TlsError",
                "http-client",
                "Could not initialize Windows TLS client",
            )
        })?;
    let mut saved=clients.lock().map_err(|_|Error::new("HttpClientUnavailable","http-client","HTTP client cache unavailable"))?;
    Ok(saved.entry((timeout,gzip)).or_insert(client).clone())
}
pub(crate) fn probe(
    port: u16,
    password: &str,
    url: &str,
    certificate: Option<&reqwest::Certificate>,
    timeout: Duration,
) -> Result<u64> {
    let proxy = reqwest::Proxy::all(format!("http://127.0.0.1:{port}"))
        .map_err(|_| Error::new("ProxyError", "connection-probe", "Invalid local endpoint"))?
        .basic_auth("netpulse", password);
    let mut builder = reqwest::blocking::Client::builder()
        .no_proxy()
        .proxy(proxy)
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none());
    if let Some(cert) = certificate {
        builder = builder.add_root_certificate(cert.clone());
    }
    let client = builder.build().map_err(|_| {
        Error::new(
            "TlsError",
            "connection-probe",
            "Could not initialize Windows TLS client",
        )
    })?;
    let start = Instant::now();
    let response=client.get(url).send().map_err(|e|{
        Error::new(if e.is_timeout(){"ProbeTimeout"}else if e.is_connect(){"ProbeConnectionFailed"}else{"ProbeTlsOrTransportFailed"},"connection-probe","Не прошла HTTPS-проверка через выбранный сервер. Подробности TLS и транспорта доступны в журнале ядра.")})?;
    if !response.status().is_success() {
        return Err(Error::new(
            "ProbeHttpError",
            "connection-probe",
            format!("HTTPS probe returned HTTP {}", response.status().as_u16()),
        ));
    }
    Ok(start.elapsed().as_millis() as u64)
}
impl Drop for NetworkCore {
    fn drop(&mut self) {
        let _ = self.disconnect();
    }
}

#[cfg(all(test, windows))]
mod tests {
    #[test]
    fn only_official_update_clients_negotiate_compressed_responses() {
        use std::{io::{Read,Write},net::TcpListener};
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();let address=listener.local_addr().unwrap();
        let reader=std::thread::spawn(move ||{
            let mut requests=Vec::new();
            for _ in 0..2 {
                let (mut socket,_)=listener.accept().unwrap();socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();let mut request=Vec::new();let mut byte=[0];
                while !request.ends_with(b"\r\n\r\n"){assert!(request.len()<8192);socket.read_exact(&mut byte).unwrap();request.push(byte[0]);}
                requests.push(String::from_utf8(request).unwrap().to_ascii_lowercase());
                socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK").unwrap();
            }requests
        });
        for client in [super::client(Duration::from_secs(3)).unwrap(),super::update_client(Duration::from_secs(3)).unwrap()]{assert_eq!(client.get(format!("http://{address}/fixture")).send().unwrap().text().unwrap(),"OK");}
        let requests=reader.join().unwrap();assert!(!requests[0].contains("gzip"));assert!(requests[1].contains("accept-encoding: gzip"));
    }
    use super::*;
    use crate::engine::{self, Engine};
    use serde_json::json;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };
    fn path() -> PathBuf {
        std::env::var_os("NETPULSE_TEST_ENGINE")
            .map(PathBuf::from)
            .expect("Set NETPULSE_TEST_ENGINE to the pinned official executable")
    }
    fn upstream() -> (Engine, u16) {
        let port = free_port().unwrap();
        let config = json!({"log":{"disabled":true},"inbounds":[{"type":"mixed","listen":"127.0.0.1","listen_port":port,"users":[{"username":"fixture","password":"fixture-only"}]}],"outbounds":[{"type":"direct","tag":"direct"}]});
        Engine::validate(&path(), &config).unwrap();
        let mut e = Engine::spawn(&path(), &config, false).unwrap();
        for _ in 0..100 {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return (e, port);
            }
            assert!(e.alive().unwrap());
            std::thread::sleep(Duration::from_millis(30));
        }
        panic!("Owned upstream failed")
    }
    struct Origin {
        port: u16,
        stop: Arc<AtomicBool>,
        join: Option<std::thread::JoinHandle<()>>,
    }
    impl Origin {
        fn new() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            listener.set_nonblocking(true).unwrap();
            let identity = native_tls::Identity::from_pkcs12(
                include_bytes!("../tests/fixtures/owned-localhost.pfx"),
                "fixture-only",
            )
            .unwrap();
            let acceptor = native_tls::TlsAcceptor::new(identity).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let s = stop.clone();
            let join = std::thread::spawn(move || {
                while !s.load(Ordering::Relaxed) {
                    if let Ok((socket, _)) = listener.accept() {
                        socket.set_nonblocking(false).unwrap();
                        socket
                            .set_read_timeout(Some(Duration::from_secs(3)))
                            .unwrap();
                        if let Ok(mut tls) = acceptor.accept(socket) {
                            let mut bytes = [0u8; 8192];
                            if let Ok(n) = tls.read(&mut bytes) {
                                let request = String::from_utf8_lossy(&bytes[..n]);
                                if request.starts_with("GET /download") {
                                    let _=tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2097152\r\nConnection: close\r\n\r\n");
                                    for _ in 0..256 {
                                        if tls.write_all(&[7u8; 8192]).is_err() {
                                            break;
                                        }
                                    }
                                } else if request.starts_with("HEAD ") {
                                    let _=tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                                } else if request.starts_with("POST ") {
                                    let size = request
                                        .lines()
                                        .find_map(|line| {
                                            line.split_once(':')
                                                .filter(|(k, _)| {
                                                    k.eq_ignore_ascii_case("content-length")
                                                })
                                                .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                                        })
                                        .unwrap_or(0);
                                    let head = bytes[..n]
                                        .windows(4)
                                        .position(|v| v == b"\r\n\r\n")
                                        .map(|i| i + 4)
                                        .unwrap_or(n);
                                    let mut read = n - head;
                                    while read < size {
                                        match tls.read(&mut bytes) {
                                            Ok(0) | Err(_) => break,
                                            Ok(n) => read += n,
                                        }
                                    }
                                    let _=tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                                } else {
                                    let _=tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\nNETPULSE");
                                }
                                let _ = tls.flush();
                            }
                        }
                    } else {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            });
            Self {
                port,
                stop,
                join: Some(join),
            }
        }
    }
    impl Drop for Origin {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(t) = self.join.take() {
                let _ = t.join();
            }
        }
    }
    #[test]
    #[ignore = "Requires bundled Windows cores; uses owned loopback endpoints"]
    fn real_xhttp_grpc_and_hysteria2_carry_https() {
        let origin = Origin::new();
        let engine_path = path();
        let xray_path = engine_path.with_file_name("xray.exe");
        let ca = include_str!("../tests/fixtures/owned-ca.pem");
        let certificate: Vec<_> = include_str!("../tests/fixtures/owned-localhost-cert.pem").lines().collect();
        let key: Vec<_> = include_str!("../tests/fixtures/owned-localhost-key.pem").lines().collect();
        let uuid = "15bc786a-b01b-4a8a-962e-cb52e089e500";
        let private_key = "AAIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eH2A";
        let public_key = "B6N8vBQgk8i3VdwbEOhstCY3StFqqFPtC9_AsrhtHHw";
        let cover = free_port().unwrap();
        let xhttp = free_port().unwrap();
        let xhttp_packet_up = free_port().unwrap();
        let grpc = free_port().unwrap();
        let vless_inbound = |port, stream| {
            json!({"listen":"127.0.0.1","port":port,"protocol":"vless",
                "settings":{"clients":[{"id":uuid}],"decryption":"none"},"streamSettings":stream})
        };
        let reality = json!({"target":format!("127.0.0.1:{cover}"),"serverNames":["localhost"],
            "privateKey":private_key,"shortIds":["0123456789abcdef"]});
        let server_config = json!({"log":{"loglevel":"info"},"inbounds":[
            vless_inbound(cover,json!({"network":"tcp","security":"tls","tlsSettings":{
                "minVersion":"1.3","alpn":["h2"],"certificates":[{"certificate":certificate,"key":key}]}})),
            vless_inbound(xhttp,json!({"network":"xhttp","security":"reality","realitySettings":reality,
                "xhttpSettings":{"path":"/fixture","mode":"stream-up"}})),
            vless_inbound(xhttp_packet_up,json!({"network":"xhttp","security":"tls",
                "tlsSettings":{"alpn":["h2","http/1.1"],"certificates":[{"certificate":certificate,"key":key}]},
                "xhttpSettings":{"host":"localhost","path":"/fixture/upload/","mode":"packet-up",
                    "sessionIDPlacement":"header","sessionIDKey":"X-Upload-Token",
                    "seqPlacement":"query","seqKey":"chunk_id","uplinkHTTPMethod":"GET",
                    "uplinkDataPlacement":"header","uplinkDataKey":"X-Data","uplinkChunkSize":"1024-2048",
                    "xPaddingObfsMode":true,"xPaddingPlacement":"queryInHeader",
                    "xPaddingKey":"hash","xPaddingHeader":"X-Client-Version","xPaddingMethod":"tokenish",
                    "serverMaxHeaderBytes":262144}})),
            vless_inbound(grpc,json!({"network":"grpc","security":"reality","realitySettings":reality,
                "grpcSettings":{"serviceName":"fixture"}}))
        ],"outbounds":[{"protocol":"freedom","settings":{"finalRules":[
            {"ip":["127.0.0.1/32"],"port":origin.port.to_string(),"action":"allow"}
        ]}}]});
        let args = ["run", "-format", "json", "-c", "stdin:"];
        let mut server = Engine::spawn_arguments(&xray_path, &server_config, &args).unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        for port in [cover, xhttp, xhttp_packet_up, grpc] {
            while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
                assert!(server.alive().unwrap() && Instant::now() < deadline, "{}", server.diagnostic(&server_config));
                std::thread::sleep(Duration::from_millis(25));
            }
        }

        let hy2_port = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let hy2_config = json!({"log":{"level":"info"},"inbounds":[{"type":"hysteria2",
            "listen":"127.0.0.1","listen_port":hy2_port,"users":[{"password":"fixture-pass"}],
            "obfs":{"type":"salamander","password":"fixture-mask"},
            "tls":{"enabled":true,"alpn":["h3"],"certificate":certificate,"key":key}
        }],"outbounds":[{"type":"direct","tag":"direct"}],"route":{"rules":[
            {"ip_cidr":["127.0.0.1/32"],"port":origin.port,"action":"route","outbound":"direct"},
            {"action":"reject"}
        ]}});
        let mut hy2 = Engine::spawn(&engine_path, &hy2_config, false).unwrap();
        let reality = format!("security=reality&sni=localhost&fp=chrome&pbk={public_key}&sid=0123456789abcdef&spx=%2F");
        let xhttp_extra = "%7B%22xPaddingBytes%22%3A%22100-200%22%7D";
        let packet_up_extra = percent_encoding::utf8_percent_encode(
            include_str!("../tests/fixtures/xhttp-packet-up-extra.json"),
            percent_encoding::NON_ALPHANUMERIC,
        );
        let profiles = [
            ("XHTTP REALITY", format!("vless://{uuid}@127.0.0.1:{xhttp}?{reality}&type=xhttp&mode=stream-up&path=%2Ffixture&extra={xhttp_extra}"), true),
            ("XHTTP TLS packet-up", format!("vless://{uuid}@127.0.0.1:{xhttp_packet_up}?security=tls&sni=localhost&fp=chrome&type=xhttp&mode=packet-up&path=%2Ffixture%2Fupload%2F&host=localhost&alpn=h2%2Chttp%2F1.1&encryption=none&extra={packet_up_extra}"), true),
            ("gRPC REALITY", format!("vless://{uuid}@127.0.0.1:{grpc}?{reality}&type=grpc&mode=multi&serviceName=fixture&authority=localhost"), true),
            ("Hysteria2", format!("hy2://fixture-pass@127.0.0.1:{hy2_port}?sni=localhost&alpn=h3&obfs=salamander&obfs-password=fixture-mask&insecure=0"), false),
        ];
        let url = format!("https://127.0.0.1:{}/download", origin.port);
        let root = reqwest::Certificate::from_pem(ca.as_bytes()).unwrap();
        for (name, uri, requires_bridge) in profiles {
            let profile = crate::imports::parse_uri(&uri).unwrap_or_else(|e| panic!("{name}: {e}"));
            let prefs = Preferences { proxy_port: free_port().unwrap(), ..Preferences::default() };
            let secret = "owned-proxy-password";
            let mut plan = RuntimePlan::new(
                &engine_path, &profile, &prefs, free_port().unwrap(), "owned-api-password", secret,
                [free_port().unwrap(), free_port().unwrap()],
            ).unwrap();
            assert_eq!(plan.bridge.is_some(), requires_bridge, "{name}");
            if !requires_bridge {
                plan.config["outbounds"][0]["tls"]["certificate"] = json!(ca.lines().collect::<Vec<_>>());
            } else if profile.outbound["tls"]["reality"].is_null() {
                plan.bridge.as_mut().unwrap()["outbounds"][0]["streamSettings"]["tlsSettings"]["certificates"] =
                    json!([{"certificate":ca.lines().collect::<Vec<_>>(),"usage":"verify"}]);
            }
            plan.validate(&engine_path).unwrap();
            let mut runtime = plan.start(&engine_path).unwrap();
            let proxy = reqwest::Proxy::all(format!("http://127.0.0.1:{}", plan.probe_port))
                .unwrap().basic_auth("netpulse", secret);
            let client = reqwest::blocking::Client::builder().no_proxy().proxy(proxy)
                .timeout(Duration::from_secs(12)).add_root_certificate(root.clone()).build().unwrap();
            let body = client.get(&url).send().and_then(|r| r.error_for_status()).and_then(|r| r.bytes())
                .unwrap_or_else(|e| panic!("{name}: {e}\nclient: {}\nserver: {}", runtime.diagnostic(&plan),
                    if requires_bridge { server.diagnostic(&server_config) } else { hy2.diagnostic(&hy2_config) }));
            assert_eq!(body.len(), 2 * 1024 * 1024, "{name}");
            assert!(body.iter().all(|&byte| byte == 7), "{name}");
            println!("{name}: 2 MiB through an authenticated NetPulse proxy");
            runtime.stop().unwrap();
        }
        hy2.stop().unwrap();
        server.stop().unwrap();
    }
    #[test]
    fn owned_https_speed_caps_upload_and_cancel() {
        use crate::diagnostics::{DiagnosticRoute, SpeedRequest, speed};
        let origin = Origin::new();
        let request = SpeedRequest {
            mode: "direct".into(),
            download_url: format!("https://127.0.0.1:{}/download", origin.port),
            upload_url: Some(format!("https://127.0.0.1:{}/upload", origin.port)),
            upload_endpoint_confirmed: true,
            duration_seconds: 2,
            max_payload_mib: 1,
        };
        let route = DiagnosticRoute {
            direct_port: None,
            vpn_port: None,
            password: Zeroizing::new(String::new()),
            engine_pid: None,
        };
        let result = speed(
            &request,
            &route,
            "direct",
            128 * 1024,
            &AtomicBool::new(false),
        );
        assert!(result.error.is_none(), "{:?}", result.error);
        assert_eq!(result.download_bytes, 64 * 1024);
        assert_eq!(result.upload_bytes, 64 * 1024);
        assert!(result.download_mbps.is_some_and(|v| v > 0.0));
        assert!(result.upload_mbps.is_some_and(|v| v > 0.0));
        assert!(result.idle_https_ms.is_some());
        let result = speed(
            &request,
            &route,
            "direct",
            128 * 1024,
            &AtomicBool::new(true),
        );
        assert!(result.cancelled);
        assert!(result.download_mbps.is_none());
        assert_eq!(result.download_bytes, 0);
    }
    #[test]
    #[ignore = "Requires pinned sing-box; owned loopback fixtures only"]
    fn real_connection_switch_rollback_metrics_and_cleanup() {
        engine::verify_engine(&path()).unwrap();
        let origin = Origin::new();
        let (_first, first_port) = upstream();
        let (_second, second_port) = upstream();
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("test.db")).unwrap();
        let prefs = Preferences {
            proxy_port: free_port().unwrap(),
            probe_url: format!("https://127.0.0.1:{}/", origin.port),
            ..Preferences::default()
        };
        store.save_preferences(&prefs).unwrap();
        let bad_port = free_port().unwrap();
        let text = format!(
            "socks5://fixture:fixture-only@127.0.0.1:{first_port}#First\nsocks5://fixture:fixture-only@127.0.0.1:{second_port}#Second\nsocks5://fixture:fixture-only@127.0.0.1:{bad_port}#Unavailable"
        );
        store
            .import(crate::imports::parse(&text).unwrap(), None)
            .unwrap();
        let profiles = store.profiles().unwrap();
        let mut core = NetworkCore::new(store, path()).unwrap();
        core.probe_certificate = Some(
            reqwest::Certificate::from_pem(include_bytes!("../tests/fixtures/owned-ca.pem"))
                .unwrap(),
        );
        let a = core.connect(&profiles[0].id).unwrap();
        assert_eq!(a.state, ConnectionState::Connected);
        let first_pid = a.engine_pid.unwrap();
        let active_latency = crate::diagnostics::latency_on_route(
            core.store.profile(&profiles[0].id).unwrap(),
            core.store.preferences().unwrap(),
            path(),
            "proxy_https_rtt",
            &AtomicBool::new(false),
            Some(&core.diagnostic_route()),
        );
        assert_eq!(active_latency.successes, 2, "{:?}", active_latency.error);
        assert_eq!(core.snapshot().engine_pid, Some(first_pid));
        let mut draft = core.store.preferences().unwrap();
        draft.proxy_port = free_port().unwrap();
        core.store.test_read_only(true);
        assert!(core.apply_preferences(draft.clone()).is_err());
        core.store.test_read_only(false);
        assert_eq!(
            core.store.preferences().unwrap().proxy_port,
            prefs.proxy_port
        );
        assert_eq!(core.snapshot().active.unwrap().id, profiles[0].id);
        // A rejected settings transaction must restore the previous working runtime.
        assert!(core.snapshot().engine_pid.is_some());
        assert!(std::net::TcpStream::connect(("127.0.0.1", draft.proxy_port)).is_err());
        let endpoint = core.local_proxy_uri().unwrap();
        let user_client = reqwest::blocking::Client::builder()
            .no_proxy()
            .proxy(reqwest::Proxy::all(endpoint.as_str()).unwrap())
            .add_root_certificate(
                reqwest::Certificate::from_pem(include_bytes!("../tests/fixtures/owned-ca.pem"))
                    .unwrap(),
            )
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        assert_eq!(
            user_client
                .get(&prefs.probe_url)
                .send()
                .unwrap()
                .text()
                .unwrap(),
            "NETPULSE"
        );
        core.select_profile(&profiles[1].id).unwrap();
        let b = core.snapshot();
        assert_eq!(b.active.unwrap().id, profiles[1].id);
        assert_ne!(b.engine_pid.unwrap(), first_pid);
        assert!(core.select_profile(&profiles[2].id).is_err());
        let rolled = core.snapshot();
        assert_eq!(
            rolled.engine_pid, b.engine_pid,
            "failed preflight must preserve the current runtime and its connections"
        );
        assert_eq!(rolled.state, ConnectionState::Connected);
        assert_eq!(rolled.active.unwrap().id, profiles[1].id);
        assert_eq!(core.store.preferences().unwrap().selected_profile.as_deref(),Some(profiles[1].id.as_str()));
        let until = Instant::now() + Duration::from_secs(3);
        let metrics = loop {
            if let Some(metrics) = core.refresh_metrics().unwrap().metrics {
                break metrics;
            }
            assert!(Instant::now() < until, "background metrics did not arrive");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(metrics.download_total > 0);
        assert!(metrics.upload_total > 0);
        let current_pid=core.snapshot().engine_pid;
        let mut sniff=core.store.preferences().unwrap();
        sniff.sniffing.enabled=!sniff.sniffing.enabled;
        sniff.sniff_excluded_apps=vec!["browser.exe".into()];
        core.apply_preferences(sniff).unwrap();
        assert_eq!(core.snapshot().engine_pid,current_pid,"Sniffing without TUN must not restart the runtime");
        let occupied=std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut port_conflict=core.store.preferences().unwrap();port_conflict.proxy_port=occupied.local_addr().unwrap().port();
        assert_eq!(core.apply_preferences(port_conflict).unwrap_err().code,"ProxyPortInUse");
        assert_eq!(core.snapshot().engine_pid,current_pid,"Port conflicts must preserve the runtime");
        // Switch both official transports repeatedly on the owned SOCKS/TLS
        // fixture. Every successful selection must still carry a real request.
        for transport in ["xray","sing-box","auto","xray","sing-box"] {
            let mut choice=core.store.preferences().unwrap();choice.transport_engine=transport.into();
            core.apply_preferences(choice).unwrap();
            assert_eq!(core.snapshot().state,ConnectionState::Connected);
            assert_eq!(core.store.preferences().unwrap().transport_engine,transport);
            let endpoint=core.local_proxy_uri().unwrap();
            let client=reqwest::blocking::Client::builder().no_proxy()
                .proxy(reqwest::Proxy::all(endpoint.as_str()).unwrap())
                .add_root_certificate(reqwest::Certificate::from_pem(include_bytes!("../tests/fixtures/owned-ca.pem")).unwrap())
                .timeout(Duration::from_secs(5)).build().unwrap();
            assert_eq!(client.get(&prefs.probe_url).send().unwrap().text().unwrap(),"NETPULSE");
        }
        let _=core.snapshot();
        assert!(core.store.logs().unwrap().iter().any(|e|e.subsystem=="Core"&&e.code=="RuntimeOutput"&&e.level=="INFO"&&e.message.contains("connection")),"Core tab must receive real INFO runtime output");
        let before=core.store.preferences().unwrap();
        let mut rejected=before.clone();rejected.transport_engine="xray".into();
        core.store.test_read_only(true);assert!(core.apply_preferences(rejected).is_err());core.store.test_read_only(false);
        assert_eq!(core.store.preferences().unwrap(),before);assert_eq!(core.snapshot().state,ConnectionState::Connected);
        let saved = core.store.backup().unwrap();
        core.disconnect().unwrap();
        assert!(std::net::TcpStream::connect(("127.0.0.1", prefs.proxy_port)).is_err());
        core.store.clear_all().unwrap();
        core.store.restore(&saved).unwrap();
        assert_eq!(core.store.profiles().unwrap().len(), 3);
        assert_eq!(
            core.store.preferences().unwrap().proxy_port,
            prefs.proxy_port
        );
        core.connect(&profiles[0].id).unwrap();
        core.engine.as_mut().unwrap().stop().unwrap();
        let crashed = core.refresh_metrics().unwrap();
        assert_eq!(crashed.state, ConnectionState::Error);
        assert!(crashed.engine_pid.is_none());
        assert_eq!(crashed.error.unwrap().code, "EngineExited");
    }
    #[test]
    #[ignore = "Requires pinned sing-box; validates configurations without applying routes"]
    fn real_engine_accepts_all_supported_protocols_and_route_modes() {
        let key =
            base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, [1u8; 32]);
        let uris=vec!["socks5://user:pass@example.org:1080".into(),"https://user:pass@example.org:443".into(),"trojan://pass@example.org:443?type=ws&path=%2Fproxy".into(),"hy2://pass@example.org:443?obfs=salamander&obfs-password=test".into(),"ss://YWVzLTEyOC1nY206cGFzcw@example.org:443".into(),format!("vless://15bc786a-b01b-4a8a-962e-cb52e089e500@example.org:443?security=reality&pbk={key}&sid=abcd&flow=xtls-rprx-vision"),"vless://15bc786a-b01b-4a8a-962e-cb52e089e500@example.org:443?type=grpc&serviceName=test".into()];
        let mut uris = uris;
        let fm = percent_encoding::utf8_percent_encode(
            r#"{"quicParams":{"debug":false,"congestion":"bbr"}}"#,
            percent_encoding::NON_ALPHANUMERIC,
        );
        uris.push(format!(
            "hysteria2://fixture@example.org:443/?sni=example.org&fm={fm}"
        ));
        uris.push("hy2://fixture@example.org:443,2000-2100/?obfs=gecko&obfs-password=fixture".into());
        uris.push(format!("vless://15bc786a-b01b-4a8a-962e-cb52e089e500@example.org:443?encryption=none&type=grpc&serviceName=fixture_grpc&mode=gun&security=reality&sni=example.org&fp=firefox&pbk={key}&sid=0123456789abcdef"));
        for uri in uris {
            let p = crate::imports::parse_uri(&uri).unwrap();
            for mode in [
                crate::model::RouteMode::Global,
                crate::model::RouteMode::Direct,
                crate::model::RouteMode::Whitelist,
                crate::model::RouteMode::Blacklist,
            ] {
                let prefs = Preferences {
                    tun: matches!(
                        mode,
                        crate::model::RouteMode::Whitelist | crate::model::RouteMode::Blacklist
                    ),
                    route_mode: mode,
                    whitelist: vec![r"C:\Apps\Telegram.exe".into()],
                    blacklist: vec![r"C:\Apps\Telegram.exe".into()],
                    ..Preferences::default()
                };
                let c = engine::configuration(
                    &p,
                    &prefs,
                    free_port().unwrap(),
                    "api-secret",
                    "proxy-secret",
                )
                .unwrap();
                Engine::validate(&path(), &c).unwrap();
            }
        }
    }
    #[test]
    #[ignore = "Requires bundled sing-box; checks only, no system changes"]
    fn real_engine_accepts_dns_routes_mtu_and_shared_app_rules() {
        use crate::model::{Dns, RouteMode};
        let profile = crate::imports::parse_uri("socks5://fixture:pass@example.org:1080").unwrap();
        for dns in [
            Dns::Udp {
                server: "1.1.1.1".into(),
            },
            Dns::Tls {
                server: "dns.example.org".into(),
            },
            Dns::Https {
                server: "dns.example.org".into(),
                path: "/dns-query".into(),
            },
        ] {
            for dns_route in ["direct", "vpn"] {
                for route_mode in [
                    RouteMode::Global,
                    RouteMode::Whitelist,
                    RouteMode::Blacklist,
                ] {
                    let p = Preferences {
                        dns: dns.clone(),
                        dns_route: dns_route.into(),
                        mtu: 1400,
                        route_mode,
                        tun: true,
                        applications: vec![r"C:\Apps\fixture.exe".into()],
                        applications_migrated: true,
                        ..Preferences::default()
                    };
                    let c =
                        engine::configuration(&profile, &p, free_port().unwrap(), "api", "proxy")
                            .unwrap();
                    Engine::validate(&path(), &c).unwrap();
                }
            }
        }
    }
    #[test]
    fn ipc_timeout_preserves_connection_until_stop_is_confirmed() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        let mut core = NetworkCore::new(store, dir.path().join("sing-box.exe")).unwrap();
        core.active = Some(crate::imports::parse_uri("socks5://127.0.0.1:1080#Fixture").unwrap());
        core.engine = Some(ManagedEngine::FaultFixture {
            monitor_error: true,
            stop_error: true,
        });
        core.state = ConnectionState::Connected;
        for _ in 0..3 {
            let snapshot = core.snapshot();
            assert_eq!(snapshot.engine_pid, Some(12345));
            assert_eq!(snapshot.state, ConnectionState::Connected);
            assert!(snapshot.active.is_some());
        }
        assert!(core.disconnect().is_err());
        assert_eq!(core.snapshot().engine_pid, Some(12345));
        if let Some(ManagedEngine::FaultFixture {
            monitor_error,
            stop_error,
        }) = core.engine.as_mut()
        {
            *monitor_error = false;
            *stop_error = false;
        }
        assert_eq!(
            core.disconnect().unwrap().state,
            ConnectionState::Disconnected
        );
        assert!(core.snapshot().engine_pid.is_none());
    }
    #[test]
    fn command_panic_does_not_poison_core_and_disconnect_still_works() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        let mut core = NetworkCore::new(store, dir.path().join("sing-box.exe")).unwrap();
        core.active = Some(crate::imports::parse_uri("socks5://127.0.0.1:1080#Fixture").unwrap());
        core.engine = Some(ManagedEngine::FaultFixture {
            monitor_error: false,
            stop_error: false,
        });
        core.state = ConnectionState::Connected;
        let mutex = std::sync::Mutex::new(core);
        {
            let mut core = mutex.lock().unwrap();
            let error = core
                .guarded::<()>(|_| panic!("owned panic fixture"))
                .unwrap_err();
            assert_eq!(error.code, "CoreOperationFailed");
        }
        assert!(!mutex.is_poisoned());
        let mut core = mutex.lock().unwrap();
        assert!(core.snapshot().engine_pid.is_none());
        assert_eq!(
            core.disconnect().unwrap().state,
            ConnectionState::Disconnected
        );
    }
    #[test]
    fn engine_and_profile_selection_failures_keep_current_runtime_and_preferences() {
        let dir=tempfile::tempdir().unwrap();
        let mut store=Store::open(&dir.path().join("state.db")).unwrap();
        store.import(crate::imports::parse("socks5://127.0.0.1:1080#First\nsocks5://127.0.0.1:1081#Second").unwrap(),None).unwrap();
        let profiles=store.profiles().unwrap();
        let mut core=NetworkCore::new(store,dir.path().join("missing-sing-box.exe")).unwrap();
        core.select_profile(&profiles[0].id).unwrap();
        let mut offline=core.store.preferences().unwrap();offline.transport_engine="xray".into();
        core.apply_preferences(offline).unwrap();
        assert_eq!(core.store.preferences().unwrap().transport_engine,"xray");
        core.active=Some(core.store.profile(&profiles[0].id).unwrap());
        core.engine=Some(ManagedEngine::FaultFixture{monitor_error:false,stop_error:false});
        core.state=ConnectionState::Connected;
        let before=core.store.preferences().unwrap();
        let mut change=before.clone();change.transport_engine="sing-box".into();
        assert!(core.apply_preferences(change).is_err());
        assert_eq!(core.store.preferences().unwrap(),before);
        assert_eq!(core.snapshot().engine_pid,Some(12345));
        assert_eq!(core.snapshot().state,ConnectionState::Connected);
        assert!(core.select_profile(&profiles[1].id).is_err());
        assert_eq!(core.store.preferences().unwrap().selected_profile,before.selected_profile);
        assert_eq!(core.snapshot().active.unwrap().id,profiles[0].id);
        let mut invalid=before.clone();invalid.transport_engine="broken".into();assert!(core.apply_preferences(invalid).is_err());
        assert_eq!(core.store.preferences().unwrap(),before);
        core.select_profile(&profiles[0].id).unwrap();assert_eq!(core.snapshot().engine_pid,Some(12345));
    }
    #[test]
    #[ignore = "Requires bundled sing-box; owned HTTPS keepalive fixtures only"]
    fn latency_get_head_double_and_keepalive_use_real_requests() {
        use std::sync::atomic::AtomicUsize;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let identity = native_tls::Identity::from_pkcs12(
            include_bytes!("../tests/fixtures/owned-localhost.pfx"),
            "fixture-only",
        )
        .unwrap();
        let acceptor = native_tls::TlsAcceptor::new(identity).unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let server = {
            let connections = connections.clone();
            let requests = requests.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    if let Ok((socket, _)) = listener.accept() {
                        let acceptor = acceptor.clone();
                        let connections = connections.clone();
                        let requests = requests.clone();
                        std::thread::spawn(move || {
                            socket.set_nonblocking(false).unwrap();
                            socket
                                .set_read_timeout(Some(Duration::from_secs(2)))
                                .unwrap();
                            if let Ok(mut stream) = acceptor.accept(socket) {
                                connections.fetch_add(1, Ordering::SeqCst);
                                loop {
                                    let mut header = Vec::new();
                                    let mut chunk = [0u8; 2048];
                                    while !header.ends_with(b"\r\n\r\n") {
                                        match stream.read(&mut chunk) {
                                            Ok(0) | Err(_) => return,
                                            Ok(n) => header.extend_from_slice(&chunk[..n]),
                                        }
                                        if header.len() > 16384 {
                                            return;
                                        }
                                    }
                                    requests.lock().unwrap().push(
                                        String::from_utf8_lossy(&header)
                                            .split_whitespace()
                                            .next()
                                            .unwrap()
                                            .to_owned(),
                                    );
                                    if stream.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n").is_err(){return;}
                                }
                            }
                        });
                    } else {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            })
        };
        let (_upstream, upstream_port) = upstream();
        let profile = crate::imports::parse_uri(&format!(
            "socks5://fixture:fixture-only@127.0.0.1:{upstream_port}#OwnedProxy"
        ))
        .unwrap();
        for method in ["proxy_https_rtt", "proxy_https_head_rtt"] {
            for mode in ["double", "keepalive"] {
                let before = connections.load(Ordering::SeqCst);
                let request_count = requests.lock().unwrap().len();
                let prefs = Preferences {
                    probe_url: format!("https://127.0.0.1:{port}/"),
                    ping_proxy_mode: mode.into(),
                    ..Preferences::default()
                };
                let result = crate::diagnostics::latency(
                    profile.clone(),
                    prefs,
                    path(),
                    method,
                    &AtomicBool::new(false),
                );
                assert_eq!(result.successes, 2, "{:?}", result.error);
                assert!(result.min_ms.is_some());
                assert_eq!(
                    connections.load(Ordering::SeqCst) - before,
                    if mode == "keepalive" { 1 } else { 2 }
                );
                let measured = requests.lock().unwrap();
                assert_eq!(measured.len() - request_count, 2);
                assert!(measured[request_count..].iter().all(|m| m
                    == if method == "proxy_https_head_rtt" {
                        "HEAD"
                    } else {
                        "GET"
                    }));
            }
        }
        stop.store(true, Ordering::SeqCst);
        server.join().unwrap();
    }
}

/// Downloads and parses outside the connection mutex; callers commit atomically.
pub fn fetch_subscription(url: &str) -> Result<crate::imports::Parsed> {
    let parsed_url = url::Url::parse(url).map_err(|_| {
        Error::new(
            "InvalidSubscription",
            "subscription-download",
            "Invalid HTTPS subscription",
        )
    })?;
    if parsed_url.scheme() != "https"
        || parsed_url.host_str().is_none()
        || !parsed_url.username().is_empty()
        || parsed_url.password().is_some()
    {
        return Err(Error::new(
            "InvalidSubscription",
            "subscription-download",
            "Subscription requires HTTPS without userinfo",
        ));
    }
    let c = client(Duration::from_secs(20))?;
    let response = c
        .get(url)
        .header("User-Agent", "NetPulse/3.0")
        .send()
        .map_err(|_| {
            Error::new(
                "SubscriptionDownloadFailed",
                "subscription-download",
                "Subscription HTTPS request failed; verify address, certificate and connectivity",
            )
        })?;
    if !response.status().is_success() {
        return Err(Error::new(
            "SubscriptionHttpError",
            "subscription-download",
            format!(
                "Subscription server returned HTTP {}",
                response.status().as_u16()
            ),
        ));
    }
    if response.url().scheme() != "https" {
        return Err(Error::new(
            "InsecureRedirect",
            "subscription-download",
            "Subscription redirected away from HTTPS",
        ));
    }
    let usage = response
        .headers()
        .get("subscription-userinfo")
        .and_then(|h| h.to_str().ok())
        .and_then(crate::store::SubscriptionUsage::parse);
    let mut bytes = Zeroizing::new(Vec::new());
    response
        .take(crate::imports::MAX_IMPORT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| Error::io("subscription-download", e))?;
    if bytes.len() > crate::imports::MAX_IMPORT {
        return Err(Error::new(
            "ImportLimit",
            "subscription-download",
            "Subscription exceeds 8 MiB",
        ));
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| {
        Error::new(
            "ImportError",
            "subscription-parse",
            "Subscription must be UTF-8",
        )
    })?;
    let mut parsed = crate::imports::parse(text)?;
    parsed.usage = usage;
    Ok(parsed)
}
