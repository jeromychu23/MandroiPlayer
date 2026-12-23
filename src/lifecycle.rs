//! Managed Android VM lifecycle controller:
//! - 4-dimensional instance identity verification (instance_uid, canonical data_root/avd_dir,
//!   PID + process lstart, ADB serial + `emu avd name` + `emu avd path`)
//! - Atomic cross-process operation mutex (`OperationMutexGuard`) preventing GUI/CLI races
//! - Concurrent stdout/stderr pipe draining during command execution (zero pipe deadlock)
//! - Safe reconnect preserving already-running VMs across any foreground app (game/Play/Launcher)
//! - Verified legacy advanced controls (custom size/orientation, reset display, APK install, nav keys, fullscreen)
//! - Safe targeted shutdown and recovery (retains lock if shutdown unconfirmed or lock corrupt)

use crate::ime::{
    base64_encode, safe_status_summary, GuestImeAction, MANDROI_IME_ACTION_COMMIT_B64,
    MANDROI_IME_ACTION_DELETE_BACKWARD, MANDROI_IME_COMPONENT, MANDROI_IME_PACKAGE,
};
use crate::instance::{
    allocate_managed_port, evaluate_process_identity, inspect_system_process,
    validate_isolated_avd_id, InstanceLock, InstanceProfile, IsolatedStore, LockInspection,
    OperationMutexGuard, ProcessIdentityStatus, ProcessQuery, ProvisionOutcome,
};
use crate::runtime::{RuntimeOrigin, RuntimeProbe};
use crate::storage::{
    avd_sparse_disk_usage_bytes, host_disk_free_bytes, parse_guest_df_k_output, StorageReport,
};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub const PLAY_STORE_PKG: &str = "com.android.vending";
pub const PLAY_SERVICES_PKG: &str = "com.google.android.gms";
const MAX_CAPTURED_OUTPUT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootStage {
    Stopped,
    Preflight,
    LaunchingProcess,
    WaitingForAdbTarget,
    WaitingForBootCompleted,
    WaitingForHomeReady,
    VerifyingGooglePlay,
    OpeningPlayStore,
    Ready,
    Stopping,
    Failed,
}

impl BootStage {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Stopped => "已關機",
            Self::Preflight => "環境與隔離配置檢查中",
            Self::LaunchingProcess => "正在啟動受管模擬器",
            Self::WaitingForAdbTarget => "等待 ADB 連線與四維身分驗證",
            Self::WaitingForBootCompleted => "等待 Android 系統開機完成",
            Self::WaitingForHomeReady => "等待 Android 前景畫面就緒",
            Self::VerifyingGooglePlay => "驗證 Google Play 商店與服務",
            Self::OpeningPlayStore => "正在開啟 Google Play 商店",
            Self::Ready => "執行中（受管裝置已驗證）",
            Self::Stopping => "正在安全關機",
            Self::Failed => "操作失敗",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LifecycleTimeouts {
    pub command_timeout: Duration,
    pub adb_online_timeout: Duration,
    pub boot_completed_timeout: Duration,
    pub home_ready_timeout: Duration,
    pub play_launch_timeout: Duration,
    pub shutdown_timeout: Duration,
    pub poll_interval: Duration,
}

impl Default for LifecycleTimeouts {
    fn default() -> Self {
        Self {
            command_timeout: Duration::from_secs(15),
            adb_online_timeout: Duration::from_secs(60),
            boot_completed_timeout: Duration::from_secs(150),
            home_ready_timeout: Duration::from_secs(60),
            play_launch_timeout: Duration::from_secs(45),
            shutdown_timeout: Duration::from_secs(30),
            poll_interval: Duration::from_millis(800),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdbDeviceEntry {
    pub serial: String,
    pub state: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlayAvailability {
    pub play_store_path: String,
    pub play_services_path: String,
    pub play_store_enabled: bool,
    pub play_services_enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestDisplayMetrics {
    pub effective_width: Option<u32>,
    pub effective_height: Option<u32>,
    pub effective_dpi: Option<u32>,
    pub smallest_screen_width_dp: Option<u32>,
    pub screen_layout_size: String,
    pub is_tablet_large_screen: bool,
    pub has_wm_override: bool,
    pub raw_am_config: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadyReport {
    pub instance_uid: String,
    pub avd_id: String,
    pub serial: String,
    pub pid: u32,
    pub runtime_origin: RuntimeOrigin,
    pub api_dir: String,
    pub provision: ProvisionOutcome,
    pub reconnected: bool,
    pub boot_elapsed_ms: u128,
    pub wm_size: String,
    pub wm_density: String,
    pub display_metrics: GuestDisplayMetrics,
    /// True when reconnecting to a live VM whose running hardware (size/DPI) differs from
    /// saved profile/config.ini — NEVER falsely reports new hardware as active until cold restart!
    pub hardware_changes_pending_restart: bool,
    pub play: PlayAvailability,
    pub foreground_window: String,
    pub storage: StorageReport,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LifecycleError {
    pub stage: BootStage,
    pub code: &'static str,
    pub message: String,
    pub remediation: String,
    /// True if an already-running managed VM was preserved alive when a later step failed.
    pub vm_still_running: bool,
}

impl std::fmt::Display for LifecycleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "[{} / {}] {}（建議：{}）",
            self.stage.label(),
            self.code,
            self.message,
            self.remediation
        )
    }
}

#[derive(Clone, Debug)]
pub struct CmdResult {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

pub trait ManagedProcess {
    fn pid(&self) -> u32;
    fn try_exit_status(&mut self) -> Option<String>;
    fn terminate(&mut self);
}

pub trait CommandRunner {
    fn run(&self, program: &Path, args: &[String], timeout: Duration) -> Result<CmdResult, String>;

    fn spawn_emulator(
        &self,
        emulator: &Path,
        args: &[String],
        envs: &HashMap<String, String>,
        log_path: &Path,
    ) -> Result<Box<dyn ManagedProcess>, String>;

    fn inspect_process(&self, pid: u32) -> ProcessQuery;

    fn kill_pid(&self, pid: u32);

    fn sleep(&self, dur: Duration);
}

struct SystemManagedProcess {
    child: Child,
}

impl ManagedProcess for SystemManagedProcess {
    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn try_exit_status(&mut self) -> Option<String> {
        match self.child.try_wait() {
            Ok(Some(status)) => Some(status.to_string()),
            _ => None,
        }
    }

    fn terminate(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[allow(dead_code)]
pub struct SystemRunner;

fn drain_pipe_capped<R: Read + Send + 'static>(mut reader: R) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut out = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if out.len() < MAX_CAPTURED_OUTPUT_BYTES {
                        let keep = (MAX_CAPTURED_OUTPUT_BYTES - out.len()).min(n);
                        out.extend_from_slice(&buf[..keep]);
                    }
                    // Continue draining remaining bytes to EOF so child never blocks on a full pipe!
                }
                Err(_) => break,
            }
        }
        out
    })
}

impl CommandRunner for SystemRunner {
    fn run(&self, program: &Path, args: &[String], timeout: Duration) -> Result<CmdResult, String> {
        run_command_with_env(program, args, None, timeout)
    }

    fn spawn_emulator(
        &self,
        emulator: &Path,
        args: &[String],
        envs: &HashMap<String, String>,
        log_path: &Path,
    ) -> Result<Box<dyn ManagedProcess>, String> {
        spawn_emulator_with_env(emulator, args, envs, log_path)
    }

    fn inspect_process(&self, pid: u32) -> ProcessQuery {
        inspect_system_process(pid)
    }

    fn kill_pid(&self, pid: u32) {
        let _ = Command::new("/bin/kill")
            .args(["-TERM", &pid.to_string()])
            .status();
    }

    fn sleep(&self, dur: Duration) {
        thread::sleep(dur);
    }
}

/// Builds isolated environment variables so `adb` and `emulator` keep ALL writable state
/// (`adbkey`, emulator settings, AVDs, locks) strictly inside `store.data_root` —
/// never inside `.app` and never touching `~/.android` — and optionally bind ADB to a
/// dedicated non-5037 loopback port.
pub fn build_isolated_subprocess_env(
    store: &IsolatedStore,
    sdk_root: Option<&Path>,
    adb_server_port: Option<u16>,
) -> Result<HashMap<String, String>, String> {
    let android_home = store.ensure_writable_android_home()?;
    let mut envs = HashMap::new();
    envs.insert(
        "ANDROID_AVD_HOME".into(),
        store.avd_home.to_string_lossy().into_owned(),
    );
    envs.insert(
        "ANDROID_USER_HOME".into(),
        android_home.to_string_lossy().into_owned(),
    );
    envs.insert(
        "ANDROID_EMULATOR_HOME".into(),
        android_home.to_string_lossy().into_owned(),
    );
    envs.insert(
        "ANDROID_PREFS_ROOT".into(),
        store.data_root.to_string_lossy().into_owned(),
    );
    if let Some(root) = sdk_root {
        let root_str = root.to_string_lossy().into_owned();
        envs.insert("ANDROID_SDK_ROOT".into(), root_str.clone());
        envs.insert("ANDROID_HOME".into(), root_str);
    }
    if let Some(port) = adb_server_port {
        envs.insert("ANDROID_ADB_SERVER_PORT".into(), port.to_string());
    }
    Ok(envs)
}

/// System runner scoped to an `IsolatedStore` with writable `android-home` and optional
/// dedicated loopback `ANDROID_ADB_SERVER_PORT`.
#[derive(Clone, Debug)]
pub struct ScopedSystemRunner {
    pub extra_env: HashMap<String, String>,
}

impl ScopedSystemRunner {
    pub fn for_runtime(
        store: &IsolatedStore,
        probe: &RuntimeProbe,
        adb_server_port: Option<u16>,
    ) -> Self {
        let extra_env =
            build_isolated_subprocess_env(store, probe.root.as_deref(), adb_server_port)
                .unwrap_or_default();
        Self { extra_env }
    }
}

impl CommandRunner for ScopedSystemRunner {
    fn run(&self, program: &Path, args: &[String], timeout: Duration) -> Result<CmdResult, String> {
        run_command_with_env(program, args, Some(&self.extra_env), timeout)
    }

    fn spawn_emulator(
        &self,
        emulator: &Path,
        args: &[String],
        envs: &HashMap<String, String>,
        log_path: &Path,
    ) -> Result<Box<dyn ManagedProcess>, String> {
        let mut merged = self.extra_env.clone();
        for (k, v) in envs {
            merged.insert(k.clone(), v.clone());
        }
        spawn_emulator_with_env(emulator, args, &merged, log_path)
    }

    fn inspect_process(&self, pid: u32) -> ProcessQuery {
        inspect_system_process(pid)
    }

    fn kill_pid(&self, pid: u32) {
        let _ = Command::new("/bin/kill")
            .args(["-TERM", &pid.to_string()])
            .status();
    }

    fn sleep(&self, dur: Duration) {
        thread::sleep(dur);
    }
}

fn run_command_with_env(
    program: &Path,
    args: &[String],
    extra_env: Option<&HashMap<String, String>>,
    timeout: Duration,
) -> Result<CmdResult, String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(envs) = extra_env {
        cmd.envs(envs).env_remove("ADB_VENDOR_KEYS");
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("無法執行命令（{}）：{e}", program.display()))?;

    // Drain stdout and stderr concurrently while waiting so large outputs (>64KB) never deadlock!
    let stdout_handle = child.stdout.take().map(drain_pipe_capped);
    let stderr_handle = child.stderr.take().map(drain_pipe_capped);

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(h) = stdout_handle {
                        let _ = h.join();
                    }
                    if let Some(h) = stderr_handle {
                        let _ = h.join();
                    }
                    return Err(format!(
                        "命令執行逾時（>{}s）：{} {}",
                        timeout.as_secs(),
                        program.display(),
                        args.join(" ")
                    ));
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("等待命令失敗：{e}"));
            }
        }
    };

    let stdout_bytes = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr_bytes = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    Ok(CmdResult {
        success: status.success(),
        stdout: String::from_utf8_lossy(&stdout_bytes).trim().to_owned(),
        stderr: String::from_utf8_lossy(&stderr_bytes).trim().to_owned(),
    })
}

fn spawn_emulator_with_env(
    emulator: &Path,
    args: &[String],
    envs: &HashMap<String, String>,
    log_path: &Path,
) -> Result<Box<dyn ManagedProcess>, String> {
    let stdout_log = File::create(log_path)
        .map_err(|e| format!("無法建立模擬器記錄檔（{}）：{e}", log_path.display()))?;
    let stderr_log = stdout_log
        .try_clone()
        .map_err(|e| format!("無法複製記錄檔控制代碼：{e}"))?;

    let child = Command::new(emulator)
        .args(args)
        .envs(envs)
        .env_remove("ADB_VENDOR_KEYS")
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_log))
        .stderr(Stdio::from(stderr_log))
        .spawn()
        .map_err(|e| format!("啟動模擬器失敗：{e}"))?;

    Ok(Box::new(SystemManagedProcess { child }))
}

pub fn parse_adb_devices(output: &str) -> Vec<AdbDeviceEntry> {
    output
        .lines()
        .skip(1)
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let serial = parts.next()?.to_owned();
            let state = parts.next()?.to_owned();
            Some(AdbDeviceEntry { serial, state })
        })
        .collect()
}

fn adb_args(serial: &str, rest: &[&str]) -> Vec<String> {
    let mut args = Vec::with_capacity(rest.len() + 2);
    args.push("-s".into());
    args.push(serial.into());
    args.extend(rest.iter().map(|s| (*s).to_owned()));
    args
}

/// 4-dimensional managed target verification:
/// 1. `lock.avd_id` has isolated prefix and matches `store`'s canonical data_root & avd_dir
/// 2. OS process `lock.pid` passes `lstart` + command + port identity check
/// 3. `adb devices -l` shows `lock.serial` in state `device`
/// 4. `adb -s <serial> emu avd name` == `lock.avd_id` AND `adb -s <serial> emu avd path` == `lock.canonical_avd_dir`
pub fn verify_managed_instance_identity(
    runner: &dyn CommandRunner,
    adb: &Path,
    store: &IsolatedStore,
    lock: &InstanceLock,
    timeout: Duration,
) -> Result<(), LifecycleError> {
    validate_isolated_avd_id(&lock.avd_id).map_err(|msg| LifecycleError {
        stage: BootStage::WaitingForAdbTarget,
        code: "UNSAFE_AVD_ID",
        message: msg,
        remediation: "僅允許操作 MandroiPlayer 專屬隔離裝置，禁止指向私人 AVD。".into(),
        vm_still_running: false,
    })?;

    let expected_root = store.canonical_data_root().map_err(|e| LifecycleError {
        stage: BootStage::WaitingForAdbTarget,
        code: "DATA_ROOT_INVALID",
        message: e,
        remediation: "檢查受管資料目錄權限且不可為符號連結。".into(),
        vm_still_running: false,
    })?;
    let expected_avd_dir = store
        .canonical_avd_dir(&lock.avd_id)
        .map_err(|e| LifecycleError {
            stage: BootStage::WaitingForAdbTarget,
            code: "AVD_PATH_INVALID",
            message: e,
            remediation: "檢查受管隔離 AVD 目錄權限且不可為符號連結。".into(),
            vm_still_running: false,
        })?;
    let lock_root = fs::canonicalize(&lock.canonical_data_root)
        .unwrap_or_else(|_| lock.canonical_data_root.clone());
    let lock_avd_dir = fs::canonicalize(&lock.canonical_avd_dir)
        .unwrap_or_else(|_| lock.canonical_avd_dir.clone());
    if lock_root != expected_root {
        return Err(LifecycleError {
            stage: BootStage::WaitingForAdbTarget,
            code: "DATA_ROOT_MISMATCH",
            message: format!(
                "安全目標驗證拒絕：鎖檔資料目錄 '{}' 與目前受管目錄 '{}' 不符。",
                lock_root.display(),
                expected_root.display()
            ),
            remediation: "避免跨資料目錄混用同名實例。".into(),
            vm_still_running: false,
        });
    }
    if lock_avd_dir != expected_avd_dir || !lock_avd_dir.starts_with(&expected_root) {
        return Err(LifecycleError {
            stage: BootStage::WaitingForAdbTarget,
            code: "AVD_PATH_MISMATCH",
            message: format!(
                "安全目標驗證拒絕：鎖檔 AVD 路徑 '{}' 與受管目錄推導路徑 '{}' 不一致。",
                lock_avd_dir.display(),
                expected_avd_dir.display()
            ),
            remediation: "已保留鎖檔並拒絕任何跨目錄操作。".into(),
            vm_still_running: false,
        });
    }

    // Check OS process identity (PID + mandatory lstart + exact command tokens)
    match evaluate_process_identity(lock, runner.inspect_process(lock.pid)) {
        ProcessIdentityStatus::AliveVerified(_) => {}
        ProcessIdentityStatus::ConfirmedDead => {
            return Err(LifecycleError {
                stage: BootStage::WaitingForAdbTarget,
                code: "MANAGED_PROCESS_DEAD",
                message: format!("受管模擬器行程（PID {}）已不存在。", lock.pid),
                remediation: "請執行「異常安全復原」清理失效鎖檔後重新啟動。".into(),
                vm_still_running: false,
            });
        }
        ProcessIdentityStatus::QueryUnavailable(reason) => {
            return Err(LifecycleError {
                stage: BootStage::WaitingForAdbTarget,
                code: "PROCESS_QUERY_UNAVAILABLE",
                message: format!("無法取得行程快照以確認身分（{reason}），拒絕操作並保留鎖檔。"),
                remediation: "請稍後重試，切勿在身分不明時強行關機或清鎖。".into(),
                vm_still_running: true,
            });
        }
        ProcessIdentityStatus::PidReused(reason)
        | ProcessIdentityStatus::IdentityMismatch(reason) => {
            return Err(LifecycleError {
                stage: BootStage::WaitingForAdbTarget,
                code: "PROCESS_IDENTITY_MISMATCH",
                message: format!("行程身分驗證失敗（拒絕操作）：{reason}"),
                remediation: "目標 PID 非本次受管實例，已中止操作以保護其他程序。".into(),
                vm_still_running: false,
            });
        }
    }

    if !lock.serial.starts_with("emulator-") {
        return Err(LifecycleError {
            stage: BootStage::WaitingForAdbTarget,
            code: "UNTRUSTED_TARGET_SERIAL",
            message: format!("目標裝置 {} 非本機受管模擬器端點。", lock.serial),
            remediation: "禁止對實體機或非受管端點執行操作。".into(),
            vm_still_running: false,
        });
    }

    let list_res = runner
        .run(adb, &["devices".into(), "-l".into()], timeout)
        .map_err(|e| LifecycleError {
            stage: BootStage::WaitingForAdbTarget,
            code: "ADB_LIST_FAILED",
            message: e,
            remediation: "確認 ADB 工具可執行並重試。".into(),
            vm_still_running: true,
        })?;
    if !list_res.success {
        return Err(LifecycleError {
            stage: BootStage::WaitingForAdbTarget,
            code: "ADB_LIST_FAILED",
            message: format!("adb devices 失敗：{}", list_res.stderr),
            remediation: "檢查本機 ADB 服務狀態。".into(),
            vm_still_running: true,
        });
    }

    let devices = parse_adb_devices(&list_res.stdout);
    let online = devices
        .iter()
        .any(|d| d.serial == lock.serial && d.state == "device");
    if !online {
        return Err(LifecycleError {
            stage: BootStage::WaitingForAdbTarget,
            code: "TARGET_NOT_ONLINE",
            message: format!("受管裝置 {} 尚未進入 ADB device 就緒狀態。", lock.serial),
            remediation: "等待模擬器完成啟動後重試。".into(),
            vm_still_running: true,
        });
    }

    // Verify `emu avd name`
    let name_res = runner
        .run(adb, &adb_args(&lock.serial, &["emu", "avd", "name"]), timeout)
        .map_err(|e| LifecycleError {
            stage: BootStage::WaitingForAdbTarget,
            code: "AVD_NAME_QUERY_FAILED",
            message: e,
            remediation: "確認模擬器 console 埠未遭占用。".into(),
            vm_still_running: true,
        })?;
    let reported_name = name_res
        .stdout
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && *l != "OK")
        .unwrap_or("");
    if !name_res.success || reported_name != lock.avd_id {
        return Err(LifecycleError {
            stage: BootStage::WaitingForAdbTarget,
            code: "TARGET_IDENTITY_MISMATCH",
            message: format!(
                "安全目標驗證拒絕：{} 回報 AVD 名稱 '{}' 與預期 '{}' 不符。",
                lock.serial, reported_name, lock.avd_id
            ),
            remediation: "該埠屬於其他模擬器，已拒絕所有操作。".into(),
            vm_still_running: false,
        });
    }

    // Verify `emu avd path` matches our exact canonical isolated AVD directory!
    let path_res = runner
        .run(adb, &adb_args(&lock.serial, &["emu", "avd", "path"]), timeout)
        .map_err(|e| LifecycleError {
            stage: BootStage::WaitingForAdbTarget,
            code: "AVD_PATH_QUERY_FAILED",
            message: format!("查詢受管裝置路徑失敗：{e}"),
            remediation: "無法確認端點歸屬於目前受管資料目錄，已拒絕操作。".into(),
            vm_still_running: true,
        })?;
    let reported_path_str = path_res
        .stdout
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && *l != "OK")
        .unwrap_or("");
    if !path_res.success || reported_path_str.is_empty() {
        return Err(LifecycleError {
            stage: BootStage::WaitingForAdbTarget,
            code: "ENDPOINT_PATH_UNVERIFIED",
            message: format!(
                "安全目標驗證拒絕：{} 無法回報有效的 emu avd path，拒絕假設其為目前受管實例。",
                lock.serial
            ),
            remediation: "請確認受管實例正常運行並重試。".into(),
            vm_still_running: true,
        });
    }
    let reported_path = PathBuf::from(reported_path_str);
    let canon_reported = fs::canonicalize(&reported_path).unwrap_or(reported_path);
    if canon_reported != expected_avd_dir || canon_reported != lock_avd_dir {
        return Err(LifecycleError {
            stage: BootStage::WaitingForAdbTarget,
            code: "ENDPOINT_PATH_MISMATCH",
            message: format!(
                "安全目標驗證拒絕：{} 指向不同資料目錄 '{}'（預期 '{}'），已拒絕操作。",
                lock.serial,
                canon_reported.display(),
                expected_avd_dir.display()
            ),
            remediation: "該端點屬於另一份資料目錄的同名 AVD，已中止操作以防止誤關他處實例。".into(),
            vm_still_running: false,
        });
    }

    Ok(())
}

/// Truthful live state reported to the GUI asynchronously on startup/reopen/refresh.
/// Clearly separates `RunningNotReady` (booting / offline), `Operational` (booted, e.g. game),
/// and `PlayStoreForeground` (booted with Google Play in foreground).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiveInstanceState {
    Stopped,
    Checking,
    RunningNotReady {
        lock: InstanceLock,
        reason: String,
    },
    Operational {
        lock: InstanceLock,
        foreground: String,
    },
    PlayStoreForeground {
        lock: InstanceLock,
        foreground: String,
    },
    StaleDead {
        lock: InstanceLock,
    },
    Error {
        code: &'static str,
        message: String,
    },
}

/// Asynchronously probes the real state of a managed instance without mutating foreground apps.
/// NEVER reports Ready/Operational when ADB is offline or `sys.boot_completed` is not `1`.
pub fn probe_live_instance_state(
    runner: &dyn CommandRunner,
    probe: &RuntimeProbe,
    store: &IsolatedStore,
    avd_id: &str,
    timeout: Duration,
) -> LiveInstanceState {
    match store.inspect_lock(avd_id, |pid| runner.inspect_process(pid)) {
        LockInspection::NoLock => LiveInstanceState::Stopped,
        LockInspection::StaleDead { lock } => LiveInstanceState::StaleDead { lock },
        LockInspection::UnreadableOrCorrupt(reason) => LiveInstanceState::Error {
            code: "LOCK_CORRUPTED_OR_UNREADABLE",
            message: format!("受管鎖檔無法讀取或已損毀（{reason}），已保留鎖檔避免誤判存活實例。"),
        },
        LockInspection::QueryUnavailable { lock, reason } => LiveInstanceState::Error {
            code: "PROCESS_QUERY_UNAVAILABLE",
            message: format!("無法確認受管行程 PID {} 狀態（{reason}），已保留鎖檔。", lock.pid),
        },
        LockInspection::IdentityConflict { lock, reason } => LiveInstanceState::Error {
            code: "PROCESS_IDENTITY_MISMATCH",
            message: format!("鎖檔 PID {} 發生身分衝突（{reason}），已拒絕操作並保留鎖檔。", lock.pid),
        },
        LockInspection::ActiveManaged(lock) => {
            let Some(adb) = probe.adb.as_deref() else {
                return LiveInstanceState::RunningNotReady {
                    lock,
                    reason: "受管行程在運行中，但找不到 ADB 執行檔以核對就緒狀態。".into(),
                };
            };

            if let Err(err) = verify_managed_instance_identity(runner, adb, store, &lock, timeout) {
                return match err.code {
                    "TARGET_NOT_ONLINE" | "ADB_LIST_FAILED" | "AVD_NAME_QUERY_FAILED" | "AVD_PATH_QUERY_FAILED" | "ENDPOINT_PATH_UNVERIFIED" => {
                        LiveInstanceState::RunningNotReady {
                            lock,
                            reason: format!("已在運行但尚未就緒／離線（{}）", err.code),
                        }
                    }
                    _ => LiveInstanceState::Error {
                        code: err.code,
                        message: err.message,
                    },
                };
            }

            // Must verify real boot completion (`sys.boot_completed=1` + `pm path android`)
            let boot_ok = runner
                .run(adb, &adb_args(&lock.serial, &["shell", "getprop", "sys.boot_completed"]), timeout)
                .is_ok_and(|r| r.success && r.stdout.trim() == "1");
            if !boot_ok {
                return LiveInstanceState::RunningNotReady {
                    lock,
                    reason: "已在運行（Android 尚未完成開機）".into(),
                };
            }
            let pm_ok = runner
                .run(adb, &adb_args(&lock.serial, &["shell", "pm", "path", "android"]), timeout)
                .is_ok_and(|r| r.success && r.stdout.contains("package:"));
            if !pm_ok {
                return LiveInstanceState::RunningNotReady {
                    lock,
                    reason: "已在運行（套件管理服務尚未就緒）".into(),
                };
            }

            // Inspect current foreground WITHOUT switching away from user's active game!
            let focus = runner
                .run(adb, &adb_args(&lock.serial, &["shell", "dumpsys", "window"]), timeout)
                .ok()
                .and_then(|r| if r.success { extract_focus_line(&r.stdout) } else { None })
                .or_else(|| {
                    runner
                        .run(adb, &adb_args(&lock.serial, &["shell", "dumpsys", "activity", "activities"]), timeout)
                        .ok()
                        .and_then(|r| if r.success { extract_resumed_activity(&r.stdout) } else { None })
                })
                .unwrap_or_default();

            if !is_interactive_foreground(&focus, true) {
                return LiveInstanceState::RunningNotReady {
                    lock,
                    reason: "已在運行（前景畫面尚未就緒）".into(),
                };
            }

            if is_play_store_foreground(&focus) {
                LiveInstanceState::PlayStoreForeground {
                    lock,
                    foreground: focus,
                }
            } else {
                LiveInstanceState::Operational {
                    lock,
                    foreground: focus,
                }
            }
        }
    }
}

/// Checks `com.android.vending` and `com.google.android.gms` installed + enabled on verified managed instance.
pub fn verify_google_play_ready(
    runner: &dyn CommandRunner,
    adb: &Path,
    store: &IsolatedStore,
    lock: &InstanceLock,
    timeout: Duration,
) -> Result<PlayAvailability, LifecycleError> {
    verify_managed_instance_identity(runner, adb, store, lock, timeout)?;

    let query_pkg = |pkg: &str, label: &str| -> Result<(String, bool), LifecycleError> {
        let path_out = runner
            .run(adb, &adb_args(&lock.serial, &["shell", "pm", "path", pkg]), timeout)
            .map_err(|e| LifecycleError {
                stage: BootStage::VerifyingGooglePlay,
                code: "PLAY_QUERY_FAILED",
                message: format!("查詢 {label}（{pkg}）失敗：{e}"),
                remediation: "請等待系統套件服務穩定後重試。".into(),
                vm_still_running: true,
            })?;
        let pkg_path = path_out
            .stdout
            .lines()
            .map(str::trim)
            .find(|l| l.starts_with("package:"))
            .unwrap_or("")
            .to_owned();
        if !path_out.success || pkg_path.is_empty() {
            return Err(LifecycleError {
                stage: BootStage::VerifyingGooglePlay,
                code: "PLAY_COMPONENT_MISSING",
                message: format!("受管裝置缺少 {label}（{pkg}）。"),
                remediation: "請確認使用的是 google_apis_playstore ARM64 系統映像。".into(),
                vm_still_running: true,
            });
        }

        let enabled_out = runner
            .run(
                adb,
                &adb_args(&lock.serial, &["shell", "pm", "list", "packages", "-e", pkg]),
                timeout,
            )
            .map_err(|e| LifecycleError {
                stage: BootStage::VerifyingGooglePlay,
                code: "PLAY_ENABLED_QUERY_FAILED",
                message: format!("查詢 {label}（{pkg}）啟用狀態失敗：{e}"),
                remediation: "請稍候重試。".into(),
                vm_still_running: true,
            })?;
        let expected_line = format!("package:{pkg}");
        let is_enabled = enabled_out
            .stdout
            .lines()
            .any(|l| l.trim() == expected_line);
        if !enabled_out.success || !is_enabled {
            return Err(LifecycleError {
                stage: BootStage::VerifyingGooglePlay,
                code: "PLAY_COMPONENT_DISABLED",
                message: format!("{label}（{pkg}）已安裝但未處於啟用狀態。"),
                remediation: "請檢查系統映像完整性或重建隔離裝置。".into(),
                vm_still_running: true,
            });
        }
        Ok((pkg_path, true))
    };

    let (play_store_path, play_store_enabled) = query_pkg(PLAY_STORE_PKG, "Google Play 商店")?;
    let (play_services_path, play_services_enabled) =
        query_pkg(PLAY_SERVICES_PKG, "Google Play 服務")?;

    Ok(PlayAvailability {
        play_store_path,
        play_services_path,
        play_store_enabled,
        play_services_enabled,
    })
}

/// Launches Google Play Store on the verified managed instance and waits until Play Store
/// or Google sign-in UI reaches foreground. Never enters credentials or accepts ToS.
pub fn open_play_store_and_verify(
    runner: &dyn CommandRunner,
    adb: &Path,
    store: &IsolatedStore,
    lock: &InstanceLock,
    timeouts: &LifecycleTimeouts,
) -> Result<String, LifecycleError> {
    verify_managed_instance_identity(runner, adb, store, lock, timeouts.command_timeout)?;

    let launch_res = runner
        .run(
            adb,
            &adb_args(
                &lock.serial,
                &[
                    "shell",
                    "monkey",
                    "-p",
                    PLAY_STORE_PKG,
                    "-c",
                    "android.intent.category.LAUNCHER",
                    "1",
                ],
            ),
            timeouts.command_timeout,
        )
        .map_err(|e| LifecycleError {
            stage: BootStage::OpeningPlayStore,
            code: "PLAY_LAUNCH_FAILED",
            message: format!("喚起 Google Play 商店失敗：{e}"),
            remediation: "確認裝置已完成開機且 Google Play 商店已啟用。".into(),
            vm_still_running: true,
        })?;
    if !launch_res.success {
        return Err(LifecycleError {
            stage: BootStage::OpeningPlayStore,
            code: "PLAY_LAUNCH_FAILED",
            message: format!("無法開啟 Google Play 商店：{}", launch_res.stderr),
            remediation: "確認 com.android.vending 套件已安裝並處於啟用狀態。".into(),
            vm_still_running: true,
        });
    }

    let deadline = Instant::now() + timeouts.play_launch_timeout;
    let mut last_focus = String::new();
    loop {
        if let Ok(win_res) = runner.run(
            adb,
            &adb_args(&lock.serial, &["shell", "dumpsys", "window"]),
            timeouts.command_timeout,
        ) {
            if let Some(focus) = extract_focus_line(&win_res.stdout) {
                last_focus = focus.clone();
                if is_play_or_signin_foreground(&focus) {
                    return Ok(focus);
                }
            }
        }
        if let Ok(act_res) = runner.run(
            adb,
            &adb_args(&lock.serial, &["shell", "dumpsys", "activity", "activities"]),
            timeouts.command_timeout,
        ) {
            if let Some(resumed) = extract_resumed_activity(&act_res.stdout) {
                if is_play_or_signin_foreground(&resumed) {
                    return Ok(resumed);
                }
                if last_focus.is_empty() {
                    last_focus = resumed;
                }
            }
        }

        if Instant::now() >= deadline {
            return Err(LifecycleError {
                stage: BootStage::OpeningPlayStore,
                code: "PLAY_FOREGROUND_TIMEOUT",
                message: format!(
                    "已送出啟動指令，但逾時未確認 Google Play 商店或登入頁進入前景（最後前景：{last_focus}）。"
                ),
                remediation: "受管模擬器仍在執行中，請於視窗確認或稍後重試開啟 Play 商店。".into(),
                vm_still_running: true,
            });
        }
        runner.sleep(timeouts.poll_interval);
    }
}

pub fn extract_focus_line(dumpsys_window: &str) -> Option<String> {
    for line in dumpsys_window.lines() {
        let t = line.trim();
        if (t.starts_with("mCurrentFocus=") || t.starts_with("mFocusedApp="))
            && !t.contains("null")
        {
            return Some(t.to_owned());
        }
    }
    None
}

pub fn extract_resumed_activity(dumpsys_activities: &str) -> Option<String> {
    for line in dumpsys_activities.lines() {
        let t = line.trim();
        if t.contains("topResumedActivity=") || t.contains("mResumedActivity:") {
            return Some(t.to_owned());
        }
    }
    None
}

const SYSTEM_HOME_PACKAGES: &[&str] = &[
    "com.google.android.apps.nexuslauncher",
    "com.android.launcher3",
    "com.android.launcher2",
    "com.android.launcher",
];

fn is_valid_android_package(pkg: &str) -> bool {
    if !pkg.contains('.') {
        return false;
    }
    pkg.split('.').all(|seg| {
        !seg.is_empty()
            && seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

/// Extracts exact `(package, activity)` from `mCurrentFocus`, `mFocusedApp`,
/// `topResumedActivity`, or `mResumedActivity` lines.
pub fn extract_focus_component(focus_line: &str) -> Option<(String, String)> {
    for raw_tok in focus_line.split_whitespace() {
        let trimmed = raw_tok.trim_matches(|c: char| matches!(c, '{' | '}' | ',' | ')' | '('));
        let candidate = trimmed.rsplit('=').next().unwrap_or(trimmed);
        let Some((pkg, act)) = candidate.split_once('/') else {
            continue;
        };
        if is_valid_android_package(pkg)
            && !act.is_empty()
            && act
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'$'))
        {
            return Some((pkg.to_owned(), act.to_owned()));
        }
    }
    None
}

/// Shared exact Play Store foreground predicate used by BOTH CLI and GUI.
/// Matches ONLY exact package `com.android.vending` (rejects `com.android.vending.fake` & `fake.com.android.vending`).
pub fn is_play_store_foreground(focus: &str) -> bool {
    extract_focus_component(focus).is_some_and(|(pkg, _)| pkg == PLAY_STORE_PKG)
}

/// Exact package check for Play Store or Google sign-in UI reached after launching Play Store.
pub fn is_play_or_signin_foreground(focus: &str) -> bool {
    extract_focus_component(focus).is_some_and(|(pkg, _)| {
        matches!(
            pkg.as_str(),
            PLAY_STORE_PKG | PLAY_SERVICES_PKG | "com.google.android.gsf.login"
        )
    })
}

/// Exact system HOME launcher check by package name (NEVER by matching `Launcher` in an Activity class name!).
pub fn is_system_home_foreground(focus: &str, resolved_home_pkg: Option<&str>) -> bool {
    let Some((pkg, act)) = extract_focus_component(focus) else {
        return false;
    };
    if act.to_ascii_lowercase().contains("fallbackhome") {
        return false;
    }
    if let Some(home_pkg) = resolved_home_pkg {
        return pkg == home_pkg;
    }
    SYSTEM_HOME_PACKAGES.contains(&pkg.as_str())
}

fn query_default_home_package(
    runner: &dyn CommandRunner,
    adb: &Path,
    serial: &str,
    timeout: Duration,
) -> Option<String> {
    let res = runner
        .run(
            adb,
            &adb_args(
                serial,
                &[
                    "shell",
                    "pm",
                    "resolve-activity",
                    "--brief",
                    "-c",
                    "android.intent.category.HOME",
                    "-a",
                    "android.intent.action.MAIN",
                ],
            ),
            timeout,
        )
        .ok()?;
    if !res.success {
        return None;
    }
    for line in res.stdout.lines().rev() {
        if let Some((pkg, act)) = extract_focus_component(line) {
            if !act.to_ascii_lowercase().contains("fallbackhome") {
                return Some(pkg);
            }
        }
    }
    None
}

/// Interactive foreground readiness check:
/// - On fresh boot: accepts system HOME launcher or Play/GMS (rejecting `FallbackHome` / `null`).
/// - On reconnect to an already-running VM: accepts ANY non-null, non-`FallbackHome` foreground app
///   (including games such as `org.example.game/.LauncherActivity`, Play Store, Settings, Launcher).
pub fn is_interactive_foreground(focus: &str, reconnecting: bool) -> bool {
    let lower = focus.to_ascii_lowercase();
    if lower.contains("fallbackhome") || lower.contains("null") || lower.trim().is_empty() {
        return false;
    }
    if reconnecting {
        return extract_focus_component(focus).is_some() || !focus.trim().is_empty();
    }
    is_system_home_foreground(focus, None) || is_play_or_signin_foreground(focus)
}

/// End-to-end bootstrap with atomic cross-process mutex, pinned system image,
/// safe reconnect preserving pre-existing running VMs, and 4D target verification.
#[allow(clippy::too_many_arguments)]
pub fn bootstrap_and_open_play<F>(
    runner: &dyn CommandRunner,
    probe: &RuntimeProbe,
    store: &IsolatedStore,
    profile_in: &InstanceProfile,
    headless: bool,
    timeouts: &LifecycleTimeouts,
    mut on_stage: F,
) -> Result<ReadyReport, LifecycleError>
where
    F: FnMut(BootStage, &str),
{
    let started_at = Instant::now();
    on_stage(BootStage::Preflight, "取得操作互斥鎖並檢查環境與隔離配置…");

    let _op_guard = OperationMutexGuard::try_acquire(store, &profile_in.id, "bootstrap")
        .map_err(|e| LifecycleError {
            stage: BootStage::Preflight,
            code: "OPERATION_IN_PROGRESS",
            message: e,
            remediation: "請等待既有啟動或復原動作結束後再試。".into(),
            vm_still_running: false,
        })?;

    if !probe.is_bootable() {
        let summary = probe.error_summary().join("；");
        return Err(LifecycleError {
            stage: BootStage::Preflight,
            code: "RUNTIME_NOT_READY",
            message: if summary.is_empty() {
                "缺少啟動所需的 Runtime 元件。".into()
            } else {
                summary
            },
            remediation: "請先補齊本機開發驗證所需的 Emulator、ADB 與 ARM64 Google Play 系統映像。".into(),
            vm_still_running: false,
        });
    }

    let adb = probe.adb.as_deref().unwrap();
    let emulator = probe.emulator.as_deref().unwrap();
    let sdk_root = probe.root.as_deref().unwrap();

    let mut profile = profile_in.clone();
    profile.validate().map_err(|msg| LifecycleError {
        stage: BootStage::Preflight,
        code: "INVALID_PROFILE",
        message: msg,
        remediation: "請修正裝置配置參數後重試。".into(),
        vm_still_running: false,
    })?;

    // Resolve pinned system image (never silently swaps an existing AVD's image on SDK upgrade)
    let image = store
        .resolve_image_for_profile(&profile, &probe.play_images)
        .map_err(|msg| LifecycleError {
            stage: BootStage::Preflight,
            code: "PINNED_IMAGE_MISSING",
            message: msg,
            remediation: "請恢復原綁定的 Play 系統映像，或使用新的隔離資料目錄建立新實例。".into(),
            vm_still_running: false,
        })?;

    // Inspect existing lock strictly WITHOUT deleting corrupt or conflicting locks
    let lock_state = store.inspect_lock(&profile.id, |pid| runner.inspect_process(pid));

    let mut newly_spawned_child: Option<Box<dyn ManagedProcess>> = None;
    let (lock, provision, reconnected) = match lock_state {
        LockInspection::UnreadableOrCorrupt(reason) => {
            return Err(LifecycleError {
                stage: BootStage::Preflight,
                code: "LOCK_CORRUPTED_OR_UNREADABLE",
                message: format!("既有受管鎖檔無法讀取或已損毀（{reason}），為避免誤判存活實例已拒絕自動覆蓋。"),
                remediation: "請先確認無殘留受管模擬器行程後，再人工移除損毀鎖檔（使用者資料 userdata-qemu.img 會完整保留）。".into(),
                vm_still_running: false,
            });
        }
        LockInspection::QueryUnavailable { lock, reason } => {
            return Err(LifecycleError {
                stage: BootStage::Preflight,
                code: "PROCESS_QUERY_UNAVAILABLE",
                message: format!(
                    "無法查詢既有鎖檔行程 PID {} 狀態（{reason}），拒絕假設其已退出並保留鎖檔。",
                    lock.pid
                ),
                remediation: "請稍後重試或確認系統程序查詢工具可用。".into(),
                vm_still_running: true,
            });
        }
        LockInspection::IdentityConflict { lock, reason } => {
            return Err(LifecycleError {
                stage: BootStage::Preflight,
                code: "PROCESS_IDENTITY_MISMATCH",
                message: format!(
                    "既有鎖檔 PID {} 身分衝突（{reason}），已拒絕自動覆蓋、清鎖或終止該行程。",
                    lock.pid
                ),
                remediation: "請人工確認該隔離裝置未在背景運行後再處理鎖檔（使用者資料會保留）。".into(),
                vm_still_running: false,
            });
        }
        LockInspection::ActiveManaged(existing_lock) => {
            on_stage(
                BootStage::WaitingForAdbTarget,
                &format!(
                    "偵測到執行中的受管實例（{}，PID {}），進行安全重連並保留既有 VM…",
                    existing_lock.serial, existing_lock.pid
                ),
            );
            (existing_lock, ProvisionOutcome::ReusedExisting, true)
        }
        LockInspection::NoLock | LockInspection::StaleDead { .. } => {
            if let LockInspection::StaleDead { lock: dead_lock } = lock_state {
                let removed = store
                    .clear_lock_and_avd_stale_locks(&profile.id)
                    .map_err(|e| LifecycleError {
                        stage: BootStage::Preflight,
                        code: "STALE_LOCK_CLEAN_FAILED",
                        message: e,
                        remediation: "檢查受管隔離目錄權限且不可含符號連結。".into(),
                        vm_still_running: false,
                    })?;
                on_stage(
                    BootStage::Preflight,
                    &format!(
                        "已驗證前次受管行程（PID {}）已退出，清理 {} 筆失效鎖檔。",
                        dead_lock.pid, removed
                    ),
                );
            }

            let provision = store
                .ensure_avd_provisioned(&mut profile, image)
                .map_err(|e| LifecycleError {
                    stage: BootStage::Preflight,
                    code: "AVD_PROVISION_FAILED",
                    message: e,
                    remediation: "確認磁碟空間充足、隔離目錄可寫入且未包含符號連結。".into(),
                    vm_still_running: false,
                })?;

            on_stage(
                BootStage::LaunchingProcess,
                match provision {
                    ProvisionOutcome::CreatedFresh => "首次建立受管隔離裝置，正在冷啟動模擬器…",
                    ProvisionOutcome::ReusedExisting => "沿用既有受管隔離裝置資料與固定映像，正在啟動模擬器…",
                },
            );

            let port = allocate_managed_port().map_err(|e| LifecycleError {
                stage: BootStage::LaunchingProcess,
                code: "PORT_ALLOCATION_FAILED",
                message: e,
                remediation: "關閉占用受管埠號的行程後重試。".into(),
                vm_still_running: false,
            })?;

            let mut emu_args = vec![
                "-avd".into(),
                profile.id.clone(),
                "-port".into(),
                port.to_string(),
                "-no-skin".into(),
                "-no-snapshot".into(),
                "-no-boot-anim".into(),
                "-no-metrics".into(),
                "-netdelay".into(),
                "none".into(),
                "-netspeed".into(),
                "full".into(),
            ];
            if headless {
                emu_args.push("-no-window".into());
                emu_args.push("-no-audio".into());
            }

            let android_home = store
                .ensure_writable_android_home()
                .map_err(|e| LifecycleError {
                    stage: BootStage::LaunchingProcess,
                    code: "ANDROID_HOME_PREP_FAILED",
                    message: e,
                    remediation: "確認隔離資料目錄可寫入且未包含符號連結。".into(),
                    vm_still_running: false,
                })?;

            let mut envs = HashMap::new();
            envs.insert(
                "ANDROID_AVD_HOME".into(),
                store.avd_home.to_string_lossy().into_owned(),
            );
            envs.insert(
                "ANDROID_USER_HOME".into(),
                android_home.to_string_lossy().into_owned(),
            );
            envs.insert(
                "ANDROID_EMULATOR_HOME".into(),
                android_home.to_string_lossy().into_owned(),
            );
            envs.insert(
                "ANDROID_PREFS_ROOT".into(),
                store.data_root.to_string_lossy().into_owned(),
            );
            envs.insert(
                "ANDROID_SDK_ROOT".into(),
                sdk_root.to_string_lossy().into_owned(),
            );
            envs.insert(
                "ANDROID_HOME".into(),
                sdk_root.to_string_lossy().into_owned(),
            );

            let log_path = store.log_path(&profile.id).map_err(|e| LifecycleError {
                stage: BootStage::LaunchingProcess,
                code: "LOG_PATH_FAILED",
                message: e,
                remediation: "確認隔離資料目錄可寫入。".into(),
                vm_still_running: false,
            })?;
            store.ensure_safe_managed_path(&log_path).map_err(|e| LifecycleError {
                stage: BootStage::LaunchingProcess,
                code: "SYMLINK_ESCAPE_REJECTED",
                message: e,
                remediation: "移除受管目錄中的非法符號連結。".into(),
                vm_still_running: false,
            })?;

            let mut proc_handle = runner
                .spawn_emulator(emulator, &emu_args, &envs, &log_path)
                .map_err(|e| LifecycleError {
                    stage: BootStage::LaunchingProcess,
                    code: "EMULATOR_SPAWN_FAILED",
                    message: e,
                    remediation: "確認本機 macOS Hypervisor.framework 可用且 emulator 具備執行權限。".into(),
                    vm_still_running: false,
                })?;

            let spawned_pid = proc_handle.pid();
            let mut lstart_opt = None;
            for _ in 0..3 {
                if let ProcessQuery::Found(snap) = runner.inspect_process(spawned_pid) {
                    if !snap.lstart.trim().is_empty() {
                        lstart_opt = Some(snap.lstart);
                        break;
                    }
                }
                runner.sleep(Duration::from_millis(20));
            }
            let Some(lstart) = lstart_opt else {
                proc_handle.terminate();
                return Err(LifecycleError {
                    stage: BootStage::LaunchingProcess,
                    code: "PROCESS_START_TIME_UNAVAILABLE",
                    message: format!(
                        "無法取得新啟動模擬器（PID {spawned_pid}）的程序啟動時間（process_lstart），已立即終止子行程且不寫入無效鎖檔。"
                    ),
                    remediation: "確認系統 /bin/ps 可正常查詢行程後重試。".into(),
                    vm_still_running: false,
                });
            };
            let canon_root = store.canonical_data_root().map_err(|e| {
                proc_handle.terminate();
                LifecycleError {
                    stage: BootStage::LaunchingProcess,
                    code: "DATA_ROOT_INVALID",
                    message: e,
                    remediation: "確認受管資料目錄有效。".into(),
                    vm_still_running: false,
                }
            })?;
            let canon_avd_dir = store.canonical_avd_dir(&profile.id).map_err(|e| {
                proc_handle.terminate();
                LifecycleError {
                    stage: BootStage::LaunchingProcess,
                    code: "AVD_PATH_INVALID",
                    message: e,
                    remediation: "確認受管隔離 AVD 目錄有效且不含符號連結。".into(),
                    vm_still_running: false,
                }
            })?;

            let new_lock = InstanceLock::new(
                &profile.id,
                canon_root,
                canon_avd_dir,
                spawned_pid,
                lstart,
                port,
            );
            // If write_lock fails, immediately terminate spawned process so no orphan remains!
            if let Err(e) = store.write_lock(&new_lock) {
                proc_handle.terminate();
                return Err(LifecycleError {
                    stage: BootStage::LaunchingProcess,
                    code: "LOCK_WRITE_FAILED",
                    message: format!("寫入受管鎖檔失敗，已立即終止新啟動行程以避免孤立程序：{e}"),
                    remediation: "檢查隔離實例目錄權限與磁碟空間。".into(),
                    vm_still_running: false,
                });
            }

            newly_spawned_child = Some(proc_handle);
            (new_lock, provision, false)
        }
    };

    // Helper: on fatal startup error of a NEWLY spawned VM, terminate ONLY if we spawned it
    // and clear lock ONLY after verifying process is genuinely dead. NEVER kill a reconnected VM!
    let cleanup_new_child_on_fatal = |child_opt: &mut Option<Box<dyn ManagedProcess>>| -> bool {
        if reconnected {
            return true; // Pre-existing VM stays alive!
        }
        if let Some(child) = child_opt.as_mut() {
            child.terminate();
        }
        match evaluate_process_identity(&lock, runner.inspect_process(lock.pid)) {
            ProcessIdentityStatus::ConfirmedDead => {
                let _ = store.clear_lock_and_avd_stale_locks(&profile.id);
                false
            }
            _ => true, // Retain lock because exit was not confirmed!
        }
    };

    // Stage 1: Wait for ADB online AND 4D managed target verification
    on_stage(
        BootStage::WaitingForAdbTarget,
        &format!(
            "等待 {} 上線並驗證四維身分（{} / 資料目錄 / PID {}）…",
            lock.serial, lock.avd_id, lock.pid
        ),
    );
    let adb_deadline = Instant::now() + timeouts.adb_online_timeout;
    loop {
        if let Some(child) = newly_spawned_child.as_mut() {
            if let Some(exit_status) = child.try_exit_status() {
                if matches!(
                    evaluate_process_identity(&lock, runner.inspect_process(lock.pid)),
                    ProcessIdentityStatus::ConfirmedDead
                ) {
                    let _ = store.clear_lock_and_avd_stale_locks(&profile.id);
                }
                let tail = read_log_tail(&store.log_path(&profile.id).unwrap_or_default(), 8);
                return Err(LifecycleError {
                    stage: BootStage::WaitingForAdbTarget,
                    code: "EMULATOR_EXITED_EARLY",
                    message: format!("模擬器進程提前退出（{exit_status}）。{tail}"),
                    remediation: "請檢查系統映像與硬體加速狀態後重試。".into(),
                    vm_still_running: false,
                });
            }
        }
        match verify_managed_instance_identity(runner, adb, store, &lock, timeouts.command_timeout) {
            Ok(()) => break,
            Err(mut err)
                if matches!(
                    err.code,
                    "TARGET_IDENTITY_MISMATCH"
                        | "ENDPOINT_PATH_MISMATCH"
                        | "PROCESS_IDENTITY_MISMATCH"
                        | "DATA_ROOT_MISMATCH"
                        | "AVD_PATH_MISMATCH"
                ) =>
            {
                let still_alive = cleanup_new_child_on_fatal(&mut newly_spawned_child);
                err.vm_still_running = still_alive;
                return Err(err);
            }
            Err(_) => {
                if Instant::now() >= adb_deadline {
                    let still_alive = if reconnected {
                        true
                    } else {
                        !matches!(
                            evaluate_process_identity(&lock, runner.inspect_process(lock.pid)),
                            ProcessIdentityStatus::ConfirmedDead
                        )
                    };
                    return Err(LifecycleError {
                        stage: BootStage::WaitingForAdbTarget,
                        code: "ADB_ONLINE_TIMEOUT",
                        message: format!(
                            "逾時（{}s）未能連線至受管裝置 {} 並通過四維身分驗證（已保留鎖檔，未假設模擬器已死）。",
                            timeouts.adb_online_timeout.as_secs(),
                            lock.serial
                        ),
                        remediation: "模擬器可能仍在啟動中，請稍候重試或使用「安全關機」確認關閉。".into(),
                        vm_still_running: still_alive,
                    });
                }
                runner.sleep(timeouts.poll_interval);
            }
        }
    }

    // Stage 2: Wait for real Android boot completion (`sys.boot_completed=1` + `pm` ready)
    on_stage(
        BootStage::WaitingForBootCompleted,
        "等待 Android 系統完成開機（sys.boot_completed=1）…",
    );
    let boot_deadline = Instant::now() + timeouts.boot_completed_timeout;
    loop {
        if let Some(child) = newly_spawned_child.as_mut() {
            if let Some(exit_status) = child.try_exit_status() {
                if matches!(
                    evaluate_process_identity(&lock, runner.inspect_process(lock.pid)),
                    ProcessIdentityStatus::ConfirmedDead
                ) {
                    let _ = store.clear_lock_and_avd_stale_locks(&profile.id);
                }
                return Err(LifecycleError {
                    stage: BootStage::WaitingForBootCompleted,
                    code: "EMULATOR_EXITED_DURING_BOOT",
                    message: format!("開機過程中模擬器異常退出（{exit_status}）。"),
                    remediation: "確認可用記憶體與磁碟空間足夠後重試。".into(),
                    vm_still_running: false,
                });
            }
        }

        let boot_prop = runner.run(
            adb,
            &adb_args(&lock.serial, &["shell", "getprop", "sys.boot_completed"]),
            timeouts.command_timeout,
        );
        if let Ok(res) = boot_prop {
            if res.success && res.stdout.trim() == "1" {
                let pm_check = runner.run(
                    adb,
                    &adb_args(&lock.serial, &["shell", "pm", "path", "android"]),
                    timeouts.command_timeout,
                );
                if let Ok(pm_res) = pm_check {
                    if pm_res.success && pm_res.stdout.contains("package:") {
                        break;
                    }
                }
            }
        }

        if Instant::now() >= boot_deadline {
            return Err(LifecycleError {
                stage: BootStage::WaitingForBootCompleted,
                code: "BOOT_COMPLETED_TIMEOUT",
                message: format!(
                    "等待 Android 開機完成逾時（>{}s），已保留現有行程與鎖檔。",
                    timeouts.boot_completed_timeout.as_secs()
                ),
                remediation: "首次冷開機較耗時，請先點選「安全關機」確認退出後再試。".into(),
                vm_still_running: true,
            });
        }
        runner.sleep(timeouts.poll_interval);
    }

    // Stage 3: Wait for interactive foreground (accepts game/Play/Launcher on reconnect!)
    on_stage(
        BootStage::WaitingForHomeReady,
        if reconnected {
            "驗證已執行受管裝置前景應用與系統互動狀態…"
        } else {
            "等待 Android 主畫面（Launcher）進入可互動狀態…"
        },
    );
    let home_deadline = Instant::now() + timeouts.home_ready_timeout;
    let current_focus = loop {
        if let Ok(win_res) = runner.run(
            adb,
            &adb_args(&lock.serial, &["shell", "dumpsys", "window"]),
            timeouts.command_timeout,
        ) {
            if let Some(focus) = extract_focus_line(&win_res.stdout) {
                if is_interactive_foreground(&focus, reconnected) {
                    break focus;
                }
            }
        }
        if Instant::now() >= home_deadline {
            return Err(LifecycleError {
                stage: BootStage::WaitingForHomeReady,
                code: "HOME_READY_TIMEOUT",
                message: format!(
                    "系統已完成開機，但逾時（>{}s）未偵測到可互動前景畫面。",
                    timeouts.home_ready_timeout.as_secs()
                ),
                remediation: "受管模擬器仍在執行中，請查看視窗狀態或稍後重試。".into(),
                vm_still_running: true,
            });
        }
        runner.sleep(timeouts.poll_interval);
    };

    // Stage 4: Verify Google Play Store & Google Play Services installed + enabled
    on_stage(
        BootStage::VerifyingGooglePlay,
        "驗證 Google Play 商店與 Google Play 服務可用性…",
    );
    let play = verify_google_play_ready(runner, adb, store, &lock, timeouts.command_timeout)?;

    // On COLD boot after a reversible tablet migration, clear stale phone `wm size`/`wm density` overrides
    // so the new tablet hardware profile (`sw>=600dp`) actually takes effect! NEVER run on live reconnect!
    if !reconnected && profile.pending_wm_override_reset {
        let _ = runner.run(
            adb,
            &adb_args(&lock.serial, &["shell", "wm", "size", "reset"]),
            timeouts.command_timeout,
        );
        let _ = runner.run(
            adb,
            &adb_args(&lock.serial, &["shell", "wm", "density", "reset"]),
            timeouts.command_timeout,
        );
        let mut cleared = profile.clone();
        cleared.pending_wm_override_reset = false;
        let _ = store.save_profile(&cleared);
    }

    let wm_size_raw = runner
        .run(adb, &adb_args(&lock.serial, &["shell", "wm", "size"]), timeouts.command_timeout)
        .map(|r| r.stdout)
        .unwrap_or_default();
    let wm_density_raw = runner
        .run(adb, &adb_args(&lock.serial, &["shell", "wm", "density"]), timeouts.command_timeout)
        .map(|r| r.stdout)
        .unwrap_or_default();
    let am_config_raw = runner
        .run(adb, &adb_args(&lock.serial, &["shell", "am", "get-config"]), timeouts.command_timeout)
        .map(|r| r.stdout)
        .unwrap_or_default();
    let wm_size = wm_size_raw.replace('\n', " / ");
    let wm_density = wm_density_raw.replace('\n', " / ");
    let display_metrics = parse_guest_display_metrics(&wm_size_raw, &wm_density_raw, &am_config_raw);
    let hardware_changes_pending_restart =
        reconnected && live_hardware_differs_from_profile(&display_metrics, &profile);

    let guest_data = runner
        .run(
            adb,
            &adb_args(&lock.serial, &["shell", "df", "-k", "/data"]),
            timeouts.command_timeout,
        )
        .ok()
        .and_then(|r| if r.success { parse_guest_df_k_output(&r.stdout) } else { None });
    let avd_host_sparse_bytes = store
        .avd_dir(&lock.avd_id)
        .map(|d| avd_sparse_disk_usage_bytes(&d))
        .unwrap_or(0);
    let storage = StorageReport {
        guest_data,
        host_free_bytes: host_disk_free_bytes(&store.data_root).ok(),
        avd_host_sparse_bytes,
        configured_disk_gib: profile.disk_data_gib,
    };

    // Stage 5: On fresh boot, open Play Store.
    // On reconnect: if user has ANY non-HOME foreground app (including games whose Activity is named `.LauncherActivity`),
    // preserve it without sending `monkey`! Only open Play Store if currently on system HOME launcher.
    let is_on_system_home = if reconnected && !current_focus.is_empty() {
        let resolved_home = query_default_home_package(runner, adb, &lock.serial, timeouts.command_timeout);
        is_system_home_foreground(&current_focus, resolved_home.as_deref())
    } else {
        true
    };
    let foreground_window = if reconnected && !current_focus.is_empty() && !is_on_system_home {
        on_stage(
            BootStage::Ready,
            &format!("已安全重連至執行中的受管裝置（前景：{current_focus}）。"),
        );
        current_focus
    } else {
        on_stage(
            BootStage::OpeningPlayStore,
            "正在開啟 Google Play 商店登入／主畫面…",
        );
        open_play_store_and_verify(runner, adb, store, &lock, timeouts)?
    };

    let _ = newly_spawned_child.take();

    on_stage(
        BootStage::Ready,
        &format!("受管裝置 {} 已就緒（{}）。", lock.serial, foreground_window),
    );

    Ok(ReadyReport {
        instance_uid: lock.instance_uid,
        avd_id: lock.avd_id,
        serial: lock.serial,
        pid: lock.pid,
        runtime_origin: probe.origin.clone(),
        api_dir: image.api_dir.clone(),
        provision,
        reconnected,
        boot_elapsed_ms: started_at.elapsed().as_millis(),
        wm_size,
        wm_density,
        display_metrics,
        hardware_changes_pending_restart,
        play,
        foreground_window,
        storage,
    })
}

/// Parses Android guest `wm size`, `wm density`, and `am get-config` into real large-screen metrics.
pub fn parse_guest_display_metrics(
    wm_size_stdout: &str,
    wm_density_stdout: &str,
    am_config_stdout: &str,
) -> GuestDisplayMetrics {
    let parse_wh = |line: &str| -> Option<(u32, u32)> {
        let (_, rhs) = line.split_once(':')?;
        let (a, b) = rhs.trim().split_once('x')?;
        Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
    };
    let parse_d = |line: &str| -> Option<u32> {
        let (_, rhs) = line.split_once(':')?;
        rhs.trim().parse().ok()
    };

    let mut phys_wh = None;
    let mut ov_wh = None;
    for l in wm_size_stdout.lines() {
        let t = l.trim();
        if t.starts_with("Override size:") {
            ov_wh = parse_wh(t);
        } else if t.starts_with("Physical size:") {
            phys_wh = parse_wh(t);
        }
    }
    let mut phys_dpi = None;
    let mut ov_dpi = None;
    for l in wm_density_stdout.lines() {
        let t = l.trim();
        if t.starts_with("Override density:") {
            ov_dpi = parse_d(t);
        } else if t.starts_with("Physical density:") {
            phys_dpi = parse_d(t);
        }
    }

    let has_wm_override = ov_wh.is_some() || ov_dpi.is_some();
    let effective_wh = ov_wh.or(phys_wh);
    let effective_dpi = ov_dpi.or(phys_dpi);

    // Parse `sw720dp` and `xlarge`/`large`/`normal`/`small` from `am get-config`
    let raw_am_config = am_config_stdout
        .lines()
        .find(|l| l.contains("dp-"))
        .or_else(|| am_config_stdout.lines().find(|l| !l.trim().is_empty()))
        .unwrap_or("")
        .trim()
        .to_owned();

    let mut parsed_sw: Option<u32> = None;
    let mut layout_size = String::new();
    for tok in raw_am_config.split('-') {
        if let Some(rest) = tok.strip_prefix("sw").and_then(|s| s.strip_suffix("dp")) {
            if let Ok(v) = rest.parse::<u32>() {
                parsed_sw = Some(v);
            }
        } else if matches!(tok, "xlarge" | "large" | "normal" | "small") {
            layout_size = tok.to_owned();
        }
    }

    let computed_sw = match (effective_wh, effective_dpi) {
        (Some((w, h)), Some(dpi)) if dpi > 0 => Some(w.min(h).saturating_mul(160) / dpi),
        _ => None,
    };
    let smallest_screen_width_dp = parsed_sw.or(computed_sw);
    let is_tablet_large_screen = smallest_screen_width_dp.is_some_and(|sw| sw >= 600);
    if layout_size.is_empty() {
        layout_size = match smallest_screen_width_dp {
            Some(sw) if sw >= 720 => "xlarge(estimated)".into(),
            Some(sw) if sw >= 600 => "large(estimated)".into(),
            Some(_) => "normal(estimated)".into(),
            None => "unknown".into(),
        };
    }

    GuestDisplayMetrics {
        effective_width: effective_wh.map(|(w, _)| w),
        effective_height: effective_wh.map(|(_, h)| h),
        effective_dpi,
        smallest_screen_width_dp,
        screen_layout_size: layout_size,
        is_tablet_large_screen,
        has_wm_override,
        raw_am_config,
    }
}

/// Returns true if the running VM's actual effective display dimensions/DPI differ from `profile`
/// (ignoring portrait/landscape axis swap of the exact same physical panel).
pub fn live_hardware_differs_from_profile(
    metrics: &GuestDisplayMetrics,
    profile: &InstanceProfile,
) -> bool {
    let size_diff = match (metrics.effective_width, metrics.effective_height) {
        (Some(w), Some(h)) => {
            let live_pair = (w.max(h), w.min(h));
            let prof_pair = (
                profile.width.max(profile.height),
                profile.width.min(profile.height),
            );
            live_pair != prof_pair
        }
        _ => false,
    };
    let dpi_diff = metrics
        .effective_dpi
        .is_some_and(|d| d != profile.dpi);
    size_diff || dpi_diff
}

/// Safely shuts down ONLY the 4D-verified managed isolated instance.
/// Retains lockfile if identity is ambiguous OR if process exit is not confirmed!
pub fn safe_shutdown(
    runner: &dyn CommandRunner,
    probe: &RuntimeProbe,
    store: &IsolatedStore,
    avd_id: &str,
    timeouts: &LifecycleTimeouts,
) -> Result<String, LifecycleError> {
    validate_isolated_avd_id(avd_id).map_err(|msg| LifecycleError {
        stage: BootStage::Stopping,
        code: "UNSAFE_AVD_ID",
        message: msg,
        remediation: "僅允許關閉 MandroiPlayer 專屬隔離裝置。".into(),
        vm_still_running: false,
    })?;

    let op_guard = OperationMutexGuard::try_acquire(store, avd_id, "shutdown").map_err(|e| {
        LifecycleError {
            stage: BootStage::Stopping,
            code: "OPERATION_IN_PROGRESS",
            message: e,
            remediation: "請等待其他操作結束後再執行安全關機。".into(),
            vm_still_running: true,
        }
    })?;

    safe_shutdown_locked(runner, probe, store, avd_id, timeouts, &op_guard, None)
}

fn safe_shutdown_locked(
    runner: &dyn CommandRunner,
    probe: &RuntimeProbe,
    store: &IsolatedStore,
    avd_id: &str,
    timeouts: &LifecycleTimeouts,
    _op_guard: &OperationMutexGuard,
    expected_generation: Option<&InstanceLock>,
) -> Result<String, LifecycleError> {
    if let Some(expected) = expected_generation {
        verify_lock_generation_unchanged(store, avd_id, Some(expected), BootStage::Stopping)?;
    }

    let lock = match store.read_lock(avd_id) {
        Ok(Some(l)) => l,
        Ok(None) => return Ok("目前沒有執行中的受管隔離裝置。".into()),
        Err(e) => {
            return Err(LifecycleError {
                stage: BootStage::Stopping,
                code: "LOCK_CORRUPTED_OR_UNREADABLE",
                message: format!("無法驗證鎖檔身分（{e}），已保留鎖檔並拒絕關機操作。"),
                remediation: "請先人工確認無殘留受管行程，避免誤關其他模擬器（使用者資料會保留）。".into(),
                vm_still_running: false,
            })
        }
    };
    if let Some(expected) = expected_generation {
        if lock.instance_uid != expected.instance_uid
            || lock.pid != expected.pid
            || lock.process_lstart != expected.process_lstart
        {
            return Err(LifecycleError {
                stage: BootStage::Stopping,
                code: "LOCK_GENERATION_CHANGED",
                message: format!(
                    "關機前偵測到鎖檔世代已變更（預期 UID={} / PID={}，實際 UID={} / PID={}），已中止停機以保護新實例。",
                    expected.instance_uid, expected.pid, lock.instance_uid, lock.pid
                ),
                remediation: "新實例已接管本隔離目錄，其程序、管理鎖與 QEMU 鎖均完整保留。".into(),
                vm_still_running: true,
            });
        }
    }

    // Step 1: Verify OS process identity BEFORE any kill attempt.
    // Strictly distinguish `ConfirmedDead` from `QueryUnavailable`, `PidReused`, and `IdentityMismatch`!
    match evaluate_process_identity(&lock, runner.inspect_process(lock.pid)) {
        ProcessIdentityStatus::ConfirmedDead => {
            verify_lock_generation_unchanged(store, avd_id, Some(&lock), BootStage::Stopping)?;
            let removed = store.clear_lock_and_avd_stale_locks(avd_id).unwrap_or(0);
            return Ok(format!(
                "受管行程（PID {}）已確認退出，已安全清理 {} 筆失效鎖檔。",
                lock.pid, removed
            ));
        }
        ProcessIdentityStatus::QueryUnavailable(reason) => {
            return Err(LifecycleError {
                stage: BootStage::Stopping,
                code: "PROCESS_QUERY_UNAVAILABLE",
                message: format!(
                    "無法取得 PID {} 行程快照以確認身分（{reason}），已拒絕關機並保留鎖檔。",
                    lock.pid
                ),
                remediation: "請確認系統程序查詢工具可用後重試，切勿在身分不明時送訊號或清鎖。".into(),
                vm_still_running: true,
            });
        }
        ProcessIdentityStatus::PidReused(reason)
        | ProcessIdentityStatus::IdentityMismatch(reason) => {
            return Err(LifecycleError {
                stage: BootStage::Stopping,
                code: "PROCESS_IDENTITY_MISMATCH",
                message: format!(
                    "關機前行程身分核對失敗（{reason}），已拒絕終止 PID {} 並保留鎖檔。",
                    lock.pid
                ),
                remediation: "請確認目前行程歸屬，切勿對非受管行程下達關機指令。".into(),
                vm_still_running: false,
            });
        }
        ProcessIdentityStatus::AliveVerified(_) => {}
    }

    // Step 2: Verify ADB endpoint identity (name + independently derived canonical path) BEFORE sending stop.
    let Some(adb) = probe.adb.as_deref() else {
        return Err(LifecycleError {
            stage: BootStage::Stopping,
            code: "MISSING_ADB",
            message: "找不到 ADB 執行檔，無法核對端點並執行安全關機（已保留鎖檔）。".into(),
            remediation: "確認本機 Android SDK Platform-Tools 可用後重試。".into(),
            vm_still_running: true,
        });
    };

    match verify_managed_instance_identity(runner, adb, store, &lock, timeouts.command_timeout) {
        Ok(()) => {
            verify_lock_generation_unchanged(store, avd_id, Some(&lock), BootStage::Stopping)?;
            // Re-verify OS process identity immediately before issuing `emu kill`
            match evaluate_process_identity(&lock, runner.inspect_process(lock.pid)) {
                ProcessIdentityStatus::AliveVerified(_) => {
                    let _ = runner.run(
                        adb,
                        &adb_args(&lock.serial, &["emu", "kill"]),
                        timeouts.command_timeout,
                    );
                }
                ProcessIdentityStatus::ConfirmedDead => {}
                ProcessIdentityStatus::QueryUnavailable(reason) => {
                    return Err(LifecycleError {
                        stage: BootStage::Stopping,
                        code: "PROCESS_QUERY_UNAVAILABLE",
                        message: format!(
                            "下達 emu kill 前重驗 PID {} 快照失敗（{reason}），已中止停止並保留鎖檔。",
                            lock.pid
                        ),
                        remediation: "請稍後重試安全關機。".into(),
                        vm_still_running: true,
                    });
                }
                ProcessIdentityStatus::PidReused(reason)
                | ProcessIdentityStatus::IdentityMismatch(reason) => {
                    return Err(LifecycleError {
                        stage: BootStage::Stopping,
                        code: "PROCESS_IDENTITY_MISMATCH",
                        message: format!(
                            "下達 emu kill 前重驗 PID {} 身分失敗（{reason}），已中止停止並保留鎖檔。",
                            lock.pid
                        ),
                        remediation: "已中止操作以防止誤關其他行程。".into(),
                        vm_still_running: false,
                    });
                }
            }
        }
        // ONLY genuine ADB offline (`TARGET_NOT_ONLINE`, after `adb devices -l` succeeded cleanly)
        // may fall back to SIGTERM, and ONLY after freshly re-verifying full OS process identity!
        Err(err) if err.code == "TARGET_NOT_ONLINE" => {
            verify_lock_generation_unchanged(store, avd_id, Some(&lock), BootStage::Stopping)?;
            match evaluate_process_identity(&lock, runner.inspect_process(lock.pid)) {
                ProcessIdentityStatus::AliveVerified(_) => {
                    runner.kill_pid(lock.pid);
                }
                ProcessIdentityStatus::ConfirmedDead => {}
                ProcessIdentityStatus::QueryUnavailable(reason) => {
                    return Err(LifecycleError {
                        stage: BootStage::Stopping,
                        code: "PROCESS_QUERY_UNAVAILABLE",
                        message: format!(
                            "端點離線且重驗 PID {} 快照失敗（{reason}），拒絕發送 SIGTERM 並保留鎖檔。",
                            lock.pid
                        ),
                        remediation: "請稍後重試，身分不明時絕不發送終止訊號。".into(),
                        vm_still_running: true,
                    });
                }
                ProcessIdentityStatus::PidReused(reason)
                | ProcessIdentityStatus::IdentityMismatch(reason) => {
                    return Err(LifecycleError {
                        stage: BootStage::Stopping,
                        code: "PROCESS_IDENTITY_MISMATCH",
                        message: format!(
                            "端點離線且重驗 PID {} 身分失敗（{reason}），拒絕發送 SIGTERM 並保留鎖檔。",
                            lock.pid
                        ),
                        remediation: "目標 PID 非受管實例，已拒絕發送終止訊號。".into(),
                        vm_still_running: false,
                    });
                }
            }
        }
        Err(err) => {
            return Err(err);
        }
    }

    // Step 3: Post-stop confirmation strictly distinguishes 4 outcomes:
    //  1. `ConfirmedDead` -> confirmed exited -> break & clear lock.
    //  2. `PidReused` (different non-empty `lstart`) -> original PID exited & OS reused PID -> break & clear lock.
    //  3. `IdentityMismatch` (SAME PID + SAME `lstart`, changed/truncated args) -> CANNOT confirm exit -> retain lock & error!
    //  4. `QueryUnavailable` -> CANNOT confirm exit -> retain lock & error!
    let deadline = Instant::now() + timeouts.shutdown_timeout;
    loop {
        match evaluate_process_identity(&lock, runner.inspect_process(lock.pid)) {
            ProcessIdentityStatus::ConfirmedDead | ProcessIdentityStatus::PidReused(_) => break,
            ProcessIdentityStatus::IdentityMismatch(reason) => {
                if Instant::now() >= deadline {
                    return Err(LifecycleError {
                        stage: BootStage::Stopping,
                        code: "SHUTDOWN_UNCONFIRMED",
                        message: format!(
                            "關機後 PID {}（啟動時間未變）之命令列參數改變或不完整（{reason}），無法確認原行程已退出，已保留鎖檔。",
                            lock.pid
                        ),
                        remediation: "請確認模擬器是否仍存活並稍後重試安全關機，切勿在未確認退出時清鎖。".into(),
                        vm_still_running: true,
                    });
                }
                runner.sleep(timeouts.poll_interval);
            }
            ProcessIdentityStatus::QueryUnavailable(reason) => {
                if Instant::now() >= deadline {
                    return Err(LifecycleError {
                        stage: BootStage::Stopping,
                        code: "SHUTDOWN_UNCONFIRMED",
                        message: format!(
                            "等待受管模擬器（PID {}，{}）退出期間無法查詢行程狀態（{reason}），未確認退出並已保留鎖檔。",
                            lock.pid, lock.serial
                        ),
                        remediation: "請確認程序查詢正常後再執行安全關機，勿直接刪除鎖檔。".into(),
                        vm_still_running: true,
                    });
                }
                runner.sleep(timeouts.poll_interval);
            }
            ProcessIdentityStatus::AliveVerified(_) => {
                if Instant::now() >= deadline {
                    runner.kill_pid(lock.pid);
                    runner.sleep(Duration::from_millis(400));
                    match evaluate_process_identity(&lock, runner.inspect_process(lock.pid)) {
                        ProcessIdentityStatus::ConfirmedDead
                        | ProcessIdentityStatus::PidReused(_) => break,
                        _ => {
                            return Err(LifecycleError {
                                stage: BootStage::Stopping,
                                code: "SHUTDOWN_UNCONFIRMED",
                                message: format!(
                                    "等待受管模擬器（PID {}，{}）退出逾時，未確認行程已結束，已保留鎖檔。",
                                    lock.pid, lock.serial
                                ),
                                remediation: "請稍後再次點選「安全關機」，勿直接刪除鎖檔。".into(),
                                vm_still_running: true,
                            });
                        }
                    }
                }
                runner.sleep(timeouts.poll_interval);
            }
        }
    }

    verify_lock_generation_unchanged(store, avd_id, Some(&lock), BootStage::Stopping)?;
    let removed = store
        .clear_lock_and_avd_stale_locks(avd_id)
        .map_err(|e| LifecycleError {
            stage: BootStage::Stopping,
            code: "LOCK_CLEAN_FAILED",
            message: e,
            remediation: "檢查受管目錄權限且不可含符號連結。".into(),
            vm_still_running: false,
        })?;
    Ok(format!(
        "已驗證身分並安全關閉受管隔離裝置 {}（{}，PID {}，清理 {} 筆鎖檔），未影響其他裝置。",
        avd_id, lock.serial, lock.pid, removed
    ))
}

/// Defense-in-depth generation guard: verifies the on-disk lock still matches the exact generation
/// (`instance_uid`, `pid`, `process_lstart`) we inspected (or still has NO lock when `expected` is `None`).
fn verify_lock_generation_unchanged(
    store: &IsolatedStore,
    avd_id: &str,
    expected: Option<&InstanceLock>,
    stage: BootStage,
) -> Result<(), LifecycleError> {
    let lock_path = store.lock_path(avd_id).map_err(|e| LifecycleError {
        stage,
        code: "LOCK_PATH_INVALID",
        message: e,
        remediation: "檢查隔離資料目錄。".into(),
        vm_still_running: false,
    })?;
    match expected {
        None => {
            if lock_path.exists() {
                return Err(LifecycleError {
                    stage,
                    code: "LOCK_GENERATION_CHANGED",
                    message: "復原期間偵測到新的受管實例鎖檔已建立，已立即中止清理以保護新實例。".into(),
                    remediation: "請先重新檢視目前執行中之新實例狀態，切勿強制刪除其鎖檔。".into(),
                    vm_still_running: true,
                });
            }
        }
        Some(exp) => match store.read_lock(avd_id) {
            Ok(Some(cur))
                if cur.instance_uid == exp.instance_uid
                    && cur.pid == exp.pid
                    && cur.process_lstart == exp.process_lstart => {}
            _ => {
                return Err(LifecycleError {
                    stage,
                    code: "LOCK_GENERATION_CHANGED",
                    message: format!(
                        "鎖檔世代已變更（原 UID={} / PID={} 已不再是磁碟上現行實例），已立即中止清理以保護新實例。",
                        exp.instance_uid, exp.pid
                    ),
                    remediation: "新實例已接管本隔離目錄，其管理鎖與 QEMU 鎖均已完整保留。".into(),
                    vm_still_running: true,
                });
            }
        },
    }
    Ok(())
}

/// Safe recovery:
/// - Acquires OS-level atomic `flock` operation mutex BEFORE reading/inspecting ANY lock
/// - Performs lock read, identity decision, and cleanup inside ONE critical section
/// - Re-verifies lock generation (`instance_uid` / `pid` / `process_lstart`, or absence of new lock)
///   right before clearing any lockfile so a replacement instance can NEVER lose its locks
pub fn safe_recover(
    runner: &dyn CommandRunner,
    probe: &RuntimeProbe,
    store: &IsolatedStore,
    avd_id: &str,
    timeouts: &LifecycleTimeouts,
) -> Result<String, LifecycleError> {
    validate_isolated_avd_id(avd_id).map_err(|msg| LifecycleError {
        stage: BootStage::Preflight,
        code: "UNSAFE_AVD_ID",
        message: msg,
        remediation: "僅允許復原 MandroiPlayer 專屬隔離裝置。".into(),
        vm_still_running: false,
    })?;

    // CRITICAL: Acquire atomic operation mutex FIRST so read -> inspect -> cleanup are atomic!
    let op_guard = OperationMutexGuard::try_acquire(store, avd_id, "recover").map_err(|e| {
        LifecycleError {
            stage: BootStage::Preflight,
            code: "OPERATION_IN_PROGRESS",
            message: e,
            remediation: "請等待其他操作完成後重試。".into(),
            vm_still_running: false,
        }
    })?;

    match store.inspect_lock(avd_id, |pid| runner.inspect_process(pid)) {
        LockInspection::ActiveManaged(expected_lock) => {
            // Stay inside the SAME held `op_guard` AND pass the original lock generation so any
            // out-of-band lock replacement aborts BEFORE `emu kill` / `KILL_PID`!
            safe_shutdown_locked(
                runner,
                probe,
                store,
                avd_id,
                timeouts,
                &op_guard,
                Some(&expected_lock),
            )
        }
        LockInspection::UnreadableOrCorrupt(reason) => Err(LifecycleError {
            stage: BootStage::Preflight,
            code: "LOCK_CORRUPTED_OR_UNREADABLE",
            message: format!("鎖檔無法讀取、缺欄或屬舊版無 UID 格式（{reason}），不足以確認原實例已退出，已保留所有鎖檔。"),
            remediation: "請先人工確認無該隔離目錄之模擬器行程後，再移除該實例之 runtime.lock（userdata-qemu.img 資料完整保留）。".into(),
            vm_still_running: false,
        }),
        LockInspection::QueryUnavailable { lock, reason } => Err(LifecycleError {
            stage: BootStage::Preflight,
            code: "PROCESS_QUERY_UNAVAILABLE",
            message: format!(
                "無法取得受管行程 PID {} 快照（{reason}），身分未明禁止清除管理鎖與 QEMU 鎖。",
                lock.pid
            ),
            remediation: "請確認系統程序查詢工具可用後重試，切勿在查詢失敗時誤判已退出。".into(),
            vm_still_running: true,
        }),
        LockInspection::IdentityConflict { lock, reason } => Err(LifecycleError {
            stage: BootStage::Preflight,
            code: "PROCESS_IDENTITY_MISMATCH",
            message: format!(
                "PID {} 發生身分衝突（{reason}），無法確認原受管實例與端點歸屬，已拒絕觸碰該行程並保留所有管理鎖與 QEMU 鎖。",
                lock.pid
            ),
            remediation: "請先人工確認無屬於此隔離資料目錄的模擬器在運行，再處理鎖檔（不會遺失使用者資料）。".into(),
            vm_still_running: false,
        }),
        LockInspection::NoLock => {
            // Re-verify no new instance lock appeared before cleaning orphaned AVD locks
            verify_lock_generation_unchanged(store, avd_id, None, BootStage::Preflight)?;
            let removed = store
                .clear_lock_and_avd_stale_locks(avd_id)
                .map_err(|e| LifecycleError {
                    stage: BootStage::Preflight,
                    code: "RECOVERY_FAILED",
                    message: e,
                    remediation: "檢查隔離目錄權限與符號連結。".into(),
                    vm_still_running: false,
                })?;
            Ok(format!(
                "安全復原完成：目前無殘留進程（清理隔離目錄內 {removed} 筆鎖檔），使用者資料已保留。"
            ))
        }
        LockInspection::StaleDead { lock } => {
            // Re-verify the exact lock generation (UID + PID + lstart) is still on disk before clearing!
            verify_lock_generation_unchanged(store, avd_id, Some(&lock), BootStage::Preflight)?;
            let removed = store
                .clear_lock_and_avd_stale_locks(avd_id)
                .map_err(|e| LifecycleError {
                    stage: BootStage::Preflight,
                    code: "RECOVERY_FAILED",
                    message: e,
                    remediation: "檢查隔離目錄權限與符號連結。".into(),
                    vm_still_running: false,
                })?;
            Ok(format!(
                "安全復原完成：已確認前次受管行程（PID {}）確實退出，清理 {} 筆失效鎖檔並保留使用者資料。",
                lock.pid, removed
            ))
        }
    }
}

// ============================================================================
// Strict `wm size` / `wm density` Tri-State Effective Value & Orientation Parsers
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverrideValue<T> {
    Absent,
    Valid(T),
    Unparseable(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WmSizeState {
    pub physical: Option<(u32, u32)>,
    pub override_size: OverrideValue<(u32, u32)>,
}

impl WmSizeState {
    /// Returns the actual effective display size:
    /// - `OverrideValue::Unparseable` -> explicit `Err` (NEVER silently falls back to Physical!)
    /// - `OverrideValue::Valid` -> `Ok(override_dims)`
    /// - `OverrideValue::Absent` -> `Ok(physical_dims)` or `Err`
    pub fn effective(&self) -> Result<(u32, u32), String> {
        match &self.override_size {
            OverrideValue::Unparseable(raw) => Err(format!("無法解析 Override size 行：'{raw}'")),
            OverrideValue::Valid(dims) => Ok(*dims),
            OverrideValue::Absent => self
                .physical
                .ok_or_else(|| "找不到有效的 Physical size".into()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WmDensityState {
    pub physical: Option<u32>,
    pub override_density: OverrideValue<u32>,
}

impl WmDensityState {
    pub fn effective(&self) -> Result<u32, String> {
        match &self.override_density {
            OverrideValue::Unparseable(raw) => {
                Err(format!("無法解析 Override density 行：'{raw}'"))
            }
            OverrideValue::Valid(d) => Ok(*d),
            OverrideValue::Absent => self
                .physical
                .ok_or_else(|| "找不到有效的 Physical density".into()),
        }
    }
}

fn parse_wxh(val: &str) -> Option<(u32, u32)> {
    let (w, h) = val.trim().split_once('x')?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

pub fn parse_wm_size(output: &str) -> WmSizeState {
    let mut physical = None;
    let mut override_size = OverrideValue::Absent;
    for line in output.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("Physical size:") {
            physical = parse_wxh(rest);
        } else if let Some(rest) = t.strip_prefix("Override size:") {
            override_size = match parse_wxh(rest) {
                Some(dims) => OverrideValue::Valid(dims),
                None => OverrideValue::Unparseable(t.to_owned()),
            };
        }
    }
    WmSizeState {
        physical,
        override_size,
    }
}

pub fn parse_wm_density(output: &str) -> WmDensityState {
    let mut physical = None;
    let mut override_density = OverrideValue::Absent;
    for line in output.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("Physical density:") {
            physical = rest.trim().parse().ok();
        } else if let Some(rest) = t.strip_prefix("Override density:") {
            override_density = match rest.trim().parse::<u32>() {
                Ok(d) => OverrideValue::Valid(d),
                Err(_) => OverrideValue::Unparseable(t.to_owned()),
            };
        }
    }
    WmDensityState {
        physical,
        override_density,
    }
}

// ============================================================================
// Verified Legacy Advanced Controls (STRICTLY scoped to 4D-verified managed VM)
// ============================================================================

pub fn apply_managed_display(
    runner: &dyn CommandRunner,
    adb: &Path,
    store: &IsolatedStore,
    lock: &InstanceLock,
    width: u32,
    height: u32,
    landscape: bool,
    timeout: Duration,
) -> Result<String, LifecycleError> {
    if !(320..=7680).contains(&width) || !(320..=7680).contains(&height) || width == height {
        return Err(LifecycleError {
            stage: BootStage::Ready,
            code: "INVALID_DISPLAY_SIZE",
            message: "自訂解析度寬高須介於 320–7680 且不可相等。".into(),
            remediation: "請輸入有效的寬度與高度像素值。".into(),
            vm_still_running: true,
        });
    }
    verify_managed_instance_identity(runner, adb, store, lock, timeout)?;

    let (target_w, target_h) = if landscape {
        (width.max(height), width.min(height))
    } else {
        (width.min(height), width.max(height))
    };
    let size_arg = format!("{target_w}x{target_h}");
    let rotation_arg = if landscape { "0" } else { "1" };

    for args in [
        vec!["shell", "wm", "size", size_arg.as_str()],
        vec!["shell", "settings", "put", "system", "accelerometer_rotation", "0"],
        vec!["shell", "settings", "put", "system", "user_rotation", rotation_arg],
    ] {
        let res = runner
            .run(adb, &adb_args(&lock.serial, &args), timeout)
            .map_err(|e| LifecycleError {
                stage: BootStage::Ready,
                code: "DISPLAY_APPLY_FAILED",
                message: e,
                remediation: "確認受管裝置執行中後重試。".into(),
                vm_still_running: true,
            })?;
        if !res.success {
            return Err(LifecycleError {
                stage: BootStage::Ready,
                code: "DISPLAY_APPLY_FAILED",
                message: format!("套用顯示設定失敗：{}", res.stderr),
                remediation: "請確認受管裝置狀態後重試。".into(),
                vm_still_running: true,
            });
        }
    }

    // Verify ACTUAL effective size (`Override size` takes precedence over `Physical size`!)
    let size_check = runner
        .run(adb, &adb_args(&lock.serial, &["shell", "wm", "size"]), timeout)
        .map_err(|e| LifecycleError {
            stage: BootStage::Ready,
            code: "DISPLAY_VERIFY_FAILED",
            message: e,
            remediation: "請稍後重試。".into(),
            vm_still_running: true,
        })?;
    if !size_check.success {
        return Err(LifecycleError {
            stage: BootStage::Ready,
            code: "DISPLAY_VERIFY_FAILED",
            message: format!("查詢 wm size 失敗：{}", size_check.stderr),
            remediation: "確認受管裝置連線正常。".into(),
            vm_still_running: true,
        });
    }
    let parsed_size = parse_wm_size(&size_check.stdout);
    let (eff_w, eff_h) = parsed_size.effective().map_err(|reason| LifecycleError {
        stage: BootStage::Ready,
        code: "DISPLAY_VERIFY_FAILED",
        message: format!("無法解析 wm size 輸出（{reason}）：{}", size_check.stdout),
        remediation: "偵測到無效或未解析的 Override size，已拒絕假報套用成功。".into(),
        vm_still_running: true,
    })?;
    if (eff_w, eff_h) != (target_w, target_h) {
        return Err(LifecycleError {
            stage: BootStage::Ready,
            code: "DISPLAY_VERIFY_FAILED",
            message: format!(
                "解析度驗證失敗：要求 {target_w}x{target_h}，但實際生效值為 {eff_w}x{eff_h}（Physical={:?}, Override={:?}）。",
                parsed_size.physical, parsed_size.override_size
            ),
            remediation: "若存在殘留 Override size，請先執行「還原顯示」或重新套用。".into(),
            vm_still_running: true,
        });
    }

    // Verify orientation & rotation actually took effect
    let accel_res = runner
        .run(
            adb,
            &adb_args(&lock.serial, &["shell", "settings", "get", "system", "accelerometer_rotation"]),
            timeout,
        )
        .map_err(|e| LifecycleError {
            stage: BootStage::Ready,
            code: "ROTATION_VERIFY_FAILED",
            message: format!("查詢自動旋轉狀態失敗：{e}"),
            remediation: "請稍後重試。".into(),
            vm_still_running: true,
        })?;
    let rot_res = runner
        .run(
            adb,
            &adb_args(&lock.serial, &["shell", "settings", "get", "system", "user_rotation"]),
            timeout,
        )
        .map_err(|e| LifecycleError {
            stage: BootStage::Ready,
            code: "ROTATION_VERIFY_FAILED",
            message: format!("查詢螢幕方向狀態失敗：{e}"),
            remediation: "請稍後重試。".into(),
            vm_still_running: true,
        })?;
    let actual_accel = accel_res.stdout.trim();
    let actual_rot = rot_res.stdout.trim();
    let orientation_dims_ok = if landscape { eff_w > eff_h } else { eff_h > eff_w };
    if !accel_res.success
        || !rot_res.success
        || actual_accel != "0"
        || actual_rot != rotation_arg
        || !orientation_dims_ok
    {
        return Err(LifecycleError {
            stage: BootStage::Ready,
            code: "ROTATION_VERIFY_FAILED",
            message: format!(
                "方向／旋轉驗證失敗：預期 accelerometer_rotation=0, user_rotation={rotation_arg}（{}），實際 accel='{actual_accel}', user_rotation='{actual_rot}', 尺寸={eff_w}x{eff_h}。",
                if landscape { "橫向" } else { "直向" }
            ),
            remediation: "部分前景應用可能鎖定螢幕方向，請切回桌面後重試。".into(),
            vm_still_running: true,
        });
    }

    Ok(format!(
        "已於受管裝置 {} 套用並驗證 {}（{}，user_rotation={}）",
        lock.serial,
        size_arg,
        if landscape { "橫向" } else { "直向" },
        actual_rot
    ))
}

pub fn reset_managed_display(
    runner: &dyn CommandRunner,
    adb: &Path,
    store: &IsolatedStore,
    lock: &InstanceLock,
    timeout: Duration,
) -> Result<String, LifecycleError> {
    verify_managed_instance_identity(runner, adb, store, lock, timeout)?;
    for args in [
        vec!["shell", "wm", "size", "reset"],
        vec!["shell", "wm", "density", "reset"],
        vec!["shell", "settings", "put", "system", "user_rotation", "0"],
        vec!["shell", "settings", "put", "system", "accelerometer_rotation", "1"],
    ] {
        let res = runner
            .run(adb, &adb_args(&lock.serial, &args), timeout)
            .map_err(|e| LifecycleError {
                stage: BootStage::Ready,
                code: "DISPLAY_RESET_FAILED",
                message: e,
                remediation: "請重試。".into(),
                vm_still_running: true,
            })?;
        if !res.success {
            return Err(LifecycleError {
                stage: BootStage::Ready,
                code: "DISPLAY_RESET_FAILED",
                message: format!("還原顯示失敗：{}", res.stderr),
                remediation: "確認受管裝置連線正常。".into(),
                vm_still_running: true,
            });
        }
    }

    // Verify Override size & Override density are completely removed and rotation restored
    let size_check = runner
        .run(adb, &adb_args(&lock.serial, &["shell", "wm", "size"]), timeout)
        .map_err(|e| LifecycleError {
            stage: BootStage::Ready,
            code: "DISPLAY_RESET_VERIFY_FAILED",
            message: format!("還原後查詢 wm size 失敗：{e}"),
            remediation: "請稍後重試。".into(),
            vm_still_running: true,
        })?;
    let parsed_size = parse_wm_size(&size_check.stdout);
    if !size_check.success
        || parsed_size.override_size != OverrideValue::Absent
        || parsed_size.physical.is_none()
    {
        return Err(LifecycleError {
            stage: BootStage::Ready,
            code: "DISPLAY_RESET_VERIFY_FAILED",
            message: format!(
                "還原顯示驗證失敗：仍殘留或無法解析 Override size，或無有效 Physical size（Physical={:?}, Override={:?}）。",
                parsed_size.physical, parsed_size.override_size
            ),
            remediation: "請重新點選「還原顯示」或重啟受管裝置。".into(),
            vm_still_running: true,
        });
    }

    let density_check = runner
        .run(adb, &adb_args(&lock.serial, &["shell", "wm", "density"]), timeout)
        .map_err(|e| LifecycleError {
            stage: BootStage::Ready,
            code: "DISPLAY_RESET_VERIFY_FAILED",
            message: format!("還原後查詢 wm density 失敗：{e}"),
            remediation: "請稍後重試。".into(),
            vm_still_running: true,
        })?;
    let parsed_density = parse_wm_density(&density_check.stdout);
    if !density_check.success
        || parsed_density.override_density != OverrideValue::Absent
        || parsed_density.effective().is_err()
    {
        return Err(LifecycleError {
            stage: BootStage::Ready,
            code: "DISPLAY_RESET_VERIFY_FAILED",
            message: format!(
                "還原密度驗證失敗：仍殘留或無法解析 Override density，或無有效密度（Physical={:?}, Override={:?}）。",
                parsed_density.physical, parsed_density.override_density
            ),
            remediation: "請重新點選「還原顯示」。".into(),
            vm_still_running: true,
        });
    }

    let accel_res = runner
        .run(
            adb,
            &adb_args(&lock.serial, &["shell", "settings", "get", "system", "accelerometer_rotation"]),
            timeout,
        )
        .map_err(|e| LifecycleError {
            stage: BootStage::Ready,
            code: "DISPLAY_RESET_VERIFY_FAILED",
            message: format!("還原後查詢自動旋轉失敗：{e}"),
            remediation: "請稍後重試。".into(),
            vm_still_running: true,
        })?;
    let rot_res = runner
        .run(
            adb,
            &adb_args(&lock.serial, &["shell", "settings", "get", "system", "user_rotation"]),
            timeout,
        )
        .map_err(|e| LifecycleError {
            stage: BootStage::Ready,
            code: "DISPLAY_RESET_VERIFY_FAILED",
            message: format!("還原後查詢方向失敗：{e}"),
            remediation: "請稍後重試。".into(),
            vm_still_running: true,
        })?;
    if !accel_res.success
        || !rot_res.success
        || accel_res.stdout.trim() != "1"
        || rot_res.stdout.trim() != "0"
    {
        return Err(LifecycleError {
            stage: BootStage::Ready,
            code: "DISPLAY_RESET_VERIFY_FAILED",
            message: format!(
                "還原旋轉設定驗證失敗（accel='{}', user_rotation='{}'）。",
                accel_res.stdout.trim(),
                rot_res.stdout.trim()
            ),
            remediation: "請重新執行還原顯示。".into(),
            vm_still_running: true,
        });
    }

    Ok(format!(
        "已還原受管裝置 {} 原始解析度（Physical {:?}，無 Override）與自動旋轉。",
        lock.serial,
        parsed_size.physical.unwrap()
    ))
}

pub fn install_managed_apk(
    runner: &dyn CommandRunner,
    adb: &Path,
    store: &IsolatedStore,
    lock: &InstanceLock,
    apk_path: &Path,
    timeout: Duration,
) -> Result<String, LifecycleError> {
    if !apk_path.is_file() {
        return Err(LifecycleError {
            stage: BootStage::Ready,
            code: "APK_NOT_FOUND",
            message: "找不到選取的 APK 檔案。".into(),
            remediation: "請重新選擇有效的 .apk 檔案。".into(),
            vm_still_running: true,
        });
    }
    verify_managed_instance_identity(runner, adb, store, lock, timeout)?;
    let args = vec![
        "-s".into(),
        lock.serial.clone(),
        "install".into(),
        "-r".into(),
        apk_path.to_string_lossy().into_owned(),
    ];
    let res = runner.run(adb, &args, timeout).map_err(|e| LifecycleError {
        stage: BootStage::Ready,
        code: "APK_INSTALL_FAILED",
        message: e,
        remediation: "確認 APK 相容於 ARM64 且裝置空間足夠。".into(),
        vm_still_running: true,
    })?;
    if !res.success {
        return Err(LifecycleError {
            stage: BootStage::Ready,
            code: "APK_INSTALL_FAILED",
            message: format!("安裝 APK 失敗：{}", res.stderr),
            remediation: "請檢查 APK 簽章與 ABI 相容性。".into(),
            vm_still_running: true,
        });
    }
    Ok(format!("已安裝 APK 至受管裝置 {}。", lock.serial))
}

/// Verifies 4D managed instance identity, installs MandroiPlayer's original MIT `MandroiImeService`
/// APK if not yet installed, and enables/selects it as the active Android IME (zero clipboard, zero logging).
pub fn ensure_managed_ime_ready(
    runner: &dyn CommandRunner,
    adb: &Path,
    store: &IsolatedStore,
    lock: &InstanceLock,
    apk_path: &Path,
    timeout: Duration,
) -> Result<String, LifecycleError> {
    verify_managed_instance_identity(runner, adb, store, lock, timeout)?;

    let installed = runner
        .run(
            adb,
            &adb_args(&lock.serial, &["shell", "pm", "path", MANDROI_IME_PACKAGE]),
            timeout,
        )
        .map(|r| r.success && r.stdout.contains("package:"))
        .unwrap_or(false);

    if !installed {
        if !apk_path.is_file() {
            return Err(LifecycleError {
                stage: BootStage::Ready,
                code: "IME_APK_MISSING",
                message: format!(
                    "受管裝置尚未安裝原創 MandroiPlayer IME，且找不到 APK（{}）。",
                    apk_path.display()
                ),
                remediation: "執行 `./scripts/build_ime_apk.sh` 產生本機 `dist/mandroi-ime.apk` 或使用內含 IME 的獨立套件後重試。".into(),
                vm_still_running: true,
            });
        }
        let args = vec![
            "-s".into(),
            lock.serial.clone(),
            "install".into(),
            "-r".into(),
            apk_path.to_string_lossy().into_owned(),
        ];
        let res = runner.run(adb, &args, timeout).map_err(|e| LifecycleError {
            stage: BootStage::Ready,
            code: "IME_INSTALL_FAILED",
            message: format!("安裝 MandroiPlayer IME APK 失敗：{e}"),
            remediation: "確認受管裝置在線且 APK 簽章有效後重試。".into(),
            vm_still_running: true,
        })?;
        if !res.success {
            return Err(LifecycleError {
                stage: BootStage::Ready,
                code: "IME_INSTALL_FAILED",
                message: format!("安裝 MandroiPlayer IME APK 失敗：{}", res.stderr.trim()),
                remediation: "確認受管裝置空間充足且 APK 有效後重試。".into(),
                vm_still_running: true,
            });
        }
        // Package installation can complete before InputMethodManager observes the service.
        let deadline = Instant::now() + timeout.min(Duration::from_secs(3));
        while Instant::now() < deadline {
            let listed = runner.run(
                adb,
                &adb_args(&lock.serial, &["shell", "ime", "list", "-a", "-s"]),
                deadline.saturating_duration_since(Instant::now()),
            );
            if listed.is_ok_and(|r| {
                r.success && r.stdout.lines().any(|s| s.trim() == MANDROI_IME_COMPONENT)
            }) {
                break;
            }
            runner.sleep(Duration::from_millis(100));
        }
        verify_managed_instance_identity(runner, adb, store, lock, timeout)?;
    }

    for args in [
        vec!["shell", "ime", "enable", MANDROI_IME_COMPONENT],
        vec!["shell", "ime", "set", MANDROI_IME_COMPONENT],
    ] {
        let res = runner
            .run(adb, &adb_args(&lock.serial, &args), timeout)
            .map_err(|e| LifecycleError {
                stage: BootStage::Ready,
                code: "IME_ENABLE_FAILED",
                message: format!("啟用 MandroiPlayer IME 失敗：{e}"),
                remediation: "確認受管裝置已完成開機後重試。".into(),
                vm_still_running: true,
            })?;
        if !res.success {
            return Err(LifecycleError {
                stage: BootStage::Ready,
                code: "IME_ENABLE_FAILED",
                message: format!("啟用 MandroiPlayer IME 失敗：{}", res.stderr.trim()),
                remediation: "確認受管裝置已安裝 MandroiPlayer IME 後重試。".into(),
                vm_still_running: true,
            });
        }
    }

    Ok(format!(
        "已在四維驗證之受管裝置 {} 啟用 MandroiPlayer IME（{}，InputConnection.commitText 通道就緒）。",
        lock.serial, MANDROI_IME_COMPONENT
    ))
}

/// Delivers a finalized UTF-8 commit or explicit backward delete to the 4D-verified managed Android
/// instance via `MandroiImeService` (`InputConnection.commitText` / `deleteSurroundingText`).
///
/// Privacy & safety invariants:
/// - Verifies 4D managed instance identity BEFORE every broadcast.
/// - NEVER uses `adb shell input text` (ASCII-only) or gRPC `sendKey` (drops non-ASCII).
/// - NEVER touches clipboard and NEVER includes user text or Base64 payload in logs or error messages.
pub fn deliver_managed_ime_action(
    runner: &dyn CommandRunner,
    adb: &Path,
    store: &IsolatedStore,
    lock: &InstanceLock,
    action: &GuestImeAction,
    timeout: Duration,
) -> Result<String, LifecycleError> {
    verify_managed_instance_identity(runner, adb, store, lock, timeout)?;

    let args: Vec<String> = match action {
        GuestImeAction::CommitUtf8(text) => {
            if text.is_empty() {
                return Ok("略過空白輸入。".into());
            }
            let b64 = base64_encode(text.as_bytes());
            vec![
                "-s".into(),
                lock.serial.clone(),
                "shell".into(),
                "am".into(),
                "broadcast".into(),
                "-a".into(),
                MANDROI_IME_ACTION_COMMIT_B64.into(),
                "--es".into(),
                "b64".into(),
                b64,
            ]
        }
        GuestImeAction::DeleteBackward(count) => {
            let n = (*count).clamp(1, 64).to_string();
            vec![
                "-s".into(),
                lock.serial.clone(),
                "shell".into(),
                "am".into(),
                "broadcast".into(),
                "-a".into(),
                MANDROI_IME_ACTION_DELETE_BACKWARD.into(),
                "--ei".into(),
                "count".into(),
                n,
            ]
        }
    };

    let res = runner.run(adb, &args, timeout).map_err(|_| LifecycleError {
        stage: BootStage::Ready,
        code: "IME_DELIVER_FAILED",
        message: "透過受管 IME 通道送出文字時發生通訊錯誤（基於隱私不記錄輸入內容）。".into(),
        remediation: "確認受管裝置在線且已啟用 MandroiPlayer IME 後重試。".into(),
        vm_still_running: true,
    })?;
    if !res.success {
        return Err(LifecycleError {
            stage: BootStage::Ready,
            code: "IME_DELIVER_FAILED",
            message: "受管 Android 拒絕或未能處理 IME 廣播（基於隱私不記錄輸入內容）。".into(),
            remediation: "請先點選「啟用受管 Android 中文輸入橋接」並確認 Android 文字欄已取得焦點。".into(),
            vm_still_running: true,
        });
    }

    Ok(safe_status_summary(action))
}

pub fn send_managed_key(
    runner: &dyn CommandRunner,
    adb: &Path,
    store: &IsolatedStore,
    lock: &InstanceLock,
    keycode: &str,
    label: &str,
    timeout: Duration,
) -> Result<String, LifecycleError> {
    verify_managed_instance_identity(runner, adb, store, lock, timeout)?;
    let res = runner
        .run(adb, &adb_args(&lock.serial, &["shell", "input", "keyevent", keycode]), timeout)
        .map_err(|e| LifecycleError {
            stage: BootStage::Ready,
            code: "KEYEVENT_FAILED",
            message: e,
            remediation: "確認受管裝置連線正常。".into(),
            vm_still_running: true,
        })?;
    if !res.success {
        return Err(LifecycleError {
            stage: BootStage::Ready,
            code: "KEYEVENT_FAILED",
            message: format!("送出「{label}」按鍵失敗：{}", res.stderr),
            remediation: "確認裝置已完成開機。".into(),
            vm_still_running: true,
        });
    }
    Ok(format!("已對受管裝置 {} 送出「{label}」。", lock.serial))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowCandidate {
    pub pid: u32,
    pub window_index: usize,
    pub title: String,
}

pub fn parse_window_candidates(output: &str) -> Vec<WindowCandidate> {
    output
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\t');
            let pid = parts.next()?.trim().parse::<u32>().ok()?;
            let window_index = parts.next()?.trim().parse::<usize>().ok()?;
            let title = parts.next()?.trim().to_owned();
            Some(WindowCandidate {
                pid,
                window_index,
                title,
            })
        })
        .collect()
}

/// Strictly selects the UNIQUE window belonging to `verified_pid` with exact `:port` suffix.
/// Rejects windows from any other PID, zero matches, or multiple ambiguous windows on the same PID.
pub fn select_unique_managed_window<'a>(
    candidates: &'a [WindowCandidate],
    verified_pid: u32,
    console_port: u16,
) -> Result<&'a WindowCandidate, (&'static str, String)> {
    let suffix = format!(":{console_port}");
    let matched: Vec<&WindowCandidate> = candidates
        .iter()
        .filter(|c| c.pid == verified_pid && c.title.ends_with(&suffix))
        .collect();
    match matched.len() {
        0 => Err((
            "FULLSCREEN_WINDOW_NOT_FOUND",
            format!("在已驗證行程 PID {verified_pid} 下找不到結尾為 '{suffix}' 的受管視窗，拒絕執行視窗操作。"),
        )),
        1 => Ok(matched[0]),
        n => Err((
            "FULLSCREEN_WINDOW_AMBIGUOUS",
            format!("已驗證行程 PID {verified_pid} 出現 {n} 個符合 '{suffix}' 的候選視窗（目標不明確），拒絕執行視窗操作。"),
        )),
    }
}

const QUERY_PID_WINDOWS_SCRIPT: &str = r#"on run argv
    set targetPid to (item 1 of argv) as integer
    set outLines to {}
    tell application "System Events"
        set matchedProcs to (every application process whose unix id is targetPid)
        if (count of matchedProcs) is not 1 then
            return ""
        end if
        set proc to item 1 of matchedProcs
        set idx to 1
        repeat with win in (windows of proc)
            set end of outLines to ((targetPid as text) & tab & (idx as text) & tab & (name of win as text))
            set idx to idx + 1
        end repeat
    end tell
    set AppleScript's text item delimiters to linefeed
    return outLines as text
end run"#;

const TOGGLE_PID_UNIQUE_WINDOW_SCRIPT: &str = r#"on run argv
    set targetPid to (item 1 of argv) as integer
    set portText to item 2 of argv
    set expectedIdx to (item 3 of argv) as integer
    tell application "System Events"
        set matchedProcs to (every application process whose unix id is targetPid)
        if (count of matchedProcs) is not 1 then error "PID_NOT_FOUND"
        set proc to item 1 of matchedProcs
        set matchedWins to {}
        set idx to 1
        repeat with win in (windows of proc)
            if (name of win as text) ends with (":" & portText) then
                set end of matchedWins to {idx, win}
            end if
            set idx to idx + 1
        end repeat
        if (count of matchedWins) is not 1 then error "WINDOW_NOT_UNIQUE"
        set chosenPair to item 1 of matchedWins
        if (item 1 of chosenPair) is not expectedIdx then error "WINDOW_INDEX_CHANGED"
        set targetWin to item 2 of chosenPair
        set activeState to value of attribute "AXFullScreen" of targetWin
        set value of attribute "AXFullScreen" of targetWin to (not activeState)
        delay 0.6
        if (value of attribute "AXFullScreen" of targetWin) is activeState then error "無法切換全螢幕"
        if activeState then return "已離開全螢幕"
        return "已進入全螢幕"
    end tell
end run"#;

pub fn toggle_managed_fullscreen(
    runner: &dyn CommandRunner,
    adb: &Path,
    store: &IsolatedStore,
    lock: &InstanceLock,
    timeout: Duration,
) -> Result<String, LifecycleError> {
    verify_managed_instance_identity(runner, adb, store, lock, timeout)?;

    // Step 1: Query windows strictly bound to the verified single PID
    let query_res = runner
        .run(
            Path::new("/usr/bin/osascript"),
            &[
                "-e".into(),
                QUERY_PID_WINDOWS_SCRIPT.into(),
                lock.pid.to_string(),
            ],
            timeout,
        )
        .map_err(|e| LifecycleError {
            stage: BootStage::Ready,
            code: "FULLSCREEN_QUERY_FAILED",
            message: format!("查詢 PID {} 模擬器視窗清單失敗：{e}", lock.pid),
            remediation: "請確認已允許 macOS 輔助使用權限或直接使用視窗原生全螢幕鈕。".into(),
            vm_still_running: true,
        })?;
    if !query_res.success {
        return Err(LifecycleError {
            stage: BootStage::Ready,
            code: "FULLSCREEN_QUERY_FAILED",
            message: format!("查詢 PID {} 模擬器視窗失敗：{}", lock.pid, query_res.stderr),
            remediation: "未執行任何視窗操作，請確認輔助使用權限。".into(),
            vm_still_running: true,
        });
    }

    let candidates = parse_window_candidates(&query_res.stdout);
    let unique_win = select_unique_managed_window(&candidates, lock.pid, lock.console_port)
        .map_err(|(code, msg)| LifecycleError {
            stage: BootStage::Ready,
            code,
            message: msg,
            remediation: "僅允許對已驗明單一 PID 與唯一受管視窗執行全螢幕切換。".into(),
            vm_still_running: true,
        })?;

    // Step 2: Re-verify process identity right before executing window action
    match evaluate_process_identity(lock, runner.inspect_process(lock.pid)) {
        ProcessIdentityStatus::AliveVerified(_) => {}
        ProcessIdentityStatus::ConfirmedDead => {
            return Err(LifecycleError {
                stage: BootStage::Ready,
                code: "MANAGED_PROCESS_DEAD",
                message: format!("PID {} 在切換全螢幕前已退出，已中止視窗操作。", lock.pid),
                remediation: "請確認裝置狀態。".into(),
                vm_still_running: false,
            });
        }
        ProcessIdentityStatus::QueryUnavailable(reason) => {
            return Err(LifecycleError {
                stage: BootStage::Ready,
                code: "PROCESS_QUERY_UNAVAILABLE",
                message: format!("切換全螢幕前無法重驗 PID {} 身分（{reason}），已中止視窗操作。", lock.pid),
                remediation: "請稍後重試。".into(),
                vm_still_running: true,
            });
        }
        ProcessIdentityStatus::PidReused(reason)
        | ProcessIdentityStatus::IdentityMismatch(reason) => {
            return Err(LifecycleError {
                stage: BootStage::Ready,
                code: "PROCESS_IDENTITY_MISMATCH",
                message: format!("切換全螢幕前重驗 PID {} 身分失敗（{reason}），已中止視窗操作。", lock.pid),
                remediation: "已阻止操作非受管視窗。".into(),
                vm_still_running: false,
            });
        }
    }

    // Step 3: Toggle ONLY the single unique window belonging to the verified PID
    let res = runner
        .run(
            Path::new("/usr/bin/osascript"),
            &[
                "-e".into(),
                TOGGLE_PID_UNIQUE_WINDOW_SCRIPT.into(),
                lock.pid.to_string(),
                lock.console_port.to_string(),
                unique_win.window_index.to_string(),
            ],
            timeout,
        )
        .map_err(|e| LifecycleError {
            stage: BootStage::Ready,
            code: "FULLSCREEN_TOGGLE_FAILED",
            message: e,
            remediation: "請確認已開啟獨立模擬器視窗，並允許 macOS 輔助使用權限，或直接按視窗綠色全螢幕鈕。".into(),
            vm_still_running: true,
        })?;
    if !res.success {
        return Err(LifecycleError {
            stage: BootStage::Ready,
            code: "FULLSCREEN_TOGGLE_FAILED",
            message: format!("切換全螢幕未成功（需要 macOS 輔助使用權限）：{}", res.stderr),
            remediation: "您亦可直接使用模擬器視窗標題列的原生全螢幕按鈕。".into(),
            vm_still_running: true,
        });
    }
    Ok(format!(
        "受管裝置 {}（PID {}，視窗 #{}）：{}",
        lock.serial, lock.pid, unique_win.window_index, res.stdout
    ))
}

fn read_log_tail(path: &Path, max_lines: usize) -> String {
    let Ok(text) = fs::read_to_string(path) else {
        return String::new();
    };
    let lines: Vec<&str> = text.lines().rev().take(max_lines).collect();
    if lines.is_empty() {
        return String::new();
    }
    let joined = lines.into_iter().rev().collect::<Vec<_>>().join(" | ");
    format!("最後日誌：{joined}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance::{ProcessSnapshot, DEFAULT_INSTANCE_ID};
    use crate::runtime::{PlaySystemImage, ProbeEnv};
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct FakeProc {
        pid: u32,
        early_exit: Option<String>,
        alive_map: Arc<Mutex<HashMap<u32, ProcessSnapshot>>>,
        terminated: Arc<Mutex<bool>>,
        refuse_death: bool,
    }

    impl ManagedProcess for FakeProc {
        fn pid(&self) -> u32 {
            self.pid
        }
        fn try_exit_status(&mut self) -> Option<String> {
            self.early_exit.clone()
        }
        fn terminate(&mut self) {
            *self.terminated.lock().unwrap() = true;
            if !self.refuse_death {
                self.alive_map.lock().unwrap().remove(&self.pid);
            }
        }
    }

    #[derive(Clone)]
    struct MockRunner {
        responses: Arc<Mutex<HashMap<String, VecDeque<Result<CmdResult, String>>>>>,
        calls: Arc<Mutex<Vec<String>>>,
        procs: Arc<Mutex<HashMap<u32, ProcessSnapshot>>>,
        inspect_overrides: Arc<Mutex<VecDeque<ProcessQuery>>>,
        on_inspect_hook: Arc<Mutex<Option<Box<dyn FnMut(u32) + Send>>>>,
        early_exit: Option<String>,
        spawned_pid: u32,
        refuse_death: bool,
        lstart_value: String,
    }

    impl MockRunner {
        fn new() -> Self {
            Self {
                responses: Arc::new(Mutex::new(HashMap::new())),
                calls: Arc::new(Mutex::new(Vec::new())),
                procs: Arc::new(Mutex::new(HashMap::new())),
                inspect_overrides: Arc::new(Mutex::new(VecDeque::new())),
                on_inspect_hook: Arc::new(Mutex::new(None)),
                early_exit: None,
                spawned_pid: 55123,
                refuse_death: false,
                lstart_value: "Mon Dec 22 23:00:00 2026".into(),
            }
        }

        fn set_on_inspect_hook(&self, hook: impl FnMut(u32) + Send + 'static) {
            *self.on_inspect_hook.lock().unwrap() = Some(Box::new(hook));
        }

        fn set_resp(&self, args_key: &str, stdout: &str) {
            let mut map = self.responses.lock().unwrap();
            map.entry(args_key.to_owned()).or_default().push_back(Ok(CmdResult {
                success: true,
                stdout: stdout.to_owned(),
                stderr: String::new(),
            }));
        }

        fn set_err(&self, args_key: &str, stderr: &str) {
            let mut map = self.responses.lock().unwrap();
            map.entry(args_key.to_owned()).or_default().push_back(Ok(CmdResult {
                success: false,
                stdout: String::new(),
                stderr: stderr.to_owned(),
            }));
        }

        fn set_run_fail(&self, args_key: &str, err_msg: &str) {
            let mut map = self.responses.lock().unwrap();
            map.entry(args_key.to_owned())
                .or_default()
                .push_back(Err(err_msg.to_owned()));
        }

        fn push_inspect_override(&self, q: ProcessQuery) {
            self.inspect_overrides.lock().unwrap().push_back(q);
        }

        fn register_proc(&self, pid: u32, lstart: &str, command: &str) {
            self.procs.lock().unwrap().insert(
                pid,
                ProcessSnapshot {
                    pid,
                    lstart: lstart.to_owned(),
                    command: command.to_owned(),
                },
            );
        }

        fn has_proc(&self, pid: u32) -> bool {
            self.procs.lock().unwrap().contains_key(&pid)
        }

        fn recorded_calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl CommandRunner for MockRunner {
        fn run(&self, program: &Path, args: &[String], _timeout: Duration) -> Result<CmdResult, String> {
            let key = if program.ends_with("osascript") {
                if args.get(1).is_some_and(|s| s.contains("outLines")) {
                    format!("OSASCRIPT_QUERY {}", args.get(2).cloned().unwrap_or_default())
                } else {
                    format!(
                        "OSASCRIPT_TOGGLE {} {} {}",
                        args.get(2).cloned().unwrap_or_default(),
                        args.get(3).cloned().unwrap_or_default(),
                        args.get(4).cloned().unwrap_or_default()
                    )
                }
            } else {
                args.join(" ")
            };
            self.calls.lock().unwrap().push(key.clone());

            if args.len() >= 4 && args[2] == "emu" && args[3] == "kill" && !self.refuse_death {
                let port_str = args[1].strip_prefix("emulator-").unwrap_or("");
                self.procs
                    .lock()
                    .unwrap()
                    .retain(|_, p| !p.command.contains(&format!("-port {port_str}")));
            }

            let mut map = self.responses.lock().unwrap();
            if let Some(q) = map.get_mut(&key) {
                if q.len() > 1 {
                    return q.pop_front().unwrap();
                } else if let Some(last) = q.front() {
                    return last.clone();
                }
            }
            let normalized = if args.len() >= 2 && args[0] == "-s" && args[1].starts_with("emulator-") {
                let mut v = args.to_vec();
                v[1] = "emulator-PORT".into();
                v.join(" ")
            } else {
                key.clone()
            };
            if let Some(q) = map.get_mut(&normalized) {
                if q.len() > 1 {
                    return q.pop_front().unwrap();
                } else if let Some(last) = q.front() {
                    return last.clone();
                }
            }
            Ok(CmdResult {
                success: false,
                stdout: String::new(),
                stderr: format!("unexpected mock command: {key}"),
            })
        }

        fn spawn_emulator(
            &self,
            _emulator: &Path,
            args: &[String],
            _envs: &HashMap<String, String>,
            _log_path: &Path,
        ) -> Result<Box<dyn ManagedProcess>, String> {
            let joined = args.join(" ");
            self.calls.lock().unwrap().push(format!("SPAWN {joined}"));
            let port = args
                .windows(2)
                .find(|w| w[0] == "-port")
                .map(|w| w[1].clone())
                .unwrap_or_else(|| "5620".into());

            let mut map = self.responses.lock().unwrap();
            if let Some(q) = map.get_mut("devices -l") {
                for item in q.iter_mut() {
                    if let Ok(r) = item {
                        r.stdout = r.stdout.replace("emulator-PORT", &format!("emulator-{port}"));
                    }
                }
            }
            if self.early_exit.is_none() {
                self.procs.lock().unwrap().insert(
                    self.spawned_pid,
                    ProcessSnapshot {
                        pid: self.spawned_pid,
                        lstart: self.lstart_value.clone(),
                        command: format!("qemu-system-aarch64 {joined}"),
                    },
                );
            }
            Ok(Box::new(FakeProc {
                pid: self.spawned_pid,
                early_exit: self.early_exit.clone(),
                alive_map: Arc::clone(&self.procs),
                terminated: Arc::new(Mutex::new(false)),
                refuse_death: self.refuse_death,
            }))
        }

        fn inspect_process(&self, pid: u32) -> ProcessQuery {
            let hook_opt = self.on_inspect_hook.lock().unwrap().take();
            if let Some(mut hook) = hook_opt {
                hook(pid);
            }
            if let Some(q) = self.inspect_overrides.lock().unwrap().pop_front() {
                return q;
            }
            match self.procs.lock().unwrap().get(&pid).cloned() {
                Some(snap) => ProcessQuery::Found(snap),
                None => ProcessQuery::ConfirmedDead,
            }
        }

        fn kill_pid(&self, pid: u32) {
            self.calls.lock().unwrap().push(format!("KILL_PID {pid}"));
            if !self.refuse_death {
                self.procs.lock().unwrap().remove(&pid);
            }
        }

        fn sleep(&self, _dur: Duration) {}
    }

    fn fast_timeouts() -> LifecycleTimeouts {
        LifecycleTimeouts {
            command_timeout: Duration::from_secs(2),
            adb_online_timeout: Duration::from_millis(20),
            boot_completed_timeout: Duration::from_millis(20),
            home_ready_timeout: Duration::from_millis(20),
            play_launch_timeout: Duration::from_millis(20),
            shutdown_timeout: Duration::from_millis(20),
            poll_interval: Duration::from_millis(1),
        }
    }

    fn fake_bootable_probe() -> RuntimeProbe {
        RuntimeProbe {
            runtime_mode: crate::runtime::RuntimeMode::Standard,
            origin: RuntimeOrigin::LocalDevEnvironment,
            root: Some(PathBuf::from("/fake/sdk")),
            adb: Some(PathBuf::from("/fake/sdk/platform-tools/adb")),
            emulator: Some(PathBuf::from("/fake/sdk/emulator/emulator")),
            avdmanager: None,
            sdkmanager: None,
            play_images: vec![PlaySystemImage {
                api_dir: "android-37.0".into(),
                api_sort_key: (37, 0),
                rel_sysdir: "system-images/android-37.0/google_apis_playstore/arm64-v8a/".into(),
                abs_dir: PathBuf::from("/fake/sdk/system-images/android-37.0/google_apis_playstore/arm64-v8a"),
                pkg_revision: Some("8".into()),
            }],
            diagnostics: Vec::new(),
            searched_roots: Vec::new(),
        }
    }

    fn temp_store(label: &str) -> (PathBuf, IsolatedStore) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mandroiplayer-lc-test-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let store = IsolatedStore::resolve(Some(dir.clone())).unwrap();
        (dir, store)
    }

    fn seed_happy_mock(mock: &MockRunner, store: &IsolatedStore, avd_id: &str) {
        let avd_dir = store.avd_dir(avd_id).unwrap();
        fs::create_dir_all(&avd_dir).unwrap();
        let canon_avd = fs::canonicalize(&avd_dir).unwrap();
        mock.set_resp(
            "devices -l",
            "List of devices attached\nemulator-5554 device model:PrivatePhone\nR58M9999 device model:PhysicalPhone\nemulator-PORT device model:MandroiPlayer\n",
        );
        mock.set_resp("-s emulator-PORT emu avd name", &format!("{avd_id}\nOK"));
        mock.set_resp(
            "-s emulator-PORT emu avd path",
            &format!("{}\nOK", canon_avd.display()),
        );
        mock.set_resp("-s emulator-PORT shell getprop sys.boot_completed", "1");
        mock.set_resp(
            "-s emulator-PORT shell pm path android",
            "package:/system/framework/framework-res.apk",
        );
        mock.set_resp(
            "-s emulator-PORT shell dumpsys window",
            "  mCurrentFocus=Window{123 u0 com.google.android.apps.nexuslauncher/com.google.android.apps.nexuslauncher.NexusLauncherActivity}",
        );
        mock.set_resp(
            "-s emulator-PORT shell dumpsys window",
            "  mCurrentFocus=Window{456 u0 com.android.vending/com.google.android.finsky.activities.MainActivity}",
        );
        mock.set_resp(
            "-s emulator-PORT shell pm path com.android.vending",
            "package:/product/priv-app/Phonesky/Phonesky.apk",
        );
        mock.set_resp(
            "-s emulator-PORT shell pm list packages -e com.android.vending",
            "package:com.android.vending",
        );
        mock.set_resp(
            "-s emulator-PORT shell pm path com.google.android.gms",
            "package:/product/priv-app/PrebuiltGmsCore/PrebuiltGmsCore.apk",
        );
        mock.set_resp(
            "-s emulator-PORT shell pm list packages -e com.google.android.gms",
            "package:com.google.android.gms",
        );
        mock.set_resp("-s emulator-PORT shell wm size", "Physical size: 1920x1080");
        mock.set_resp("-s emulator-PORT shell wm density", "Physical density: 270");
        mock.set_resp(
            "-s emulator-PORT shell monkey -p com.android.vending -c android.intent.category.LAUNCHER 1",
            "Events injected: 1",
        );
        mock.set_resp("-s emulator-PORT emu kill", "OK");
    }

    #[test]
    fn happy_path_4d_verified_bootstrap_advanced_controls_and_shutdown() {
        let (dir, store) = temp_store("happy-4d");
        let mock = MockRunner::new();
        seed_happy_mock(&mock, &store, DEFAULT_INSTANCE_ID);
        mock.set_resp("-s emulator-PORT shell input keyevent 4", "");
        let probe = fake_bootable_probe();
        let profile = InstanceProfile::default();

        let report = bootstrap_and_open_play(
            &mock,
            &probe,
            &store,
            &profile,
            false,
            &fast_timeouts(),
            |_, _| {},
        )
        .unwrap();

        assert_eq!(report.provision, ProvisionOutcome::CreatedFresh);
        assert!(!report.reconnected);
        assert!(report.play.play_store_enabled && report.play.play_services_enabled);
        let calls = mock.recorded_calls();
        assert!(!calls.iter().any(|c| c.contains("emulator-5554")));
        assert!(!calls.iter().any(|c| c.contains("R58M9999")));

        // Advanced control works ONLY on verified managed instance
        let lock = store.read_lock(DEFAULT_INSTANCE_ID).unwrap().unwrap();
        let key_msg = send_managed_key(
            &mock,
            probe.adb.as_deref().unwrap(),
            &store,
            &lock,
            "4",
            "返回",
            Duration::from_secs(1),
        )
        .unwrap();
        assert!(key_msg.contains("返回"));

        let msg = safe_shutdown(&mock, &probe, &store, &profile.id, &fast_timeouts()).unwrap();
        assert!(msg.contains("已驗證身分並安全關閉"));
        assert!(!store.lock_path(&profile.id).unwrap().exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn refuses_shutdown_when_same_avd_name_belongs_to_different_data_dir() {
        let (dir_a, store_a) = temp_store("dir-a");
        let (dir_b, store_b) = temp_store("dir-b");
        let avd_a = store_a.avd_dir(DEFAULT_INSTANCE_ID).unwrap();
        let avd_b = store_b.avd_dir(DEFAULT_INSTANCE_ID).unwrap();
        fs::create_dir_all(&avd_a).unwrap();
        fs::create_dir_all(&avd_b).unwrap();

        let canon_root_a = store_a.canonical_data_root().unwrap();
        let canon_avd_a = fs::canonicalize(&avd_a).unwrap();
        let canon_avd_b = fs::canonicalize(&avd_b).unwrap();

        let lock_a = InstanceLock::new(
            DEFAULT_INSTANCE_ID,
            canon_root_a,
            canon_avd_a,
            7777,
            "Mon Dec 22 23:00:00 2026".into(),
            5620,
        );
        store_a.write_lock(&lock_a).unwrap();

        let mock = MockRunner::new();
        mock.register_proc(
            7777,
            "Mon Dec 22 23:00:00 2026",
            "qemu-system-aarch64 -avd mandroiplayer-isolated-default -port 5620",
        );
        mock.set_resp("devices -l", "List of devices attached\nemulator-5620 device\n");
        mock.set_resp("-s emulator-5620 emu avd name", &format!("{DEFAULT_INSTANCE_ID}\nOK"));
        // Endpoint reports dir_b instead of dir_a!
        mock.set_resp("-s emulator-5620 emu avd path", &format!("{}\nOK", canon_avd_b.display()));

        let err = safe_shutdown(
            &mock,
            &fake_bootable_probe(),
            &store_a,
            DEFAULT_INSTANCE_ID,
            &fast_timeouts(),
        )
        .unwrap_err();
        assert_eq!(err.code, "ENDPOINT_PATH_MISMATCH");
        assert!(!mock.recorded_calls().iter().any(|c| c.contains("emu kill")));
        assert!(!mock.recorded_calls().iter().any(|c| c.contains("KILL_PID")));
        assert!(store_a.lock_path(DEFAULT_INSTANCE_ID).unwrap().exists());

        let _ = fs::remove_dir_all(&dir_a);
        let _ = fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn shutdown_retains_lock_when_process_refuses_to_exit() {
        let (dir, store) = temp_store("unconfirmed-shutdown");
        let avd = store.avd_dir(DEFAULT_INSTANCE_ID).unwrap();
        fs::create_dir_all(&avd).unwrap();
        let canon_root = store.canonical_data_root().unwrap();
        let canon_avd = fs::canonicalize(&avd).unwrap();

        let lock = InstanceLock::new(
            DEFAULT_INSTANCE_ID,
            canon_root,
            canon_avd.clone(),
            6666,
            "Mon Dec 22 23:00:00 2026".into(),
            5620,
        );
        store.write_lock(&lock).unwrap();

        let mut mock = MockRunner::new();
        mock.refuse_death = true;
        mock.register_proc(
            6666,
            "Mon Dec 22 23:00:00 2026",
            "qemu-system-aarch64 -avd mandroiplayer-isolated-default -port 5620",
        );
        mock.set_resp("devices -l", "List of devices attached\nemulator-5620 device\n");
        mock.set_resp("-s emulator-5620 emu avd name", &format!("{DEFAULT_INSTANCE_ID}\nOK"));
        mock.set_resp("-s emulator-5620 emu avd path", &format!("{}\nOK", canon_avd.display()));
        mock.set_resp("-s emulator-5620 emu kill", "OK");

        let err = safe_shutdown(
            &mock,
            &fake_bootable_probe(),
            &store,
            DEFAULT_INSTANCE_ID,
            &fast_timeouts(),
        )
        .unwrap_err();
        assert_eq!(err.code, "SHUTDOWN_UNCONFIRMED");
        assert!(err.vm_still_running);
        assert!(
            store.lock_path(DEFAULT_INSTANCE_ID).unwrap().exists(),
            "lock MUST be retained when shutdown is unconfirmed"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconnect_preserves_running_vm_with_game_in_foreground_and_never_kills_on_partial_error() {
        let (dir, store) = temp_store("reconnect-game");
        let avd = store.avd_dir(DEFAULT_INSTANCE_ID).unwrap();
        fs::create_dir_all(&avd).unwrap();
        let canon_root = store.canonical_data_root().unwrap();
        let canon_avd = fs::canonicalize(&avd).unwrap();

        let lock = InstanceLock::new(
            DEFAULT_INSTANCE_ID,
            canon_root,
            canon_avd.clone(),
            8181,
            "Mon Dec 22 23:00:00 2026".into(),
            5622,
        );
        store.write_lock(&lock).unwrap();

        // Scenario A: Game is in foreground -> reconnect succeeds & preserves game without spawning new VM
        let mock = MockRunner::new();
        mock.register_proc(
            8181,
            "Mon Dec 22 23:00:00 2026",
            "qemu-system-aarch64 -avd mandroiplayer-isolated-default -port 5622",
        );
        mock.set_resp("devices -l", "List of devices attached\nemulator-5622 device\n");
        mock.set_resp("-s emulator-5622 emu avd name", &format!("{DEFAULT_INSTANCE_ID}\nOK"));
        mock.set_resp("-s emulator-5622 emu avd path", &format!("{}\nOK", canon_avd.display()));
        mock.set_resp("-s emulator-5622 shell getprop sys.boot_completed", "1");
        mock.set_resp("-s emulator-5622 shell pm path android", "package:/system/framework/framework-res.apk");
        mock.set_resp(
            "-s emulator-5622 shell dumpsys window",
            "  mCurrentFocus=Window{abc u0 com.example.game/.GameActivity}",
        );
        mock.set_resp("-s emulator-5622 shell pm path com.android.vending", "package:/product/Phonesky.apk");
        mock.set_resp("-s emulator-5622 shell pm list packages -e com.android.vending", "package:com.android.vending");
        mock.set_resp("-s emulator-5622 shell pm path com.google.android.gms", "package:/product/GmsCore.apk");
        mock.set_resp("-s emulator-5622 shell pm list packages -e com.google.android.gms", "package:com.google.android.gms");
        mock.set_resp("-s emulator-5622 shell wm size", "Physical size: 1920x1080");
        mock.set_resp("-s emulator-5622 shell wm density", "Physical density: 270");

        let rep = bootstrap_and_open_play(
            &mock,
            &fake_bootable_probe(),
            &store,
            &InstanceProfile::default(),
            true,
            &fast_timeouts(),
            |_, _| {},
        )
        .unwrap();
        assert!(rep.reconnected);
        assert!(rep.foreground_window.contains("com.example.game/.GameActivity"));
        assert!(!mock.recorded_calls().iter().any(|c| c.starts_with("SPAWN")));

        // Scenario B: Reconnect hits Play foreground failure -> existing VM MUST NOT be killed!
        let mock_fail = MockRunner::new();
        mock_fail.register_proc(
            8181,
            "Mon Dec 22 23:00:00 2026",
            "qemu-system-aarch64 -avd mandroiplayer-isolated-default -port 5622",
        );
        mock_fail.set_resp("devices -l", "List of devices attached\nemulator-5622 device\n");
        mock_fail.set_resp("-s emulator-5622 emu avd name", &format!("{DEFAULT_INSTANCE_ID}\nOK"));
        mock_fail.set_resp("-s emulator-5622 emu avd path", &format!("{}\nOK", canon_avd.display()));
        mock_fail.set_resp("-s emulator-5622 shell getprop sys.boot_completed", "1");
        mock_fail.set_resp("-s emulator-5622 shell pm path android", "package:/system/framework/framework-res.apk");
        mock_fail.set_resp(
            "-s emulator-5622 shell dumpsys window",
            "  mCurrentFocus=Window{123 u0 com.google.android.apps.nexuslauncher/.NexusLauncherActivity}",
        );
        mock_fail.set_resp("-s emulator-5622 shell pm path com.android.vending", "package:/product/Phonesky.apk");
        mock_fail.set_resp("-s emulator-5622 shell pm list packages -e com.android.vending", "package:com.android.vending");
        mock_fail.set_resp("-s emulator-5622 shell pm path com.google.android.gms", "package:/product/GmsCore.apk");
        mock_fail.set_resp("-s emulator-5622 shell pm list packages -e com.google.android.gms", "package:com.google.android.gms");
        mock_fail.set_resp("-s emulator-5622 shell wm size", "Physical size: 1920x1080");
        mock_fail.set_resp("-s emulator-5622 shell wm density", "Physical density: 270");
        mock_fail.set_err(
            "-s emulator-5622 shell monkey -p com.android.vending -c android.intent.category.LAUNCHER 1",
            "monkey failed",
        );

        let err = bootstrap_and_open_play(
            &mock_fail,
            &fake_bootable_probe(),
            &store,
            &InstanceProfile::default(),
            true,
            &fast_timeouts(),
            |_, _| {},
        )
        .unwrap_err();
        assert_eq!(err.code, "PLAY_LAUNCH_FAILED");
        assert!(err.vm_still_running);
        assert!(mock_fail.has_proc(8181), "existing VM must stay alive");
        assert!(store.lock_path(DEFAULT_INSTANCE_ID).unwrap().exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_lock_and_pid_reuse_are_preserved_and_never_killed_by_recover() {
        let (dir, store) = temp_store("corrupt-recover");
        store.ensure_safe_instance_dir(DEFAULT_INSTANCE_ID).unwrap();
        let lock_path = store.lock_path(DEFAULT_INSTANCE_ID).unwrap();
        fs::write(&lock_path, "not-a-valid-lock\n").unwrap();

        let mock = MockRunner::new();
        let err = safe_recover(
            &mock,
            &fake_bootable_probe(),
            &store,
            DEFAULT_INSTANCE_ID,
            &fast_timeouts(),
        )
        .unwrap_err();
        assert_eq!(err.code, "LOCK_CORRUPTED_OR_UNREADABLE");
        assert!(lock_path.exists(), "corrupt lock must NOT be auto-deleted");

        // PID reuse (identity conflict with offline endpoint): MUST refuse to clear lock AND never kill PID!
        let canon_root = store.canonical_data_root().unwrap();
        let avd_dir = store.avd_dir(DEFAULT_INSTANCE_ID).unwrap();
        fs::create_dir_all(&avd_dir).unwrap();
        let qemu_lock = avd_dir.join("hardware-qemu.ini.lock");
        fs::write(&qemu_lock, "qemu-lock").unwrap();
        let lock = InstanceLock::new(
            DEFAULT_INSTANCE_ID,
            canon_root.clone(),
            fs::canonicalize(&avd_dir).unwrap(),
            9090,
            "Mon Dec 22 09:00:00 2026".into(),
            5624,
        );
        store.write_lock(&lock).unwrap();
        mock.register_proc(9090, "Mon Dec 22 12:00:00 2026", "/usr/bin/unrelated-app");

        let conflict_err = safe_recover(
            &mock,
            &fake_bootable_probe(),
            &store,
            DEFAULT_INSTANCE_ID,
            &fast_timeouts(),
        )
        .unwrap_err();
        assert_eq!(conflict_err.code, "PROCESS_IDENTITY_MISMATCH");
        assert!(!mock.recorded_calls().iter().any(|c| c.contains("KILL_PID")));
        assert!(mock.has_proc(9090));
        assert!(lock_path.exists(), "runtime.lock MUST be preserved when identity is unknown");
        assert!(qemu_lock.exists(), "QEMU lock MUST be preserved when identity is unknown");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn system_runner_drains_large_stdout_and_stderr_without_pipe_deadlock() {
        let runner = SystemRunner;
        // Generate >512 KB combined stdout + stderr (well beyond macOS 64KB pipe buffer)
        let res = runner
            .run(
                Path::new("/usr/bin/python3"),
                &[
                    "-c".into(),
                    "import sys; sys.stdout.write('A'*300000); sys.stderr.write('B'*300000)".into(),
                ],
                Duration::from_secs(5),
            )
            .unwrap();
        assert!(res.success);
        assert_eq!(res.stdout.len(), 300_000);
        assert_eq!(res.stderr.len(), 300_000);
    }

    #[test]
    fn detects_missing_play_and_missing_runtime_and_boot_timeout() {
        let (dir, store) = temp_store("failures");
        let empty_probe = RuntimeProbe::detect_with_env(&ProbeEnv {
            exe_path: None,
            home_dir: Some(dir.clone()),
            managed_runtime_root: None,
            explicit_sdk_root: None,
            android_home: None,
            android_sdk_root: None,
            runtime_mode_override: None,
        });
        let mock = MockRunner::new();
        let err = bootstrap_and_open_play(
            &mock,
            &empty_probe,
            &store,
            &InstanceProfile::default(),
            true,
            &fast_timeouts(),
            |_, _| {},
        )
        .unwrap_err();
        assert_eq!(err.code, "RUNTIME_NOT_READY");

        // Missing Play Store on verified managed instance
        let avd = store.avd_dir(DEFAULT_INSTANCE_ID).unwrap();
        fs::create_dir_all(&avd).unwrap();
        let canon_root = store.canonical_data_root().unwrap();
        let canon_avd = fs::canonicalize(&avd).unwrap();
        let lock = InstanceLock::new(
            DEFAULT_INSTANCE_ID,
            canon_root,
            canon_avd.clone(),
            4444,
            "Mon Dec 22 23:00:00 2026".into(),
            5626,
        );
        let mock_no_play = MockRunner::new();
        mock_no_play.register_proc(
            4444,
            "Mon Dec 22 23:00:00 2026",
            "qemu-system-aarch64 -avd mandroiplayer-isolated-default -port 5626",
        );
        mock_no_play.set_resp("devices -l", "List of devices attached\nemulator-5626 device\n");
        mock_no_play.set_resp("-s emulator-5626 emu avd name", &format!("{DEFAULT_INSTANCE_ID}\nOK"));
        mock_no_play.set_resp("-s emulator-5626 emu avd path", &format!("{}\nOK", canon_avd.display()));
        mock_no_play.set_err("-s emulator-5626 shell pm path com.android.vending", "");

        let probe = fake_bootable_probe();
        let play_err = verify_google_play_ready(
            &mock_no_play,
            probe.adb.as_deref().unwrap(),
            &store,
            &lock,
            Duration::from_secs(1),
        )
        .unwrap_err();
        assert_eq!(play_err.code, "PLAY_COMPONENT_MISSING");

        let _ = fs::remove_dir_all(&dir);
    }

    // ========================================================================
    // 7 Independent Isolated Regression Tests (1 control + 6 failure cases)
    // ========================================================================

    fn setup_live_instance(
        store: &IsolatedStore,
        mock: &MockRunner,
        pid: u32,
        port: u16,
    ) -> InstanceLock {
        let avd_dir = store.avd_dir(DEFAULT_INSTANCE_ID).unwrap();
        fs::create_dir_all(&avd_dir).unwrap();
        let canon_root = store.canonical_data_root().unwrap();
        let canon_avd = fs::canonicalize(&avd_dir).unwrap();
        let lstart = "Mon Dec 22 23:00:00 2026";
        let lock = InstanceLock::new(
            DEFAULT_INSTANCE_ID,
            canon_root,
            canon_avd.clone(),
            pid,
            lstart.into(),
            port,
        );
        store.write_lock(&lock).unwrap();
        mock.register_proc(
            pid,
            lstart,
            &format!("qemu-system-aarch64 -avd {DEFAULT_INSTANCE_ID} -port {port}"),
        );
        let serial = format!("emulator-{port}");
        mock.set_resp("devices -l", &format!("List of devices attached\n{serial} device"));
        mock.set_resp(&format!("-s {serial} emu avd name"), DEFAULT_INSTANCE_ID);
        mock.set_resp(
            &format!("-s {serial} emu avd path"),
            &format!("{}\nOK", canon_avd.display()),
        );
        lock
    }

    #[test]
    fn regression_control_online() {
        let (dir, store) = temp_store("reg-control-online");
        let mock = MockRunner::new();
        let lock = setup_live_instance(&store, &mock, 222, 5620);
        verify_managed_instance_identity(
            &mock,
            Path::new("/fake/adb"),
            &store,
            &lock,
            Duration::from_secs(1),
        )
        .unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn regression_reused_port_never_kills_second_instance() {
        let (dir_a, store_a) = temp_store("reg-reused-a");
        let (dir_b, store_b) = temp_store("reg-reused-b");
        let mock = MockRunner::new();

        // Store A had dead PID 111 on port 5620; Store B now runs live PID 222 on port 5620 with SAME AVD name
        let avd_a = store_a.avd_dir(DEFAULT_INSTANCE_ID).unwrap();
        fs::create_dir_all(&avd_a).unwrap();
        let lock_a = InstanceLock::new(
            DEFAULT_INSTANCE_ID,
            store_a.canonical_data_root().unwrap(),
            fs::canonicalize(&avd_a).unwrap(),
            111,
            "Mon Dec 22 22:00:00 2026".into(),
            5620,
        );
        store_a.write_lock(&lock_a).unwrap();
        let _lock_b = setup_live_instance(&store_b, &mock, 222, 5620);

        let _ = safe_shutdown(
            &mock,
            &fake_bootable_probe(),
            &store_a,
            DEFAULT_INSTANCE_ID,
            &fast_timeouts(),
        );
        assert!(
            !mock.recorded_calls().iter().any(|c| c.contains("emu kill")),
            "must NOT send emu kill to second instance: {:?}",
            mock.recorded_calls()
        );
        assert!(mock.has_proc(222), "second instance PID 222 must stay alive");

        let _ = fs::remove_dir_all(&dir_a);
        let _ = fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn regression_game_reconnect_preserves_running_work() {
        let (dir, store) = temp_store("reg-game-reconnect");
        let mock = MockRunner::new();
        let _lock = setup_live_instance(&store, &mock, 222, 5620);
        mock.set_resp("-s emulator-5620 shell getprop sys.boot_completed", "1");
        mock.set_resp(
            "-s emulator-5620 shell pm path android",
            "package:/system/framework/framework-res.apk",
        );
        mock.set_resp(
            "-s emulator-5620 shell dumpsys window",
            "mCurrentFocus=Window{123 u0 org.example.game/.Battle}",
        );
        mock.set_resp("-s emulator-5620 shell pm path com.android.vending", "package:/product/Phonesky.apk");
        mock.set_resp("-s emulator-5620 shell pm list packages -e com.android.vending", "package:com.android.vending");
        mock.set_resp("-s emulator-5620 shell pm path com.google.android.gms", "package:/product/GmsCore.apk");
        mock.set_resp("-s emulator-5620 shell pm list packages -e com.google.android.gms", "package:com.google.android.gms");
        mock.set_resp("-s emulator-5620 shell wm size", "Physical size: 1920x1080");
        mock.set_resp("-s emulator-5620 shell wm density", "Physical density: 270");

        let rep = bootstrap_and_open_play(
            &mock,
            &fake_bootable_probe(),
            &store,
            &InstanceProfile::default(),
            false,
            &fast_timeouts(),
            |_, _| {},
        )
        .unwrap();
        assert!(rep.reconnected);
        assert!(rep.foreground_window.contains("org.example.game/.Battle"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn regression_offline_live_lock_preserves_both_managed_and_qemu_locks() {
        let (dir, store) = temp_store("reg-offline-live");
        let mock = MockRunner::new();
        let _lock = setup_live_instance(&store, &mock, 222, 5620);
        mock.responses.lock().unwrap().clear();
        mock.set_resp("devices -l", "List of devices attached\nemulator-5620 offline");

        let qemu_lock = store.avd_dir(DEFAULT_INSTANCE_ID).unwrap().join("hardware-qemu.ini.lock");
        fs::write(&qemu_lock, "live").unwrap();

        let err = bootstrap_and_open_play(
            &mock,
            &fake_bootable_probe(),
            &store,
            &InstanceProfile::default(),
            false,
            &fast_timeouts(),
            |_, _| {},
        )
        .unwrap_err();
        assert_eq!(err.code, "ADB_ONLINE_TIMEOUT");
        assert!(mock.has_proc(222), "live PID 222 must remain alive");
        assert!(store.read_lock(DEFAULT_INSTANCE_ID).unwrap().is_some(), "runtime.lock must remain");
        assert!(qemu_lock.exists(), "QEMU lock must remain");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn regression_overlapping_launch_spawns_only_once() {
        let (dir, store) = temp_store("reg-overlap");
        let mock = MockRunner::new();
        seed_happy_mock(&mock, &store, DEFAULT_INSTANCE_ID);
        let mut other = mock.clone();
        other.spawned_pid += 1;
        let probe = fake_bootable_probe();
        let profile = InstanceProfile::default();
        let t = fast_timeouts();

        let mut nested_err_code = None;
        let _ = bootstrap_and_open_play(&mock, &probe, &store, &profile, false, &t, |stage, _| {
            if nested_err_code.is_none() && stage == BootStage::LaunchingProcess {
                let res = bootstrap_and_open_play(&other, &probe, &store, &profile, false, &t, |_, _| {});
                nested_err_code = res.err().map(|e| e.code);
            }
        });
        assert_eq!(nested_err_code, Some("OPERATION_IN_PROGRESS"));
        assert_eq!(
            mock.recorded_calls()
                .iter()
                .filter(|c| c.starts_with("SPAWN "))
                .count(),
            1
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn regression_symlink_cleanup_refuses_escape_and_preserves_external_file() {
        let (root, store) = temp_store("reg-symlink");
        let outside = root.join("sibling");
        fs::create_dir_all(&outside).unwrap();
        let external_lock = outside.join("foreign.lock");
        fs::write(&external_lock, "other").unwrap();
        fs::create_dir_all(&store.avd_home).unwrap();
        std::os::unix::fs::symlink(&outside, store.avd_dir(DEFAULT_INSTANCE_ID).unwrap()).unwrap();

        let res = safe_recover(
            &MockRunner::new(),
            &fake_bootable_probe(),
            &store,
            DEFAULT_INSTANCE_ID,
            &fast_timeouts(),
        );
        assert!(res.is_err(), "symlink escape must fail: {res:?}");
        assert!(external_lock.exists(), "external file must remain intact");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn regression_output_drain_4mb_and_preserves_timeout() {
        let code_4mb = r#"import os,time
os.set_blocking(1,False)
left=4194304
end=time.monotonic()+5
while left and time.monotonic()<end:
 try: left-=os.write(1,b'x'*min(left,8192))
 except BlockingIOError: time.sleep(.001)
"#;
        let res = SystemRunner
            .run(
                Path::new("/usr/bin/python3"),
                &["-I".into(), "-S".into(), "-c".into(), code_4mb.into()],
                Duration::from_secs(15),
            )
            .unwrap();
        assert!(res.success, "{}", res.stderr);
        assert_eq!(res.stdout.len(), 4_194_304);

        // Verify timeout enforcement is preserved while draining
        let timeout_err = SystemRunner
            .run(
                Path::new("/usr/bin/python3"),
                &["-c".into(), "import time; time.sleep(5)".into()],
                Duration::from_millis(250),
            )
            .unwrap_err();
        assert!(timeout_err.contains("逾時"), "{timeout_err}");
    }

    // ========================================================================
    // Round-2 Regression & Hardening Tests (7 identity/lock cases + positive
    // dead cleanup + fullscreen + effective wm size/rotation + async live state)
    // ========================================================================

    #[test]
    fn regression_r2_path_query_error_never_sends_sigterm_and_retains_lock() {
        let (dir, store) = temp_store("r2-path-query-err");
        let mock = MockRunner::new();
        let _lock = setup_live_instance(&store, &mock, 222, 5620);
        // Name succeeds, but `emu avd path` fails with runner Err!
        mock.responses.lock().unwrap().remove("-s emulator-5620 emu avd path");
        mock.set_run_fail("-s emulator-5620 emu avd path", "console connection reset");

        let err = safe_shutdown(
            &mock,
            &fake_bootable_probe(),
            &store,
            DEFAULT_INSTANCE_ID,
            &fast_timeouts(),
        )
        .unwrap_err();
        assert_eq!(err.code, "AVD_PATH_QUERY_FAILED");
        assert!(!mock.recorded_calls().iter().any(|c| c.contains("KILL_PID")), "{:?}", mock.recorded_calls());
        assert!(!mock.recorded_calls().iter().any(|c| c.contains("emu kill")), "{:?}", mock.recorded_calls());
        assert!(mock.has_proc(222), "live process must remain untouched");
        assert!(store.lock_path(DEFAULT_INSTANCE_ID).unwrap().exists(), "lock must be retained");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn regression_r2_second_snapshot_missing_never_sends_sigterm_and_retains_lock() {
        let (dir, store) = temp_store("r2-second-snap-missing");
        let mock = MockRunner::new();
        let lock = setup_live_instance(&store, &mock, 222, 5620);
        // 1st inspect_process succeeds (Found), 2nd inspect_process inside verify_managed_instance_identity
        // fails (Unavailable) or disappears (ConfirmedDead) -> MUST NEVER trigger KILL_PID!
        let snap = ProcessSnapshot {
            pid: 222,
            lstart: lock.process_lstart.clone(),
            command: format!("qemu-system-aarch64 -avd {DEFAULT_INSTANCE_ID} -port 5620"),
        };
        mock.push_inspect_override(ProcessQuery::Found(snap));
        mock.push_inspect_override(ProcessQuery::Unavailable("second ps query failed".into()));

        let err = safe_shutdown(
            &mock,
            &fake_bootable_probe(),
            &store,
            DEFAULT_INSTANCE_ID,
            &fast_timeouts(),
        )
        .unwrap_err();
        assert_eq!(err.code, "PROCESS_QUERY_UNAVAILABLE");
        assert!(!mock.recorded_calls().iter().any(|c| c.contains("KILL_PID")));
        assert!(mock.has_proc(222));
        assert!(store.lock_path(DEFAULT_INSTANCE_ID).unwrap().exists());

        // Also test when 2nd snapshot reports ConfirmedDead -> MUST NOT trigger KILL_PID!
        let snap2 = ProcessSnapshot {
            pid: 222,
            lstart: lock.process_lstart.clone(),
            command: format!("qemu-system-aarch64 -avd {DEFAULT_INSTANCE_ID} -port 5620"),
        };
        mock.push_inspect_override(ProcessQuery::Found(snap2));
        mock.push_inspect_override(ProcessQuery::ConfirmedDead);

        let err2 = safe_shutdown(
            &mock,
            &fake_bootable_probe(),
            &store,
            DEFAULT_INSTANCE_ID,
            &fast_timeouts(),
        )
        .unwrap_err();
        assert_eq!(err2.code, "MANAGED_PROCESS_DEAD");
        assert!(!mock.recorded_calls().iter().any(|c| c.contains("KILL_PID")));
        assert!(store.lock_path(DEFAULT_INSTANCE_ID).unwrap().exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn regression_r2_missing_start_time_refuses_shutdown_and_retains_lock() {
        let (dir, store) = temp_store("r2-missing-lstart");
        let avd = store.avd_dir(DEFAULT_INSTANCE_ID).unwrap();
        fs::create_dir_all(&avd).unwrap();
        let canon_root = store.canonical_data_root().unwrap();
        let canon_avd = fs::canonicalize(&avd).unwrap();

        // Case A: Serialized lock with empty process_lstart -> rejected by read_lock & safe_shutdown!
        let bad_lock = InstanceLock::new(
            DEFAULT_INSTANCE_ID,
            canon_root,
            canon_avd,
            222,
            String::new(),
            5620,
        );
        store.write_lock(&bad_lock).unwrap();
        let mock = MockRunner::new();
        mock.register_proc(
            222,
            "Tue Dec 23 01:00:00 2026",
            &format!("qemu-system-aarch64 -avd {DEFAULT_INSTANCE_ID} -port 5620"),
        );
        mock.set_resp("devices -l", "List of devices attached\n"); // offline

        let err = safe_shutdown(
            &mock,
            &fake_bootable_probe(),
            &store,
            DEFAULT_INSTANCE_ID,
            &fast_timeouts(),
        )
        .unwrap_err();
        assert_eq!(err.code, "LOCK_CORRUPTED_OR_UNREADABLE");
        assert!(!mock.recorded_calls().iter().any(|c| c.contains("KILL_PID")));
        assert!(mock.has_proc(222));
        assert!(store.lock_path(DEFAULT_INSTANCE_ID).unwrap().exists());

        // Case B: New spawn where inspector cannot retrieve process_lstart -> terminates child, writes NO lock!
        let (dir2, store2) = temp_store("r2-spawn-no-lstart");
        let mut mock2 = MockRunner::new();
        mock2.lstart_value = String::new(); // empty lstart from OS inspector!
        seed_happy_mock(&mock2, &store2, DEFAULT_INSTANCE_ID);
        let spawn_err = bootstrap_and_open_play(
            &mock2,
            &fake_bootable_probe(),
            &store2,
            &InstanceProfile::default(),
            true,
            &fast_timeouts(),
            |_, _| {},
        )
        .unwrap_err();
        assert_eq!(spawn_err.code, "PROCESS_START_TIME_UNAVAILABLE");
        assert!(!store2.lock_path(DEFAULT_INSTANCE_ID).unwrap().exists());

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir2);
    }

    #[test]
    fn regression_r2_inconsistent_avd_path_refuses_emu_kill_and_retains_lock() {
        let (dir_a, store_a) = temp_store("r2-inconsistent-a");
        let (dir_b, store_b) = temp_store("r2-inconsistent-b");
        let avd_a = store_a.avd_dir(DEFAULT_INSTANCE_ID).unwrap();
        let avd_b = store_b.avd_dir(DEFAULT_INSTANCE_ID).unwrap();
        fs::create_dir_all(&avd_a).unwrap();
        fs::create_dir_all(&avd_b).unwrap();
        let canon_root_a = store_a.canonical_data_root().unwrap();
        let canon_avd_b = fs::canonicalize(&avd_b).unwrap();

        // Internally inconsistent lock: data_root = A, canonical_avd_dir = B, PID = B's PID!
        let inconsistent_lock = InstanceLock::new(
            DEFAULT_INSTANCE_ID,
            canon_root_a,
            canon_avd_b.clone(),
            222,
            "Mon Dec 22 23:00:00 2026".into(),
            5620,
        );
        store_a.write_lock(&inconsistent_lock).unwrap();

        let mock = MockRunner::new();
        mock.register_proc(
            222,
            "Mon Dec 22 23:00:00 2026",
            &format!("qemu-system-aarch64 -avd {DEFAULT_INSTANCE_ID} -port 5620"),
        );
        mock.set_resp("devices -l", "List of devices attached\nemulator-5620 device");
        mock.set_resp("-s emulator-5620 emu avd name", DEFAULT_INSTANCE_ID);
        mock.set_resp("-s emulator-5620 emu avd path", &format!("{}\nOK", canon_avd_b.display()));

        // Both safe_shutdown AND direct verify_managed_instance_identity MUST reject!
        let err = safe_shutdown(
            &mock,
            &fake_bootable_probe(),
            &store_a,
            DEFAULT_INSTANCE_ID,
            &fast_timeouts(),
        )
        .unwrap_err();
        assert_eq!(err.code, "LOCK_CORRUPTED_OR_UNREADABLE");
        assert!(!mock.recorded_calls().iter().any(|c| c.contains("emu kill")));
        assert!(!mock.recorded_calls().iter().any(|c| c.contains("KILL_PID")));
        assert!(mock.has_proc(222));
        assert!(store_a.lock_path(DEFAULT_INSTANCE_ID).unwrap().exists());

        let direct_err = verify_managed_instance_identity(
            &mock,
            Path::new("/fake/adb"),
            &store_a,
            &inconsistent_lock,
            Duration::from_secs(1),
        )
        .unwrap_err();
        assert_eq!(direct_err.code, "AVD_PATH_MISMATCH");

        let _ = fs::remove_dir_all(&dir_a);
        let _ = fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn regression_r2_live_snapshot_unavailable_never_clears_lock() {
        let (dir, store) = temp_store("r2-live-snap-unavail");
        let mock = MockRunner::new();
        let _lock = setup_live_instance(&store, &mock, 222, 5620);
        let qemu_lock = store.avd_dir(DEFAULT_INSTANCE_ID).unwrap().join("hardware-qemu.ini.lock");
        fs::write(&qemu_lock, "live-qemu").unwrap();

        // Process 222 is ALIVE, but `ps` snapshot query is unavailable!
        mock.push_inspect_override(ProcessQuery::Unavailable("ps permission denied".into()));
        let stop_err = safe_shutdown(
            &mock,
            &fake_bootable_probe(),
            &store,
            DEFAULT_INSTANCE_ID,
            &fast_timeouts(),
        )
        .unwrap_err();
        assert_eq!(stop_err.code, "PROCESS_QUERY_UNAVAILABLE");
        assert!(mock.has_proc(222));
        assert!(store.lock_path(DEFAULT_INSTANCE_ID).unwrap().exists(), "runtime.lock must remain");
        assert!(qemu_lock.exists(), "QEMU lock must remain");

        mock.push_inspect_override(ProcessQuery::Unavailable("ps permission denied".into()));
        let rec_err = safe_recover(
            &mock,
            &fake_bootable_probe(),
            &store,
            DEFAULT_INSTANCE_ID,
            &fast_timeouts(),
        )
        .unwrap_err();
        assert_eq!(rec_err.code, "PROCESS_QUERY_UNAVAILABLE");
        assert!(store.lock_path(DEFAULT_INSTANCE_ID).unwrap().exists());
        assert!(qemu_lock.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn regression_r2_conflict_offline_never_clears_lock() {
        let (dir, store) = temp_store("r2-conflict-offline");
        let avd = store.avd_dir(DEFAULT_INSTANCE_ID).unwrap();
        fs::create_dir_all(&avd).unwrap();
        let qemu_lock = avd.join("hardware-qemu.ini.lock");
        fs::write(&qemu_lock, "live-qemu").unwrap();
        let canon_root = store.canonical_data_root().unwrap();
        let canon_avd = fs::canonicalize(&avd).unwrap();

        let lock = InstanceLock::new(
            DEFAULT_INSTANCE_ID,
            canon_root,
            canon_avd,
            222,
            "Mon Dec 22 22:00:00 2026".into(),
            5620,
        );
        store.write_lock(&lock).unwrap();

        let mock = MockRunner::new();
        // PID 222 now belongs to a different process, and endpoint has NO path response (offline)!
        mock.register_proc(222, "Tue Dec 23 01:00:00 2026", "/usr/bin/other-app");
        mock.set_err("-s emulator-5620 emu avd path", "device not found");

        let err = safe_recover(
            &mock,
            &fake_bootable_probe(),
            &store,
            DEFAULT_INSTANCE_ID,
            &fast_timeouts(),
        )
        .unwrap_err();
        assert_eq!(err.code, "PROCESS_IDENTITY_MISMATCH");
        assert!(!mock.recorded_calls().iter().any(|c| c.contains("KILL_PID")));
        assert!(mock.has_proc(222));
        assert!(store.lock_path(DEFAULT_INSTANCE_ID).unwrap().exists(), "runtime.lock must remain");
        assert!(qemu_lock.exists(), "QEMU lock must remain");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn regression_r2_confirmed_dead_positive_cleanup_succeeds() {
        let (dir, store) = temp_store("r2-confirmed-dead-cleanup");
        let avd = store.avd_dir(DEFAULT_INSTANCE_ID).unwrap();
        fs::create_dir_all(&avd).unwrap();
        let userdata = avd.join("userdata-qemu.img");
        fs::write(&userdata, b"keep-my-data").unwrap();
        let qemu_lock = avd.join("hardware-qemu.ini.lock");
        fs::write(&qemu_lock, "stale").unwrap();
        let canon_root = store.canonical_data_root().unwrap();
        let canon_avd = fs::canonicalize(&avd).unwrap();

        let lock = InstanceLock::new(
            DEFAULT_INSTANCE_ID,
            canon_root,
            canon_avd,
            222,
            "Mon Dec 22 22:00:00 2026".into(),
            5620,
        );
        store.write_lock(&lock).unwrap();

        // Process 222 is genuinely ConfirmedDead (not in procs map -> ProcessQuery::ConfirmedDead)
        let mock = MockRunner::new();
        let msg = safe_recover(
            &mock,
            &fake_bootable_probe(),
            &store,
            DEFAULT_INSTANCE_ID,
            &fast_timeouts(),
        )
        .unwrap();
        assert!(msg.contains("確實退出"), "{msg}");
        assert!(!store.lock_path(DEFAULT_INSTANCE_ID).unwrap().exists());
        assert!(!qemu_lock.exists());
        assert_eq!(fs::read(&userdata).unwrap(), b"keep-my-data");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fullscreen_rejects_other_pid_same_suffix_multiple_windows_and_dead_pid_and_succeeds_single_target() {
        let (dir, store) = temp_store("r2-fullscreen");
        let mock = MockRunner::new();
        let lock = setup_live_instance(&store, &mock, 222, 5620);
        let adb = Path::new("/fake/adb");

        // 1. Another PID (999) has matching `:5620` suffix listed FIRST, verified PID 222 has no match -> MUST reject, ZERO toggle!
        mock.set_resp("OSASCRIPT_QUERY 222", "999\t1\tAndroid Emulator - foreign:5620\n222\t1\tOther Window");
        let err1 = toggle_managed_fullscreen(&mock, adb, &store, &lock, Duration::from_secs(1)).unwrap_err();
        assert_eq!(err1.code, "FULLSCREEN_WINDOW_NOT_FOUND");
        assert!(!mock.recorded_calls().iter().any(|c| c.starts_with("OSASCRIPT_TOGGLE")));

        // 2. Same verified PID 222 has TWO candidate windows matching `:5620` -> ambiguous, MUST reject, ZERO toggle!
        mock.responses.lock().unwrap().remove("OSASCRIPT_QUERY 222");
        mock.set_resp(
            "OSASCRIPT_QUERY 222",
            "222\t1\tAndroid Emulator - main:5620\n222\t2\tAndroid Emulator - secondary:5620",
        );
        let err2 = toggle_managed_fullscreen(&mock, adb, &store, &lock, Duration::from_secs(1)).unwrap_err();
        assert_eq!(err2.code, "FULLSCREEN_WINDOW_AMBIGUOUS");
        assert!(!mock.recorded_calls().iter().any(|c| c.starts_with("OSASCRIPT_TOGGLE")));

        // 3. Dead PID -> MUST reject before even querying windows!
        mock.procs.lock().unwrap().remove(&222);
        let err3 = toggle_managed_fullscreen(&mock, adb, &store, &lock, Duration::from_secs(1)).unwrap_err();
        assert_eq!(err3.code, "MANAGED_PROCESS_DEAD");
        assert!(!mock.recorded_calls().iter().any(|c| c.starts_with("OSASCRIPT_TOGGLE")));

        // 4. Normal single unique target (even with foreign PID listed first!) -> selects ONLY PID 222 window #2 and succeeds!
        mock.register_proc(
            222,
            &lock.process_lstart,
            &format!("qemu-system-aarch64 -avd {DEFAULT_INSTANCE_ID} -port 5620"),
        );
        mock.responses.lock().unwrap().remove("OSASCRIPT_QUERY 222");
        mock.set_resp(
            "OSASCRIPT_QUERY 222",
            "999\t1\tAndroid Emulator - foreign:5620\n222\t2\tAndroid Emulator - mandroiplayer-isolated-default:5620",
        );
        mock.set_resp("OSASCRIPT_TOGGLE 222 5620 2", "已進入全螢幕");
        let ok_msg = toggle_managed_fullscreen(&mock, adb, &store, &lock, Duration::from_secs(1)).unwrap();
        assert!(ok_msg.contains("PID 222") && ok_msg.contains("已進入全螢幕"), "{ok_msg}");
        assert!(mock.recorded_calls().iter().any(|c| c == "OSASCRIPT_TOGGLE 222 5620 2"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn display_verify_parses_effective_wm_size_rotation_and_reset_override_removal() {
        let (dir, store) = temp_store("r2-display-verify");
        let mock = MockRunner::new();
        let lock = setup_live_instance(&store, &mock, 222, 5620);
        let adb = Path::new("/fake/adb");

        // Common write commands succeed
        mock.set_resp("-s emulator-5620 shell wm size 1920x1080", "");
        mock.set_resp("-s emulator-5620 shell wm size 1280x720", "");
        mock.set_resp("-s emulator-5620 shell wm size 720x1280", "");
        mock.set_resp("-s emulator-5620 shell settings put system accelerometer_rotation 0", "");
        mock.set_resp("-s emulator-5620 shell settings put system user_rotation 0", "");
        mock.set_resp("-s emulator-5620 shell settings put system user_rotation 1", "");
        mock.set_resp("-s emulator-5620 shell wm size reset", "");
        mock.set_resp("-s emulator-5620 shell wm density reset", "");
        mock.set_resp("-s emulator-5620 shell settings put system accelerometer_rotation 1", "");

        // 1. Both Physical (1920x1080) and Override (1280x720) present -> requesting 1920x1080 MUST FAIL!
        mock.set_resp(
            "-s emulator-5620 shell wm size",
            "Physical size: 1920x1080\nOverride size: 1280x720",
        );
        let err_override = apply_managed_display(&mock, adb, &store, &lock, 1920, 1080, true, Duration::from_secs(1)).unwrap_err();
        assert_eq!(err_override.code, "DISPLAY_VERIFY_FAILED");
        assert!(err_override.message.contains("1280x720"), "{}", err_override.message);

        // 2. Effective Override matches 1280x720, but rotation did NOT take effect (user_rotation=1 instead of 0) -> MUST FAIL!
        mock.set_resp("-s emulator-5620 shell settings get system accelerometer_rotation", "0");
        mock.set_resp("-s emulator-5620 shell settings get system user_rotation", "1");
        let err_rot = apply_managed_display(&mock, adb, &store, &lock, 1280, 720, true, Duration::from_secs(1)).unwrap_err();
        assert_eq!(err_rot.code, "ROTATION_VERIFY_FAILED");

        // 3. Normal landscape override succeeds when effective size & rotation match
        mock.responses.lock().unwrap().remove("-s emulator-5620 shell settings get system user_rotation");
        mock.set_resp("-s emulator-5620 shell settings get system user_rotation", "0");
        let ok_land = apply_managed_display(&mock, adb, &store, &lock, 1280, 720, true, Duration::from_secs(1)).unwrap();
        assert!(ok_land.contains("1280x720") && ok_land.contains("橫向"), "{ok_land}");

        // 4. Normal portrait succeeds when effective size is 720x1280 and user_rotation=1
        mock.responses.lock().unwrap().remove("-s emulator-5620 shell wm size");
        mock.set_resp("-s emulator-5620 shell wm size", "Physical size: 1920x1080\nOverride size: 720x1280");
        mock.responses.lock().unwrap().remove("-s emulator-5620 shell settings get system user_rotation");
        mock.set_resp("-s emulator-5620 shell settings get system user_rotation", "1");
        let ok_port = apply_managed_display(&mock, adb, &store, &lock, 1280, 720, false, Duration::from_secs(1)).unwrap();
        assert!(ok_port.contains("720x1280") && ok_port.contains("直向"), "{ok_port}");

        // 5. Reset display FAILS when Override size lingers!
        let err_reset = reset_managed_display(&mock, adb, &store, &lock, Duration::from_secs(1)).unwrap_err();
        assert_eq!(err_reset.code, "DISPLAY_RESET_VERIFY_FAILED");

        // 6. Reset display SUCCEEDS when Override size & Override density are removed and rotation restored
        mock.responses.lock().unwrap().remove("-s emulator-5620 shell wm size");
        mock.set_resp("-s emulator-5620 shell wm size", "Physical size: 1920x1080");
        mock.set_resp("-s emulator-5620 shell wm density", "Physical density: 270");
        mock.responses.lock().unwrap().remove("-s emulator-5620 shell settings get system accelerometer_rotation");
        mock.set_resp("-s emulator-5620 shell settings get system accelerometer_rotation", "1");
        mock.responses.lock().unwrap().remove("-s emulator-5620 shell settings get system user_rotation");
        mock.set_resp("-s emulator-5620 shell settings get system user_rotation", "0");
        let ok_reset = reset_managed_display(&mock, adb, &store, &lock, Duration::from_secs(1)).unwrap();
        assert!(ok_reset.contains("無 Override"), "{ok_reset}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_live_instance_state_distinguishes_running_not_ready_operational_game_and_play_foreground() {
        let (dir, store) = temp_store("r2-live-state-probe");
        let mock = MockRunner::new();
        let _lock = setup_live_instance(&store, &mock, 222, 5620);
        let probe = fake_bootable_probe();

        // Case 1: Lock + live PID, but ADB offline -> RunningNotReady (NEVER Operational / Ready!)
        mock.responses.lock().unwrap().remove("devices -l");
        mock.set_resp("devices -l", "List of devices attached\nemulator-5620 offline");
        let s1 = probe_live_instance_state(&mock, &probe, &store, DEFAULT_INSTANCE_ID, Duration::from_secs(1));
        assert!(matches!(s1, LiveInstanceState::RunningNotReady { .. }), "{s1:?}");

        // Case 2: Online, but sys.boot_completed=0 -> RunningNotReady (NEVER Operational / Ready!)
        mock.responses.lock().unwrap().remove("devices -l");
        mock.set_resp("devices -l", "List of devices attached\nemulator-5620 device");
        mock.set_resp("-s emulator-5620 shell getprop sys.boot_completed", "0");
        let s2 = probe_live_instance_state(&mock, &probe, &store, DEFAULT_INSTANCE_ID, Duration::from_secs(1));
        assert!(matches!(s2, LiveInstanceState::RunningNotReady { .. }), "{s2:?}");

        // Case 3: Booted with user's game in foreground -> Operational (preserves game, ZERO monkey calls!)
        mock.responses.lock().unwrap().remove("-s emulator-5620 shell getprop sys.boot_completed");
        mock.set_resp("-s emulator-5620 shell getprop sys.boot_completed", "1");
        mock.set_resp("-s emulator-5620 shell pm path android", "package:/system/framework/framework-res.apk");
        mock.set_resp(
            "-s emulator-5620 shell dumpsys window",
            "mCurrentFocus=Window{99 u0 com.example.rpg/.BattleActivity}",
        );
        let s3 = probe_live_instance_state(&mock, &probe, &store, DEFAULT_INSTANCE_ID, Duration::from_secs(1));
        assert!(
            matches!(s3, LiveInstanceState::Operational { ref foreground, .. } if foreground.contains("com.example.rpg/.BattleActivity")),
            "{s3:?}"
        );
        assert!(
            !mock.recorded_calls().iter().any(|c| c.contains("monkey")),
            "probing/reopening MUST NEVER switch away from user's running game!"
        );

        // Case 4: Booted with Google Play Store in foreground -> PlayStoreForeground
        mock.responses.lock().unwrap().remove("-s emulator-5620 shell dumpsys window");
        mock.set_resp(
            "-s emulator-5620 shell dumpsys window",
            "mCurrentFocus=Window{100 u0 com.android.vending/.AssetBrowserActivity}",
        );
        let s4 = probe_live_instance_state(&mock, &probe, &store, DEFAULT_INSTANCE_ID, Duration::from_secs(1));
        assert!(matches!(s4, LiveInstanceState::PlayStoreForeground { .. }), "{s4:?}");

        let _ = fs::remove_dir_all(&dir);
    }

    // ========================================================================
    // Round-3 Independent Regression Tests (6 mandatory fixes + positive controls)
    // ========================================================================

    #[test]
    fn regression_r3_replacement_during_recovery_protects_new_instance_and_nolock_branch() {
        // Subcase A: Dead PID 111 lock -> during recovery's inspect_process:
        // (1) Concurrent bootstrap attempt is immediately blocked by held `OperationMutexGuard`!
        // (2) Even if a non-locking writer replaces disk lock with live PID 222 + QEMU lock,
        //     generation re-check aborts recovery & preserves PID 222's locks & userdata!
        let (dir, store) = temp_store("r3-replace-recover");
        let avd = store.avd_dir(DEFAULT_INSTANCE_ID).unwrap();
        fs::create_dir_all(&avd).unwrap();
        let userdata = avd.join("userdata-qemu.img");
        fs::write(&userdata, b"important-userdata").unwrap();
        let qemu_lock = avd.join("hardware-qemu.ini.lock");
        fs::write(&qemu_lock, "old-111").unwrap();

        let canon_root = store.canonical_data_root().unwrap();
        let canon_avd = fs::canonicalize(&avd).unwrap();
        let old_lock = InstanceLock::new(
            DEFAULT_INSTANCE_ID,
            canon_root.clone(),
            canon_avd.clone(),
            111,
            "Mon Dec 22 22:00:00 2026".into(),
            5620,
        );
        store.write_lock(&old_lock).unwrap();

        let mock = MockRunner::new();
        let concurrent_err = Arc::new(Mutex::new(None::<&'static str>));
        let concurrent_err_clone = Arc::clone(&concurrent_err);
        let store_clone = store.clone();
        let mock_clone = mock.clone();
        let qemu_clone = qemu_lock.clone();
        let canon_root_clone = canon_root.clone();
        let canon_avd_clone = canon_avd.clone();

        mock.set_on_inspect_hook(move |pid| {
            assert_eq!(pid, 111);
            // 1. Concurrent launcher MUST be blocked because safe_recover ALREADY holds flock!
            let boot_res = bootstrap_and_open_play(
                &mock_clone,
                &fake_bootable_probe(),
                &store_clone,
                &InstanceProfile::default(),
                true,
                &fast_timeouts(),
                |_, _| {},
            );
            *concurrent_err_clone.lock().unwrap() = boot_res.err().map(|e| e.code);

            // 2. Also simulate an out-of-band lock replacement to live PID 222 + new QEMU lock!
            let new_lock = InstanceLock::new(
                DEFAULT_INSTANCE_ID,
                canon_root_clone.clone(),
                canon_avd_clone.clone(),
                222,
                "Tue Dec 23 04:00:00 2026".into(),
                5620,
            );
            store_clone.write_lock(&new_lock).unwrap();
            fs::write(&qemu_clone, "live-222").unwrap();
            mock_clone.register_proc(
                222,
                "Tue Dec 23 04:00:00 2026",
                &format!("qemu-system-aarch64 -avd {DEFAULT_INSTANCE_ID} -port 5620"),
            );
            mock_clone.set_resp("devices -l", "List of devices attached\nemulator-5620 device");
            mock_clone.set_resp("-s emulator-5620 emu avd name", DEFAULT_INSTANCE_ID);
            mock_clone.set_resp(
                "-s emulator-5620 emu avd path",
                &format!("{}\nOK", canon_avd_clone.display()),
            );
        });

        let rec_err = safe_recover(
            &mock,
            &fake_bootable_probe(),
            &store,
            DEFAULT_INSTANCE_ID,
            &fast_timeouts(),
        )
        .unwrap_err();
        assert_eq!(*concurrent_err.lock().unwrap(), Some("OPERATION_IN_PROGRESS"));
        assert_eq!(rec_err.code, "LOCK_GENERATION_CHANGED");
        assert!(mock.has_proc(222), "new PID 222 must remain alive");
        let cur_lock = store.read_lock(DEFAULT_INSTANCE_ID).unwrap().expect("PID 222 lock must remain");
        assert_eq!(cur_lock.pid, 222);
        assert!(qemu_lock.exists(), "PID 222 QEMU lock must remain");
        assert_eq!(fs::read(&userdata).unwrap(), b"important-userdata");
        // Verify PID 222 is still fully manageable!
        verify_managed_instance_identity(
            &mock,
            Path::new("/fake/adb"),
            &store,
            &cur_lock,
            Duration::from_secs(1),
        )
        .unwrap();

        // Subcase B: Initial NoLock -> new instance PID 222 created before cleanup -> generation guard aborts!
        let (dir_b, store_b) = temp_store("r3-nolock-replace");
        let avd_b = store_b.avd_dir(DEFAULT_INSTANCE_ID).unwrap();
        fs::create_dir_all(&avd_b).unwrap();
        let qemu_b = avd_b.join("hardware-qemu.ini.lock");
        fs::write(&qemu_b, "live-222-b").unwrap();
        let userdata_b = avd_b.join("userdata-qemu.img");
        fs::write(&userdata_b, b"userdata-b").unwrap();
        // Initially NoLock -> new lock written before cleanup -> verify_lock_generation_unchanged(None) MUST reject!
        let lock_b = InstanceLock::new(
            DEFAULT_INSTANCE_ID,
            store_b.canonical_data_root().unwrap(),
            fs::canonicalize(&avd_b).unwrap(),
            222,
            "Tue Dec 23 04:01:00 2026".into(),
            5622,
        );
        store_b.write_lock(&lock_b).unwrap();
        let gen_err = verify_lock_generation_unchanged(
            &store_b,
            DEFAULT_INSTANCE_ID,
            None,
            BootStage::Preflight,
        )
        .unwrap_err();
        assert_eq!(gen_err.code, "LOCK_GENERATION_CHANGED");
        assert!(store_b.read_lock(DEFAULT_INSTANCE_ID).unwrap().is_some());
        assert!(qemu_b.exists());
        assert_eq!(fs::read(&userdata_b).unwrap(), b"userdata-b");

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn regression_r3_post_stop_changed_args_retains_lock_and_fails_while_confirmed_dead_succeeds() {
        let (dir, store) = temp_store("r3-post-stop-args");
        let mut mock = MockRunner::new();
        mock.refuse_death = true;
        let lock = setup_live_instance(&store, &mock, 222, 5620);
        mock.set_resp("-s emulator-5620 emu kill", "OK");

        let valid_snap = ProcessSnapshot {
            pid: 222,
            lstart: lock.process_lstart.clone(),
            command: format!("qemu-system-aarch64 -avd {DEFAULT_INSTANCE_ID} -port 5620"),
        };
        // Pre-stop checks (Step 1, verify_managed_instance_identity, pre-emu-kill re-verify) succeed
        mock.push_inspect_override(ProcessQuery::Found(valid_snap.clone()));
        mock.push_inspect_override(ProcessQuery::Found(valid_snap.clone()));
        mock.push_inspect_override(ProcessQuery::Found(valid_snap));
        // Post-stop: SAME PID & SAME lstart, but truncated/changed args!
        mock.register_proc(222, &lock.process_lstart, "qemu-system-aarch64 -avd truncated");

        let err = safe_shutdown(
            &mock,
            &fake_bootable_probe(),
            &store,
            DEFAULT_INSTANCE_ID,
            &fast_timeouts(),
        )
        .unwrap_err();
        assert_eq!(err.code, "SHUTDOWN_UNCONFIRMED");
        assert!(err.vm_still_running);
        assert!(
            store.lock_path(DEFAULT_INSTANCE_ID).unwrap().exists(),
            "lock MUST be retained when post-stop args changed with same PID+lstart"
        );
        assert!(
            !mock.recorded_calls().iter().any(|c| c.contains("KILL_PID")),
            "must NOT blindly send SIGTERM to truncated/unverified args"
        );

        // Positive control: once genuinely ConfirmedDead, shutdown succeeds and clears lock
        mock.procs.lock().unwrap().remove(&222);
        let ok = safe_shutdown(
            &mock,
            &fake_bootable_probe(),
            &store,
            DEFAULT_INSTANCE_ID,
            &fast_timeouts(),
        )
        .unwrap();
        assert!(ok.contains("已確認退出"), "{ok}");
        assert!(!store.lock_path(DEFAULT_INSTANCE_ID).unwrap().exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn regression_r3_ambiguous_tokens_refuses_shutdown_and_fullscreen_with_zero_side_effects() {
        let cases = [
            ("conflict_avd_only", format!("qemu-system-aarch64 -avd {DEFAULT_INSTANCE_ID} -avd other -port 5620")),
            ("conflict_port_only", format!("qemu-system-aarch64 -avd {DEFAULT_INSTANCE_ID} -port 5620 -port 5630")),
            ("conflict_ports_pair", format!("qemu-system-aarch64 -avd {DEFAULT_INSTANCE_ID} -port 5620 -ports 5630,5631")),
            ("conflict_both", format!("qemu-system-aarch64 -avd {DEFAULT_INSTANCE_ID} -avd other -port 5620 -port 5630")),
        ];

        for (label, bad_cmd) in cases {
            let (dir, store) = temp_store(&format!("r3-ambig-{label}"));
            let mock = MockRunner::new();
            let lock = setup_live_instance(&store, &mock, 222, 5620);
            // Replace process command with ambiguous/contradictory flags
            mock.register_proc(222, &lock.process_lstart, &bad_cmd);
            // Fullscreen mock query/toggle prepared so any accidental call would be visible
            mock.set_resp(
                "OSASCRIPT_QUERY 222",
                &format!("222\t1\tAndroid Emulator - {DEFAULT_INSTANCE_ID}:5620"),
            );
            mock.set_resp("OSASCRIPT_TOGGLE 222 5620 1", "已進入全螢幕");

            // 1. Fullscreen entry point MUST reject with 0 OSASCRIPT_TOGGLE calls!
            let fs_err = toggle_managed_fullscreen(
                &mock,
                Path::new("/fake/adb"),
                &store,
                &lock,
                Duration::from_secs(1),
            )
            .unwrap_err();
            assert_eq!(fs_err.code, "PROCESS_IDENTITY_MISMATCH", "{label}: {fs_err}");
            assert_eq!(
                mock.recorded_calls()
                    .iter()
                    .filter(|c| c.starts_with("OSASCRIPT_TOGGLE"))
                    .count(),
                0,
                "{label}: fullscreen must have 0 side-effect calls"
            );

            // 2. Offline shutdown entry point MUST reject with 0 KILL_PID and 0 emu kill calls!
            mock.responses.lock().unwrap().remove("devices -l");
            mock.set_resp("devices -l", "List of devices attached\n");
            let stop_err = safe_shutdown(
                &mock,
                &fake_bootable_probe(),
                &store,
                DEFAULT_INSTANCE_ID,
                &fast_timeouts(),
            )
            .unwrap_err();
            assert_eq!(stop_err.code, "PROCESS_IDENTITY_MISMATCH", "{label}: {stop_err}");
            assert_eq!(
                mock.recorded_calls()
                    .iter()
                    .filter(|c| c.contains("KILL_PID") || c.contains("emu kill"))
                    .count(),
                0,
                "{label}: shutdown must have 0 side-effect calls"
            );
            assert!(store.lock_path(DEFAULT_INSTANCE_ID).unwrap().exists());

            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn regression_r3_independent_launcher_game_reconnect_preserves_game_zero_monkey() {
        let (dir, store) = temp_store("r3-launcher-game");
        let mock = MockRunner::new();
        let lock = setup_live_instance(&store, &mock, 222, 5620);
        mock.set_resp("-s emulator-5620 shell getprop sys.boot_completed", "1");
        mock.set_resp(
            "-s emulator-5620 shell pm path android",
            "package:/system/framework/framework-res.apk",
        );
        // Game whose Activity class name contains `LauncherActivity`!
        mock.set_resp(
            "-s emulator-5620 shell dumpsys window",
            "mCurrentFocus=Window{123 u0 org.example.game/.LauncherActivity}",
        );
        mock.set_resp("-s emulator-5620 shell pm path com.android.vending", "package:/product/Phonesky.apk");
        mock.set_resp("-s emulator-5620 shell pm list packages -e com.android.vending", "package:com.android.vending");
        mock.set_resp("-s emulator-5620 shell pm path com.google.android.gms", "package:/product/GmsCore.apk");
        mock.set_resp("-s emulator-5620 shell pm list packages -e com.google.android.gms", "package:com.google.android.gms");
        mock.set_resp("-s emulator-5620 shell wm size", "Physical size: 1920x1080");
        mock.set_resp("-s emulator-5620 shell wm density", "Physical density: 270");

        let rep = bootstrap_and_open_play(
            &mock,
            &fake_bootable_probe(),
            &store,
            &InstanceProfile::default(),
            false,
            &fast_timeouts(),
            |_, _| {},
        )
        .unwrap();
        assert!(rep.reconnected);
        assert!(rep.foreground_window.contains("org.example.game/.LauncherActivity"));
        assert_eq!(
            mock.recorded_calls()
                .iter()
                .filter(|c| c.contains("monkey") || c.contains("am start"))
                .count(),
            0,
            "reconnecting while org.example.game/.LauncherActivity is focused MUST NOT launch Play: {:?}",
            mock.recorded_calls()
        );

        // Positive control: explicit open_play_store_and_verify STILL opens Play Store cleanly!
        mock.set_resp(
            "-s emulator-5620 shell monkey -p com.android.vending -c android.intent.category.LAUNCHER 1",
            "Events injected: 1",
        );
        mock.responses.lock().unwrap().remove("-s emulator-5620 shell dumpsys window");
        mock.set_resp(
            "-s emulator-5620 shell dumpsys window",
            "mCurrentFocus=Window{456 u0 com.android.vending/.AssetBrowserActivity}",
        );
        let focus = open_play_store_and_verify(
            &mock,
            Path::new("/fake/adb"),
            &store,
            &lock,
            &fast_timeouts(),
        )
        .unwrap();
        assert!(is_play_store_foreground(&focus));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn regression_r3_independent_live_rejects_fake_play_packages_and_accepts_real_vending() {
        let (dir, store) = temp_store("r3-fake-play-pkg");
        let mock = MockRunner::new();
        let _lock = setup_live_instance(&store, &mock, 222, 5620);
        let probe = fake_bootable_probe();
        mock.set_resp("-s emulator-5620 shell getprop sys.boot_completed", "1");
        mock.set_resp(
            "-s emulator-5620 shell pm path android",
            "package:/system/framework/framework-res.apk",
        );

        for fake_focus in [
            "mCurrentFocus=Window{123 u0 com.android.vending.fake/.Battle}",
            "mCurrentFocus=Window{123 u0 fake.com.android.vending/.Main}",
            "mFocusedApp=ActivityRecord{77 u0 com.android.vending.fake/.AssetBrowserActivity t5}",
        ] {
            assert!(!is_play_store_foreground(fake_focus), "shared predicate must reject {fake_focus}");
            assert!(!is_play_or_signin_foreground(fake_focus), "signin predicate must reject {fake_focus}");
            mock.responses.lock().unwrap().remove("-s emulator-5620 shell dumpsys window");
            mock.set_resp("-s emulator-5620 shell dumpsys window", fake_focus);
            let st = probe_live_instance_state(&mock, &probe, &store, DEFAULT_INSTANCE_ID, Duration::from_secs(1));
            assert!(
                matches!(st, LiveInstanceState::Operational { .. }),
                "fake Play package '{fake_focus}' MUST NOT be PlayStoreForeground, got {st:?}"
            );
        }

        // Positive control: real com.android.vending/.AssetBrowserActivity -> PlayStoreForeground!
        let real_focus = "mFocusedApp=ActivityRecord{99 u0 com.android.vending/.AssetBrowserActivity t9}";
        assert!(is_play_store_foreground(real_focus));
        mock.responses.lock().unwrap().remove("-s emulator-5620 shell dumpsys window");
        mock.set_resp("-s emulator-5620 shell dumpsys window", real_focus);
        let st_real = probe_live_instance_state(&mock, &probe, &store, DEFAULT_INSTANCE_ID, Duration::from_secs(1));
        assert!(matches!(st_real, LiveInstanceState::PlayStoreForeground { .. }), "{st_real:?}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn regression_r3_independent_display_rejects_unparseable_override_on_apply_and_reset() {
        let (dir, store) = temp_store("r3-unparseable-override");
        let mock = MockRunner::new();
        let lock = setup_live_instance(&store, &mock, 222, 5620);
        let adb = Path::new("/fake/adb");

        mock.set_resp("-s emulator-5620 shell wm size 1920x1080", "");
        mock.set_resp("-s emulator-5620 shell settings put system accelerometer_rotation 0", "");
        mock.set_resp("-s emulator-5620 shell settings put system user_rotation 0", "");
        mock.set_resp("-s emulator-5620 shell settings put system accelerometer_rotation 1", "");
        mock.set_resp("-s emulator-5620 shell wm size reset", "");
        mock.set_resp("-s emulator-5620 shell wm density reset", "");
        mock.set_resp("-s emulator-5620 shell settings get system accelerometer_rotation", "0");
        mock.set_resp("-s emulator-5620 shell settings get system user_rotation", "0");

        // Unparseable Override size (`Override size: ?`) alongside valid Physical size -> BOTH apply & reset MUST FAIL!
        mock.set_resp(
            "-s emulator-5620 shell wm size",
            "Physical size: 1920x1080\nOverride size: ?",
        );
        let apply_err = apply_managed_display(&mock, adb, &store, &lock, 1920, 1080, true, Duration::from_secs(1))
            .unwrap_err();
        assert_eq!(apply_err.code, "DISPLAY_VERIFY_FAILED");

        let reset_size_err = reset_managed_display(&mock, adb, &store, &lock, Duration::from_secs(1))
            .unwrap_err();
        assert_eq!(reset_size_err.code, "DISPLAY_RESET_VERIFY_FAILED");

        // Valid Physical size with no Override size, but unparseable Override density (`Override density: ?`) -> reset MUST FAIL!
        mock.responses.lock().unwrap().remove("-s emulator-5620 shell wm size");
        mock.set_resp("-s emulator-5620 shell wm size", "Physical size: 1920x1080");
        mock.set_resp(
            "-s emulator-5620 shell wm density",
            "Physical density: 270\nOverride density: ?",
        );
        let reset_dens_err = reset_managed_display(&mock, adb, &store, &lock, Duration::from_secs(1))
            .unwrap_err();
        assert_eq!(reset_dens_err.code, "DISPLAY_RESET_VERIFY_FAILED");

        let _ = fs::remove_dir_all(&dir);
    }

    // ========================================================================
    // Round-4 Defensive Non-Flock Active Lock Replacement Regression Tests
    // ========================================================================

    fn run_active_replacement_case(online: bool) {
        let label = if online { "r4-active-replace-online" } else { "r4-active-replace-offline" };
        let (dir, store) = temp_store(label);
        let mock = MockRunner::new();
        let _lock_a = setup_live_instance(&store, &mock, 111, 5622);
        let avd = store.avd_dir(DEFAULT_INSTANCE_ID).unwrap();
        let userdata = avd.join("userdata-qemu.img");
        fs::write(&userdata, b"keep-b-userdata").unwrap();
        let qemu_lock = avd.join("hardware-qemu.ini.lock");

        let store_clone = store.clone();
        let mock_clone = mock.clone();
        let qemu_clone = qemu_lock.clone();
        mock.set_on_inspect_hook(move |pid| {
            assert_eq!(pid, 111);
            // Verify safe_recover already holds the flock operation mutex
            assert!(
                OperationMutexGuard::try_acquire(&store_clone, DEFAULT_INSTANCE_ID, "start")
                    .is_err()
            );
            // Return instance A's live snapshot while an external non-flock writer replaces disk lock with live B (PID 222)
            let snap_a = mock_clone.procs.lock().unwrap().remove(&111).unwrap();
            mock_clone.push_inspect_override(ProcessQuery::Found(snap_a));
            mock_clone.responses.lock().unwrap().clear();
            let _lock_b = setup_live_instance(&store_clone, &mock_clone, 222, 5620);
            if online {
                mock_clone.set_resp("-s emulator-5620 emu kill", "OK");
            } else {
                mock_clone.responses.lock().unwrap().clear();
                mock_clone.set_resp("devices -l", "List of devices attached\nemulator-5620 offline");
            }
            fs::write(&qemu_clone, "live-222").unwrap();
        });

        let err = safe_recover(
            &mock,
            &fake_bootable_probe(),
            &store,
            DEFAULT_INSTANCE_ID,
            &fast_timeouts(),
        )
        .unwrap_err();
        assert_eq!(err.code, "LOCK_GENERATION_CHANGED", "{err}");
        assert_eq!(
            mock.recorded_calls()
                .iter()
                .filter(|c| c.contains("KILL_PID") || c.contains("emu kill"))
                .count(),
            0,
            "must NOT send KILL_PID or emu kill to replacement instance B: {:?}",
            mock.recorded_calls()
        );
        assert!(mock.has_proc(222), "replacement instance B (PID 222) must remain alive");
        assert_eq!(
            store.read_lock(DEFAULT_INSTANCE_ID).unwrap().map(|l| l.pid),
            Some(222),
            "instance B runtime.lock must remain intact"
        );
        assert!(qemu_lock.exists(), "instance B QEMU lock must remain intact");
        assert_eq!(fs::read(&userdata).unwrap(), b"keep-b-userdata");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn regression_r4_active_replacement_offline_aborts_before_kill_and_preserves_new_instance() {
        run_active_replacement_case(false);
    }

    #[test]
    fn regression_r4_active_replacement_online_aborts_before_emu_kill_and_preserves_new_instance() {
        run_active_replacement_case(true);
    }

    #[test]
    fn regression_r4_active_recover_same_generation_shuts_down_cleanly_and_preserves_userdata() {
        let (dir, store) = temp_store("r4-active-recover-same-gen");
        let mock = MockRunner::new();
        let _lock = setup_live_instance(&store, &mock, 222, 5620);
        mock.set_resp("-s emulator-5620 emu kill", "OK");
        let avd = store.avd_dir(DEFAULT_INSTANCE_ID).unwrap();
        let qemu_lock = avd.join("hardware-qemu.ini.lock");
        let userdata = avd.join("userdata-qemu.img");
        fs::write(&qemu_lock, "live").unwrap();
        fs::write(&userdata, b"my-data").unwrap();

        let msg = safe_recover(
            &mock,
            &fake_bootable_probe(),
            &store,
            DEFAULT_INSTANCE_ID,
            &fast_timeouts(),
        )
        .unwrap();
        assert!(msg.contains("已驗證身分並安全關閉"), "{msg}");
        assert_eq!(
            mock.recorded_calls()
                .iter()
                .filter(|c| c.contains("emu kill"))
                .count(),
            1
        );
        assert!(!mock.has_proc(222));
        assert!(store.read_lock(DEFAULT_INSTANCE_ID).unwrap().is_none());
        assert!(!qemu_lock.exists());
        assert_eq!(fs::read(&userdata).unwrap(), b"my-data");
        // Verify flock mutex was cleanly released
        assert!(OperationMutexGuard::try_acquire(&store, DEFAULT_INSTANCE_ID, "start").is_ok());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn isolated_subprocess_env_separates_writable_android_home_and_dedicated_adb_port() {
        let (dir, store) = temp_store("scoped-env");
        let readonly_runtime = dir.join("readonly-app/Contents/Resources/runtime");
        fs::create_dir_all(&readonly_runtime).unwrap();

        let envs =
            build_isolated_subprocess_env(&store, Some(&readonly_runtime), Some(5049)).unwrap();
        let expected_ah = fs::canonicalize(store.android_home_dir()).unwrap();
        assert_eq!(
            envs.get("ANDROID_USER_HOME").map(String::as_str),
            Some(expected_ah.to_string_lossy().as_ref())
        );
        assert_eq!(
            envs.get("ANDROID_EMULATOR_HOME").map(String::as_str),
            Some(expected_ah.to_string_lossy().as_ref())
        );
        assert_eq!(
            envs.get("ANDROID_ADB_SERVER_PORT").map(String::as_str),
            Some("5049")
        );
        assert_eq!(
            envs.get("ANDROID_SDK_ROOT").map(String::as_str),
            Some(readonly_runtime.to_string_lossy().as_ref())
        );
        assert!(store.android_home_dir().is_dir());
        assert!(!store.android_home_dir().starts_with(&readonly_runtime));

        // Standalone default port resolution picks non-5037 port when no CLI/env override
        assert_eq!(
            IsolatedStore::resolve_adb_server_port(Some(5051), false),
            Some(5051)
        );
        assert_ne!(
            crate::instance::DEFAULT_STANDALONE_ADB_PORT,
            5037,
            "standalone default ADB port must never collide with system 5037"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn guest_display_metrics_and_live_reconnect_pending_restart_guard() {
        // 1) Tablet large-screen config parses sw720dp & xlarge accurately
        let tablet = parse_guest_display_metrics(
            "Physical size: 1920x1080\n",
            "Physical density: 240\n",
            "en-rUS-ldltr-sw720dp-w1280dp-h672dp-xlarge-long-land-notnight-hdpi-v37\n",
        );
        assert_eq!(tablet.smallest_screen_width_dp, Some(720));
        assert_eq!(tablet.screen_layout_size, "xlarge");
        assert!(tablet.is_tablet_large_screen);
        assert!(!tablet.has_wm_override);
        assert!(!live_hardware_differs_from_profile(&tablet, &InstanceProfile::default()));

        // 2) Live phone VM (1280x720@320dpi => sw360dp) vs saved tablet profile (1920x1080@240dpi)
        // MUST trigger `hardware_changes_pending_restart = true` on live reconnect!
        let phone = parse_guest_display_metrics(
            "Physical size: 1280x720\n",
            "Physical density: 320\n",
            "en-rUS-ldltr-sw360dp-w640dp-h360dp-normal-long-land-notnight-xhdpi-v37\n",
        );
        assert_eq!(phone.smallest_screen_width_dp, Some(360));
        assert_eq!(phone.screen_layout_size, "normal");
        assert!(!phone.is_tablet_large_screen);
        assert!(live_hardware_differs_from_profile(&phone, &InstanceProfile::default()));

        // 3) Full reconnect flow: live VM still at 1280x720@320dpi while saved profile has 1920x1080@240dpi
        let (dir, store) = temp_store("live-reconnect-pending");
        let avd_id = DEFAULT_INSTANCE_ID;
        let avd_dir = store.avd_dir(avd_id).unwrap();
        fs::create_dir_all(&avd_dir).unwrap();
        let mut profile = InstanceProfile::default();
        profile.pending_wm_override_reset = true;
        let probe = fake_bootable_probe();
        store.ensure_avd_provisioned(&mut profile, &probe.play_images[0]).unwrap();

        let lock = InstanceLock::new(
            avd_id,
            store.canonical_data_root().unwrap(),
            store.canonical_avd_dir(avd_id).unwrap(),
            7777,
            "Tue Dec 23 12:30:00 2026".into(),
            5620,
        );
        store.write_lock(&lock).unwrap();

        let mock = MockRunner::new();
        mock.procs.lock().unwrap().insert(
            7777,
            ProcessSnapshot {
                pid: 7777,
                lstart: "Tue Dec 23 12:30:00 2026".into(),
                command: format!("/fake/emulator -avd {avd_id} -port 5620"),
            },
        );
        mock.set_resp("devices -l", "List of devices attached\nemulator-5620 device model:MandroiPlayer\n");
        mock.set_resp("-s emulator-5620 emu avd name", &format!("{avd_id}\nOK\n"));
        mock.set_resp(
            "-s emulator-5620 emu avd path",
            &format!("{}\nOK\n", store.canonical_avd_dir(avd_id).unwrap().display()),
        );
        mock.set_resp("-s emulator-5620 shell getprop sys.boot_completed", "1\n");
        mock.set_resp(
            "-s emulator-5620 shell pm path android",
            "package:/system/framework/framework-res.apk\n",
        );
        mock.set_resp(
            "-s emulator-5620 shell dumpsys window",
            "mFocusedApp=ActivityRecord{1 u0 com.example.game/.MainActivity t1}\n",
        );
        mock.set_resp(
            "-s emulator-5620 shell pm path com.android.vending",
            "package:/product/priv-app/Phonesky/Phonesky.apk\n",
        );
        mock.set_resp(
            "-s emulator-5620 shell pm list packages -e com.android.vending",
            "package:com.android.vending\n",
        );
        mock.set_resp(
            "-s emulator-5620 shell pm path com.google.android.gms",
            "package:/apex/GmsCore.apk\n",
        );
        mock.set_resp(
            "-s emulator-5620 shell pm list packages -e com.google.android.gms",
            "package:com.google.android.gms\n",
        );
        mock.set_resp("-s emulator-5620 shell wm size", "Physical size: 1280x720\n");
        mock.set_resp("-s emulator-5620 shell wm density", "Physical density: 320\n");
        mock.set_resp(
            "-s emulator-5620 shell am get-config",
            "en-rUS-ldltr-sw360dp-w640dp-h360dp-normal-long-land-v37\n",
        );
        mock.set_resp(
            "-s emulator-5620 shell df -k /data",
            "Filesystem 1K-blocks Used Available Use% Mounted on\n/dev/block/dm-5 10167132 641352 9378324 7% /data\n",
        );

        let report = bootstrap_and_open_play(
            &mock,
            &probe,
            &store,
            &profile,
            true,
            &fast_timeouts(),
            |_, _| {},
        )
        .unwrap();
        assert!(report.reconnected);
        assert!(
            report.hardware_changes_pending_restart,
            "live reconnect MUST report pending restart instead of falsely claiming tablet hardware active"
        );
        assert_eq!(report.display_metrics.smallest_screen_width_dp, Some(360));
        assert!(!report.display_metrics.is_tablet_large_screen);
        // Must NOT have run `wm size reset` during live reconnect!
        let calls = mock.calls.lock().unwrap().clone();
        assert!(
            !calls.iter().any(|c| c.contains("wm size reset")),
            "live reconnect must not reset wm size on running VM: {calls:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ime_delivery_verifies_4d_identity_encodes_utf8_base64_and_never_logs_plaintext() {
        let (dir, store) = temp_store("ime-4d");
        let avd_id = DEFAULT_INSTANCE_ID;
        let avd_dir = store.avd_dir(avd_id).unwrap();
        fs::create_dir_all(&avd_dir).unwrap();
        let lock = InstanceLock::new(
            avd_id,
            store.canonical_data_root().unwrap(),
            store.canonical_avd_dir(avd_id).unwrap(),
            8181,
            "Tue Dec 23 13:00:00 2026".into(),
            5620,
        );
        store.write_lock(&lock).unwrap();

        let mock = MockRunner::new();
        mock.procs.lock().unwrap().insert(
            8181,
            ProcessSnapshot {
                pid: 8181,
                lstart: "Tue Dec 23 13:00:00 2026".into(),
                command: format!("/fake/emulator -avd {avd_id} -port 5620"),
            },
        );
        mock.set_resp("devices -l", "List of devices attached\nemulator-5620 device model:MandroiPlayer\n");
        mock.set_resp("-s emulator-5620 emu avd name", &format!("{avd_id}\nOK\n"));
        mock.set_resp(
            "-s emulator-5620 emu avd path",
            &format!("{}\nOK\n", store.canonical_avd_dir(avd_id).unwrap().display()),
        );
        let sample = "繁體中文測試123！@#";
        let expected_b64 = base64_encode(sample.as_bytes());
        mock.set_resp(
            &format!(
                "-s emulator-5620 shell am broadcast -a {MANDROI_IME_ACTION_COMMIT_B64} --es b64 {expected_b64}"
            ),
            "Broadcast completed: result=0\n",
        );
        mock.set_resp(
            &format!(
                "-s emulator-5620 shell am broadcast -a {MANDROI_IME_ACTION_DELETE_BACKWARD} --ei count 1"
            ),
            "Broadcast completed: result=0\n",
        );

        let adb = PathBuf::from("/fake/adb");
        let ok_msg = deliver_managed_ime_action(
            &mock,
            &adb,
            &store,
            &lock,
            &GuestImeAction::CommitUtf8(sample.into()),
            Duration::from_secs(2),
        )
        .unwrap();
        assert!(!ok_msg.contains(sample), "status must never leak user text");
        assert!(!ok_msg.contains(&expected_b64), "status must never leak base64 payload");

        deliver_managed_ime_action(
            &mock,
            &adb,
            &store,
            &lock,
            &GuestImeAction::DeleteBackward(1),
            Duration::from_secs(2),
        )
        .unwrap();

        let calls = mock.calls.lock().unwrap().clone();
        assert!(
            !calls.iter().any(|c| c.contains("input text")),
            "must NEVER use ASCII-only adb shell input text"
        );
        assert!(calls.iter().any(|c| c.contains(MANDROI_IME_ACTION_COMMIT_B64)));
        assert!(calls.iter().any(|c| c.contains(MANDROI_IME_ACTION_DELETE_BACKWARD)));

        // Negative: wrong AVD path (4D mismatch) MUST reject with ZERO broadcasts!
        let bad_mock = MockRunner::new();
        bad_mock.procs.lock().unwrap().insert(
            8181,
            ProcessSnapshot {
                pid: 8181,
                lstart: "Tue Dec 23 13:00:00 2026".into(),
                command: format!("/fake/emulator -avd {avd_id} -port 5620"),
            },
        );
        bad_mock.set_resp("-s emulator-5620 emu avd name", &format!("{avd_id}\nOK\n"));
        bad_mock.set_resp("-s emulator-5620 emu avd path", "/other/private/avd\nOK\n");
        let err = deliver_managed_ime_action(
            &bad_mock,
            &adb,
            &store,
            &lock,
            &GuestImeAction::CommitUtf8("機密文字".into()),
            Duration::from_secs(2),
        )
        .unwrap_err();
        assert!(!err.to_string().contains("機密文字"));
        let bad_calls = bad_mock.calls.lock().unwrap().clone();
        assert!(
            !bad_calls.iter().any(|c| c.contains("broadcast")),
            "unverified 4D target must receive ZERO IME broadcasts: {bad_calls:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
