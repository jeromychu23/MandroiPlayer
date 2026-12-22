//! Managed Android VM lifecycle controller:
//! - Safe target verification (strictly rejects non-managed emulators / physical devices)
//! - Real staged boot & readiness verification (ADB -> sys.boot_completed -> HOME -> Play Store & Play Services)
//! - Launches Google Play Store / sign-in UI without entering credentials or clicking ToS
//! - Safe targeted shutdown and stale-state recovery with bounded timeouts

use crate::instance::{
    allocate_managed_port, is_system_managed_pid_alive, validate_isolated_avd_id, InstanceLock,
    InstanceProfile, IsolatedStore, LockInspection, ProvisionOutcome,
};
use crate::runtime::{RuntimeOrigin, RuntimeProbe};
use std::collections::HashMap;
use std::fs::File;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub const PLAY_STORE_PKG: &str = "com.android.vending";
pub const PLAY_SERVICES_PKG: &str = "com.google.android.gms";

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
            Self::WaitingForAdbTarget => "等待 ADB 連線與安全目標驗證",
            Self::WaitingForBootCompleted => "等待 Android 系統開機完成",
            Self::WaitingForHomeReady => "等待主畫面（HOME）就緒",
            Self::VerifyingGooglePlay => "驗證 Google Play 商店與服務",
            Self::OpeningPlayStore => "正在開啟 Google Play 商店",
            Self::Ready => "執行中（Google Play 就緒）",
            Self::Stopping => "正在安全關機",
            Self::Failed => "啟動或檢查失敗",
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
    pub avd_id: String,
    pub serial: String,
    pub pid: u32,
    pub runtime_origin: RuntimeOrigin,
    pub api_dir: String,
    pub provision: ProvisionOutcome,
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

    fn is_pid_alive(&self, pid: u32, avd_id: &str) -> bool;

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

impl CommandRunner for SystemRunner {
    fn run(&self, program: &Path, args: &[String], timeout: Duration) -> Result<CmdResult, String> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("無法執行命令（{}）：{e}", program.display()))?;

        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => {
                    let output = child
                        .wait_with_output()
                        .map_err(|e| format!("讀取命令輸出失敗：{e}"))?;
                    return Ok(CmdResult {
                        success: output.status.success(),
                        stdout: String::from_utf8_lossy(&output.stdout).trim().to_owned(),
                        stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
                    });
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!(
                            "命令執行逾時（>{}s）：{} {}",
                            timeout.as_secs(),
                            program.display(),
                            args.join(" ")
                        ));
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                Err(e) => {
                    let _ = child.kill();
                    return Err(format!("等待命令失敗：{e}"));
                }
            }
        }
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

    fn is_pid_alive(&self, pid: u32, avd_id: &str) -> bool {
        is_system_managed_pid_alive(pid, avd_id)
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

/// Verifies that `serial` is an online emulator whose `emu avd name` EXACTLY matches
/// our isolated `avd_id` (and enforces the `mandroiplayer-isolated-` prefix).
pub fn verify_managed_target(
    runner: &dyn CommandRunner,
    adb: &Path,
    serial: &str,
    expected_avd_id: &str,
    timeout: Duration,
) -> Result<(), LifecycleError> {
    validate_isolated_avd_id(expected_avd_id).map_err(|msg| LifecycleError {
        stage: BootStage::WaitingForAdbTarget,
        code: "UNSAFE_AVD_ID",
        message: msg,
        remediation: "僅允許操作 MandroiPlayer 專屬隔離裝置，禁止指向私人 AVD。".into(),
    })?;

    if !serial.starts_with("emulator-") {
        return Err(LifecycleError {
            stage: BootStage::WaitingForAdbTarget,
            code: "UNTRUSTED_TARGET_SERIAL",
            message: format!("目標裝置 {serial} 不是受管本機模擬器（拒絕操作實體機或外部 TCP 裝置）。"),
            remediation: "確認受管隔離裝置已啟動，不可對非受管裝置執行操作。".into(),
        });
    }

    let list_res = runner
        .run(adb, &["devices".into(), "-l".into()], timeout)
        .map_err(|e| LifecycleError {
            stage: BootStage::WaitingForAdbTarget,
            code: "ADB_LIST_FAILED",
            message: e,
            remediation: "確認 ADB 工具可執行並重試。".into(),
        })?;
    if !list_res.success {
        return Err(LifecycleError {
            stage: BootStage::WaitingForAdbTarget,
            code: "ADB_LIST_FAILED",
            message: format!("adb devices 失敗：{}", list_res.stderr),
            remediation: "檢查本機 ADB 服務狀態。".into(),
        });
    }

    let devices = parse_adb_devices(&list_res.stdout);
    let online = devices
        .iter()
        .any(|d| d.serial == serial && d.state == "device");
    if !online {
        return Err(LifecycleError {
            stage: BootStage::WaitingForAdbTarget,
            code: "TARGET_NOT_ONLINE",
            message: format!("受管裝置 {serial} 尚未進入 ADB device 就緒狀態。"),
            remediation: "等待模擬器開機完成或執行安全復原後重試。".into(),
        });
    }

    let name_res = runner
        .run(adb, &adb_args(serial, &["emu", "avd", "name"]), timeout)
        .map_err(|e| LifecycleError {
            stage: BootStage::WaitingForAdbTarget,
            code: "AVD_NAME_QUERY_FAILED",
            message: e,
            remediation: "確認模擬器 console 埠未遭占用。".into(),
        })?;

    let reported_name = name_res
        .stdout
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && *l != "OK")
        .unwrap_or("");

    if !name_res.success || reported_name != expected_avd_id {
        return Err(LifecycleError {
            stage: BootStage::WaitingForAdbTarget,
            code: "TARGET_IDENTITY_MISMATCH",
            message: format!(
                "安全目標驗證失敗：{serial} 回報 AVD 名稱為 '{reported_name}'，與預期受管裝置 '{expected_avd_id}' 不符，已拒絕操作。"
            ),
            remediation: "請先執行「異常安全復原」以重新配置乾淨受管連接埠，切勿手動強制關閉其他模擬器。".into(),
        });
    }

    Ok(())
}

/// Checks `com.android.vending` (Play Store) and `com.google.android.gms` (Play Services)
/// are installed and enabled on the verified managed device.
pub fn verify_google_play_ready(
    runner: &dyn CommandRunner,
    adb: &Path,
    serial: &str,
    expected_avd_id: &str,
    timeout: Duration,
) -> Result<PlayAvailability, LifecycleError> {
    verify_managed_target(runner, adb, serial, expected_avd_id, timeout)?;

    let query_pkg = |pkg: &str, label: &str| -> Result<(String, bool), LifecycleError> {
        let path_out = runner
            .run(adb, &adb_args(serial, &["shell", "pm", "path", pkg]), timeout)
            .map_err(|e| LifecycleError {
                stage: BootStage::VerifyingGooglePlay,
                code: "PLAY_QUERY_FAILED",
                message: format!("查詢 {label}（{pkg}）失敗：{e}"),
                remediation: "請等待系統套件服務穩定後重試。".into(),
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
                remediation: "請確認使用的是 google_apis_playstore ARM64 系統映像，而非純 AOSP 或僅 Google APIs 映像。".into(),
            });
        }

        let enabled_out = runner
            .run(
                adb,
                &adb_args(serial, &["shell", "pm", "list", "packages", "-e", pkg]),
                timeout,
            )
            .map_err(|e| LifecycleError {
                stage: BootStage::VerifyingGooglePlay,
                code: "PLAY_ENABLED_QUERY_FAILED",
                message: format!("查詢 {label}（{pkg}）啟用狀態失敗：{e}"),
                remediation: "請稍候重試。".into(),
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

/// Launches Google Play Store on the verified managed device and waits until either
/// Play Store (`com.android.vending`) or Google sign-in (`com.google.android.gms` / `gsf.login`)
/// is verified in the foreground. Never inputs credentials or accepts ToS.
pub fn open_play_store_and_verify(
    runner: &dyn CommandRunner,
    adb: &Path,
    serial: &str,
    expected_avd_id: &str,
    timeouts: &LifecycleTimeouts,
) -> Result<String, LifecycleError> {
    verify_managed_target(runner, adb, serial, expected_avd_id, timeouts.command_timeout)?;

    let launch_res = runner
        .run(
            adb,
            &adb_args(
                serial,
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
        })?;
    if !launch_res.success {
        return Err(LifecycleError {
            stage: BootStage::OpeningPlayStore,
            code: "PLAY_LAUNCH_FAILED",
            message: format!("無法開啟 Google Play 商店：{}", launch_res.stderr),
            remediation: "確認 com.android.vending 套件已安裝並處於啟用狀態。".into(),
        });
    }

    let deadline = Instant::now() + timeouts.play_launch_timeout;
    let mut last_focus = String::new();
    loop {
        if let Ok(win_res) = runner.run(
            adb,
            &adb_args(serial, &["shell", "dumpsys", "window"]),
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
            &adb_args(serial, &["shell", "dumpsys", "activity", "activities"]),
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
                remediation: "請在模擬器視窗確認畫面狀態，或點選「開啟 Google Play」重試。".into(),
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

pub fn is_home_ready_focus(focus: &str) -> bool {
    let lower = focus.to_ascii_lowercase();
    !lower.contains("fallbackhome")
        && !lower.contains("null")
        && (lower.contains("launcher")
            || lower.contains("nexuslauncher")
            || lower.contains("home")
            || lower.contains("com.android.vending")
            || lower.contains("com.google.android.gms"))
}

/// End-to-end bootstrap: preflight -> create/reopen isolated AVD -> launch ->
/// verify ADB target -> wait real boot -> wait HOME -> verify Play Store & Play Services ->
/// open Play Store & verify foreground.
#[allow(clippy::too_many_arguments)]
pub fn bootstrap_and_open_play<F>(
    runner: &dyn CommandRunner,
    probe: &RuntimeProbe,
    store: &IsolatedStore,
    profile: &InstanceProfile,
    headless: bool,
    timeouts: &LifecycleTimeouts,
    mut on_stage: F,
) -> Result<ReadyReport, LifecycleError>
where
    F: FnMut(BootStage, &str),
{
    let started_at = Instant::now();
    on_stage(BootStage::Preflight, "檢查 Runtime 元件與隔離裝置設定…");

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
        });
    }

    let adb = probe.adb.as_deref().unwrap();
    let emulator = probe.emulator.as_deref().unwrap();
    let sdk_root = probe.root.as_deref().unwrap();
    let image = probe.preferred_play_image().unwrap();

    profile.validate().map_err(|msg| LifecycleError {
        stage: BootStage::Preflight,
        code: "INVALID_PROFILE",
        message: msg,
        remediation: "請修正裝置配置參數後重試。".into(),
    })?;

    // Check existing lock and recover stale locks safely
    let lock_state = store
        .inspect_and_recover_stale_lock(&profile.id, |pid, id| runner.is_pid_alive(pid, id))
        .map_err(|e| LifecycleError {
            stage: BootStage::Preflight,
            code: "LOCK_INSPECTION_FAILED",
            message: e,
            remediation: "請檢查 MandroiPlayer 資料目錄讀寫權限。".into(),
        })?;

    let mut active_child: Option<Box<dyn ManagedProcess>> = None;
    let (serial, pid, provision) = match lock_state {
        LockInspection::ActiveManaged(lock) => {
            on_stage(
                BootStage::WaitingForAdbTarget,
                &format!("偵測到既有受管實例（{}，PID {}），進行安全重連…", lock.serial, lock.pid),
            );
            (lock.serial, lock.pid, ProvisionOutcome::ReusedExisting)
        }
        LockInspection::NoLock | LockInspection::StaleRecovered { .. } => {
            if let LockInspection::StaleRecovered {
                previous_pid,
                removed_files,
            } = lock_state
            {
                on_stage(
                    BootStage::Preflight,
                    &format!("已自動清理殘留鎖檔（前次 PID {previous_pid}，移除 {removed_files} 筆）。"),
                );
            }

            let provision = store
                .ensure_avd_provisioned(profile, image)
                .map_err(|e| LifecycleError {
                    stage: BootStage::Preflight,
                    code: "AVD_PROVISION_FAILED",
                    message: e,
                    remediation: "確認磁碟空間充足且 MandroiPlayer 資料目錄可寫入。".into(),
                })?;

            on_stage(
                BootStage::LaunchingProcess,
                match provision {
                    ProvisionOutcome::CreatedFresh => "首次建立受管隔離裝置，正在冷啟動模擬器…",
                    ProvisionOutcome::ReusedExisting => "沿用既有受管隔離裝置資料，正在啟動模擬器…",
                },
            );

            let port = allocate_managed_port().map_err(|e| LifecycleError {
                stage: BootStage::LaunchingProcess,
                code: "PORT_ALLOCATION_FAILED",
                message: e,
                remediation: "關閉占用受管埠號的行程後重試。".into(),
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
            })?;

            let proc_handle = runner
                .spawn_emulator(emulator, &emu_args, &envs, &log_path)
                .map_err(|e| LifecycleError {
                    stage: BootStage::LaunchingProcess,
                    code: "EMULATOR_SPAWN_FAILED",
                    message: e,
                    remediation: "確認本機 macOS Hypervisor.framework 可用且 emulator 具備執行權限。".into(),
                })?;

            let spawned_pid = proc_handle.pid();
            let lock = InstanceLock::new(&profile.id, spawned_pid, port);
            store.write_lock(&lock).map_err(|e| LifecycleError {
                stage: BootStage::LaunchingProcess,
                code: "LOCK_WRITE_FAILED",
                message: e,
                remediation: "確認實例目錄可寫入。".into(),
            })?;

            let serial = lock.serial.clone();
            active_child = Some(proc_handle);
            (serial, spawned_pid, provision)
        }
    };

    // Stage 1: Wait for ADB online AND exact managed AVD name verification
    on_stage(
        BootStage::WaitingForAdbTarget,
        &format!("等待 {serial} 上線並驗證 AVD 身分 ({})…", profile.id),
    );
    let adb_deadline = Instant::now() + timeouts.adb_online_timeout;
    loop {
        if let Some(child) = active_child.as_mut() {
            if let Some(exit_status) = child.try_exit_status() {
                let _ = store.clear_lock_and_avd_stale_locks(&profile.id);
                let tail = read_log_tail(&store.log_path(&profile.id).unwrap_or_default(), 8);
                return Err(LifecycleError {
                    stage: BootStage::WaitingForAdbTarget,
                    code: "EMULATOR_EXITED_EARLY",
                    message: format!("模擬器進程提前退出（{exit_status}）。{tail}"),
                    remediation: "請檢查系統映像與硬體加速狀態，或執行安全復原後重試。".into(),
                });
            }
        }
        match verify_managed_target(runner, adb, &serial, &profile.id, timeouts.command_timeout) {
            Ok(()) => break,
            Err(err) if err.code == "TARGET_IDENTITY_MISMATCH" => {
                if let Some(child) = active_child.as_mut() {
                    child.terminate();
                }
                let _ = store.clear_lock_and_avd_stale_locks(&profile.id);
                return Err(err);
            }
            Err(_) => {
                if Instant::now() >= adb_deadline {
                    if let Some(child) = active_child.as_mut() {
                        child.terminate();
                    }
                    let _ = store.clear_lock_and_avd_stale_locks(&profile.id);
                    return Err(LifecycleError {
                        stage: BootStage::WaitingForAdbTarget,
                        code: "ADB_ONLINE_TIMEOUT",
                        message: format!(
                            "逾時（{}s）未能連線至受管裝置 {serial} 並通過身分驗證。",
                            timeouts.adb_online_timeout.as_secs()
                        ),
                        remediation: "請執行「異常安全復原」後重試，並確認本機無防火牆阻擋 localhost ADB 埠。".into(),
                    });
                }
                runner.sleep(timeouts.poll_interval);
            }
        }
    }

    // Stage 2: Wait for real Android boot completion (`sys.boot_completed=1` + package service ready)
    on_stage(
        BootStage::WaitingForBootCompleted,
        "等待 Android 系統完成開機（sys.boot_completed=1）…",
    );
    let boot_deadline = Instant::now() + timeouts.boot_completed_timeout;
    loop {
        if let Some(child) = active_child.as_mut() {
            if let Some(exit_status) = child.try_exit_status() {
                let _ = store.clear_lock_and_avd_stale_locks(&profile.id);
                return Err(LifecycleError {
                    stage: BootStage::WaitingForBootCompleted,
                    code: "EMULATOR_EXITED_DURING_BOOT",
                    message: format!("開機過程中模擬器異常退出（{exit_status}）。"),
                    remediation: "執行安全復原後重試，並確認可用記憶體與磁碟空間足夠。".into(),
                });
            }
        }

        let boot_prop = runner.run(
            adb,
            &adb_args(&serial, &["shell", "getprop", "sys.boot_completed"]),
            timeouts.command_timeout,
        );
        if let Ok(res) = boot_prop {
            if res.success && res.stdout.trim() == "1" {
                let pm_check = runner.run(
                    adb,
                    &adb_args(&serial, &["shell", "pm", "path", "android"]),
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
                    "等待 Android 開機完成逾時（>{}s）。",
                    timeouts.boot_completed_timeout.as_secs()
                ),
                remediation: "首次冷開機較耗時，請先安全關機或復原後再試。".into(),
            });
        }
        runner.sleep(timeouts.poll_interval);
    }

    // Stage 3: Wait for HOME / Launcher ready
    on_stage(
        BootStage::WaitingForHomeReady,
        "等待 Android 主畫面（Launcher）進入可互動狀態…",
    );
    let home_deadline = Instant::now() + timeouts.home_ready_timeout;
    loop {
        if let Ok(win_res) = runner.run(
            adb,
            &adb_args(&serial, &["shell", "dumpsys", "window"]),
            timeouts.command_timeout,
        ) {
            if let Some(focus) = extract_focus_line(&win_res.stdout) {
                if is_home_ready_focus(&focus) {
                    break;
                }
            }
        }
        if Instant::now() >= home_deadline {
            return Err(LifecycleError {
                stage: BootStage::WaitingForHomeReady,
                code: "HOME_READY_TIMEOUT",
                message: format!(
                    "系統已完成開機，但逾時（>{}s）未偵測到 Launcher 主畫面就緒。",
                    timeouts.home_ready_timeout.as_secs()
                ),
                remediation: "請查看模擬器視窗是否停留在系統初始化畫面，或稍後重試。".into(),
            });
        }
        runner.sleep(timeouts.poll_interval);
    }

    // Stage 4: Verify Google Play Store & Google Play Services installed + enabled
    on_stage(
        BootStage::VerifyingGooglePlay,
        "驗證 Google Play 商店與 Google Play 服務可用性…",
    );
    let play = verify_google_play_ready(
        runner,
        adb,
        &serial,
        &profile.id,
        timeouts.command_timeout,
    )?;

    // Read guest display metrics for truthful status display
    let wm_size = runner
        .run(adb, &adb_args(&serial, &["shell", "wm", "size"]), timeouts.command_timeout)
        .map(|r| r.stdout.replace('\n', " / "))
        .unwrap_or_default();
    let wm_density = runner
        .run(adb, &adb_args(&serial, &["shell", "wm", "density"]), timeouts.command_timeout)
        .map(|r| r.stdout.replace('\n', " / "))
        .unwrap_or_default();

    // Stage 5: Open Google Play Store / sign-in UI and verify foreground
    on_stage(
        BootStage::OpeningPlayStore,
        "正在開啟 Google Play 商店登入／主畫面…",
    );
    let foreground_window = open_play_store_and_verify(
        runner,
        adb,
        &serial,
        &profile.id,
        timeouts,
    )?;

    // Detach child handle cleanly so the running VM stays alive after bootstrap returns
    let _ = active_child.take();

    on_stage(
        BootStage::Ready,
        &format!("受管裝置 {serial} 已就緒，Google Play 商店已開啟。"),
    );

    Ok(ReadyReport {
        avd_id: profile.id.clone(),
        serial,
        pid,
        runtime_origin: probe.origin.clone(),
        api_dir: image.api_dir.clone(),
        provision,
        boot_elapsed_ms: started_at.elapsed().as_millis(),
        wm_size,
        wm_density,
        play,
        foreground_window,
    })
}

/// Safely shuts down ONLY the verified managed isolated instance.
/// Never kills shared `adb` server or unverified/external emulators.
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
    })?;

    let lock = match store.read_lock(avd_id) {
        Ok(Some(l)) => l,
        Ok(None) => return Ok("目前沒有執行中的受管隔離裝置。".into()),
        Err(e) => {
            return Err(LifecycleError {
                stage: BootStage::Stopping,
                code: "LOCK_READ_FAILED",
                message: e,
                remediation: "請改用「異常安全復原」清理損毀鎖檔。".into(),
            })
        }
    };

    if let Some(adb) = probe.adb.as_deref() {
        match verify_managed_target(runner, adb, &lock.serial, avd_id, timeouts.command_timeout) {
            Ok(()) => {
                let _ = runner.run(
                    adb,
                    &adb_args(&lock.serial, &["emu", "kill"]),
                    timeouts.command_timeout,
                );
            }
            Err(err) if err.code == "TARGET_IDENTITY_MISMATCH" => {
                return Err(err);
            }
            Err(_) => {
                // Target may already be offline/dead; fall through to PID verification below
            }
        }
    }

    let deadline = Instant::now() + timeouts.shutdown_timeout;
    while runner.is_pid_alive(lock.pid, avd_id) {
        if Instant::now() >= deadline {
            // Escalate SIGTERM strictly to the verified managed PID
            runner.kill_pid(lock.pid);
            runner.sleep(Duration::from_millis(500));
            break;
        }
        runner.sleep(timeouts.poll_interval);
    }

    if runner.is_pid_alive(lock.pid, avd_id) {
        return Err(LifecycleError {
            stage: BootStage::Stopping,
            code: "SHUTDOWN_TIMEOUT",
            message: format!("等待受管模擬器（PID {}）退出逾時。", lock.pid),
            remediation: "請稍後再點選「安全關機」或「異常安全復原」。".into(),
        });
    }

    let removed = store
        .clear_lock_and_avd_stale_locks(avd_id)
        .unwrap_or(0);
    Ok(format!(
        "已安全關閉受管隔離裝置 {}（{}，清理 {} 筆鎖檔），未影響其他裝置。",
        avd_id, lock.serial, removed
    ))
}

/// Safely recovers stale locks or stuck managed state without deleting userdata
/// and without affecting any non-managed VM or device.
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
    })?;

    match store.inspect_and_recover_stale_lock(avd_id, |pid, id| runner.is_pid_alive(pid, id)) {
        Ok(LockInspection::NoLock) => {
            let removed = store.clear_lock_and_avd_stale_locks(avd_id).unwrap_or(0);
            Ok(format!(
                "安全復原完成：目前無殘留進程（清理隔離目錄內 {removed} 筆鎖檔），使用者資料已保留。"
            ))
        }
        Ok(LockInspection::StaleRecovered {
            previous_pid,
            removed_files,
        }) => Ok(format!(
            "安全復原完成：已清理失效鎖檔（前次 PID {previous_pid}，移除 {removed_files} 筆），使用者資料已保留。"
        )),
        Ok(LockInspection::ActiveManaged(_)) => {
            safe_shutdown(runner, probe, store, avd_id, timeouts)
        }
        Err(_) => {
            // Corrupted lock file: remove strictly inside isolated store
            let removed = store
                .clear_lock_and_avd_stale_locks(avd_id)
                .map_err(|e| LifecycleError {
                    stage: BootStage::Preflight,
                    code: "RECOVERY_FAILED",
                    message: e,
                    remediation: "請檢查 MandroiPlayer 資料目錄權限。".into(),
                })?;
            Ok(format!(
                "安全復原完成：已移除損毀的受管鎖檔（{removed} 筆），使用者資料已保留。"
            ))
        }
    }
}

fn read_log_tail(path: &Path, max_lines: usize) -> String {
    let Ok(text) = std::fs::read_to_string(path) else {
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
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct FakeProc {
        pid: u32,
        early_exit: Option<String>,
        terminated: Arc<Mutex<bool>>,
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
        }
    }

    #[derive(Clone)]
    struct MockRunner {
        /// Map of joined args -> queue of responses (last response repeats if queue len == 1)
        responses: Arc<Mutex<HashMap<String, VecDeque<CmdResult>>>>,
        calls: Arc<Mutex<Vec<String>>>,
        alive_pids: Arc<Mutex<Vec<(u32, String)>>>,
        early_exit: Option<String>,
        spawned_pid: u32,
    }

    impl MockRunner {
        fn new() -> Self {
            Self {
                responses: Arc::new(Mutex::new(HashMap::new())),
                calls: Arc::new(Mutex::new(Vec::new())),
                alive_pids: Arc::new(Mutex::new(Vec::new())),
                early_exit: None,
                spawned_pid: 55123,
            }
        }

        fn set_resp(&self, args_key: &str, stdout: &str) {
            let mut map = self.responses.lock().unwrap();
            let entry = map.entry(args_key.to_owned()).or_default();
            entry.push_back(CmdResult {
                success: true,
                stdout: stdout.to_owned(),
                stderr: String::new(),
            });
        }

        fn set_err(&self, args_key: &str, stderr: &str) {
            let mut map = self.responses.lock().unwrap();
            let entry = map.entry(args_key.to_owned()).or_default();
            entry.push_back(CmdResult {
                success: false,
                stdout: String::new(),
                stderr: stderr.to_owned(),
            });
        }

        fn recorded_calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl CommandRunner for MockRunner {
        fn run(&self, _program: &Path, args: &[String], _timeout: Duration) -> Result<CmdResult, String> {
            let key = args.join(" ");
            self.calls.lock().unwrap().push(key.clone());

            // Simulate emu kill stopping the managed PID
            if args.len() >= 4 && args[2] == "emu" && args[3] == "kill" {
                self.alive_pids.lock().unwrap().clear();
            }

            let mut map = self.responses.lock().unwrap();
            if let Some(q) = map.get_mut(&key) {
                if q.len() > 1 {
                    return Ok(q.pop_front().unwrap());
                } else if let Some(last) = q.front() {
                    return Ok(last.clone());
                }
            }
            // Fallback wildcard match replacing emulator-<port> with emulator-PORT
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
            self.calls
                .lock()
                .unwrap()
                .push(format!("SPAWN {}", args.join(" ")));
            let avd_id = args
                .windows(2)
                .find(|w| w[0] == "-avd")
                .map(|w| w[1].clone())
                .unwrap_or_default();
            let port = args
                .windows(2)
                .find(|w| w[0] == "-port")
                .map(|w| w[1].clone())
                .unwrap_or_else(|| "5620".into());

            // Populate dynamic `devices -l` response if placeholder `PORT` was used
            let mut map = self.responses.lock().unwrap();
            if let Some(q) = map.get_mut("devices -l") {
                for item in q.iter_mut() {
                    item.stdout = item.stdout.replace("emulator-PORT", &format!("emulator-{port}"));
                }
            }
            if self.early_exit.is_none() {
                self.alive_pids
                    .lock()
                    .unwrap()
                    .push((self.spawned_pid, avd_id));
            }
            Ok(Box::new(FakeProc {
                pid: self.spawned_pid,
                early_exit: self.early_exit.clone(),
                terminated: Arc::new(Mutex::new(false)),
            }))
        }

        fn is_pid_alive(&self, pid: u32, avd_id: &str) -> bool {
            self.alive_pids
                .lock()
                .unwrap()
                .iter()
                .any(|(p, id)| *p == pid && id == avd_id)
        }

        fn kill_pid(&self, pid: u32) {
            self.alive_pids.lock().unwrap().retain(|(p, _)| *p != pid);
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
        std::fs::create_dir_all(&dir).unwrap();
        let store = IsolatedStore::resolve(Some(dir.clone())).unwrap();
        (dir, store)
    }

    fn seed_happy_mock(mock: &MockRunner) {
        // Coexistence with an unrelated private emulator-5554 and physical USB phone!
        mock.set_resp(
            "devices -l",
            "List of devices attached\nemulator-5554 device model:PrivatePhone\nR58M9999 device model:PhysicalPhone\nemulator-PORT device model:MandroiPlayer\n",
        );
        mock.set_resp(
            "-s emulator-PORT emu avd name",
            &format!("{DEFAULT_INSTANCE_ID}\nOK"),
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
    fn happy_path_first_create_coexists_safely_with_other_devices_and_shuts_down() {
        let (dir, store) = temp_store("happy");
        let mock = MockRunner::new();
        seed_happy_mock(&mock);
        let probe = fake_bootable_probe();
        let profile = InstanceProfile::default();
        let mut stages = Vec::new();

        let report = bootstrap_and_open_play(
            &mock,
            &probe,
            &store,
            &profile,
            false,
            &fast_timeouts(),
            |s, _| stages.push(s),
        )
        .unwrap();

        assert_eq!(report.provision, ProvisionOutcome::CreatedFresh);
        assert!(report.play.play_store_enabled);
        assert!(report.play.play_services_enabled);
        assert!(report.foreground_window.contains("com.android.vending"));
        assert!(stages.contains(&BootStage::VerifyingGooglePlay));
        assert!(stages.contains(&BootStage::OpeningPlayStore));
        assert_eq!(*stages.last().unwrap(), BootStage::Ready);

        // Verify ZERO commands ever targeted private emulator-5554 or physical device R58M9999
        let calls = mock.recorded_calls();
        assert!(!calls.iter().any(|c| c.contains("emulator-5554")), "{calls:?}");
        assert!(!calls.iter().any(|c| c.contains("R58M9999")), "{calls:?}");

        // Safe shutdown targets only our managed instance
        let msg = safe_shutdown(&mock, &probe, &store, &profile.id, &fast_timeouts()).unwrap();
        assert!(msg.contains("已安全關閉"));
        assert!(!store.lock_path(&profile.id).unwrap().exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_target_identity_mismatch_and_refuses_shutdown_of_foreign_emulator() {
        let (dir, store) = temp_store("mismatch");
        let mock = MockRunner::new();
        mock.set_resp(
            "devices -l",
            "List of devices attached\nemulator-5620 device model:OtherAVD\n",
        );
        mock.set_resp("-s emulator-5620 emu avd name", "Medium_Phone_API_37.0\nOK");

        let probe = fake_bootable_probe();
        let err = verify_managed_target(
            &mock,
            probe.adb.as_deref().unwrap(),
            "emulator-5620",
            DEFAULT_INSTANCE_ID,
            Duration::from_secs(1),
        )
        .unwrap_err();
        assert_eq!(err.code, "TARGET_IDENTITY_MISMATCH");

        // Even if a lock points to 5620, safe_shutdown must refuse to send emu kill
        store
            .write_lock(&InstanceLock::new(DEFAULT_INSTANCE_ID, 7777, 5620))
            .unwrap();
        let shut_err = safe_shutdown(&mock, &probe, &store, DEFAULT_INSTANCE_ID, &fast_timeouts())
            .unwrap_err();
        assert_eq!(shut_err.code, "TARGET_IDENTITY_MISMATCH");
        assert!(!mock.recorded_calls().iter().any(|c| c.contains("emu kill")));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_missing_play_store_and_missing_play_services() {
        let mock = MockRunner::new();
        mock.set_resp(
            "devices -l",
            "List of devices attached\nemulator-5620 device model:AOSP\n",
        );
        mock.set_resp(
            "-s emulator-5620 emu avd name",
            &format!("{DEFAULT_INSTANCE_ID}\nOK"),
        );
        mock.set_err("-s emulator-5620 shell pm path com.android.vending", "");

        let probe = fake_bootable_probe();
        let err = verify_google_play_ready(
            &mock,
            probe.adb.as_deref().unwrap(),
            "emulator-5620",
            DEFAULT_INSTANCE_ID,
            Duration::from_secs(1),
        )
        .unwrap_err();
        assert_eq!(err.code, "PLAY_COMPONENT_MISSING");
        assert!(err.message.contains("com.android.vending"));

        // Now Play Store exists & enabled, but GMS is disabled
        let mock2 = MockRunner::new();
        mock2.set_resp(
            "devices -l",
            "List of devices attached\nemulator-5620 device model:AOSP\n",
        );
        mock2.set_resp(
            "-s emulator-5620 emu avd name",
            &format!("{DEFAULT_INSTANCE_ID}\nOK"),
        );
        mock2.set_resp(
            "-s emulator-5620 shell pm path com.android.vending",
            "package:/product/priv-app/Phonesky/Phonesky.apk",
        );
        mock2.set_resp(
            "-s emulator-5620 shell pm list packages -e com.android.vending",
            "package:com.android.vending",
        );
        mock2.set_resp(
            "-s emulator-5620 shell pm path com.google.android.gms",
            "package:/product/priv-app/GmsCore/GmsCore.apk",
        );
        mock2.set_resp(
            "-s emulator-5620 shell pm list packages -e com.google.android.gms",
            "",
        );

        let err2 = verify_google_play_ready(
            &mock2,
            probe.adb.as_deref().unwrap(),
            "emulator-5620",
            DEFAULT_INSTANCE_ID,
            Duration::from_secs(1),
        )
        .unwrap_err();
        assert_eq!(err2.code, "PLAY_COMPONENT_DISABLED");
        assert!(err2.message.contains("com.google.android.gms"));
    }

    #[test]
    fn reports_boot_timeout_and_missing_runtime_clearly() {
        let (dir, store) = temp_store("timeout");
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
        assert_eq!(err.stage, BootStage::Preflight);
        assert_eq!(err.code, "RUNTIME_NOT_READY");

        // Now bootable probe, ADB online, but sys.boot_completed stays 0 -> BOOT_COMPLETED_TIMEOUT
        let mock_timeout = MockRunner::new();
        mock_timeout.set_resp(
            "devices -l",
            "List of devices attached\nemulator-PORT device model:MandroiPlayer\n",
        );
        mock_timeout.set_resp(
            "-s emulator-PORT emu avd name",
            &format!("{DEFAULT_INSTANCE_ID}\nOK"),
        );
        mock_timeout.set_resp("-s emulator-PORT shell getprop sys.boot_completed", "0");

        let err_to = bootstrap_and_open_play(
            &mock_timeout,
            &fake_bootable_probe(),
            &store,
            &InstanceProfile::default(),
            true,
            &fast_timeouts(),
            |_, _| {},
        )
        .unwrap_err();
        assert_eq!(err_to.stage, BootStage::WaitingForBootCompleted);
        assert_eq!(err_to.code, "BOOT_COMPLETED_TIMEOUT");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_early_emulator_exit_and_cleans_up_lock() {
        let (dir, store) = temp_store("early-exit");
        let mut mock = MockRunner::new();
        mock.early_exit = Some("exit status: 1".into());
        let err = bootstrap_and_open_play(
            &mock,
            &fake_bootable_probe(),
            &store,
            &InstanceProfile::default(),
            true,
            &fast_timeouts(),
            |_, _| {},
        )
        .unwrap_err();
        assert_eq!(err.code, "EMULATOR_EXITED_EARLY");
        assert!(!store.lock_path(DEFAULT_INSTANCE_ID).unwrap().exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn safe_recover_handles_stale_lock_without_affecting_other_devices() {
        let (dir, store) = temp_store("recover");
        store
            .write_lock(&InstanceLock::new(DEFAULT_INSTANCE_ID, 88888, 5624))
            .unwrap();
        let mock = MockRunner::new();
        let msg = safe_recover(
            &mock,
            &fake_bootable_probe(),
            &store,
            DEFAULT_INSTANCE_ID,
            &fast_timeouts(),
        )
        .unwrap();
        assert!(msg.contains("已清理失效鎖檔"));
        assert!(!store.lock_path(DEFAULT_INSTANCE_ID).unwrap().exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reopen_preserves_existing_avd_and_detects_play_foreground_timeout() {
        let (dir, store) = temp_store("reopen-play-timeout");
        let probe = fake_bootable_probe();
        let profile = InstanceProfile::default();
        store
            .ensure_avd_provisioned(&profile, probe.preferred_play_image().unwrap())
            .unwrap();
        let userdata = store.avd_dir(&profile.id).unwrap().join("userdata-qemu.img");
        std::fs::write(&userdata, b"existing-userdata").unwrap();

        // Reopen happy path
        let mock = MockRunner::new();
        seed_happy_mock(&mock);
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
        assert_eq!(report.provision, ProvisionOutcome::ReusedExisting);
        assert_eq!(std::fs::read(&userdata).unwrap(), b"existing-userdata");
        let _ = safe_shutdown(&mock, &probe, &store, &profile.id, &fast_timeouts()).unwrap();

        // Play foreground timeout failure scenario
        let mock_stuck = MockRunner::new();
        mock_stuck.set_resp(
            "devices -l",
            "List of devices attached\nemulator-PORT device model:MandroiPlayer\n",
        );
        mock_stuck.set_resp(
            "-s emulator-PORT emu avd name",
            &format!("{DEFAULT_INSTANCE_ID}\nOK"),
        );
        mock_stuck.set_resp("-s emulator-PORT shell getprop sys.boot_completed", "1");
        mock_stuck.set_resp(
            "-s emulator-PORT shell pm path android",
            "package:/system/framework/framework-res.apk",
        );
        // Window stays on launcher forever even after monkey launches vending
        mock_stuck.set_resp(
            "-s emulator-PORT shell dumpsys window",
            "  mCurrentFocus=Window{123 u0 com.google.android.apps.nexuslauncher/com.google.android.apps.nexuslauncher.NexusLauncherActivity}",
        );
        mock_stuck.set_resp(
            "-s emulator-PORT shell dumpsys activity activities",
            "  topResumedActivity=ActivityRecord{launcher}",
        );
        mock_stuck.set_resp(
            "-s emulator-PORT shell pm path com.android.vending",
            "package:/product/priv-app/Phonesky/Phonesky.apk",
        );
        mock_stuck.set_resp(
            "-s emulator-PORT shell pm list packages -e com.android.vending",
            "package:com.android.vending",
        );
        mock_stuck.set_resp(
            "-s emulator-PORT shell pm path com.google.android.gms",
            "package:/product/priv-app/PrebuiltGmsCore/PrebuiltGmsCore.apk",
        );
        mock_stuck.set_resp(
            "-s emulator-PORT shell pm list packages -e com.google.android.gms",
            "package:com.google.android.gms",
        );
        mock_stuck.set_resp("-s emulator-PORT shell wm size", "Physical size: 1920x1080");
        mock_stuck.set_resp("-s emulator-PORT shell wm density", "Physical density: 270");
        mock_stuck.set_resp(
            "-s emulator-PORT shell monkey -p com.android.vending -c android.intent.category.LAUNCHER 1",
            "Events injected: 1",
        );

        let err = bootstrap_and_open_play(
            &mock_stuck,
            &probe,
            &store,
            &profile,
            true,
            &fast_timeouts(),
            |_, _| {},
        )
        .unwrap_err();
        assert_eq!(err.stage, BootStage::OpeningPlayStore);
        assert_eq!(err.code, "PLAY_FOREGROUND_TIMEOUT");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
