use std::{
    collections::BTreeSet,
    fs,
    io::{BufRead, BufReader, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream},
    path::PathBuf,
    process::{Child, ExitStatus, Stdio},
    sync::{Arc, Mutex, TryLockError, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use std::{io::Read, process::ChildStdin};

#[cfg(windows)]
use std::process::Command;

#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};

use crate::process_recovery::{
    SERVICE_GUARD_ARGUMENT, SERVICE_GUARD_FREE_PORT_ARGUMENT, SERVICE_GUARD_HOME_ARGUMENT,
};
#[cfg(windows)]
use crate::runtime::WindowsProcessGuard;
#[cfg(unix)]
use crate::runtime::process_tree_alive;
use crate::{
    AppError, AppResult, ApplicationPaths,
    balance::{
        BALANCE_OVERLAY_ENV, BalanceBridgeEndpoint, BalanceLaunchPlan, prepare_balance_launch,
    },
    child_process::{configure_process_group, new_command},
    log_file::{BoundedLog, SERVER_LOG_MAX_BYTES},
    paths::atomic_write,
    pet::{PetBridgeEndpoint, PetListener, PetService, PetSnapshot},
    process_recovery::recover_owned_services,
    profile_check::{check_credentials, credential_check_failed},
    runtime::terminate_tree,
};

const READY_TIMEOUT: Duration = Duration::from_secs(60);
const STARTUP_DIAGNOSTIC_GRACE: Duration = Duration::from_millis(100);
const STOP_TIMEOUT: Duration = Duration::from_secs(8);
const PORT_RELEASE_TIMEOUT: Duration = Duration::from_secs(5);
const OUTPUT_JOIN_TIMEOUT: Duration = Duration::from_secs(2);
const GUARD_LOG_MAX_BYTES: u64 = 256 * 1024;
#[cfg(any(unix, windows))]
const SERVICE_GUARD_KILL_DELAY: Duration = Duration::from_secs(3);

/// The guard runs before Tauri installs logging. Its pipe can already be
/// disconnected during shutdown, so neither diagnostics nor the panic hook
/// may use the panicking stderr print macros.
struct GuardDiagnostics {
    log: Mutex<Option<BoundedLog>>,
}

impl GuardDiagnostics {
    fn new(paths: &ApplicationPaths) -> Self {
        Self {
            log: Mutex::new(
                BoundedLog::open(
                    &paths.app_home.join("service-guard.log"),
                    GUARD_LOG_MAX_BYTES,
                )
                .ok(),
            ),
        }
    }

    #[cfg(test)]
    fn without_file() -> Self {
        Self {
            log: Mutex::new(None),
        }
    }

    fn report(&self, message: &str) {
        let line = self.record(message);
        write_guard_message(std::io::stderr().lock(), &line);
    }

    #[cfg(test)]
    fn report_to(&self, writer: impl Write, message: &str) {
        let line = self.record(message);
        write_guard_message(writer, &line);
    }

    fn record(&self, message: &str) -> String {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let line = format!(
            "[DSH guard][unix_ms={timestamp}][pid={}] {message}",
            std::process::id()
        );
        // Write the private log first, without waiting on another reporter or
        // recursively taking its lock if a panic happened during logging.
        let log = match self.log.try_lock() {
            Ok(log) => Some(log),
            Err(TryLockError::Poisoned(error)) => Some(error.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        };
        if let Some(mut log) = log
            && let Some(log) = log.as_mut()
        {
            let _ = log.write_line(&line);
        }
        line
    }

    fn install_panic_hook(self: &Arc<Self>) {
        let diagnostics = Arc::clone(self);
        std::panic::set_hook(Box::new(move |info| {
            // Payloads may contain user values. Record only known categories
            // and the source location, never arbitrary panic text.
            let text = info
                .payload()
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| info.payload().downcast_ref::<&str>().copied())
                .unwrap_or_default();
            let category = if text.contains("failed printing to stderr") {
                "stderr-write-failed"
            } else if text.contains("Windows process guard poisoned") {
                "process-guard-lock-poisoned"
            } else {
                "other"
            };
            if let Some(location) = info.location() {
                diagnostics.report(&format!(
                    "panic: category={category}; location={}:{}",
                    location.file(),
                    location.line()
                ));
            } else {
                diagnostics.report(&format!("panic: category={category}"));
            }
        }));
    }
}

fn write_guard_message(mut writer: impl Write, message: &str) {
    let _ = writeln!(writer, "{message}");
}

#[derive(Debug)]
pub struct ServerManager {
    paths: ApplicationPaths,
    child: Option<Child>,
    output_thread: Option<JoinHandle<()>>,
    diagnostic_log: Option<Arc<Mutex<BoundedLog>>>,
    exit_recorded: bool,
    web_url: Option<String>,
    guard_stdin: Option<ChildStdin>,
    balance_endpoint: Option<BalanceBridgeEndpoint>,
    pet: PetService,
    pet_endpoint: Option<PetBridgeEndpoint>,
    #[cfg(unix)]
    shutdown_pid: Option<u32>,
    #[cfg(windows)]
    job: Option<WindowsProcessGuard>,
}

#[derive(Default)]
struct StartupDiagnostics {
    address_in_use: bool,
    incompatible_plugins: BTreeSet<String>,
    inactive_packages: BTreeSet<String>,
    optional_activation_report: bool,
    repairable_projection_cache: bool,
    credential_permissions: Option<AppError>,
}

impl StartupDiagnostics {
    fn observe(&mut self, line: &str) {
        self.address_in_use |= line.contains("EADDRINUSE");
        if let Some(package) = incompatible_loader_package(line) {
            self.incompatible_plugins.insert(package.clone());
            self.inactive_packages.insert(package);
        }
        self.optional_activation_report |=
            line.starts_with("dsh: warning: ") && line.ends_with(" did not activate");
        if self.optional_activation_report
            && let Some(package) = inactive_startup_package(line)
        {
            self.inactive_packages.insert(package.to_owned());
        }
        self.repairable_projection_cache |= projection_cache_schema_failure(line);
        if let Some(error) = credential_permissions_error(line) {
            self.credential_permissions = Some(error);
        }
    }

    fn verify_marketplace_packages(&self, packages: &[String]) -> AppResult<()> {
        let inactive = packages
            .iter()
            .filter(|package| self.inactive_packages.contains(*package))
            .map(String::as_str)
            .collect::<Vec<_>>();
        if inactive.is_empty() {
            return Ok(());
        }
        let names = inactive.join(", ");
        Err(AppError::new("marketPluginActivationFailed")
            .value("plugins", &names)
            .detail(names))
    }
}

impl ServerManager {
    pub fn new(paths: ApplicationPaths) -> Self {
        Self {
            paths,
            child: None,
            output_thread: None,
            diagnostic_log: None,
            exit_recorded: false,
            web_url: None,
            guard_stdin: None,
            balance_endpoint: None,
            pet: PetService::default(),
            pet_endpoint: None,
            #[cfg(unix)]
            shutdown_pid: None,
            #[cfg(windows)]
            job: None,
        }
    }

    pub fn with_pet_listener(paths: ApplicationPaths, listener: PetListener) -> Self {
        let mut manager = Self::new(paths);
        manager.pet = PetService::new(listener);
        manager
    }

    /// The loopback balance bridge endpoint of the running service, if
    /// the bridge overlay was staged and injected for this launch.
    pub fn balance_endpoint(&self) -> Option<BalanceBridgeEndpoint> {
        self.balance_endpoint.clone()
    }

    pub fn pet_snapshot(&self) -> PetSnapshot {
        self.pet.snapshot()
    }

    pub fn can_restart_automatically(&mut self) -> bool {
        !self.is_running()
            || self
                .pet_endpoint
                .as_ref()
                .is_some_and(PetBridgeEndpoint::confirms_idle)
    }

    pub fn is_running(&mut self) -> bool {
        let Some(child) = self.child.as_mut() else {
            return false;
        };
        match child.try_wait() {
            Ok(None) => true,
            result => {
                if !self.exit_recorded {
                    let summary = match result {
                        Ok(Some(status)) => {
                            format!("guard exited: {}", process_exit_summary(status))
                        }
                        Err(error) => format!(
                            "guard wait failed: kind={:?}, os_code={:?}",
                            error.kind(),
                            error.raw_os_error()
                        ),
                        Ok(None) => unreachable!(),
                    };
                    self.record_event(&summary);
                    self.exit_recorded = true;
                }
                false
            }
        }
    }

    fn record_event(&self, message: &str) {
        if let Some(log) = &self.diagnostic_log
            && let Ok(mut log) = log.lock()
        {
            let _ = log.write_line(&format!("[DSH launcher] {message}"));
        }
    }

    pub fn start(&mut self) -> AppResult<String> {
        self.start_cancellable(|| false)
    }

    /// Service readiness needs a responding Web document, not merely
    /// a printed address. Only follow same-origin bootstrap redirects and never
    /// send this loopback probe through a configured system proxy.
    pub fn verify_web_ready(&mut self, url: &str, cancelled: impl Fn() -> bool) -> AppResult<()> {
        self.verify_web_ready_until(url, cancelled, Instant::now() + Duration::from_secs(15))
    }

    fn verify_web_ready_until(
        &mut self,
        url: &str,
        cancelled: impl Fn() -> bool,
        deadline: Instant,
    ) -> AppResult<()> {
        if parse_web_url(&format!("dsh web: {url}")).is_none() {
            return Err(AppError::new("serviceNoAddress"));
        }
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(2))
            .build()
            .map_err(|_| AppError::new("serviceNoAddress"))?;
        let mut failure = WebReadinessFailure::ProcessUnavailable;
        while Instant::now() < deadline {
            if cancelled() {
                self.record_event("Web readiness cancelled");
                return Err(AppError::new("deploymentCancelled"));
            }
            if !self.is_running() {
                failure = WebReadinessFailure::ProcessUnavailable;
                break;
            }
            match check_web_document(&client, url) {
                Ok(()) if self.is_running() => {
                    self.record_event("Web readiness verified: successful HTML response");
                    return Ok(());
                }
                Ok(()) => {
                    failure = WebReadinessFailure::ProcessUnavailable;
                    break;
                }
                Err(error) => failure = error,
            }
            thread::sleep(Duration::from_millis(200));
        }
        let guard_running = self.is_running();
        self.record_event(&format!(
            "Web readiness failed: {failure:?}; guard_running={guard_running}"
        ));
        Err(AppError::new("serviceNoAddress"))
    }

    pub fn start_cancellable(&mut self, cancelled: impl Fn() -> bool) -> AppResult<String> {
        self.start_with_plugin_verification(&[], cancelled)
    }

    pub fn start_with_plugin_verification(
        &mut self,
        marketplace_packages: &[String],
        cancelled: impl Fn() -> bool,
    ) -> AppResult<String> {
        if cancelled() {
            return Err(AppError::new("deploymentCancelled"));
        }
        if self.is_running() {
            return self
                .web_url
                .clone()
                .ok_or_else(|| AppError::new("serviceStartingNoAddress"));
        }
        let recovered = recover_owned_services(&self.paths)?;
        if recovered > 0 {
            log::warn!("recovered {recovered} stale DSH service process tree(s)");
        }
        self.stop()?;
        let dsh_home = std::env::var_os("DSH_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| self.paths.dsh_home.clone());
        check_credentials(&self.paths, &dsh_home)?;
        let plan = prepare_balance_launch(&self.paths);
        if let Some(reason) = plan.unavailable_reason {
            log::warn!("balance bridge unavailable for this launch: {reason}");
        }
        match self.start_attempt(&plan, marketplace_packages, &cancelled) {
            Ok(url) => {
                self.activate_bridges(&plan);
                Ok(url)
            }
            Err(error) if should_retry_without_pet(&plan, &error) => {
                log::warn!(
                    "Harness did not start with the pet bridge; retrying with balance only: {error}"
                );
                let balance_only = plan.without_pet();
                match self.start_attempt(&balance_only, marketplace_packages, &cancelled) {
                    Ok(url) => {
                        self.activate_bridges(&balance_only);
                        Ok(url)
                    }
                    Err(balance_error)
                        if should_retry_without_overlay(&balance_only, &balance_error) =>
                    {
                        log::warn!(
                            "Harness did not start with the balance bridge overlay; retrying without it: {balance_error}"
                        );
                        let bare = balance_only.without_overlay();
                        match self.start_attempt(&bare, marketplace_packages, &cancelled) {
                            Ok(url) => {
                                self.activate_bridges(&bare);
                                Ok(url)
                            }
                            Err(retry_error) => {
                                log::error!("bridge-free Harness start also failed: {retry_error}");
                                Err(retry_error)
                            }
                        }
                    }
                    Err(balance_error) => Err(balance_error),
                }
            }
            Err(error) if should_retry_without_overlay(&plan, &error) => {
                log::warn!(
                    "Harness did not start with the balance bridge overlay; retrying without it: {error}"
                );
                let bare = plan.without_overlay();
                match self.start_attempt(&bare, marketplace_packages, &cancelled) {
                    Ok(url) => {
                        self.activate_bridges(&bare);
                        Ok(url)
                    }
                    Err(retry_error) => {
                        log::error!("balance-free Harness start also failed: {retry_error}");
                        Err(retry_error)
                    }
                }
            }
            Err(error) => Err(error),
        }
    }

    fn activate_bridges(&mut self, plan: &BalanceLaunchPlan) {
        self.balance_endpoint = plan.endpoint.clone();
        self.pet_endpoint = plan.pet_endpoint.clone();
        self.pet.start(plan.pet_endpoint.clone());
    }

    fn start_attempt(
        &mut self,
        plan: &BalanceLaunchPlan,
        marketplace_packages: &[String],
        cancelled: impl Fn() -> bool,
    ) -> AppResult<String> {
        let environment = self.service_environment(&plan.env)?;
        let mut default_address_in_use = false;
        let mut incompatible_plugins = BTreeSet::new();
        let mut repairable_projection_cache = false;
        for use_free_port in [false, true] {
            if cancelled() {
                self.stop()?;
                return Err(AppError::new("deploymentCancelled"));
            }
            if use_free_port && !default_address_in_use {
                break;
            }
            let (sender, receiver) = mpsc::channel();
            let log = Arc::new(Mutex::new(BoundedLog::open(
                &self.paths.server_log,
                SERVER_LOG_MAX_BYTES,
            )?));
            self.diagnostic_log = Some(Arc::clone(&log));
            self.exit_recorded = false;
            self.record_event(&format!("starting Harness: free_port={use_free_port}"));
            let mut command = {
                let executable = std::env::current_exe()
                    .map_err(|error| AppError::io("serviceGuardFailed", &error))?;
                let mut command = new_command(executable);
                command
                    .arg(SERVICE_GUARD_ARGUMENT)
                    .arg(SERVICE_GUARD_HOME_ARGUMENT)
                    .arg(&self.paths.app_home);
                if use_free_port {
                    command.arg(SERVICE_GUARD_FREE_PORT_ARGUMENT);
                }
                command.stdin(Stdio::piped());
                command
            };
            command
                .envs(environment.iter().map(|(key, value)| (key, value)))
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            configure_process_group(&mut command);
            let mut child = command
                .spawn()
                .map_err(|error| AppError::io("serviceStartFailed", &error))?;
            #[cfg(windows)]
            let job = match WindowsProcessGuard::attach(&child) {
                Ok(job) => job,
                Err(error) => {
                    stop_child(&mut child);
                    return Err(error);
                }
            };
            if let Err(error) =
                atomic_write(&self.paths.server_pid, child.id().to_string().as_bytes())
            {
                stop_child(&mut child);
                return Err(error);
            }
            {
                self.guard_stdin = child.stdin.take();
                if self.guard_stdin.is_none() {
                    stop_child(&mut child);
                    return Err(AppError::new("serviceGuardFailed"));
                }
            }
            let Some(stdout) = child.stdout.take() else {
                self.guard_stdin = None;
                stop_child(&mut child);
                return Err(AppError::new("serviceOutputUnreadable"));
            };
            let Some(stderr) = child.stderr.take() else {
                self.guard_stdin = None;
                stop_child(&mut child);
                return Err(AppError::new("serviceOutputUnreadable"));
            };
            let thread =
                match thread::Builder::new()
                    .name("dsh-web-output".into())
                    .spawn(move || {
                        let sender_out = sender.clone();
                        let stdout_log = Arc::clone(&log);
                        let stdout_thread =
                            thread::spawn(move || capture(stdout, &stdout_log, &sender_out));
                        capture(stderr, &log, &sender);
                        let _ = stdout_thread.join();
                    }) {
                    Ok(thread) => thread,
                    Err(error) => {
                        self.guard_stdin = None;
                        stop_child(&mut child);
                        return Err(AppError::io("serviceOutputUnreadable", &error));
                    }
                };
            self.child = Some(child);
            self.output_thread = Some(thread);
            #[cfg(windows)]
            {
                self.job = Some(job);
            }
            let deadline = Instant::now() + READY_TIMEOUT;
            let mut diagnostics = StartupDiagnostics::default();
            while Instant::now() < deadline {
                #[cfg(windows)]
                if let Some(job) = self.job.as_ref() {
                    job.observe()?;
                }
                if cancelled() {
                    self.stop()?;
                    return Err(AppError::new("deploymentCancelled"));
                }
                match receiver.recv_timeout(Duration::from_millis(200)) {
                    Ok(line) => {
                        diagnostics.observe(&line);
                        if let Some(url) = parse_web_url(&line) {
                            if self.is_running() {
                                self.web_url = Some(url.clone());
                                match self.verify_web_ready(&url, &cancelled) {
                                    Ok(()) => {
                                        if !marketplace_packages.is_empty() {
                                            // The Web URL and Loader warnings arrive on separate
                                            // pipes. Allow the stderr reader to catch up before
                                            // committing a pending marketplace installation.
                                            let until = Instant::now() + STARTUP_DIAGNOSTIC_GRACE;
                                            while Instant::now() < until {
                                                let Ok(line) = receiver.recv_timeout(
                                                    until.saturating_duration_since(Instant::now()),
                                                ) else {
                                                    break;
                                                };
                                                diagnostics.observe(&line);
                                            }
                                            if let Err(error) = diagnostics
                                                .verify_marketplace_packages(marketplace_packages)
                                            {
                                                self.stop()?;
                                                return Err(error);
                                            }
                                        }
                                        return Ok(url);
                                    }
                                    Err(error) if error.code == "deploymentCancelled" => {
                                        self.stop()?;
                                        return Err(error);
                                    }
                                    Err(_) => {}
                                }
                            }
                            break;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) if self.is_running() => continue,
                    Err(_) => break,
                }
            }
            self.stop()?;
            // Stopping joins the output readers. Also collect diagnostics
            // that arrived while the document probe or shutdown was in flight.
            for line in receiver.try_iter() {
                diagnostics.observe(&line);
            }
            if let Some(error) = diagnostics.credential_permissions {
                return Err(error);
            }
            incompatible_plugins.extend(diagnostics.incompatible_plugins);
            repairable_projection_cache |= diagnostics.repairable_projection_cache;
            if !use_free_port {
                default_address_in_use = diagnostics.address_in_use;
            }
        }
        let mut error = AppError::new(if default_address_in_use {
            "freePortFailed"
        } else {
            "serviceNoAddress"
        });
        if !incompatible_plugins.is_empty() {
            error = error.value(
                "incompatiblePlugins",
                incompatible_plugins
                    .into_iter()
                    .collect::<Vec<_>>()
                    .join(","),
            );
        }
        if repairable_projection_cache {
            error = error.value("repairableProjectionCache", true);
        }
        Err(error)
    }

    pub fn stop(&mut self) -> AppResult<()> {
        if self.child.is_some() {
            self.record_event("stop requested; cleaning up owned service processes");
        }
        self.pet.stop();
        let web_url = self.web_url.clone();
        #[cfg(unix)]
        if let Some(mut child) = self.child.take() {
            let pid = child.id();
            self.shutdown_pid = Some(pid);
            terminate_tree(pid, false);
            let deadline = Instant::now() + STOP_TIMEOUT;
            while Instant::now() < deadline && process_tree_alive(pid) {
                let _ = child.try_wait();
                thread::sleep(Duration::from_millis(100));
            }
            if process_tree_alive(pid) {
                terminate_tree(pid, true);
            }
            let status = child.wait()?;
            self.record_event(&format!(
                "guard reaped during stop: {}",
                process_exit_summary(status)
            ));
            self.guard_stdin = None;
        }
        #[cfg(unix)]
        if let Some(pid) = self.shutdown_pid {
            let deadline = Instant::now() + PORT_RELEASE_TIMEOUT;
            while Instant::now() < deadline && process_tree_alive(pid) {
                terminate_tree(pid, true);
                thread::sleep(Duration::from_millis(100));
            }
            if process_tree_alive(pid) {
                return Err(AppError::new("serviceProcessTreeStillRunning").value("processId", pid));
            }
            self.shutdown_pid = None;
        }
        #[cfg(windows)]
        if let Some(mut child) = self.child.take() {
            let pid = child.id();
            self.guard_stdin = None;
            // Give the guard a chance to observe stdin EOF and clean up its
            // own Node job/tree before the outer ownership boundary is
            // terminated. This matters most when either guard has fallen
            // back from Job Objects to process snapshots.
            let graceful_deadline = Instant::now() + STOP_TIMEOUT;
            while Instant::now() < graceful_deadline && child.try_wait()?.is_none() {
                thread::sleep(Duration::from_millis(50));
            }
            if let Some(job) = self.job.as_ref() {
                if let Err(error) = job.terminate() {
                    log::warn!("outer Windows process guard termination failed: {error}");
                    terminate_tree(pid, true);
                }
            } else {
                terminate_tree(pid, true);
            }
            let deadline = Instant::now() + STOP_TIMEOUT;
            while Instant::now() < deadline && child.try_wait()?.is_none() {
                thread::sleep(Duration::from_millis(100));
            }
            if child.try_wait()?.is_none() {
                terminate_tree(pid, true);
                let _ = child.kill();
                let deadline = Instant::now() + PORT_RELEASE_TIMEOUT;
                while Instant::now() < deadline && child.try_wait()?.is_none() {
                    thread::sleep(Duration::from_millis(100));
                }
            }
            if child.try_wait()?.is_none() {
                return Err(AppError::new("serviceProcessTreeStillRunning").value("processId", pid));
            }
            let status = child.wait()?;
            self.record_event(&format!(
                "guard reaped during stop: {}",
                process_exit_summary(status)
            ));
        }
        #[cfg(windows)]
        if let Some(job) = self.job.as_ref()
            && !job.wait_until_empty(PORT_RELEASE_TIMEOUT)?
        {
            return Err(AppError::new("serviceProcessTreeStillRunning"));
        }
        #[cfg(windows)]
        drop(self.job.take());
        if let Some(thread) = self.output_thread.take() {
            let deadline = Instant::now() + OUTPUT_JOIN_TIMEOUT;
            while !thread.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(50));
            }
            if thread.is_finished() {
                let _ = thread.join();
            } else {
                log::warn!("DSH output reader did not stop before its cleanup deadline");
            }
        }
        let _ = fs::remove_file(&self.paths.server_pid);
        if let Some(url) = web_url
            && !wait_for_port_release(&url, PORT_RELEASE_TIMEOUT)
        {
            return Err(
                AppError::new("serviceShutdownIncomplete").value("address", display_address(&url))
            );
        }
        self.web_url = None;
        self.balance_endpoint = None;
        self.pet_endpoint = None;
        Ok(())
    }

    fn service_environment(
        &self,
        extra: &[(String, std::ffi::OsString)],
    ) -> AppResult<Vec<(String, std::ffi::OsString)>> {
        let mut environment: Vec<(String, std::ffi::OsString)> = std::env::vars_os()
            .filter_map(|(key, value)| key.into_string().ok().map(|key| (key, value)))
            .collect();
        // Proxy variables are never vaguely inherited: the unified proxy
        // configuration decides exactly which ones the guard (and through it
        // the Harness service and its pnpm/npm children) receives.
        environment.retain(|(key, _)| !crate::network::is_proxy_env_key(key));
        environment.extend(crate::network::active_subprocess_env());
        // Always hand the guard the resolved desktop home explicitly: the
        // guard's ownership check compares it against this manager's paths,
        // and an inherited or absent value would resolve differently.
        environment.retain(|(key, _)| key != "DSH_DESKTOP_HOME");
        environment.push((
            "DSH_DESKTOP_HOME".into(),
            self.paths.app_home.clone().into_os_string(),
        ));
        if std::env::var_os("DSH_HOME").is_none() {
            environment.retain(|(key, _)| key != "DSH_HOME");
            environment.push((
                "DSH_HOME".into(),
                self.paths.dsh_home.clone().into_os_string(),
            ));
        }
        for (key, value) in extra {
            environment.retain(|(existing, _)| existing != key);
            environment.push((key.clone(), value.clone()));
        }
        Ok(environment)
    }
}

impl Drop for ServerManager {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(any(unix, windows))]
pub fn handle_service_guard_cli() -> bool {
    let options = match parse_service_guard_arguments(std::env::args_os().skip(1)) {
        Ok(options) => options,
        Err(()) => {
            write_guard_message(
                std::io::stderr().lock(),
                "DSH service guard received invalid arguments",
            );
            std::process::exit(2);
        }
    };
    let Some((owner_home, use_free_port)) = options else {
        return false;
    };
    let result = ApplicationPaths::from_environment().and_then(|paths| {
        let actual_home = fs::canonicalize(&paths.app_home)
            .map_err(|error| AppError::io("serviceGuardFailed", &error))?;
        let owner_home = fs::canonicalize(owner_home)
            .map_err(|error| AppError::io("serviceGuardFailed", &error))?;
        if owner_home != actual_home {
            return Err(AppError::new("serviceGuardOwnershipMismatch"));
        }
        run_service_guard(&paths, use_free_port)
    });
    if let Err(error) = result {
        write_guard_message(
            std::io::stderr().lock(),
            &format!("DSH service guard failed: {error}"),
        );
        std::process::exit(1);
    }
    true
}

#[cfg(any(unix, windows))]
fn parse_service_guard_arguments(
    mut arguments: impl Iterator<Item = std::ffi::OsString>,
) -> Result<Option<(PathBuf, bool)>, ()> {
    if arguments.next().as_deref() != Some(std::ffi::OsStr::new(SERVICE_GUARD_ARGUMENT)) {
        return Ok(None);
    }
    if arguments.next().as_deref() != Some(std::ffi::OsStr::new(SERVICE_GUARD_HOME_ARGUMENT)) {
        return Err(());
    }
    let owner_home = arguments.next().map(PathBuf::from).ok_or(())?;
    let use_free_port = match arguments.next() {
        None => false,
        Some(value) if value == SERVICE_GUARD_FREE_PORT_ARGUMENT => true,
        Some(_) => return Err(()),
    };
    if arguments.next().is_some() {
        return Err(());
    }
    Ok(Some((owner_home, use_free_port)))
}

#[cfg(not(any(unix, windows)))]
pub fn handle_service_guard_cli() -> bool {
    false
}

#[cfg(any(unix, windows))]
fn run_service_guard(paths: &ApplicationPaths, use_free_port: bool) -> AppResult<()> {
    let diagnostics = Arc::new(GuardDiagnostics::new(paths));
    diagnostics.install_panic_hook();
    diagnostics.report(&format!(
        "starting service; desktop_version={}",
        env!("CARGO_PKG_VERSION")
    ));
    let result = run_service_guard_inner(paths, use_free_port, Arc::clone(&diagnostics));
    if let Err(error) = &result {
        diagnostics.report(&format!("DSH service guard failed: {error}"));
    }
    result
}

#[cfg(unix)]
fn run_service_guard_inner(
    paths: &ApplicationPaths,
    use_free_port: bool,
    diagnostics: Arc<GuardDiagnostics>,
) -> AppResult<()> {
    let group = std::process::id();
    if unsafe { libc::getpgrp() } != i32::try_from(group).unwrap_or_default() {
        return Err(AppError::new("serviceGuardInvalidGroup"));
    }
    let mut command = new_command(&paths.node_bin);
    command
        .arg(&paths.dsh_bin)
        .args(guard_web_args(
            balance_overlay_from_environment().as_deref(),
            use_free_port,
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let mut service = command
        .spawn()
        .map_err(|error| AppError::io("serviceStartFailed", &error))?;

    // The service inherited the default SIGTERM disposition. The guard ignores
    // SIGTERM only after spawning it, so a normal group shutdown stops the
    // service while leaving the guard alive long enough to reap the child.
    unsafe {
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
    }
    let monitor_diagnostics = Arc::clone(&diagnostics);
    let _monitor = match thread::Builder::new()
        .name("dsh-parent-monitor".into())
        .spawn(move || {
            let mut input = std::io::stdin().lock();
            let mut byte = [0_u8; 1];
            loop {
                match input.read(&mut byte) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            monitor_diagnostics.report("parent control pipe closed; stopping Harness");
            let _ = signal_guard_group(group, libc::SIGTERM);
            thread::sleep(SERVICE_GUARD_KILL_DELAY);
            let _ = signal_guard_group(group, libc::SIGKILL);
        }) {
        Ok(monitor) => monitor,
        Err(error) => {
            stop_guard_service(&mut service, group);
            return Err(AppError::io("serviceGuardFailed", &error));
        }
    };

    match service.wait() {
        Ok(status) => {
            diagnostics.report(&format!("Harness exited: {}", process_exit_summary(status)))
        }
        Err(error) => {
            stop_guard_service(&mut service, group);
            return Err(error.into());
        }
    }
    // The service root may exit while leaving descendants in the group. Kill
    // the complete group, including this guard, so no descendant can outlive
    // the ownership boundary.
    signal_guard_group(group, libc::SIGKILL)
        .map_err(|error| AppError::io("serviceGuardFailed", &error))?;
    unsafe { libc::_exit(0) }
}

#[cfg(windows)]
fn run_service_guard_inner(
    paths: &ApplicationPaths,
    use_free_port: bool,
    diagnostics: Arc<GuardDiagnostics>,
) -> AppResult<()> {
    let mut command = new_command(&paths.node_bin);
    command
        .arg(&paths.dsh_bin)
        .args(guard_web_args(
            balance_overlay_from_environment().as_deref(),
            use_free_port,
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    configure_process_group(&mut command);
    run_windows_guarded_service(command, diagnostics)
}

#[cfg(windows)]
fn run_windows_guarded_service(
    mut command: Command,
    diagnostics: Arc<GuardDiagnostics>,
) -> AppResult<()> {
    let mut service = command
        .spawn()
        .map_err(|error| AppError::io("serviceStartFailed", &error))?;
    let process_guard = match WindowsProcessGuard::attach(&service) {
        Ok(guard) => Arc::new(guard),
        Err(error) => {
            stop_child(&mut service);
            return Err(error);
        }
    };

    let service_pid = service.id();
    let parent_gone = Arc::new(AtomicBool::new(false));
    let monitor_state = Arc::clone(&parent_gone);
    let monitor_guard = Arc::clone(&process_guard);
    let monitor_diagnostics = Arc::clone(&diagnostics);
    let monitor = match thread::Builder::new()
        .name("dsh-parent-monitor".into())
        .spawn(move || {
            let mut input = std::io::stdin().lock();
            let mut byte = [0_u8; 1];
            loop {
                match input.read(&mut byte) {
                    Ok(0) => {
                        monitor_diagnostics.report("parent control pipe closed; stopping Harness");
                        break;
                    }
                    Err(error) => {
                        monitor_diagnostics.report(&format!("parent control pipe read failed: kind={:?}, os_code={:?}; stopping Harness", error.kind(), error.raw_os_error()));
                        break;
                    }
                    Ok(_) => {}
                }
            }
            monitor_state.store(true, Ordering::SeqCst);
            let terminated = monitor_guard.terminate().is_ok()
                && monitor_guard
                    .wait_until_empty(SERVICE_GUARD_KILL_DELAY)
                    .unwrap_or(false);
            if !terminated {
                terminate_tree(service_pid, true);
            }
        }) {
        Ok(monitor) => monitor,
        Err(error) => {
            let _ = process_guard.terminate();
            stop_child(&mut service);
            return Err(AppError::io("serviceGuardFailed", &error));
        }
    };

    let status = match service.wait() {
        Ok(status) => status,
        Err(error) => {
            let _ = process_guard.terminate();
            terminate_tree(service_pid, true);
            return Err(error.into());
        }
    };
    diagnostics.report(&format!("Harness exited: {}", process_exit_summary(status)));
    if parent_gone.load(Ordering::SeqCst) {
        let _ = monitor.join();
        return Ok(());
    }
    process_guard.terminate()?;
    if !process_guard.wait_until_empty(SERVICE_GUARD_KILL_DELAY)? {
        terminate_tree(service_pid, true);
        if !process_guard.wait_until_empty(SERVICE_GUARD_KILL_DELAY)? {
            return Err(
                AppError::new("serviceProcessTreeStillRunning").value("processId", service_pid)
            );
        }
    }
    if status.success() {
        Ok(())
    } else {
        Err(AppError::new("processFailed").value("status", status.to_string()))
    }
}

#[cfg(unix)]
fn stop_guard_service(service: &mut Child, group: u32) {
    let _ = signal_guard_group(group, libc::SIGTERM);
    let deadline = Instant::now() + SERVICE_GUARD_KILL_DELAY;
    while Instant::now() < deadline && service.try_wait().ok().flatten().is_none() {
        thread::sleep(Duration::from_millis(50));
    }
    // This also terminates the guard itself and any descendant that survived
    // the graceful signal, even if the service root has already exited.
    let _ = signal_guard_group(group, libc::SIGKILL);
}

#[cfg(unix)]
fn signal_guard_group(group: u32, signal: libc::c_int) -> std::io::Result<()> {
    let group = i32::try_from(group)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid group"))?;
    let result = unsafe { libc::kill(-group, signal) };
    if result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Retry once without the optional balance overlay whenever it was
/// actually injected and the failure was not an operator cancellation. A
/// bridge that breaks Harness startup must never take the core service down
/// with it.
fn should_retry_without_overlay(plan: &BalanceLaunchPlan, error: &AppError) -> bool {
    plan.overlay_active() && bridge_retryable_start_error(error)
}

fn should_retry_without_pet(plan: &BalanceLaunchPlan, error: &AppError) -> bool {
    plan.pet_active() && bridge_retryable_start_error(error)
}

fn bridge_retryable_start_error(error: &AppError) -> bool {
    !credential_check_failed(error)
        && !matches!(
            error.code.as_str(),
            "deploymentCancelled" | "marketPluginActivationFailed"
        )
}

/// The `dsh web` argument vector. The launcher-level `--patch` option belongs
/// to the web subcommand and must precede the app-level flags forwarded to
/// Harness. The desktop app owns browser selection and opening.
fn guard_web_args(
    overlay: Option<&std::ffi::OsStr>,
    use_free_port: bool,
) -> Vec<std::ffi::OsString> {
    let mut args = vec![std::ffi::OsString::from("web")];
    if let Some(overlay) = overlay {
        args.push(std::ffi::OsString::from("--patch"));
        args.push(overlay.to_os_string());
    }
    args.push(std::ffi::OsString::from("--no-open"));
    if use_free_port {
        args.push(std::ffi::OsString::from("--port"));
        args.push(std::ffi::OsString::from("0"));
    }
    args
}

fn process_exit_summary(status: ExitStatus) -> String {
    if let Some(code) = status.code() {
        return format!("exit_code={code}, hex=0x{:08X}", code as u32);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return format!("signal={signal}");
        }
    }
    "exit status unavailable".into()
}

/// The overlay path the parent staged for this launch, if any. Delivered
/// through the guard's environment so the guard CLI grammar stays unchanged.
fn balance_overlay_from_environment() -> Option<std::ffi::OsString> {
    let value = std::env::var_os(BALANCE_OVERLAY_ENV)?;
    (!value.is_empty()).then_some(value)
}

fn stop_child(child: &mut Child) {
    terminate_tree(child.id(), false);
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && child.try_wait().ok().flatten().is_none() {
        thread::sleep(Duration::from_millis(50));
    }
    if child.try_wait().ok().flatten().is_none() {
        terminate_tree(child.id(), true);
        let _ = child.kill();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && child.try_wait().ok().flatten().is_none() {
            thread::sleep(Duration::from_millis(50));
        }
    }
    if child.try_wait().ok().flatten().is_some() {
        let _ = child.wait();
    }
}

fn capture(
    stream: impl std::io::Read,
    log: &Arc<Mutex<BoundedLog>>,
    sender: &mpsc::Sender<String>,
) {
    let mut reader = BufReader::new(stream);
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        match reader.read_until(b'\n', &mut bytes) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                if let Ok(mut log) = log.lock() {
                    let _ = log.write_line(&format!(
                        "[DSH launcher] output read failed: kind={:?}, os_code={:?}",
                        error.kind(),
                        error.raw_os_error()
                    ));
                }
                break;
            }
        }
        if bytes.last() == Some(&b'\n') {
            bytes.pop();
            if bytes.last() == Some(&b'\r') {
                bytes.pop();
            }
        }
        // Windows subprocesses can emit legacy codepage bytes. A bad UTF-8
        // line must not close the pipe before the guard finishes shutdown.
        let line = String::from_utf8_lossy(&bytes).into_owned();
        if let Ok(mut log) = log.lock() {
            let _ = log.write_line(&line);
        }
        let _ = sender.send(line);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum WebReadinessFailure {
    InvalidAddress,
    RequestTimeout,
    ConnectionFailed,
    RequestFailed,
    HttpStatus(u16),
    InvalidRedirect,
    CrossOriginRedirect,
    BodyUnreadable,
    NotHtml,
    RedirectLimit,
    ProcessUnavailable,
}

#[cfg(test)]
fn web_document_ready(client: &reqwest::blocking::Client, url: &str) -> bool {
    check_web_document(client, url).is_ok()
}

fn check_web_document(
    client: &reqwest::blocking::Client,
    url: &str,
) -> Result<(), WebReadinessFailure> {
    let mut current = url::Url::parse(url).map_err(|_| WebReadinessFailure::InvalidAddress)?;
    let origin = current.origin();
    let mut cookies = std::collections::BTreeMap::new();
    // Harness exchanges the printed ?token URL for a session cookie and a
    // redirect to /. Keep only this probe's cookies in memory; no browser or
    // user credential store is read or written, and no cross-origin redirect
    // may receive the bootstrap token or cookies.
    for _ in 0..4 {
        let cookie = cookies
            .values()
            .cloned()
            .collect::<Vec<String>>()
            .join("; ");
        let mut request = client.get(current.clone());
        if !cookie.is_empty() {
            request = request.header(reqwest::header::COOKIE, cookie);
        }
        let response = request.send().map_err(|error| {
            // Raw reqwest errors can include the private launch-token URL.
            if error.is_timeout() {
                WebReadinessFailure::RequestTimeout
            } else if error.is_connect() {
                WebReadinessFailure::ConnectionFailed
            } else {
                WebReadinessFailure::RequestFailed
            }
        })?;
        if response.status().is_redirection() {
            let Some(next) = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| current.join(value).ok())
            else {
                return Err(WebReadinessFailure::InvalidRedirect);
            };
            if next.origin() != origin {
                return Err(WebReadinessFailure::CrossOriginRedirect);
            }
            for header in response.headers().get_all(reqwest::header::SET_COOKIE) {
                if let Ok(value) = header.to_str()
                    && let Some(pair) = value.split(';').next()
                    && let Some((name, _)) = pair.split_once('=')
                {
                    cookies.insert(name.to_owned(), pair.to_owned());
                }
            }
            current = next;
            continue;
        }
        if !response.status().is_success() {
            return Err(WebReadinessFailure::HttpStatus(response.status().as_u16()));
        }
        let mut body = String::new();
        response
            .take(2 * 1024 * 1024)
            .read_to_string(&mut body)
            .map_err(|_| WebReadinessFailure::BodyUnreadable)?;
        return if body.to_ascii_lowercase().contains("<html") {
            Ok(())
        } else {
            Err(WebReadinessFailure::NotHtml)
        };
    }
    Err(WebReadinessFailure::RedirectLimit)
}

fn parse_web_url(line: &str) -> Option<String> {
    let candidate = line
        .trim()
        .strip_prefix("dsh web: ")?
        .split_whitespace()
        .next()?;
    let url = url::Url::parse(candidate).ok()?;
    (["http", "https"].contains(&url.scheme())
        && local_addresses(&url).is_some()
        && url.port_or_known_default().is_some())
    .then(|| candidate.to_owned())
}

/// Extract only the registry package named by a loader import/apply failure.
/// The full service line can contain session content, paths, or other user
/// data, so it never crosses the core/UI boundary. A strict npm-name check
/// also excludes loader aliases such as `cordis:include`.
fn incompatible_loader_package(line: &str) -> Option<String> {
    const MARKERS: [&str; 2] = [
        "failed to import loader entry ",
        "failed to apply loader entry ",
    ];
    let suffix = MARKERS
        .iter()
        .find_map(|marker| line.find(marker).map(|index| &line[index + marker.len()..]))?;
    let open = suffix.find('(')?;
    let close = suffix[open + 1..].find(')')? + open + 1;
    let package = suffix[open + 1..close].trim();
    valid_npm_package_name(package).then(|| package.to_owned())
}

fn inactive_startup_package(line: &str) -> Option<&str> {
    let (id, rest) = line.split_once(" (")?;
    if id != "(no id)" && (id.is_empty() || id.chars().any(char::is_whitespace)) {
        return None;
    }
    let (specifier, _) = rest.split_once("): ")?;
    // A bundle can mount a subpath of its own package. Match only the package
    // portion against the exact receipt name being verified.
    let slash = specifier
        .match_indices('/')
        .nth(usize::from(specifier.starts_with('@')));
    let name = slash.map_or(specifier, |(end, _)| &specifier[..end]);
    valid_npm_package_name(name).then_some(name)
}

fn credential_permissions_error(line: &str) -> Option<AppError> {
    let line = line
        .trim_start()
        .strip_prefix("Error: credentials-local: ")?;
    let (_, mode) = line.rsplit_once(" is readable beyond its owner (mode ")?;
    let (mode, _) = mode.split_once(");")?;
    if mode.is_empty() || mode.len() > 3 {
        return None;
    }
    let mode = u32::from_str_radix(mode, 8).ok()?;
    Some(AppError::new("credentialsPermissions").value("mode", format!("{mode:04o}")))
}

/// Recognize only the durable projection-cache boundary and reduce the result
/// to a boolean. Raw service output can contain user paths or session content
/// and must never be copied into the launcher snapshot.
fn projection_cache_schema_failure(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("session_projcache")
        && (lower.contains("invalid-record")
            || lower.contains("invalid record")
            || lower.contains("schema"))
}

fn valid_npm_package_name(value: &str) -> bool {
    let valid_part = |part: &str| {
        !part.is_empty()
            && part.len() <= 214
            && part.chars().all(|character| {
                character.is_ascii_lowercase()
                    || character.is_ascii_digit()
                    || matches!(character, '-' | '_' | '.')
            })
    };
    if let Some(scoped) = value.strip_prefix('@') {
        let Some((scope, name)) = scoped.split_once('/') else {
            return false;
        };
        !name.contains('/') && valid_part(scope) && valid_part(name)
    } else {
        !value.contains('/') && valid_part(value)
    }
}

fn local_addresses(url: &url::Url) -> Option<Vec<SocketAddr>> {
    let port = url.port_or_known_default()?;
    match url.host()? {
        url::Host::Ipv4(address) if address.is_loopback() => {
            Some(vec![SocketAddr::new(IpAddr::V4(address), port)])
        }
        url::Host::Ipv6(address) if address.is_loopback() => {
            Some(vec![SocketAddr::new(IpAddr::V6(address), port)])
        }
        url::Host::Domain(domain) if domain.eq_ignore_ascii_case("localhost") => Some(vec![
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port),
        ]),
        _ => None,
    }
}

fn wait_for_port_release(url: &str, timeout: Duration) -> bool {
    let Some(addresses) = url::Url::parse(url).ok().as_ref().and_then(local_addresses) else {
        return false;
    };
    let deadline = Instant::now() + timeout;
    loop {
        let open = addresses
            .iter()
            .any(|address| TcpStream::connect_timeout(address, Duration::from_millis(100)).is_ok());
        if !open {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn display_address(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|url| {
            Some(format!(
                "{}:{}",
                url.host_str()?,
                url.port_or_known_default()?
            ))
        })
        .unwrap_or_else(|| "local-service".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    #[cfg(any(unix, windows))]
    struct GuardTestProcess(Child);

    #[cfg(any(unix, windows))]
    impl Drop for GuardTestProcess {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                terminate_tree(self.0.id(), true);
            }
            let _ = self.0.wait();
        }
    }

    #[test]
    fn guard_web_args_place_the_overlay_before_app_passthrough_flags() {
        let args = guard_web_args(Some(std::ffi::OsStr::new("/tmp/overlay.yml")), true);
        let args: Vec<_> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "web",
                "--patch",
                "/tmp/overlay.yml",
                "--no-open",
                "--port",
                "0"
            ]
        );

        let args = guard_web_args(None, false);
        let args: Vec<_> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["web", "--no-open"]);

        let args = guard_web_args(None, true);
        let args: Vec<_> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["web", "--no-open", "--port", "0"]);
    }

    #[cfg(windows)]
    #[test]
    fn windows_exit_diagnostics_preserve_native_crash_codes() {
        use std::os::windows::process::ExitStatusExt;
        let summary = process_exit_summary(ExitStatus::from_raw(0xC0000409));
        assert!(summary.contains("exit_code=-1073740791, hex=0xC0000409"));
        assert!(process_exit_summary(ExitStatus::from_raw(0)).contains("exit_code=0"));
    }

    #[test]
    fn start_retries_without_the_overlay_unless_cancelled() {
        let plan = BalanceLaunchPlan {
            overlay: Some(PathBuf::from("overlay.yml")),
            ..BalanceLaunchPlan::default()
        };
        assert!(should_retry_without_overlay(
            &plan,
            &AppError::new("serviceNoAddress")
        ));
        assert!(should_retry_without_overlay(
            &plan,
            &AppError::new("freePortFailed")
        ));
        assert!(!should_retry_without_overlay(
            &plan,
            &AppError::new("deploymentCancelled")
        ));
        assert!(!should_retry_without_overlay(
            &plan,
            &AppError::new("credentialsPermissions")
        ));
        assert!(!should_retry_without_overlay(
            &BalanceLaunchPlan::default(),
            &AppError::new("serviceNoAddress")
        ));
    }

    #[test]
    fn startup_diagnostics_reject_only_pending_packages_that_failed_to_activate() {
        let mut diagnostics = StartupDiagnostics::default();
        diagnostics.observe("notice (@scope/healthy): informational message");
        diagnostics.observe("dsh: warning: 2 entries did not activate");
        diagnostics.observe("outside (@scope/unrelated): failed to import: error");
        diagnostics
            .observe("pending (@scope/new-plugin/host): pending (waiting for service: missing)");
        diagnostics
            .verify_marketplace_packages(&["@scope/healthy".into()])
            .unwrap();
        let error = diagnostics
            .verify_marketplace_packages(&["@scope/new-plugin".into()])
            .unwrap_err();
        assert_eq!(error.code, "marketPluginActivationFailed");
        assert_eq!(error.values["plugins"], "@scope/new-plugin");
    }

    #[test]
    fn credential_permission_diagnostic_keeps_only_the_octal_mode() {
        let line = "    Error: credentials-local: /private/synthetic.yml is readable beyond its owner (mode 644); run \"chmod 600 /private/synthetic.yml\" before starting again";
        let error = credential_permissions_error(line).unwrap();
        assert_eq!(error.code, "credentialsPermissions");
        assert_eq!(error.values["mode"], "0644");
        assert!(error.safe_detail.is_none());
        assert!(credential_permissions_error(&line.replace("644", "secret")).is_none());
    }

    #[test]
    fn readiness_requires_official_line_and_web_url() {
        assert_eq!(
            parse_web_url("dsh web: http://127.0.0.1:3000"),
            Some("http://127.0.0.1:3000".into())
        );
        assert_eq!(parse_web_url("http://127.0.0.1:3000"), None);
        assert_eq!(parse_web_url("dsh web: file:///tmp/a"), None);
        assert_eq!(parse_web_url("dsh web: http://example.com:3000"), None);
    }

    #[test]
    fn loader_failures_expose_only_valid_package_names() {
        assert_eq!(
            incompatible_loader_package(
                "Error: failed to import loader entry better-sidebar (dsh-better-sidebar): missing export"
            )
            .as_deref(),
            Some("dsh-better-sidebar")
        );
        assert_eq!(
            incompatible_loader_package(
                "failed to apply loader entry cache (@deepseek-ai/dsh-session-projection-cache): invalid record"
            )
            .as_deref(),
            Some("@deepseek-ai/dsh-session-projection-cache")
        );
        assert_eq!(
            incompatible_loader_package(
                "failed to apply loader entry include (cordis:include): nested failure"
            ),
            None
        );
        assert_eq!(
            incompatible_loader_package(
                "failed to import loader entry unsafe (../../user-data): invalid"
            ),
            None
        );
    }

    #[test]
    fn projection_cache_schema_failures_are_reduced_to_a_safe_repair_flag() {
        assert!(projection_cache_schema_failure(
            "storage-domain session_projcache invalid-record: expected boolean"
        ));
        assert!(projection_cache_schema_failure(
            "session_projcache row failed schema validation"
        ));
        assert!(!projection_cache_schema_failure(
            "session content failed schema validation"
        ));
        assert!(!projection_cache_schema_failure(
            "session_projcache checkpoint write delayed"
        ));
    }

    #[test]
    fn captured_service_output_stays_within_the_log_limit() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("server.log");
        let log = Arc::new(Mutex::new(BoundedLog::open(&path, 16).unwrap()));
        let (sender, receiver) = mpsc::channel();

        capture(
            std::io::Cursor::new(b"first-line\nsecond-line\n"),
            &log,
            &sender,
        );

        drop(sender);
        assert_eq!(receiver.into_iter().count(), 2);
        assert!(fs::metadata(path).unwrap().len() <= 16);
    }

    struct DisconnectedWriter;

    impl Write for DisconnectedWriter {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
    }

    #[test]
    fn windows_guard_reports_to_a_private_bounded_log_when_stderr_is_disconnected() {
        let temp = tempfile::tempdir().unwrap();
        let paths = ApplicationPaths::from_home(temp.path());
        let diagnostics = GuardDiagnostics::new(&paths);
        diagnostics.report_to(DisconnectedWriter, "stop failed: fixture");
        let path = temp.path().join("service-guard.log");
        let log = fs::read_to_string(&path).unwrap();
        assert!(log.contains("stop failed: fixture"));
        assert!(log.contains("unix_ms="));
        GuardDiagnostics::without_file().report_to(DisconnectedWriter, "fixture");
        diagnostics.report_to(
            DisconnectedWriter,
            &"x".repeat(GUARD_LOG_MAX_BYTES as usize),
        );
        assert!(fs::metadata(path).unwrap().len() <= GUARD_LOG_MAX_BYTES);
    }

    #[test]
    fn windows_capture_drains_invalid_utf8_and_keeps_later_output_after_the_listener_leaves() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("server.log");
        let log = Arc::new(Mutex::new(
            BoundedLog::open(&path, SERVER_LOG_MAX_BYTES).unwrap(),
        ));
        let (sender, receiver) = mpsc::channel();
        let bytes = b"legacy \xff\r\ndsh web: http://127.0.0.1:3080\r\nlast \xfe";
        capture(std::io::Cursor::new(bytes), &log, &sender);
        drop(sender);
        let lines: Vec<_> = receiver.into_iter().collect();
        assert_eq!(
            lines,
            [
                "legacy \u{fffd}",
                "dsh web: http://127.0.0.1:3080",
                "last \u{fffd}"
            ]
        );
        assert!(fs::read_to_string(&path).unwrap().contains("last \u{fffd}"));
        let (sender, receiver) = mpsc::channel();
        drop(receiver);
        let mut reader = std::io::Cursor::new(bytes);
        capture(&mut reader, &log, &sender);
        assert_eq!(reader.position(), bytes.len() as u64);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn windows_guard_reporting_survives_a_closed_real_stderr_pipe() {
        let temp = tempfile::tempdir().unwrap();
        let mut command = new_command(std::env::current_exe().unwrap());
        command
            .args([
                "--ignored",
                "--exact",
                "service::tests::guard_closed_stderr_helper",
            ])
            .env("DSH_DESKTOP_HOME", temp.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        configure_process_group(&mut command);
        let mut child = GuardTestProcess(command.spawn().unwrap());
        drop(child.0.stderr.take());
        child.0.stdin.as_mut().unwrap().write_all(b"g").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while child.0.try_wait().unwrap().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            child
                .0
                .try_wait()
                .unwrap()
                .is_some_and(|status| status.success())
        );
        assert!(
            fs::read_to_string(temp.path().join("service-guard.log"))
                .unwrap()
                .contains("closed pipe fixture")
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    #[ignore]
    fn guard_closed_stderr_helper() {
        std::io::stdin().read_exact(&mut [0_u8; 1]).unwrap();
        let paths = ApplicationPaths::from_environment().unwrap();
        let diagnostics = Arc::new(GuardDiagnostics::new(&paths));
        diagnostics.install_panic_hook();
        diagnostics.report("closed pipe fixture");
        write_guard_message(
            std::io::stderr().lock(),
            "DSH service guard failed: fixture",
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn windows_capture_keeps_a_child_stderr_pipe_open_after_a_legacy_codepage_line() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("server.log");
        let log = Arc::new(Mutex::new(
            BoundedLog::open(&path, SERVER_LOG_MAX_BYTES).unwrap(),
        ));
        let mut command = new_command(std::env::current_exe().unwrap());
        command
            .args([
                "--ignored",
                "--exact",
                "service::tests::legacy_codepage_output_helper",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        configure_process_group(&mut command);
        let mut child = GuardTestProcess(command.spawn().unwrap());
        let stderr = child.0.stderr.take().unwrap();
        let (sender, receiver) = mpsc::channel();
        let reader = thread::spawn(move || capture(stderr, &log, &sender));
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(5)).unwrap(),
            "legacy \u{fffd}"
        );
        child.0.stdin.as_mut().unwrap().write_all(b"g").unwrap();
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(5)).unwrap(),
            "guard diagnostic after legacy output"
        );
        assert!(child.0.wait().unwrap().success());
        reader.join().unwrap();
        assert!(
            fs::read_to_string(path)
                .unwrap()
                .contains("guard diagnostic after legacy output")
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    #[ignore]
    fn legacy_codepage_output_helper() {
        std::io::stderr().write_all(b"legacy \xff\r\n").unwrap();
        std::io::stdin().read_exact(&mut [0_u8; 1]).unwrap();
        write_guard_message(
            std::io::stderr().lock(),
            "guard diagnostic after legacy output",
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_snapshot_guard_cleanup_survives_a_poisoned_process_map() {
        let mut command = new_command(std::env::current_exe().unwrap());
        command
            .args([
                "--ignored",
                "--exact",
                "service::tests::readiness_child_waits",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_process_group(&mut command);
        let child = GuardTestProcess(command.spawn().unwrap());
        let guard = Arc::new(WindowsProcessGuard::attach_snapshot(&child.0).unwrap());
        let poison_guard = Arc::clone(&guard);
        assert!(
            thread::spawn(move || {
                if let WindowsProcessGuard::Snapshot { processes } = &*poison_guard {
                    let _lock = processes.lock().unwrap();
                    panic!("synthetic process-map poison");
                }
            })
            .join()
            .is_err()
        );
        guard.terminate().unwrap();
        assert!(guard.wait_until_empty(Duration::from_secs(5)).unwrap());
        drop(guard);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn service_guard_arguments_require_an_owner_home() {
        let home = PathBuf::from("owner-home");
        let options = parse_service_guard_arguments(
            [
                SERVICE_GUARD_ARGUMENT.into(),
                SERVICE_GUARD_HOME_ARGUMENT.into(),
                home.clone().into_os_string(),
            ]
            .into_iter(),
        )
        .unwrap();
        assert_eq!(options, Some((home.clone(), false)));

        let options = parse_service_guard_arguments(
            [
                SERVICE_GUARD_ARGUMENT.into(),
                SERVICE_GUARD_HOME_ARGUMENT.into(),
                home.into_os_string(),
                SERVICE_GUARD_FREE_PORT_ARGUMENT.into(),
            ]
            .into_iter(),
        )
        .unwrap();
        assert_eq!(options, Some((PathBuf::from("owner-home"), true)));
        assert!(
            parse_service_guard_arguments([SERVICE_GUARD_ARGUMENT.into()].into_iter()).is_err()
        );
        assert_eq!(
            parse_service_guard_arguments(["--version".into()].into_iter()).unwrap(),
            None
        );
    }

    #[test]
    fn shutdown_verification_waits_for_the_local_port_to_close() {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let url = format!("http://{address}");

        assert!(!wait_for_port_release(&url, Duration::from_millis(20)));
        drop(listener);
        assert!(wait_for_port_release(&url, Duration::from_secs(1)));
    }

    #[cfg(any(unix, windows))]
    fn manager_with_waiting_child(paths: ApplicationPaths) -> ServerManager {
        let mut command = new_command(std::env::current_exe().unwrap());
        command
            .args([
                "--ignored",
                "--exact",
                "service::tests::readiness_child_waits",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_process_group(&mut command);
        let mut child = command.spawn().unwrap();
        let mut manager = ServerManager::new(paths);
        manager.guard_stdin = child.stdin.take();
        manager.child = Some(child);
        manager
    }

    #[cfg(any(unix, windows))]
    #[test]
    #[ignore]
    fn readiness_child_waits() {
        let _ = std::io::stdin().read_to_end(&mut Vec::new());
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn live_process_and_announced_address_do_not_make_a_refused_page_ready() {
        let temp = tempfile::tempdir().unwrap();
        let mut manager = manager_with_waiting_child(ApplicationPaths::from_home(temp.path()));
        let log_path = temp.path().join("server.log");
        manager.diagnostic_log = Some(Arc::new(Mutex::new(
            BoundedLog::open(&log_path, SERVER_LOG_MAX_BYTES).unwrap(),
        )));
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let url = format!(
            "http://{}/?token=do-not-log-fixture",
            listener.local_addr().unwrap()
        );
        drop(listener);
        assert_eq!(parse_web_url(&format!("dsh web: {url}")), Some(url.clone()));
        let error = manager
            .verify_web_ready_until(&url, || false, Instant::now() + Duration::from_millis(300))
            .unwrap_err();
        assert_eq!(error.code, "serviceNoAddress");
        assert!(manager.is_running());
        let log = fs::read_to_string(&log_path).unwrap();
        assert!(log.contains("ConnectionFailed; guard_running=true"));
        assert!(!log.contains("do-not-log-fixture"));
        assert_eq!(
            manager.verify_web_ready(&url, || true).unwrap_err().code,
            "deploymentCancelled"
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn service_readiness_waits_for_a_successful_document() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let mut manager = manager_with_waiting_child(ApplicationPaths::from_home(temp.path()));
        let log_path = temp.path().join("server.log");
        manager.diagnostic_log = Some(Arc::new(Mutex::new(
            BoundedLog::open(&log_path, SERVER_LOG_MAX_BYTES).unwrap(),
        )));
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            for status in ["500 Internal Server Error", "200 OK"] {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = [0; 2048];
                assert!(socket.read(&mut request).unwrap() > 0);
                let body = "<html>fixture</html>";
                write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        manager.verify_web_ready(&url, || false).unwrap();
        server.join().unwrap();
        drop(manager.guard_stdin.take());
        manager.child.as_mut().unwrap().wait().unwrap();
        // A previously healthy page cannot make a dead managed process ready.
        assert_eq!(
            manager.verify_web_ready(&url, || false).unwrap_err().code,
            "serviceNoAddress"
        );
        assert!(!manager.is_running());
        let log = fs::read_to_string(log_path).unwrap();
        assert!(log.contains("Web readiness verified"));
        assert_eq!(
            log.matches("guard exited: exit_code=0, hex=0x00000000")
                .count(),
            1
        );
        assert!(log.contains("ProcessUnavailable; guard_running=false"));
    }

    #[test]
    fn marketplace_readiness_requires_html_and_refuses_cross_origin_redirects() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            for (status, body) in [
                ("500 Internal Server Error", "<html>failure</html>"),
                ("200 OK", "still compiling"),
                ("302 Found", "<html>redirect</html>"),
                ("200 OK", "<!doctype html><html>Harness</html>"),
            ] {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = [0; 2048];
                let count = socket.read(&mut request).unwrap();
                assert!(count > 0);
                write!(socket, "HTTP/1.1 {status}\r\nContent-Length: {}\r\nLocation: http://example.invalid/elsewhere\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        assert_eq!(
            check_web_document(&client, &url),
            Err(WebReadinessFailure::HttpStatus(500))
        );
        assert_eq!(
            check_web_document(&client, &url),
            Err(WebReadinessFailure::NotHtml)
        );
        assert_eq!(
            check_web_document(&client, &url),
            Err(WebReadinessFailure::CrossOriginRedirect)
        );
        assert!(web_document_ready(&client, &url));
        server.join().unwrap();
    }

    #[test]
    fn marketplace_readiness_exchanges_bootstrap_token_for_an_in_memory_cookie() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let url = format!("http://{}/?token=fixture", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            for authenticated in [false, true] {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut reader = BufReader::new(socket.try_clone().unwrap());
                let mut request = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    request.push_str(&line);
                }
                if authenticated {
                    assert!(
                        request
                            .to_lowercase()
                            .contains("cookie: fixture-session=verified")
                    );
                    let body = "<html>Harness</html>";
                    write!(
                        socket,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                } else {
                    assert!(request.contains("/?token=fixture"));
                    socket.write_all(b"HTTP/1.1 302 Found\r\nLocation: /\r\nSet-Cookie: fixture-session=verified; HttpOnly; Path=/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                }
            }
        });
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        assert!(web_document_ready(&client, &url));
        server.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unix_process_group_closes_descendants_and_releases_their_port() {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let executable = std::env::current_exe().unwrap();
        let mut command = new_command(executable);
        command
            .args([
                "--ignored",
                "--exact",
                "service::tests::unix_process_group_parent_waits",
            ])
            .env("DSH_UNIX_PROCESS_GROUP_TEST_ADDRESS", address.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_process_group(&mut command);
        let mut child = command.spawn().unwrap();
        let pid = child.id();
        let url = format!("http://{address}");
        let deadline = Instant::now() + Duration::from_secs(5);
        while wait_for_port_release(&url, Duration::from_millis(20)) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!wait_for_port_release(&url, Duration::from_millis(20)));

        terminate_tree(pid, false);
        let deadline = Instant::now() + Duration::from_secs(5);
        while process_tree_alive(pid) && Instant::now() < deadline {
            let _ = child.try_wait();
            thread::sleep(Duration::from_millis(20));
        }
        if process_tree_alive(pid) {
            terminate_tree(pid, true);
        }
        let _ = child.wait();
        assert!(!process_tree_alive(pid));
        assert!(wait_for_port_release(&url, Duration::from_secs(2)));
    }

    #[cfg(unix)]
    #[test]
    fn unix_service_guard_stops_the_service_when_its_parent_pipe_closes() {
        let temp = tempfile::tempdir().unwrap();
        let paths = ApplicationPaths::from_home(temp.path().join("desktop"));
        paths.ensure_dirs().unwrap();
        fs::create_dir_all(paths.node_bin.parent().unwrap()).unwrap();
        fs::create_dir_all(paths.dsh_bin.parent().unwrap()).unwrap();
        symlink("/bin/sh", &paths.node_bin).unwrap();
        let service_pid = temp.path().join("service.pid");
        fs::write(
            &paths.dsh_bin,
            "echo $$ > \"$DSH_GUARD_TEST_PID\"\ntrap 'exit 0' TERM INT\nwhile :; do sleep 1; done\n",
        )
        .unwrap();

        let executable = std::env::current_exe().unwrap();
        let mut command = new_command(executable);
        command
            .args([
                "--ignored",
                "--exact",
                "service::tests::unix_service_guard_helper",
            ])
            .env("DSH_DESKTOP_HOME", &paths.app_home)
            .env("DSH_GUARD_TEST_PID", &service_pid)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_process_group(&mut command);
        let mut guard = GuardTestProcess(command.spawn().unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !service_pid.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(service_pid.exists());
        let pid = fs::read_to_string(&service_pid)
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap();

        drop(guard.0.stdin.take());
        let deadline = Instant::now() + SERVICE_GUARD_KILL_DELAY + Duration::from_secs(3);
        while guard.0.try_wait().unwrap().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(guard.0.try_wait().unwrap().is_some());
        let deadline = Instant::now() + Duration::from_secs(2);
        while unsafe { libc::kill(pid, 0) } == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }

    #[cfg(unix)]
    #[test]
    fn unix_service_guard_stops_descendants_after_the_service_root_exits() {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let temp = tempfile::tempdir().unwrap();
        let paths = ApplicationPaths::from_home(temp.path().join("desktop"));
        paths.ensure_dirs().unwrap();
        fs::create_dir_all(paths.node_bin.parent().unwrap()).unwrap();
        fs::create_dir_all(paths.dsh_bin.parent().unwrap()).unwrap();
        symlink("/bin/sh", &paths.node_bin).unwrap();
        let signal = temp.path().join("descendant-ready");
        fs::write(
            &paths.dsh_bin,
            "\"$DSH_GUARD_TEST_EXECUTABLE\" --ignored --exact service::tests::unix_guard_descendant_holds_port &\nwhile [ ! -f \"$DSH_GUARD_TEST_SIGNAL\" ]; do sleep 0.01; done\nexit 0\n",
        )
        .unwrap();

        let executable = std::env::current_exe().unwrap();
        let mut command = new_command(&executable);
        command
            .args([
                "--ignored",
                "--exact",
                "service::tests::unix_service_guard_helper",
            ])
            .env("DSH_DESKTOP_HOME", &paths.app_home)
            .env("DSH_GUARD_TEST_EXECUTABLE", &executable)
            .env("DSH_GUARD_TEST_ADDRESS", address.to_string())
            .env("DSH_GUARD_TEST_SIGNAL", &signal)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_process_group(&mut command);
        let mut guard = GuardTestProcess(command.spawn().unwrap());
        let url = format!("http://{address}");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !signal.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(signal.exists());
        let deadline = Instant::now() + Duration::from_secs(3);
        while guard.0.try_wait().unwrap().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(guard.0.try_wait().unwrap().is_some());
        assert!(wait_for_port_release(&url, Duration::from_secs(2)));
    }

    #[cfg(unix)]
    #[test]
    fn unix_service_guard_injects_the_overlay_before_app_arguments() {
        let temp = tempfile::tempdir().unwrap();
        let paths = ApplicationPaths::from_home(temp.path().join("desktop"));
        paths.ensure_dirs().unwrap();
        fs::create_dir_all(paths.node_bin.parent().unwrap()).unwrap();
        fs::create_dir_all(paths.dsh_bin.parent().unwrap()).unwrap();
        symlink("/bin/sh", &paths.node_bin).unwrap();
        let argv_file = temp.path().join("argv");
        // The fake "dsh web" records the arguments the guard passed it.
        fs::write(
            &paths.dsh_bin,
            "printf '%s\\n' \"$@\" > \"$DSH_GUARD_TEST_ARGV\"\n",
        )
        .unwrap();

        let executable = std::env::current_exe().unwrap();
        let mut command = new_command(executable);
        command
            .args([
                "--ignored",
                "--exact",
                "service::tests::unix_service_guard_helper",
            ])
            .env("DSH_DESKTOP_HOME", &paths.app_home)
            .env("DSH_GUARD_TEST_ARGV", &argv_file)
            .env(BALANCE_OVERLAY_ENV, "/tmp/dsh-test-overlay.yml")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_process_group(&mut command);
        let mut guard = GuardTestProcess(command.spawn().unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !argv_file.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(argv_file.exists());
        let args: Vec<String> = fs::read_to_string(&argv_file)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            args,
            ["web", "--patch", "/tmp/dsh-test-overlay.yml", "--no-open"]
        );
        // The service script exits at once, so the guard reaps it and the
        // group teardown ends the guard itself.
        let deadline = Instant::now() + Duration::from_secs(5);
        while guard.0.try_wait().unwrap().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(guard.0.try_wait().unwrap().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn unix_service_guard_without_overlay_still_disables_browser_handoff() {
        let temp = tempfile::tempdir().unwrap();
        let paths = ApplicationPaths::from_home(temp.path().join("desktop"));
        paths.ensure_dirs().unwrap();
        fs::create_dir_all(paths.node_bin.parent().unwrap()).unwrap();
        fs::create_dir_all(paths.dsh_bin.parent().unwrap()).unwrap();
        symlink("/bin/sh", &paths.node_bin).unwrap();
        let argv_file = temp.path().join("argv");
        fs::write(
            &paths.dsh_bin,
            "printf '%s\\n' \"$@\" > \"$DSH_GUARD_TEST_ARGV\"\n",
        )
        .unwrap();

        let executable = std::env::current_exe().unwrap();
        let mut command = new_command(executable);
        command
            .args([
                "--ignored",
                "--exact",
                "service::tests::unix_service_guard_helper",
            ])
            .env("DSH_DESKTOP_HOME", &paths.app_home)
            .env("DSH_GUARD_TEST_ARGV", &argv_file)
            .env_remove(BALANCE_OVERLAY_ENV)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_process_group(&mut command);
        let mut guard = GuardTestProcess(command.spawn().unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !argv_file.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(argv_file.exists());
        assert_eq!(fs::read_to_string(&argv_file).unwrap(), "web\n--no-open\n");
        let deadline = Instant::now() + Duration::from_secs(5);
        while guard.0.try_wait().unwrap().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(guard.0.try_wait().unwrap().is_some());
    }

    #[cfg(unix)]
    #[test]
    #[ignore]
    fn unix_service_guard_helper() {
        let paths = ApplicationPaths::from_environment().unwrap();
        run_service_guard(&paths, false).unwrap();
    }

    #[cfg(unix)]
    #[test]
    #[ignore]
    fn unix_guard_descendant_holds_port() {
        let address = std::env::var("DSH_GUARD_TEST_ADDRESS")
            .unwrap()
            .parse::<SocketAddr>()
            .unwrap();
        let _listener = std::net::TcpListener::bind(address).unwrap();
        fs::write(std::env::var_os("DSH_GUARD_TEST_SIGNAL").unwrap(), b"ready").unwrap();
        thread::sleep(Duration::from_secs(30));
    }

    #[cfg(unix)]
    #[test]
    #[ignore]
    fn unix_process_group_parent_waits() {
        let executable = std::env::current_exe().unwrap();
        let mut command = new_command(executable);
        command
            .args([
                "--ignored",
                "--exact",
                "service::tests::unix_process_group_grandchild_holds_port",
            ])
            .env(
                "DSH_UNIX_PROCESS_GROUP_TEST_ADDRESS",
                std::env::var_os("DSH_UNIX_PROCESS_GROUP_TEST_ADDRESS").unwrap(),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = command.spawn().unwrap();
        thread::sleep(Duration::from_secs(30));
        let _ = child.kill();
        let _ = child.wait();
    }

    #[cfg(unix)]
    #[test]
    #[ignore]
    fn unix_process_group_grandchild_holds_port() {
        let address = std::env::var("DSH_UNIX_PROCESS_GROUP_TEST_ADDRESS")
            .unwrap()
            .parse::<SocketAddr>()
            .unwrap();
        let _listener = std::net::TcpListener::bind(address).unwrap();
        thread::sleep(Duration::from_secs(30));
    }

    #[cfg(windows)]
    #[test]
    fn windows_snapshot_outer_guard_allows_pipe_cleanup_before_escalation() {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let temp = tempfile::tempdir().unwrap();
        let signal = temp.path().join("guard-child-ready");
        let executable = std::env::current_exe().unwrap();
        let mut command = new_command(executable);
        command
            .args([
                "--ignored",
                "--exact",
                "service::tests::windows_service_guard_helper",
            ])
            .env("DSH_WINDOWS_GUARD_TEST_ADDRESS", address.to_string())
            .env("DSH_WINDOWS_GUARD_TEST_SIGNAL", &signal)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_process_group(&mut command);
        let mut guard = GuardTestProcess(command.spawn().unwrap());
        let outer_guard = WindowsProcessGuard::attach_snapshot(&guard.0).unwrap();
        let url = format!("http://{address}");
        let deadline = Instant::now() + Duration::from_secs(5);
        while (!signal.exists() || wait_for_port_release(&url, Duration::from_millis(20)))
            && Instant::now() < deadline
        {
            outer_guard.observe().unwrap();
            thread::sleep(Duration::from_millis(20));
        }
        outer_guard.observe().unwrap();
        assert!(signal.exists());
        assert!(!wait_for_port_release(&url, Duration::from_millis(20)));

        drop(guard.0.stdin.take());
        let deadline = Instant::now() + SERVICE_GUARD_KILL_DELAY + Duration::from_secs(3);
        while guard.0.try_wait().unwrap().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(guard.0.try_wait().unwrap().is_some());
        outer_guard.terminate().unwrap();
        assert!(
            outer_guard
                .wait_until_empty(Duration::from_secs(2))
                .unwrap()
        );
        assert!(wait_for_port_release(&url, Duration::from_secs(2)));
    }

    #[cfg(windows)]
    #[test]
    fn windows_service_guard_stops_descendants_after_the_service_root_exits() {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let temp = tempfile::tempdir().unwrap();
        let signal = temp.path().join("orphan-descendant-ready");
        let executable = std::env::current_exe().unwrap();
        let mut command = new_command(executable);
        command
            .args([
                "--ignored",
                "--exact",
                "service::tests::windows_service_guard_root_exit_helper",
            ])
            .env("DSH_WINDOWS_GUARD_TEST_ADDRESS", address.to_string())
            .env("DSH_WINDOWS_GUARD_TEST_SIGNAL", &signal)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_process_group(&mut command);
        let mut guard = GuardTestProcess(command.spawn().unwrap());
        let url = format!("http://{address}");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !signal.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(signal.exists());
        let deadline = Instant::now() + Duration::from_secs(5);
        while guard.0.try_wait().unwrap().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(guard.0.try_wait().unwrap().is_some());
        assert!(wait_for_port_release(&url, Duration::from_secs(2)));
    }

    #[cfg(windows)]
    #[test]
    #[ignore]
    fn windows_service_guard_helper() {
        let executable = std::env::current_exe().unwrap();
        let mut command = new_command(executable);
        command
            .args([
                "--ignored",
                "--exact",
                "service::tests::windows_service_guard_child_holds_port",
            ])
            .env(
                "DSH_WINDOWS_GUARD_TEST_ADDRESS",
                std::env::var_os("DSH_WINDOWS_GUARD_TEST_ADDRESS").unwrap(),
            )
            .env(
                "DSH_WINDOWS_GUARD_TEST_SIGNAL",
                std::env::var_os("DSH_WINDOWS_GUARD_TEST_SIGNAL").unwrap(),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_process_group(&mut command);
        run_windows_guarded_service(command, Arc::new(GuardDiagnostics::without_file())).unwrap();
    }

    #[cfg(windows)]
    #[test]
    #[ignore]
    fn windows_service_guard_child_holds_port() {
        let address = std::env::var("DSH_WINDOWS_GUARD_TEST_ADDRESS")
            .unwrap()
            .parse::<SocketAddr>()
            .unwrap();
        let _listener = std::net::TcpListener::bind(address).unwrap();
        fs::write(
            std::env::var_os("DSH_WINDOWS_GUARD_TEST_SIGNAL").unwrap(),
            b"ready",
        )
        .unwrap();
        thread::sleep(Duration::from_secs(30));
    }

    #[cfg(windows)]
    #[test]
    #[ignore]
    fn windows_service_guard_root_exit_helper() {
        let executable = std::env::current_exe().unwrap();
        let mut command = new_command(executable);
        command
            .args([
                "--ignored",
                "--exact",
                "service::tests::windows_service_root_exits_with_descendant",
            ])
            .env(
                "DSH_WINDOWS_GUARD_TEST_ADDRESS",
                std::env::var_os("DSH_WINDOWS_GUARD_TEST_ADDRESS").unwrap(),
            )
            .env(
                "DSH_WINDOWS_GUARD_TEST_SIGNAL",
                std::env::var_os("DSH_WINDOWS_GUARD_TEST_SIGNAL").unwrap(),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_process_group(&mut command);
        run_windows_guarded_service(command, Arc::new(GuardDiagnostics::without_file())).unwrap();
    }

    #[cfg(windows)]
    #[test]
    #[ignore]
    fn windows_service_root_exits_with_descendant() {
        let executable = std::env::current_exe().unwrap();
        let mut command = new_command(executable);
        command
            .args([
                "--ignored",
                "--exact",
                "service::tests::windows_service_guard_child_holds_port",
            ])
            .env(
                "DSH_WINDOWS_GUARD_TEST_ADDRESS",
                std::env::var_os("DSH_WINDOWS_GUARD_TEST_ADDRESS").unwrap(),
            )
            .env(
                "DSH_WINDOWS_GUARD_TEST_SIGNAL",
                std::env::var_os("DSH_WINDOWS_GUARD_TEST_SIGNAL").unwrap(),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_process_group(&mut command);
        let _descendant = command.spawn().unwrap();
        let signal = PathBuf::from(std::env::var_os("DSH_WINDOWS_GUARD_TEST_SIGNAL").unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !signal.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(signal.exists());
    }

    #[cfg(windows)]
    #[test]
    fn windows_process_guard_closes_descendants_and_releases_their_port() {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let temp = tempfile::tempdir().unwrap();
        let signal = temp.path().join("attached");
        let executable = std::env::current_exe().unwrap();
        let mut command = new_command(executable);
        command
            .args([
                "--ignored",
                "--exact",
                "service::tests::windows_job_parent_waits",
            ])
            .env("DSH_WINDOWS_JOB_TEST_ADDRESS", address.to_string())
            .env("DSH_WINDOWS_JOB_TEST_SIGNAL", &signal)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_process_group(&mut command);
        let mut child = command.spawn().unwrap();
        let job = WindowsProcessGuard::attach_snapshot(&child).unwrap();
        fs::write(&signal, b"attached").unwrap();
        let url = format!("http://{address}");
        let deadline = Instant::now() + Duration::from_secs(5);
        while wait_for_port_release(&url, Duration::from_millis(20)) && Instant::now() < deadline {
            job.observe().unwrap();
            thread::sleep(Duration::from_millis(20));
        }
        job.observe().unwrap();
        assert!(!wait_for_port_release(&url, Duration::from_millis(20)));

        drop(job);
        let deadline = Instant::now() + Duration::from_secs(5);
        while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(child.try_wait().unwrap().is_some());
        assert!(wait_for_port_release(&url, Duration::from_secs(2)));
    }

    #[cfg(windows)]
    #[test]
    #[ignore]
    fn windows_job_parent_waits() {
        let signal = PathBuf::from(std::env::var_os("DSH_WINDOWS_JOB_TEST_SIGNAL").unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !signal.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(signal.exists());
        let executable = std::env::current_exe().unwrap();
        let mut command = new_command(executable);
        command
            .args([
                "--ignored",
                "--exact",
                "service::tests::windows_job_grandchild_holds_port",
            ])
            .env(
                "DSH_WINDOWS_JOB_TEST_ADDRESS",
                std::env::var_os("DSH_WINDOWS_JOB_TEST_ADDRESS").unwrap(),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_process_group(&mut command);
        let mut child = command.spawn().unwrap();
        thread::sleep(Duration::from_secs(30));
        let _ = child.kill();
        let _ = child.wait();
    }

    #[cfg(windows)]
    #[test]
    #[ignore]
    fn windows_job_grandchild_holds_port() {
        let address = std::env::var("DSH_WINDOWS_JOB_TEST_ADDRESS")
            .unwrap()
            .parse::<SocketAddr>()
            .unwrap();
        let _listener = std::net::TcpListener::bind(address).unwrap();
        thread::sleep(Duration::from_secs(30));
    }
}
