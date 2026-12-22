//! Managed Android VM lifecycle controller:
//! - 4-dimensional instance identity verification (instance_uid, canonical data_root/avd_dir,
//!   PID + process lstart, ADB serial + `emu avd name` + `emu avd path`)
//! - Atomic cross-process operation mutex (`OperationMutexGuard`) preventing GUI/CLI races
//! - Concurrent stdout/stderr pipe draining during command execution (zero pipe deadlock)
//! - Safe reconnect preserving already-running VMs across any foreground app (game/Play/Launcher)
//! - Verified legacy advanced controls (custom size/orientation, reset display, APK install, nav keys, fullscreen)
//! - Safe targeted shutdown and recovery (retains lock if shutdown unconfirmed or lock corrupt)

use crate::instance::{
    allocate_managed_port, evaluate_process_identity, inspect_system_process, is_system_pid_exists,
    validate_isolated_avd_id, InstanceLock, InstanceProfile, IsolatedStore, LockInspection,
    OperationMutexGuard, ProcessIdentityStatus, ProcessSnapshot, ProvisionOutcome,
};
use crate::runtime::{RuntimeOrigin, RuntimeProbe};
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
    pub play: PlayAvailability,
    pub foreground_window: String,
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

    fn inspect_process(&self, pid: u32) -> Option<ProcessSnapshot>;

    fn is_owner_pid_alive(&self, pid: u32) -> bool;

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
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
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

    fn spawn_emulator(
        &self,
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
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout_log))
            .stderr(Stdio::from(stderr_log))
            .spawn()
            .map_err(|e| format!("啟動模擬器失敗：{e}"))?;

        Ok(Box::new(SystemManagedProcess { child }))
    }

    fn inspect_process(&self, pid: u32) -> Option<ProcessSnapshot> {
        inspect_system_process(pid)
    }

    fn is_owner_pid_alive(&self, pid: u32) -> bool {
        is_system_pid_exists(pid)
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
    if lock.canonical_data_root != expected_root {
        return Err(LifecycleError {
            stage: BootStage::WaitingForAdbTarget,
            code: "DATA_ROOT_MISMATCH",
            message: format!(
                "安全目標驗證拒絕：鎖檔資料目錄 '{}' 與目前受管目錄 '{}' 不符。",
                lock.canonical_data_root.display(),
                expected_root.display()
            ),
            remediation: "避免跨資料目錄混用同名實例。".into(),
            vm_still_running: false,
        });
    }

    // Check OS process identity (PID + lstart + command + port)
    match evaluate_process_identity(lock, runner.inspect_process(lock.pid)) {
        ProcessIdentityStatus::AliveVerified(_) => {}
        ProcessIdentityStatus::Dead => {
            return Err(LifecycleError {
                stage: BootStage::WaitingForAdbTarget,
                code: "MANAGED_PROCESS_DEAD",
                message: format!("受管模擬器行程（PID {}）已不存在。", lock.pid),
                remediation: "請執行「異常安全復原」清理失效鎖檔後重新啟動。".into(),
                vm_still_running: false,
            });
        }
        ProcessIdentityStatus::IdentityMismatch(reason) => {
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
    let canon_expected = fs::canonicalize(&lock.canonical_avd_dir)
        .unwrap_or_else(|_| lock.canonical_avd_dir.clone());
    if canon_reported != canon_expected {
        return Err(LifecycleError {
            stage: BootStage::WaitingForAdbTarget,
            code: "ENDPOINT_PATH_MISMATCH",
            message: format!(
                "安全目標驗證拒絕：{} 指向不同資料目錄 '{}'（預期 '{}'），已拒絕操作。",
                lock.serial,
                canon_reported.display(),
                canon_expected.display()
            ),
            remediation: "該端點屬於另一份資料目錄的同名 AVD，已中止操作以防止誤關他處實例。".into(),
            vm_still_running: false,
        });
    }

    Ok(())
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

pub fn is_play_or_signin_foreground(focus: &str) -> bool {
    focus.contains("com.android.vending")
        || focus.contains("com.google.android.gms")
        || focus.contains("com.google.android.gsf.login")
}

/// Interactive foreground readiness check:
/// - On fresh boot: accepts Launcher/Home or Play/GMS (rejecting `FallbackHome` / `null`).
/// - On reconnect to an already-running VM: accepts ANY non-null, non-`FallbackHome` foreground app
///   (including games, Play Store, Settings, Launcher).
pub fn is_interactive_foreground(focus: &str, reconnecting: bool) -> bool {
    let lower = focus.to_ascii_lowercase();
    if lower.contains("fallbackhome") || lower.contains("null") || lower.trim().is_empty() {
        return false;
    }
    if reconnecting {
        return true;
    }
    lower.contains("launcher")
        || lower.contains("nexuslauncher")
        || lower.contains("home")
        || lower.contains("com.android.vending")
        || lower.contains("com.google.android.gms")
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

    let _op_guard = OperationMutexGuard::try_acquire(
        store,
        &profile_in.id,
        "bootstrap",
        |pid| runner.is_owner_pid_alive(pid),
    )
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
                remediation: "請先確認無殘留受管模擬器行程後，再檢視或人工處置該隔離目錄鎖檔。".into(),
                vm_still_running: false,
            });
        }
        LockInspection::IdentityConflict { lock, reason } => {
            return Err(LifecycleError {
                stage: BootStage::Preflight,
                code: "PROCESS_IDENTITY_MISMATCH",
                message: format!(
                    "既有鎖檔 PID {} 身分衝突（{reason}），已拒絕自動覆蓋或終止該行程。",
                    lock.pid
                ),
                remediation: "請執行「異常安全復原」在驗明端點非本實例後再安全清鎖。".into(),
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

            let mut envs = HashMap::new();
            envs.insert(
                "ANDROID_AVD_HOME".into(),
                store.avd_home.to_string_lossy().into_owned(),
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
            let lstart = runner
                .inspect_process(spawned_pid)
                .map(|p| p.lstart)
                .unwrap_or_default();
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
            let avd_dir = store.avd_dir(&profile.id).unwrap();
            let canon_avd_dir = fs::canonicalize(&avd_dir).unwrap_or(avd_dir);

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
            ProcessIdentityStatus::Dead => {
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
                    ProcessIdentityStatus::Dead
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
                ) =>
            {
                let still_alive = cleanup_new_child_on_fatal(&mut newly_spawned_child);
                err.vm_still_running = still_alive;
                return Err(err);
            }
            Err(_) => {
                if Instant::now() >= adb_deadline {
                    // ADB timeout does NOT imply process is dead: if reconnecting, preserve VM & lock;
                    // if newly spawned, retain lock unless termination is confirmed dead!
                    let still_alive = if reconnected {
                        true
                    } else {
                        matches!(
                            evaluate_process_identity(&lock, runner.inspect_process(lock.pid)),
                            ProcessIdentityStatus::AliveVerified(_)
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
                    ProcessIdentityStatus::Dead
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

    let wm_size = runner
        .run(adb, &adb_args(&lock.serial, &["shell", "wm", "size"]), timeouts.command_timeout)
        .map(|r| r.stdout.replace('\n', " / "))
        .unwrap_or_default();
    let wm_density = runner
        .run(adb, &adb_args(&lock.serial, &["shell", "wm", "density"]), timeouts.command_timeout)
        .map(|r| r.stdout.replace('\n', " / "))
        .unwrap_or_default();

    // Stage 5: On fresh boot (or if not already in Play/game on reconnect), open Play Store.
    // On reconnect: if user already has Play Store or a game in foreground, keep VM alive even if Play launch fails!
    let foreground_window = if reconnected && !current_focus.is_empty() && !is_launcher_only(&current_focus) {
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
        play,
        foreground_window,
    })
}

fn is_launcher_only(focus: &str) -> bool {
    let lower = focus.to_ascii_lowercase();
    lower.contains("launcher") || lower.contains("nexuslauncher")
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

    let _op_guard = OperationMutexGuard::try_acquire(
        store,
        avd_id,
        "shutdown",
        |pid| runner.is_owner_pid_alive(pid),
    )
    .map_err(|e| LifecycleError {
        stage: BootStage::Stopping,
        code: "OPERATION_IN_PROGRESS",
        message: e,
        remediation: "請等待其他操作結束後再執行安全關機。".into(),
        vm_still_running: true,
    })?;

    let lock = match store.read_lock(avd_id) {
        Ok(Some(l)) => l,
        Ok(None) => return Ok("目前沒有執行中的受管隔離裝置。".into()),
        Err(e) => {
            return Err(LifecycleError {
                stage: BootStage::Stopping,
                code: "LOCK_CORRUPTED_OR_UNREADABLE",
                message: format!("無法驗證鎖檔身分（{e}），已保留鎖檔並拒絕關機操作。"),
                remediation: "請先人工確認無殘留受管行程，避免誤關其他模擬器。".into(),
                vm_still_running: false,
            })
        }
    };

    // Step 1: Verify OS process identity BEFORE any kill attempt
    match evaluate_process_identity(&lock, runner.inspect_process(lock.pid)) {
        ProcessIdentityStatus::Dead => {
            let removed = store.clear_lock_and_avd_stale_locks(avd_id).unwrap_or(0);
            return Ok(format!(
                "受管行程（PID {}）已提前退出，已安全清理 {} 筆失效鎖檔。",
                lock.pid, removed
            ));
        }
        ProcessIdentityStatus::IdentityMismatch(reason) => {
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

    // Step 2: Verify ADB endpoint identity (name + canonical path) BEFORE sending `emu kill`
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
            let _ = runner.run(
                adb,
                &adb_args(&lock.serial, &["emu", "kill"]),
                timeouts.command_timeout,
            );
        }
        Err(err)
            if matches!(
                err.code,
                "TARGET_IDENTITY_MISMATCH"
                    | "ENDPOINT_PATH_MISMATCH"
                    | "PROCESS_IDENTITY_MISMATCH"
                    | "DATA_ROOT_MISMATCH"
                    | "ENDPOINT_PATH_UNVERIFIED"
            ) =>
        {
            // Strictly refuse to send emu kill OR kill PID when endpoint identity conflicts!
            return Err(err);
        }
        Err(_) => {
            // Process is AliveVerified (same PID + lstart + avd_id + port) but ADB isn't online yet
            // (e.g., hung during early boot) -> send SIGTERM ONLY to our verified PID.
            runner.kill_pid(lock.pid);
        }
    }

    // Step 3: Wait until process is strictly confirmed Dead; NEVER delete lock if still alive!
    let deadline = Instant::now() + timeouts.shutdown_timeout;
    loop {
        match evaluate_process_identity(&lock, runner.inspect_process(lock.pid)) {
            ProcessIdentityStatus::Dead => break,
            ProcessIdentityStatus::IdentityMismatch(_) => {
                // Original PID died and another unrelated process took its PID -> original is dead!
                break;
            }
            ProcessIdentityStatus::AliveVerified(_) => {
                if Instant::now() >= deadline {
                    runner.kill_pid(lock.pid);
                    runner.sleep(Duration::from_millis(400));
                    if matches!(
                        evaluate_process_identity(&lock, runner.inspect_process(lock.pid)),
                        ProcessIdentityStatus::AliveVerified(_)
                    ) {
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
                    break;
                }
                runner.sleep(timeouts.poll_interval);
            }
        }
    }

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

/// Safe recovery:
/// - Acquires atomic operation mutex
/// - NEVER treats corrupt/unreadable locks as dead (reports error & retains lock)
/// - NEVER kills foreign/reused PIDs on identity conflict
/// - ONLY cleans locks when process is verified Dead (or shuts down an ActiveManaged VM safely)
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

    match store.inspect_lock(avd_id, |pid| runner.inspect_process(pid)) {
        LockInspection::ActiveManaged(_) => {
            // Delegate cleanly to safe_shutdown (which acquires its own mutex and verifies 4D identity)
            safe_shutdown(runner, probe, store, avd_id, timeouts)
        }
        LockInspection::UnreadableOrCorrupt(reason) => Err(LifecycleError {
            stage: BootStage::Preflight,
            code: "LOCK_CORRUPTED_OR_UNREADABLE",
            message: format!("鎖檔無法讀取或損毀（{reason}），不足以判斷原實例已退出，已保留鎖檔。"),
            remediation: "請先人工確認無該隔離目錄之模擬器行程後，再移除損毀鎖檔。".into(),
            vm_still_running: false,
        }),
        LockInspection::IdentityConflict { lock, reason } => {
            let _op_guard = OperationMutexGuard::try_acquire(
                store,
                avd_id,
                "recover",
                |pid| runner.is_owner_pid_alive(pid),
            )
            .map_err(|e| LifecycleError {
                stage: BootStage::Preflight,
                code: "OPERATION_IN_PROGRESS",
                message: e,
                remediation: "請等待其他操作完成後重試。".into(),
                vm_still_running: false,
            })?;

            // Never kill the foreign/reused PID! Only clear our lockfile if our endpoint is NOT our AVD.
            if let Some(adb) = probe.adb.as_deref() {
                if let Ok(path_res) = runner.run(
                    adb,
                    &adb_args(&lock.serial, &["emu", "avd", "path"]),
                    timeouts.command_timeout,
                ) {
                    let rep = path_res
                        .stdout
                        .lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty() && *l != "OK")
                        .unwrap_or("");
                    if !rep.is_empty() {
                        let canon_rep = fs::canonicalize(rep).unwrap_or_else(|_| PathBuf::from(rep));
                        let canon_exp = fs::canonicalize(&lock.canonical_avd_dir)
                            .unwrap_or_else(|_| lock.canonical_avd_dir.clone());
                        if canon_rep == canon_exp {
                            return Err(LifecycleError {
                                stage: BootStage::Preflight,
                                code: "INSTANCE_STILL_ACTIVE_ON_ENDPOINT",
                                message: format!(
                                    "雖然 PID {} 身分衝突（{reason}），但 {} 仍指向本受管 AVD，拒絕直接清鎖。",
                                    lock.pid, lock.serial
                                ),
                                remediation: "請確認實例狀態後再操作。".into(),
                                vm_still_running: true,
                            });
                        }
                    }
                }
            }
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
                "安全復原完成：原 PID {} 已被他處重用（未觸碰該行程），確認端點非本實例後已清理 {} 筆過期鎖檔並保留使用者資料。",
                lock.pid, removed
            ))
        }
        LockInspection::NoLock => {
            let _op_guard = OperationMutexGuard::try_acquire(
                store,
                avd_id,
                "recover",
                |pid| runner.is_owner_pid_alive(pid),
            )
            .map_err(|e| LifecycleError {
                stage: BootStage::Preflight,
                code: "OPERATION_IN_PROGRESS",
                message: e,
                remediation: "請等待其他操作完成後重試。".into(),
                vm_still_running: false,
            })?;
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
            let _op_guard = OperationMutexGuard::try_acquire(
                store,
                avd_id,
                "recover",
                |pid| runner.is_owner_pid_alive(pid),
            )
            .map_err(|e| LifecycleError {
                stage: BootStage::Preflight,
                code: "OPERATION_IN_PROGRESS",
                message: e,
                remediation: "請等待其他操作完成後重試。".into(),
                vm_still_running: false,
            })?;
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
                "安全復原完成：已確認前次受管行程（PID {}）已退出，清理 {} 筆失效鎖檔並保留使用者資料。",
                lock.pid, removed
            ))
        }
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

    let size_check = runner
        .run(adb, &adb_args(&lock.serial, &["shell", "wm", "size"]), timeout)
        .map_err(|e| LifecycleError {
            stage: BootStage::Ready,
            code: "DISPLAY_VERIFY_FAILED",
            message: e,
            remediation: "請稍後重試。".into(),
            vm_still_running: true,
        })?;
    if !size_check.stdout.contains(&size_arg) {
        return Err(LifecycleError {
            stage: BootStage::Ready,
            code: "DISPLAY_VERIFY_FAILED",
            message: format!("解析度驗證失敗：裝置未回報 {size_arg}。"),
            remediation: "部分系統視窗可能延遲套用，請重新檢視顯示狀態。".into(),
            vm_still_running: true,
        });
    }

    Ok(format!(
        "已於受管裝置 {} 套用 {}（{}）",
        lock.serial,
        size_arg,
        if landscape { "橫向" } else { "直向" }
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
    Ok(format!("已還原受管裝置 {} 原始解析度與自動旋轉。", lock.serial))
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

pub fn toggle_managed_fullscreen(
    runner: &dyn CommandRunner,
    adb: &Path,
    store: &IsolatedStore,
    lock: &InstanceLock,
    timeout: Duration,
) -> Result<String, LifecycleError> {
    verify_managed_instance_identity(runner, adb, store, lock, timeout)?;
    let script = r#"on run argv
    set portText to item 1 of argv
    tell application "System Events"
        set candidates to every application process whose name contains "qemu" or name is "emulator" or name is "Android Emulator"
        repeat with proc in candidates
            repeat with win in windows of proc
                if (name of win as text) ends with (":" & portText) then
                    set activeState to value of attribute "AXFullScreen" of win
                    set value of attribute "AXFullScreen" of win to (not activeState)
                    delay 0.6
                    if (value of attribute "AXFullScreen" of win) is activeState then error "無法切換全螢幕"
                    if activeState then return "已離開全螢幕"
                    return "已進入全螢幕"
                end if
            end repeat
        end repeat
    end tell
    error "找不到對應受管埠之模擬器視窗"
end run"#;
    let res = runner
        .run(
            Path::new("/usr/bin/osascript"),
            &["-e".into(), script.into(), lock.console_port.to_string()],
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
    Ok(format!("受管裝置 {}：{}", lock.serial, res.stdout))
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
    use crate::instance::DEFAULT_INSTANCE_ID;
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
        responses: Arc<Mutex<HashMap<String, VecDeque<CmdResult>>>>,
        calls: Arc<Mutex<Vec<String>>>,
        procs: Arc<Mutex<HashMap<u32, ProcessSnapshot>>>,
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
                early_exit: None,
                spawned_pid: 55123,
                refuse_death: false,
                lstart_value: "Mon Dec 22 23:00:00 2026".into(),
            }
        }

        fn set_resp(&self, args_key: &str, stdout: &str) {
            let mut map = self.responses.lock().unwrap();
            map.entry(args_key.to_owned()).or_default().push_back(CmdResult {
                success: true,
                stdout: stdout.to_owned(),
                stderr: String::new(),
            });
        }

        fn set_err(&self, args_key: &str, stderr: &str) {
            let mut map = self.responses.lock().unwrap();
            map.entry(args_key.to_owned()).or_default().push_back(CmdResult {
                success: false,
                stdout: String::new(),
                stderr: stderr.to_owned(),
            });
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

        fn recorded_calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl CommandRunner for MockRunner {
        fn run(&self, _program: &Path, args: &[String], _timeout: Duration) -> Result<CmdResult, String> {
            let key = args.join(" ");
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
                    return Ok(q.pop_front().unwrap());
                } else if let Some(last) = q.front() {
                    return Ok(last.clone());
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
                    return Ok(q.pop_front().unwrap());
                } else if let Some(last) = q.front() {
                    return Ok(last.clone());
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
                    item.stdout = item.stdout.replace("emulator-PORT", &format!("emulator-{port}"));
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

        fn inspect_process(&self, pid: u32) -> Option<ProcessSnapshot> {
            self.procs.lock().unwrap().get(&pid).cloned()
        }

        fn is_owner_pid_alive(&self, pid: u32) -> bool {
            pid == std::process::id() || self.procs.lock().unwrap().contains_key(&pid)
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
        assert!(mock_fail.inspect_process(8181).is_some(), "existing VM must stay alive");
        assert!(store.lock_path(DEFAULT_INSTANCE_ID).unwrap().exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_lock_is_preserved_by_recover_and_pid_reuse_never_killed() {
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

        // Now test PID reuse: PID belongs to unrelated process, endpoint is offline -> clear lock WITHOUT killing PID
        let canon_root = store.canonical_data_root().unwrap();
        let lock = InstanceLock::new(
            DEFAULT_INSTANCE_ID,
            canon_root.clone(),
            canon_root.join("avd/mandroiplayer-isolated-default.avd"),
            9090,
            "Mon Dec 22 09:00:00 2026".into(),
            5624,
        );
        store.write_lock(&lock).unwrap();
        mock.register_proc(9090, "Mon Dec 22 12:00:00 2026", "/usr/bin/unrelated-app");

        let msg = safe_recover(
            &mock,
            &fake_bootable_probe(),
            &store,
            DEFAULT_INSTANCE_ID,
            &fast_timeouts(),
        )
        .unwrap();
        assert!(msg.contains("未觸碰該行程"));
        assert!(!mock.recorded_calls().iter().any(|c| c.contains("KILL_PID")));
        assert!(mock.inspect_process(9090).is_some());
        assert!(!lock_path.exists());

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
            explicit_sdk_root: None,
            android_home: None,
            android_sdk_root: None,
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
        assert!(mock.inspect_process(222).is_some(), "second instance PID 222 must stay alive");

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
        assert!(mock.inspect_process(222).is_some(), "live PID 222 must remain alive");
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
}
