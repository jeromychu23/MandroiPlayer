//! MandroiPlayer native macOS desktop app + CLI lifecycle probe harness.
//!
//! Architecture:
//! - `runtime`: Finder-safe runtime / local dev SDK discovery (no shell PATH dependency)
//! - `instance`: Dedicated isolated `ANDROID_AVD_HOME`, anti-symlink checks, atomic mutex, 4D locks, pinned images
//! - `lifecycle`: 4D target verification, concurrent pipe draining, safe reconnect, verified advanced controls
//! - `engine`: Preserved legacy SDK controller & unit tests for regression compatibility

#[allow(dead_code)]
mod engine;
mod ime;
mod ime_transport;
mod native_ime;
mod instance;
mod lifecycle;
mod runtime;
mod setup;
mod storage;

use eframe::egui::*;
use ime::{GuestImeAction, HostImeEvent, ImeSessionStateMachine};
use instance::{
    DisplayPreset, InstanceLock, InstanceProfile, IsolatedStore, ProvisionOutcome, DISPLAY_PRESETS,
};
use lifecycle::{
    apply_managed_display, bootstrap_and_open_play, deliver_managed_ime_action,
    ensure_managed_ime_ready, install_managed_apk, open_play_store_and_verify,
    probe_live_instance_state, reset_managed_display, safe_recover, safe_shutdown,
    send_managed_key, toggle_managed_fullscreen, BootStage, LifecycleTimeouts, LiveInstanceState,
    ReadyReport, ScopedSystemRunner,
};
use runtime::{DiagnosticSeverity, RuntimeMode, RuntimeOrigin, RuntimeProbe};
use setup::{
    run_first_run_setup, CurlDownloader, SetupProgressEvent, SetupResult, SetupSources,
    OFFICIAL_TERMS_URL, REQUIRED_LICENSE_DISCLOSURES,
};
use storage::{
    avd_sparse_disk_usage_bytes, expand_managed_storage, format_bytes_gib, host_disk_free_bytes,
    StorageResizeTools, SystemResizeTools, DEFAULT_DISK_DATA_GIB,
    SIDE_BY_SIDE_NON_INHERITANCE_NOTICE, STORAGE_PRESETS_GIB,
};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const APP_NAME: &str = "MandroiPlayer";
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const BUILD_GIT_SHA: &str = env!("MANDROIPLAYER_GIT_SHA");
const BUILD_GIT_SHORT: &str = env!("MANDROIPLAYER_GIT_SHORT");
const BUILD_GIT_DIRTY: &str = env!("MANDROIPLAYER_GIT_DIRTY");
const BUILD_CHANNEL: &str = env!("MANDROIPLAYER_BUILD_CHANNEL");

const MINT: Color32 = Color32::from_rgb(111, 234, 199);
const INK: Color32 = Color32::from_rgb(17, 23, 34);
const CARD_BG: Color32 = Color32::from_rgb(28, 36, 50);
const SUBTLE: Color32 = Color32::from_rgb(168, 179, 196);
const WARN_AMBER: Color32 = Color32::from_rgb(245, 196, 81);
const ERR_RED: Color32 = Color32::from_rgb(242, 116, 116);

#[derive(Clone, Debug)]
struct LiveProgress {
    stage: BootStage,
    detail: String,
    logs: Vec<String>,
}

enum JobOutcome {
    Probed(LiveInstanceState),
    Booted(ReadyReport, Option<InstanceLock>),
    SetupCompleted(SetupResult),
    ActionMessage(String),
    Stopped(String),
    Recovered(String),
    Failed { message: String, vm_still_running: bool },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ApkPickerOutcome {
    Selected(PathBuf),
    Cancelled,
    Failed(String),
}

fn classify_apk_picker_output(
    success: bool,
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> ApkPickerOutcome {
    if success {
        let trimmed = stdout.trim();
        if trimmed.is_empty() {
            ApkPickerOutcome::Failed("檔案選取器未回傳有效的 APK 路徑。".into())
        } else {
            ApkPickerOutcome::Selected(PathBuf::from(trimmed))
        }
    } else {
        let lower = stderr.to_ascii_lowercase();
        if stderr.contains("(-128)")
            || lower.contains("user canceled")
            || lower.contains("user cancelled")
        {
            ApkPickerOutcome::Cancelled
        } else {
            let detail = stderr.trim();
            ApkPickerOutcome::Failed(format!(
                "檔案選取器執行失敗（exit={:?}）：{}",
                exit_code,
                if detail.is_empty() {
                    "未回傳錯誤詳情"
                } else {
                    detail
                }
            ))
        }
    }
}

fn live_state_badge(stage: BootStage, live_state: &LiveInstanceState) -> (Color32, String) {
    match live_state {
        LiveInstanceState::Checking => (WARN_AMBER, "● 檢查中".into()),
        LiveInstanceState::RunningNotReady { .. } => (WARN_AMBER, "● 已在運行（未就緒）".into()),
        LiveInstanceState::Operational { .. } => (MINT, "● 可操作".into()),
        LiveInstanceState::PlayStoreForeground { .. } => (MINT, "● Play 在前景".into()),
        LiveInstanceState::StaleDead { .. } => (WARN_AMBER, "● 殘留失效鎖檔".into()),
        LiveInstanceState::Error { .. } => (ERR_RED, "● 狀態異常".into()),
        LiveInstanceState::Stopped => {
            let col = match stage {
                BootStage::Ready => MINT,
                BootStage::Failed => ERR_RED,
                BootStage::Stopped => SUBTLE,
                _ => WARN_AMBER,
            };
            (col, format!("● {}", stage.label()))
        }
    }
}

struct MandroiPlayerApp {
    probe: RuntimeProbe,
    store: Result<IsolatedStore, String>,
    profile: InstanceProfile,
    stage: BootStage,
    live_state: LiveInstanceState,
    active_lock: Option<InstanceLock>,
    active_report: Option<ReadyReport>,
    status_msg: String,
    error_msg: Option<String>,
    show_advanced: bool,
    // Restored legacy advanced display inputs (applied ONLY to verified managed VM)
    custom_width: u32,
    custom_height: u32,
    custom_landscape: bool,
    // Public GitHub candidate First-Run Runtime Setup (strictly user-consented)
    setup_terms_accepted: bool,
    setup_running: bool,
    setup_cancel: Arc<AtomicBool>,
    setup_progress: Arc<Mutex<Option<SetupProgressEvent>>>,
    // Managed instance selector & storage expansion / side-by-side 64 GiB creation
    managed_instances: Vec<String>,
    storage_target_gib: u32,
    host_free_bytes: Option<u64>,
    avd_sparse_bytes: u64,
    // Transitional in-app macOS Zhuyin IME bridge (zero clipboard, zero global hook, zero text logs)
    ime_sm: ImeSessionStateMachine,
    ime_bridge_active: bool,
    ime_draft_input: String,
    progress: Arc<Mutex<LiveProgress>>,
    job: Option<thread::JoinHandle<JobOutcome>>,
    shot: Option<String>,
    shot_requested: bool,
    shot_started_at: Instant,
    frames: u32,
}

impl MandroiPlayerApp {
    fn new(shot: Option<String>) -> Self {
        let probe = RuntimeProbe::detect();
        let store = IsolatedStore::resolve(None);
        let profile = match &store {
            Ok(s) => s
                .load_profile_for(instance::DEFAULT_INSTANCE_ID)
                .unwrap_or_default(),
            Err(_) => InstanceProfile::default(),
        };

        let managed_instances = match &store {
            Ok(s) => s.list_managed_instances(),
            Err(_) => vec![instance::DEFAULT_INSTANCE_ID.into()],
        };
        let host_free_bytes = store
            .as_ref()
            .ok()
            .and_then(|s| host_disk_free_bytes(&s.data_root).ok());
        let avd_sparse_bytes = store
            .as_ref()
            .ok()
            .and_then(|s| s.avd_dir(&profile.id).ok())
            .map(|d| avd_sparse_disk_usage_bytes(&d))
            .unwrap_or(0);
        let storage_target_gib = profile.disk_data_gib.max(DEFAULT_DISK_DATA_GIB);

        let custom_width = profile.width;
        let custom_height = profile.height;

        let mut app = Self {
            probe,
            store,
            profile,
            stage: BootStage::Stopped,
            live_state: LiveInstanceState::Stopped,
            active_lock: None,
            active_report: None,
            status_msg: String::new(),
            error_msg: None,
            show_advanced: false,
            custom_width,
            custom_height,
            custom_landscape: true,
            setup_terms_accepted: false,
            setup_running: false,
            setup_cancel: Arc::new(AtomicBool::new(false)),
            setup_progress: Arc::new(Mutex::new(None)),
            managed_instances,
            storage_target_gib,
            host_free_bytes,
            avd_sparse_bytes,
            ime_sm: ImeSessionStateMachine::default(),
            ime_bridge_active: false,
            ime_draft_input: String::new(),
            progress: Arc::new(Mutex::new(LiveProgress {
                stage: BootStage::Stopped,
                detail: String::new(),
                logs: Vec::new(),
            })),
            job: None,
            shot,
            shot_requested: false,
            shot_started_at: Instant::now(),
            frames: 0,
        };
        app.sync_live_state_async();
        app
    }

    fn is_vm_running(&self) -> bool {
        matches!(
            self.live_state,
            LiveInstanceState::RunningNotReady { .. }
                | LiveInstanceState::Operational { .. }
                | LiveInstanceState::PlayStoreForeground { .. }
        )
    }

    fn is_vm_operational(&self) -> bool {
        matches!(
            self.live_state,
            LiveInstanceState::Operational { .. } | LiveInstanceState::PlayStoreForeground { .. }
        )
    }

    /// Reconciles GUI state asynchronously against actual ADB endpoint, boot completion,
    /// and foreground state. NEVER claims Ready from lock + PID alone!
    fn sync_live_state_async(&mut self) {
        self.probe = RuntimeProbe::detect();
        let Ok(store) = self.store.clone() else {
            self.live_state = LiveInstanceState::Stopped;
            self.active_lock = None;
            return;
        };
        let has_lock_file = store
            .lock_path(&self.profile.id)
            .map(|p| p.exists())
            .unwrap_or(false);
        if !has_lock_file {
            self.live_state = LiveInstanceState::Stopped;
            self.active_lock = None;
            self.active_report = None;
            if self.stage != BootStage::Failed {
                self.stage = BootStage::Stopped;
            }
            if self.status_msg.is_empty() {
                self.status_msg = if self.probe.is_bootable() {
                    "環境就緒，按「啟動並開啟 Google Play」即可建立或重開受管隔離 Android。".into()
                } else {
                    "偵測到缺少必要元件，請先確認下方診斷項目。".into()
                };
            }
            return;
        }

        // Lock exists: immediately show Checking and probe real state asynchronously!
        self.live_state = LiveInstanceState::Checking;
        self.stage = BootStage::WaitingForAdbTarget;
        self.status_msg = "檢查中：正在異步核對受管裝置端點、開機完成狀態與前景畫面…".into();
        let probe = self.probe.clone();
        let avd_id = self.profile.id.clone();
        let adb_port = IsolatedStore::resolve_adb_server_port(
            None,
            probe.runtime_mode == RuntimeMode::BundledStandalone,
        );
        self.job = Some(thread::spawn(move || {
            let runner = ScopedSystemRunner::for_runtime(&store, &probe, adb_port);
            let state = probe_live_instance_state(
                &runner,
                &probe,
                &store,
                &avd_id,
                Duration::from_secs(5),
            );
            JobOutcome::Probed(state)
        }));
    }

    fn apply_probed_state(&mut self, state: LiveInstanceState) {
        match &state {
            LiveInstanceState::Stopped => {
                self.active_lock = None;
                self.active_report = None;
                self.stage = BootStage::Stopped;
                self.status_msg = if self.probe.is_bootable() {
                    "環境就緒，按「啟動並開啟 Google Play」即可建立或重開受管隔離 Android。".into()
                } else {
                    "偵測到缺少必要元件，請先確認下方診斷項目。".into()
                };
            }
            LiveInstanceState::Checking => {
                self.stage = BootStage::WaitingForAdbTarget;
            }
            LiveInstanceState::RunningNotReady { lock, reason } => {
                self.active_lock = Some(lock.clone());
                self.stage = BootStage::WaitingForBootCompleted;
                self.status_msg = format!(
                    "受管裝置（{}，PID {}）{reason}；未就緒前不標示可操作，但可隨時安全關機。",
                    lock.serial, lock.pid
                );
            }
            LiveInstanceState::Operational { lock, foreground } => {
                self.active_lock = Some(lock.clone());
                self.stage = BootStage::Ready;
                self.status_msg = format!(
                    "受管裝置（{}，PID {}）已可操作，保留目前前景（{foreground}），不會切走執行中遊戲。",
                    lock.serial, lock.pid
                );
            }
            LiveInstanceState::PlayStoreForeground { lock, foreground } => {
                self.active_lock = Some(lock.clone());
                self.stage = BootStage::Ready;
                self.status_msg = format!(
                    "受管裝置（{}，PID {}）已就緒且 Google Play 商店在前景（{foreground}）。",
                    lock.serial, lock.pid
                );
            }
            LiveInstanceState::StaleDead { lock } => {
                self.active_lock = None;
                self.active_report = None;
                self.stage = BootStage::Stopped;
                self.status_msg = format!(
                    "偵測到前次受管行程（PID {}）已確認退出之殘留鎖檔，可點選「異常安全復原」或直接啟動清理。",
                    lock.pid
                );
            }
            LiveInstanceState::Error { code, message } => {
                self.active_lock = None;
                self.active_report = None;
                self.stage = BootStage::Failed;
                self.error_msg = Some(format!("[{code}] {message}"));
            }
        }
        self.live_state = state;
    }

    fn refresh_env(&mut self) {
        self.error_msg = None;
        self.status_msg.clear();
        self.sync_live_state_async();
        if self.error_msg.is_none()
            && self.live_state == LiveInstanceState::Stopped
            && self.active_lock.is_none()
        {
            self.status_msg = "已完成環境與隔離裝置狀態重新偵測。".into();
        }
    }

    fn start_bootstrap(&mut self) {
        let Ok(store) = self.store.clone() else {
            self.error_msg = self.store.clone().err();
            return;
        };
        let probe = self.probe.clone();
        let profile = self.profile.clone();
        let progress = Arc::clone(&self.progress);
        {
            let mut p = progress.lock().unwrap();
            p.stage = BootStage::Preflight;
            p.detail = "準備啟動或安全重連受管隔離 Android…".into();
            p.logs.clear();
            p.logs.push("開始執行受管啟動與 Google Play 就緒驗證流程".into());
        }
        self.stage = BootStage::Preflight;
        self.error_msg = None;
        self.status_msg = "正在背景執行受管啟動流程…".into();

        let adb_port = IsolatedStore::resolve_adb_server_port(
            None,
            probe.runtime_mode == RuntimeMode::BundledStandalone,
        );
        self.job = Some(thread::spawn(move || {
            let runner = ScopedSystemRunner::for_runtime(&store, &probe, adb_port);
            let timeouts = LifecycleTimeouts::default();
            let res = bootstrap_and_open_play(
                &runner,
                &probe,
                &store,
                &profile,
                false,
                &timeouts,
                |st, msg| {
                    let mut p = progress.lock().unwrap();
                    p.stage = st;
                    p.detail = msg.to_owned();
                    p.logs.push(format!("[{}] {}", st.label(), msg));
                    if p.logs.len() > 24 {
                        p.logs.remove(0);
                    }
                },
            );
            match res {
                Ok(report) => {
                    let lock = store.read_lock(&report.avd_id).ok().flatten();
                    JobOutcome::Booted(report, lock)
                }
                Err(err) => JobOutcome::Failed {
                    message: err.to_string(),
                    vm_still_running: err.vm_still_running,
                },
            }
        }));
    }

    fn run_verified_action(
        &mut self,
        status_label: &str,
        f: impl FnOnce(&ScopedSystemRunner, PathBuf, IsolatedStore, InstanceLock) -> Result<String, lifecycle::LifecycleError>
            + Send
            + 'static,
    ) {
        let Ok(store) = self.store.clone() else {
            self.error_msg = self.store.clone().err();
            return;
        };
        let Some(lock) = self.active_lock.clone() else {
            self.error_msg = Some("目前沒有已驗明身分的執行中受管裝置。".into());
            return;
        };
        let Some(adb) = self.probe.adb.clone() else {
            self.error_msg = Some("找不到 ADB 執行檔。".into());
            return;
        };
        let probe = self.probe.clone();
        let adb_port = IsolatedStore::resolve_adb_server_port(
            None,
            probe.runtime_mode == RuntimeMode::BundledStandalone,
        );
        self.error_msg = None;
        self.status_msg = status_label.to_owned();
        self.job = Some(thread::spawn(move || {
            let runner = ScopedSystemRunner::for_runtime(&store, &probe, adb_port);
            match f(&runner, adb, store, lock) {
                Ok(msg) => JobOutcome::ActionMessage(msg),
                Err(err) => JobOutcome::Failed {
                    message: err.to_string(),
                    vm_still_running: err.vm_still_running,
                },
            }
        }));
    }

    fn start_open_play(&mut self) {
        self.run_verified_action("正在開啟 Google Play 商店…", |runner, adb, store, lock| {
            let timeouts = LifecycleTimeouts::default();
            open_play_store_and_verify(runner, &adb, &store, &lock, &timeouts)
                .map(|focus| format!("已驗證前景視窗：{focus}"))
        });
    }

    fn start_apply_custom_display(&mut self) {
        let (w, h, landscape) = (self.custom_width, self.custom_height, self.custom_landscape);
        self.run_verified_action("正在套用顯示設定至受管裝置…", move |runner, adb, store, lock| {
            apply_managed_display(
                runner,
                &adb,
                &store,
                &lock,
                w,
                h,
                landscape,
                LifecycleTimeouts::default().command_timeout,
            )
        });
    }

    fn start_reset_display(&mut self) {
        self.run_verified_action("正在還原受管裝置原始顯示設定…", |runner, adb, store, lock| {
            reset_managed_display(
                runner,
                &adb,
                &store,
                &lock,
                LifecycleTimeouts::default().command_timeout,
            )
        });
    }

    fn start_install_apk(&mut self) {
        self.run_verified_action("等待選取 APK 並安裝至受管裝置…", |runner, adb, store, lock| {
            let o = Command::new("/usr/bin/osascript")
                .args(["-e", "POSIX path of (choose file of type {\"apk\"})"])
                .output()
                .map_err(|e| lifecycle::LifecycleError {
                    stage: BootStage::Ready,
                    code: "APK_PICKER_FAILED",
                    message: format!("無法執行系統檔案選取器：{e}"),
                    remediation: "確認 /usr/bin/osascript 與 macOS 檔案對話框可用後重試。".into(),
                    vm_still_running: true,
                })?;
            let stdout = String::from_utf8_lossy(&o.stdout);
            let stderr = String::from_utf8_lossy(&o.stderr);
            match classify_apk_picker_output(o.status.success(), o.status.code(), &stdout, &stderr)
            {
                ApkPickerOutcome::Cancelled => Ok("已由使用者取消安裝 APK。".into()),
                ApkPickerOutcome::Failed(err) => Err(lifecycle::LifecycleError {
                    stage: BootStage::Ready,
                    code: "APK_PICKER_ERROR",
                    message: err,
                    remediation: "檢查 macOS 檔案對話框權限或重新執行安裝 APK。".into(),
                    vm_still_running: true,
                }),
                ApkPickerOutcome::Selected(apk) => install_managed_apk(
                    runner,
                    &adb,
                    &store,
                    &lock,
                    &apk,
                    Duration::from_secs(90),
                ),
            }
        });
    }

    fn start_nav_key(&mut self, keycode: &'static str, label: &'static str) {
        self.run_verified_action(&format!("正在送出「{label}」按鍵…"), move |runner, adb, store, lock| {
            send_managed_key(
                runner,
                &adb,
                &store,
                &lock,
                keycode,
                label,
                LifecycleTimeouts::default().command_timeout,
            )
        });
    }

    fn start_toggle_fullscreen(&mut self) {
        self.run_verified_action("正在切換受管模擬器視窗全螢幕…", |runner, adb, store, lock| {
            toggle_managed_fullscreen(
                runner,
                &adb,
                &store,
                &lock,
                LifecycleTimeouts::default().command_timeout,
            )
        });
    }

    fn start_shutdown(&mut self) {
        let Ok(store) = self.store.clone() else {
            return;
        };
        let probe = self.probe.clone();
        let avd_id = self.profile.id.clone();
        self.stage = BootStage::Stopping;
        self.error_msg = None;
        self.status_msg = "正在核對四維身分並安全關閉受管隔離裝置…".into();
        let adb_port = IsolatedStore::resolve_adb_server_port(
            None,
            probe.runtime_mode == RuntimeMode::BundledStandalone,
        );
        self.job = Some(thread::spawn(move || {
            let runner = ScopedSystemRunner::for_runtime(&store, &probe, adb_port);
            let timeouts = LifecycleTimeouts::default();
            match safe_shutdown(&runner, &probe, &store, &avd_id, &timeouts) {
                Ok(msg) => JobOutcome::Stopped(msg),
                Err(err) => JobOutcome::Failed {
                    message: err.to_string(),
                    vm_still_running: err.vm_still_running,
                },
            }
        }));
    }

    fn start_recover(&mut self) {
        let Ok(store) = self.store.clone() else {
            return;
        };
        let probe = self.probe.clone();
        let avd_id = self.profile.id.clone();
        self.error_msg = None;
        self.status_msg = "正在執行隔離實例安全復原…".into();
        let adb_port = IsolatedStore::resolve_adb_server_port(
            None,
            probe.runtime_mode == RuntimeMode::BundledStandalone,
        );
        self.job = Some(thread::spawn(move || {
            let runner = ScopedSystemRunner::for_runtime(&store, &probe, adb_port);
            let timeouts = LifecycleTimeouts::default();
            match safe_recover(&runner, &probe, &store, &avd_id, &timeouts) {
                Ok(msg) => JobOutcome::Recovered(msg),
                Err(err) => JobOutcome::Failed {
                    message: err.to_string(),
                    vm_still_running: err.vm_still_running,
                },
            }
        }));
    }

    fn apply_preset(&mut self, preset: &DisplayPreset) {
        if self.is_vm_running() {
            self.error_msg = Some("受管模擬器執行中禁止修改開機硬體配置，請先安全關機。".into());
            return;
        }
        self.profile.width = preset.width;
        self.profile.height = preset.height;
        self.profile.dpi = preset.dpi;
        self.custom_width = preset.width;
        self.custom_height = preset.height;
        if let Ok(store) = &self.store {
            match store.save_profile(&self.profile) {
                Ok(()) => self.status_msg = format!("已保存顯示設定：{}", preset.label),
                Err(e) => self.error_msg = Some(e),
            }
        }
    }

    fn apply_tablet_migration(&mut self) {
        if self.is_vm_running() {
            self.error_msg = Some(
                "受管裝置正在運行中；請先安全關機再套用桌面／平板大螢幕設定（避免活機重連誤報已生效）。"
                    .into(),
            );
            return;
        }
        let Ok(store) = self.store.clone() else {
            self.error_msg = self.store.clone().err();
            return;
        };
        let avd_id = self.profile.id.clone();
        match store.migrate_to_tablet_profile(&avd_id, false, instance::inspect_system_process) {
            Ok(res) => {
                if let Ok(p) = store.load_profile_for(&avd_id) {
                    self.custom_width = p.width;
                    self.custom_height = p.height;
                    self.profile = p;
                }
                self.error_msg = None;
                self.status_msg = format!(
                    "已為 {} 套用可回復平板大螢幕設定（{}×{} @ {} DPI → {}×{} @ {} DPI，預期 sw{}dp >= 600dp）；既有 userdata-qemu.img 與既有自訂 wm 覆寫均完整保留，下次冷開時生效。",
                    res.avd_id,
                    res.previous_width,
                    res.previous_height,
                    res.previous_dpi,
                    res.new_width,
                    res.new_height,
                    res.new_dpi,
                    res.expected_sw_dp
                );
            }
            Err(e) => self.error_msg = Some(e),
        }
    }

    fn resolve_ime_apk_path() -> PathBuf {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(macos_dir) = exe.parent() {
                if macos_dir.file_name().and_then(|s| s.to_str()) == Some("MacOS") {
                    if let Some(contents_dir) = macos_dir.parent() {
                        let bundled = contents_dir.join("Resources/mandroi-ime.apk");
                        if bundled.is_file() {
                            return bundled;
                        }
                    }
                }
            }
        }
        PathBuf::from("dist/mandroi-ime.apk")
    }

    fn start_enable_managed_ime(&mut self) {
        let apk = Self::resolve_ime_apk_path();
        self.run_verified_action(
            "正在驗證四維身分並啟用受管 Android 中文輸入橋接…",
            move |runner, adb, store, lock| {
                ensure_managed_ime_ready(
                    runner,
                    &adb,
                    &store,
                    &lock,
                    &apk,
                    Duration::from_secs(30),
                )
            },
        );
    }

    fn start_deliver_ime_action(&mut self, action: GuestImeAction) {
        self.run_verified_action(
            "正在透過受管 Android InputConnection 送出輸入…",
            move |runner, adb, store, lock| {
                deliver_managed_ime_action(
                    runner,
                    &adb,
                    &store,
                    &lock,
                    &action,
                    LifecycleTimeouts::default().command_timeout,
                )
            },
        );
    }

    fn revert_tablet_migration(&mut self) {
        if self.is_vm_running() {
            self.error_msg = Some("受管裝置執行中禁止回復開機硬體設定，請先安全關機。".into());
            return;
        }
        let Ok(store) = self.store.clone() else {
            self.error_msg = self.store.clone().err();
            return;
        };
        let avd_id = self.profile.id.clone();
        match store.revert_tablet_profile(&avd_id, instance::inspect_system_process) {
            Ok(p) => {
                self.custom_width = p.width;
                self.custom_height = p.height;
                self.profile = p;
                self.error_msg = None;
                self.status_msg = format!(
                    "已還原 {} 至遷移前設定（{}×{} @ {} DPI），既有 userdata-qemu.img 完整保留。",
                    self.profile.id, self.profile.width, self.profile.height, self.profile.dpi
                );
            }
            Err(e) => self.error_msg = Some(e),
        }
    }

    fn refresh_storage_snapshots(&mut self) {
        if let Ok(store) = &self.store {
            self.managed_instances = store.list_managed_instances();
            self.host_free_bytes = host_disk_free_bytes(&store.data_root).ok();
            self.avd_sparse_bytes = store
                .avd_dir(&self.profile.id)
                .map(|d| avd_sparse_disk_usage_bytes(&d))
                .unwrap_or(0);
        }
    }

    fn select_managed_instance(&mut self, avd_id: &str) {
        if self.job.is_some() {
            return;
        }
        let Ok(store) = self.store.clone() else {
            return;
        };
        match store.load_profile_for(avd_id) {
            Ok(p) => {
                self.custom_width = p.width;
                self.custom_height = p.height;
                self.storage_target_gib = p.disk_data_gib.max(DEFAULT_DISK_DATA_GIB);
                self.profile = p;
                self.active_lock = None;
                self.active_report = None;
                self.error_msg = None;
                self.status_msg = format!("已切換檢視受管裝置：{avd_id}（原機資料完整保留）。");
                self.refresh_storage_snapshots();
                self.sync_live_state_async();
            }
            Err(e) => self.error_msg = Some(e),
        }
    }

    fn create_side_by_side_64g_instance(&mut self) {
        if self.job.is_some() {
            return;
        }
        let Ok(store) = self.store.clone() else {
            self.error_msg = self.store.clone().err();
            return;
        };
        let target_gib = self.storage_target_gib.max(DEFAULT_DISK_DATA_GIB);
        let new_id = store.next_side_by_side_instance_id(target_gib);
        let display_name = format!("MandroiPlayer Android ({target_gib} GiB)");
        match store.create_side_by_side_instance(&new_id, &display_name, target_gib) {
            Ok(p) => {
                self.refresh_storage_snapshots();
                self.custom_width = p.width;
                self.custom_height = p.height;
                self.storage_target_gib = p.disk_data_gib.max(DEFAULT_DISK_DATA_GIB);
                self.profile = p;
                self.active_lock = None;
                self.active_report = None;
                self.error_msg = None;
                self.status_msg = format!(
                    "已並存建立全新 {} GiB 受管隔離裝置 {}（不繼承原機 App／Google 登入／存檔；原機完整保留，隨時可於上方選單切回）。",
                    target_gib, new_id
                );
                self.sync_live_state_async();
            }
            Err(e) => self.error_msg = Some(e),
        }
    }

    fn start_expand_storage(&mut self) {
        if self.is_vm_running() {
            self.error_msg = Some("受管模擬器執行中禁止擴容儲存空間，請先安全關機。".into());
            return;
        }
        let Ok(store) = self.store.clone() else {
            self.error_msg = self.store.clone().err();
            return;
        };
        let probe = self.probe.clone();
        let avd_id = self.profile.id.clone();
        let target_gib = self.storage_target_gib;
        self.error_msg = None;
        self.status_msg = format!("正在檢查並離線擴容受管裝置 {avd_id} 至 {target_gib} GiB…");
        self.job = Some(thread::spawn(move || {
            let tools = match SystemResizeTools::from_probe(&probe) {
                Ok(t) => t,
                Err(err) => {
                    return JobOutcome::Failed {
                        message: err.to_string(),
                        vm_still_running: false,
                    };
                }
            };
            match expand_managed_storage(
                &store,
                &avd_id,
                target_gib,
                &tools,
                instance::inspect_system_process,
            ) {
                Ok(res) => JobOutcome::ActionMessage(res.summary),
                Err(err) => JobOutcome::Failed {
                    message: err.to_string(),
                    vm_still_running: false,
                },
            }
        }));
    }

    fn start_first_run_setup(&mut self) {
        if !self.setup_terms_accepted {
            self.error_msg = Some(
                "請先自行閱讀並勾選同意 Google / Android SDK 官方條款，再開始下載與核實元件。"
                    .into(),
            );
            return;
        }
        if self.probe.runtime_mode == RuntimeMode::BundledStandalone {
            self.error_msg = Some(
                "本機離線獨立版禁止自動連線下載外部元件；請改用公開版或重新建置離線包。".into(),
            );
            return;
        }
        let Ok(store) = self.store.clone() else {
            self.error_msg = self.store.clone().err();
            return;
        };
        let accepted = self.setup_terms_accepted;
        let cancel = Arc::new(AtomicBool::new(false));
        self.setup_cancel = Arc::clone(&cancel);
        let setup_progress = Arc::clone(&self.setup_progress);
        *setup_progress.lock().unwrap() = Some(SetupProgressEvent {
            step_index: 0,
            total_steps: 8,
            message: "準備連線 Google 官方 Android SDK Repository…".into(),
        });
        self.setup_running = true;
        self.error_msg = None;
        self.status_msg = "正在執行使用者同意之首次執行環境準備與 SHA-1 核實…".into();

        self.job = Some(thread::spawn(move || {
            let sources = SetupSources::default();
            let downloader = CurlDownloader;
            match run_first_run_setup(&store, &sources, &downloader, accepted, &cancel, |ev| {
                *setup_progress.lock().unwrap() = Some(ev);
            }) {
                Ok(res) => JobOutcome::SetupCompleted(res),
                Err(err) => JobOutcome::Failed {
                    message: err.to_string(),
                    vm_still_running: false,
                },
            }
        }));
    }
}

fn primary_button(ui: &mut Ui, enabled: bool, label: &str) -> bool {
    ui.add_enabled(
        enabled,
        Button::new(RichText::new(label).color(INK).strong())
            .fill(MINT)
            .corner_radius(8)
            .min_size(vec2(148., 38.)),
    )
    .clicked()
}

impl eframe::App for MandroiPlayerApp {
    fn update(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        if self.job.is_some() {
            if self.setup_running {
                if let Some(ev) = self.setup_progress.lock().unwrap().clone() {
                    self.status_msg =
                        format!("首次準備 ({}/{})：{}", ev.step_index, ev.total_steps, ev.message);
                }
            } else if self.live_state != LiveInstanceState::Checking
                && self.stage != BootStage::Stopping
            {
                let p = self.progress.lock().unwrap();
                self.stage = p.stage;
                if !p.detail.is_empty() {
                    self.status_msg = p.detail.clone();
                }
            }
            ctx.request_repaint_after(Duration::from_millis(200));
        }

        if self.job.as_ref().is_some_and(|j| j.is_finished()) {
            self.setup_running = false;
            let outcome = match self.job.take().unwrap().join() {
                Ok(o) => o,
                Err(_) => JobOutcome::Failed {
                    message: "背景工作執行緒異常中斷".into(),
                    vm_still_running: false,
                },
            };
            match outcome {
                JobOutcome::Probed(state) => {
                    self.apply_probed_state(state);
                }
                JobOutcome::Booted(report, lock) => {
                    self.stage = BootStage::Ready;
                    self.status_msg = if report.reconnected && report.hardware_changes_pending_restart {
                        format!(
                            "已安全重連執行中的受管裝置（{}，實測 sw{}dp），保留現有畫面；新保存的平板硬體設定尚未生效，請於安全關機重開後套用。",
                            report.serial,
                            report
                                .display_metrics
                                .smallest_screen_width_dp
                                .map(|v| v.to_string())
                                .unwrap_or_else(|| "?".into())
                        )
                    } else if report.reconnected {
                        format!(
                            "已安全重連執行中的受管裝置（{}），保留現有畫面。",
                            report.serial
                        )
                    } else {
                        format!(
                            "啟動完成（{}，耗時 {:.1} 秒），請於 Android 視窗內自行登入 Google Play。",
                            report.serial,
                            report.boot_elapsed_ms as f64 / 1000.0
                        )
                    };
                    if let Some(l) = lock.clone() {
                        self.live_state = if lifecycle::is_play_store_foreground(&report.foreground_window) {
                            LiveInstanceState::PlayStoreForeground {
                                lock: l,
                                foreground: report.foreground_window.clone(),
                            }
                        } else {
                            LiveInstanceState::Operational {
                                lock: l,
                                foreground: report.foreground_window.clone(),
                            }
                        };
                    }
                    self.active_lock = lock;
                    self.active_report = Some(report);
                    self.error_msg = None;
                }
                JobOutcome::SetupCompleted(res) => {
                    *self.setup_progress.lock().unwrap() = None;
                    let names: Vec<String> = res
                        .installed_packages
                        .iter()
                        .map(|p| format!("{} ({})", p.id, p.revision))
                        .collect();
                    self.error_msg = None;
                    self.probe = RuntimeProbe::detect();
                    self.status_msg = format!(
                        "首次環境準備完成（已通過 SHA-1 核實並安裝至受管可寫目錄 {}）：{}",
                        res.runtime_root.display(),
                        names.join("、")
                    );
                }
                JobOutcome::ActionMessage(msg) => {
                    self.status_msg = msg;
                    self.error_msg = None;
                    if let Ok(store) = &self.store {
                        if let Ok(p) = store.load_profile_for(&self.profile.id) {
                            self.profile = p;
                        }
                    }
                    self.refresh_storage_snapshots();
                }
                JobOutcome::Stopped(msg) => {
                    self.stage = BootStage::Stopped;
                    self.live_state = LiveInstanceState::Stopped;
                    self.active_lock = None;
                    self.active_report = None;
                    self.status_msg = msg;
                    self.error_msg = None;
                }
                JobOutcome::Recovered(msg) => {
                    self.stage = BootStage::Stopped;
                    self.live_state = LiveInstanceState::Stopped;
                    self.active_lock = None;
                    self.active_report = None;
                    self.status_msg = msg;
                    self.error_msg = None;
                }
                JobOutcome::Failed {
                    message,
                    vm_still_running,
                } => {
                    self.error_msg = Some(message);
                    // Re-sync truth asynchronously so running VM stays controllable & safely stoppable!
                    self.sync_live_state_async();
                    if !vm_still_running && self.active_lock.is_none() && self.live_state != LiveInstanceState::Checking {
                        self.stage = BootStage::Failed;
                    }
                }
            }
        }

        CentralPanel::default()
            .frame(Frame::new().fill(INK).inner_margin(24))
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing = vec2(10., 10.);
                ui.spacing_mut().button_padding = vec2(14., 8.);

                // Clean two-row header: prevents version/status overlap at default & minimum widths
                ui.horizontal(|ui| {
                    ui.label(RichText::new(APP_NAME).size(24.).color(MINT).strong());
                    ui.label(RichText::new(format!("v{APP_VERSION}")).size(13.).color(SUBTLE));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let busy = self.job.is_some();
                        if ui.add_enabled(!busy, Button::new("重新偵測")).clicked() {
                            self.refresh_env();
                        }
                        let (badge_col, short_badge) = match self.probe.origin {
                            RuntimeOrigin::Bundled => (MINT, "內建獨立 Runtime（僅本機離線自用）"),
                            RuntimeOrigin::ManagedRuntime => (MINT, "受管使用者 Runtime（已同意核實）"),
                            RuntimeOrigin::LocalDevEnvironment => (WARN_AMBER, "本機開發環境"),
                            RuntimeOrigin::Missing => (ERR_RED, "缺少 Runtime"),
                        };
                        ui.colored_label(badge_col, RichText::new(short_badge).strong());
                    });
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "來源 commit: {BUILD_GIT_SHORT} ({BUILD_GIT_DIRTY}) · {BUILD_CHANNEL} · {}",
                            self.probe.origin.display_label()
                        ))
                        .size(11.5)
                        .color(SUBTLE),
                    );
                });

                ui.separator();

                ScrollArea::vertical().show(ui, |ui| {
                    let busy = self.job.is_some();
                    let is_running = self.is_vm_running();
                    let is_operational = self.is_vm_operational();

                    // Main single-VM card
                    Frame::new()
                        .fill(CARD_BG)
                        .inner_margin(18)
                        .corner_radius(12)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                ui.vertical(|ui| {
                                    ui.label(
                                        RichText::new(&self.profile.display_name)
                                            .size(19.)
                                            .color(Color32::WHITE)
                                            .strong(),
                                    );
                                    let api_label = self
                                        .profile
                                        .pinned_api_dir
                                        .as_deref()
                                        .or_else(|| {
                                            self.probe
                                                .preferred_play_image()
                                                .map(|img| img.api_dir.as_str())
                                        })
                                        .unwrap_or("未偵測 Play 映像");
                                    ui.label(
                                        RichText::new(format!(
                                            "{} vCPU · {} MiB · {} × {} · {} DPI · 上限 {} GiB (sparse) · Google Play ({})",
                                            self.profile.vcpu,
                                            self.profile.ram_mib,
                                            self.profile.width,
                                            self.profile.height,
                                            self.profile.dpi,
                                            self.profile.disk_data_gib,
                                            api_label
                                        ))
                                        .color(SUBTLE),
                                    );
                                });
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let (badge_col, badge_text) =
                                        live_state_badge(self.stage, &self.live_state);
                                    ui.label(RichText::new(badge_text).color(badge_col).strong());
                                });
                            });

                            ui.add_space(6.);
                            ui.horizontal_wrapped(|ui| {
                                if !is_running {
                                    if primary_button(
                                        ui,
                                        !busy && self.probe.is_bootable(),
                                        "啟動並開啟 Google Play",
                                    ) {
                                        self.start_bootstrap();
                                    }
                                } else {
                                    if primary_button(
                                        ui,
                                        !busy && is_operational,
                                        "開啟 Google Play",
                                    ) {
                                        self.start_open_play();
                                    }
                                    if ui.add_enabled(!busy, Button::new("安全關機")).clicked() {
                                        self.start_shutdown();
                                    }
                                }
                                if ui.add_enabled(!busy, Button::new("異常安全復原")).clicked() {
                                    self.start_recover();
                                }
                                if ui
                                    .button(if self.show_advanced {
                                        "收合進階操作與診斷"
                                    } else {
                                        "進階操作與診斷"
                                    })
                                    .clicked()
                                {
                                    self.show_advanced = !self.show_advanced;
                                }
                            });

                            if let Some(lock) = &self.active_lock {
                                ui.add_space(6.);
                                ui.separator();
                                ui.horizontal_wrapped(|ui| {
                                    ui.colored_label(
                                        MINT,
                                        format!(
                                            "受管裝置：{} ({}, PID {})",
                                            lock.serial, lock.avd_id, lock.pid
                                        ),
                                    );
                                    if ui.button("複製 ADB Serial").clicked() {
                                        ctx.copy_text(lock.serial.clone());
                                        self.status_msg = format!("已複製 {}", lock.serial);
                                    }
                                });
                            }
                            if let Some(report) = &self.active_report {
                                let sw_label = report
                                    .display_metrics
                                    .smallest_screen_width_dp
                                    .map(|v| format!("sw{v}dp"))
                                    .unwrap_or_else(|| "sw?dp".into());
                                ui.label(
                                    RichText::new(format!(
                                        "顯示：{} / {} · 系統分類：{} ({}) · Play 商店：已啟用 · Play 服務：已啟用",
                                        report.wm_size,
                                        report.wm_density,
                                        sw_label,
                                        report.display_metrics.screen_layout_size
                                    ))
                                    .size(12.)
                                    .color(SUBTLE),
                                );
                                if report.hardware_changes_pending_restart {
                                    ui.colored_label(
                                        WARN_AMBER,
                                        "注意：目前為活機重連，新的桌面／平板硬體設定（config.ini）尚未生效；請先「安全關機」再重開才會套用。",
                                    );
                                }
                                ui.label(
                                    RichText::new(format!("前景狀態：{}", report.foreground_window))
                                        .size(12.)
                                        .color(SUBTLE),
                                );
                                if let Some(g) = &report.storage.guest_data {
                                    ui.label(
                                        RichText::new(format!(
                                            "Android 來賓 /data：總計 {:.2} GiB · 可用 {:.2} GiB（已用 {:.2} GiB，{}）",
                                            g.total_gib(),
                                            g.available_gib(),
                                            g.used_gib(),
                                            g.filesystem
                                        ))
                                        .size(12.)
                                        .color(MINT),
                                    );
                                }
                            }
                            let host_free_str = self
                                .host_free_bytes
                                .map(format_bytes_gib)
                                .unwrap_or_else(|| "未知".into());
                            ui.label(
                                RichText::new(format!(
                                    "macOS 宿主磁碟剩餘：{host_free_str} · 本受管裝置宿主實際占用（sparse）：{}",
                                    format_bytes_gib(self.avd_sparse_bytes)
                                ))
                                .size(12.)
                                .color(SUBTLE),
                            );
                        });

                    if let Some(err) = &self.error_msg {
                        Frame::new()
                            .fill(Color32::from_rgb(56, 28, 34))
                            .inner_margin(14)
                            .corner_radius(10)
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.colored_label(ERR_RED, RichText::new("操作未完成").strong());
                                ui.label(err);
                            });
                    } else if !self.status_msg.is_empty() {
                        ui.colored_label(MINT, &self.status_msg);
                    }

                    if self.probe.runtime_mode == RuntimeMode::Standard
                        && !self.probe.is_bootable()
                    {
                        Frame::new()
                            .fill(CARD_BG)
                            .inner_margin(16)
                            .corner_radius(10)
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(
                                    RichText::new("首次執行環境準備（需使用者明確同意 Google 官方條款）")
                                        .size(15.)
                                        .color(MINT)
                                        .strong(),
                                );
                                ui.label(
                                    RichText::new(
                                        "公開版 DMG 僅包含 MandroiPlayer 自有 MIT 原始碼與啟動器聲明，不預先內含 Android SDK 或 Google Play 系統映像。您可自行同意以下官方條款後，由本機直接從 Google 官方 Android SDK Repository 下載、逐檔進行大小與 SHA-1 雜湊核實，並安裝至受管可寫資料目錄（不修改 .app，也不動用 ~/.android）：",
                                    )
                                    .size(12.)
                                    .color(SUBTLE),
                                );
                                for (lic_id, desc) in REQUIRED_LICENSE_DISCLOSURES {
                                    ui.label(
                                        RichText::new(format!("• [{lic_id}] {desc}"))
                                            .size(12.)
                                            .color(Color32::WHITE),
                                    );
                                }
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new(format!("官方條款：{OFFICIAL_TERMS_URL}"))
                                            .size(12.)
                                            .color(SUBTLE),
                                    );
                                    if ui.button("於瀏覽器開啟官方條款").clicked() {
                                        let _ = Command::new("/usr/bin/open")
                                            .arg(OFFICIAL_TERMS_URL)
                                            .spawn();
                                    }
                                });
                                ui.add_space(4.);
                                ui.add_enabled(
                                    !busy,
                                    Checkbox::new(
                                        &mut self.setup_terms_accepted,
                                        "我已自行閱讀並同意上述 Google / Android SDK 官方授權條款（android-sdk-license 與 android-sdk-arm-dbt-license），並授權下載上述元件至受管可寫目錄",
                                    ),
                                );
                                ui.horizontal_wrapped(|ui| {
                                    if primary_button(
                                        ui,
                                        !busy && self.setup_terms_accepted,
                                        "開始下載並核實元件（SHA-1）",
                                    ) {
                                        self.start_first_run_setup();
                                    }
                                    if self.setup_running
                                        && ui.button("取消下載").clicked()
                                    {
                                        self.setup_cancel.store(true, Ordering::Relaxed);
                                        self.status_msg = "正在取消下載並清理暫存檔…".into();
                                    }
                                });
                            });
                    }

                    if !self.probe.diagnostics.is_empty() {
                        Frame::new()
                            .fill(CARD_BG)
                            .inner_margin(14)
                            .corner_radius(10)
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(RichText::new("環境診斷與注意事項").strong());
                                for d in &self.probe.diagnostics {
                                    let col = match d.severity {
                                        DiagnosticSeverity::Error => ERR_RED,
                                        DiagnosticSeverity::Warning => WARN_AMBER,
                                    };
                                    ui.colored_label(
                                        col,
                                        format!("[{}] {}: {}", d.code, d.component, d.message),
                                    );
                                    ui.label(
                                        RichText::new(format!("建議處置：{}", d.remediation))
                                            .size(12.)
                                            .color(SUBTLE),
                                    );
                                }
                            });
                    }

                    if self.show_advanced {
                        Frame::new()
                            .fill(CARD_BG)
                            .inner_margin(14)
                            .corner_radius(10)
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(
                                    RichText::new("開機預設規格（僅關機時可修改並保存）").strong(),
                                );
                                ui.add_enabled_ui(!busy && !is_running, |ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        for preset in &DISPLAY_PRESETS {
                                            let selected = self.profile.width == preset.width
                                                && self.profile.height == preset.height
                                                && self.profile.dpi == preset.dpi;
                                            if ui
                                                .selectable_label(selected, preset.label)
                                                .clicked()
                                            {
                                                self.apply_preset(preset);
                                            }
                                        }
                                        if ui
                                            .button("套用可回復平板大螢幕預設（保留資料）")
                                            .clicked()
                                        {
                                            self.apply_tablet_migration();
                                        }
                                        let has_bkp = self
                                            .store
                                            .as_ref()
                                            .map(|s| s.has_tablet_migration_backup(&self.profile.id))
                                            .unwrap_or(false);
                                        if has_bkp
                                            && ui.button("回復遷移前顯示設定").clicked()
                                        {
                                            self.revert_tablet_migration();
                                        }
                                    });
                                });

                                ui.separator();
                                ui.label(
                                    RichText::new("受管隔離裝置切換與 64 GiB 儲存空間管理（按需增長 sparse，絕不縮小／絕不自動替換舊機）")
                                        .strong(),
                                );
                                ui.label(
                                    RichText::new(SIDE_BY_SIDE_NON_INHERITANCE_NOTICE)
                                        .size(12.)
                                        .color(WARN_AMBER),
                                );
                                ui.add_enabled_ui(!busy, |ui| {
                                    let current_id = self.profile.id.clone();
                                    let instances = self.managed_instances.clone();
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label("目前選取受管裝置：");
                                        for id in instances {
                                            let selected = id == current_id;
                                            if ui.selectable_label(selected, &id).clicked()
                                                && !selected
                                            {
                                                self.select_managed_instance(&id);
                                            }
                                        }
                                    });
                                });
                                ui.add_enabled_ui(!busy && !is_running, |ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label("目標容量上限（GiB）：");
                                        for gib in STORAGE_PRESETS_GIB {
                                            let selected = self.storage_target_gib == gib;
                                            if ui
                                                .selectable_label(selected, format!("{gib} GiB"))
                                                .clicked()
                                            {
                                                self.storage_target_gib =
                                                    gib.max(self.profile.disk_data_gib);
                                            }
                                        }
                                        if ui
                                            .button("並存另建 64 GiB+ 新受管裝置（保留原機不動）")
                                            .clicked()
                                        {
                                            self.create_side_by_side_64g_instance();
                                        }
                                        if ui
                                            .button("離線無損擴容（僅明文 ext4／未首開）")
                                            .clicked()
                                        {
                                            self.start_expand_storage();
                                        }
                                    });
                                });

                                ui.separator();
                                ui.label(
                                    RichText::new(
                                        "進階控制（僅對四維驗明身分之受管隔離裝置生效）",
                                    )
                                    .strong(),
                                );
                                ui.add_enabled_ui(!busy && is_operational, |ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label("自訂解析度");
                                        ui.add(
                                            DragValue::new(&mut self.custom_width)
                                                .range(320..=7680)
                                                .suffix(" px"),
                                        );
                                        ui.label("×");
                                        ui.add(
                                            DragValue::new(&mut self.custom_height)
                                                .range(320..=7680)
                                                .suffix(" px"),
                                        );
                                        ui.selectable_value(
                                            &mut self.custom_landscape,
                                            true,
                                            "橫向",
                                        );
                                        ui.selectable_value(
                                            &mut self.custom_landscape,
                                            false,
                                            "直向",
                                        );
                                        if ui.button("套用顯示與方向").clicked() {
                                            self.start_apply_custom_display();
                                        }
                                        if ui.button("還原顯示").clicked() {
                                            self.start_reset_display();
                                        }
                                    });
                                    ui.horizontal_wrapped(|ui| {
                                        if ui.button("安裝 APK").clicked() {
                                            self.start_install_apk();
                                        }
                                        if ui.button("返回").clicked() {
                                            self.start_nav_key("4", "返回");
                                        }
                                        if ui.button("主畫面").clicked() {
                                            self.start_nav_key("3", "主畫面");
                                        }
                                        if ui.button("最近使用").clicked() {
                                            self.start_nav_key("187", "最近使用");
                                        }
                                        if ui
                                            .button("切換全螢幕")
                                            .on_hover_text(
                                                "僅針對受管模擬器視窗埠，需要 macOS 輔助使用權限",
                                            )
                                            .clicked()
                                        {
                                            self.start_toggle_fullscreen();
                                        }
                                    });

                                    ui.separator();
                                    ui.label(
                                        RichText::new(
                                            "Mac 內建注音／繁體中文輸入橋接（過渡狀態 Transitional）",
                                        )
                                        .color(MINT)
                                        .strong(),
                                    );
                                    ui.label(
                                        RichText::new(
                                            "過渡說明：目前外部 Android Emulator Qt 視窗不直接接收 macOS 注音組字，因此先提供 MandroiPlayer 內建過渡輸入列接收 macOS 原生注音 preedit／選字確定，僅將確定後之 UTF-8 透過四維驗證之原創 MIT Android InputMethodService（InputConnection.commitText）送入焦點欄位。零剪貼簿、零全域鍵盤監聽、零輸入內容日誌。",
                                        )
                                        .size(11.5)
                                        .color(SUBTLE),
                                    );
                                    let mut pending_ime_action: Option<GuestImeAction> = None;
                                    let window_focused = ctx.input(|i| i.focused);
                                    if !window_focused && self.ime_sm.is_window_focused() {
                                        let _ = self.ime_sm.handle_event(HostImeEvent::WindowBlur);
                                    } else if window_focused && !self.ime_sm.is_window_focused() {
                                        let _ = self.ime_sm.handle_event(HostImeEvent::WindowFocus);
                                    }
                                    ui.horizontal_wrapped(|ui| {
                                        if ui.button("啟用受管 Android 中文輸入橋接").clicked() {
                                            self.start_enable_managed_ime();
                                        }
                                        let resp = ui.add(
                                            TextEdit::singleline(&mut self.ime_draft_input)
                                                .hint_text("在此以 macOS 注音輸入後按 Enter 送出（不記錄內容）")
                                                .desired_width(300.),
                                        );
                                        self.ime_bridge_active = resp.has_focus();
                                        if self.ime_bridge_active {
                                            ctx.input(|i| {
                                                for ev in &i.events {
                                                    match ev {
                                                        Event::Ime(ImeEvent::Preedit(s)) => {
                                                            let _ = self.ime_sm.handle_event(
                                                                HostImeEvent::Preedit(s.clone()),
                                                            );
                                                        }
                                                        Event::Ime(ImeEvent::Disabled) => {
                                                            let _ = self.ime_sm.handle_event(
                                                                HostImeEvent::CancelPreedit,
                                                            );
                                                        }
                                                        Event::Ime(ImeEvent::Commit(s)) => {
                                                            if let Some(act) =
                                                                self.ime_sm.handle_event(
                                                                    HostImeEvent::Commit(s.clone()),
                                                                )
                                                            {
                                                                pending_ime_action = Some(act);
                                                            }
                                                        }
                                                        Event::Key {
                                                            key: Key::Escape,
                                                            pressed: true,
                                                            ..
                                                        } => {
                                                            let _ = self.ime_sm.handle_event(
                                                                HostImeEvent::CancelPreedit,
                                                            );
                                                        }
                                                        _ => {}
                                                    }
                                                }
                                            });
                                        }
                                        let send_clicked = ui.button("送出文字").clicked()
                                            || (resp.lost_focus()
                                                && ctx.input(|i| i.key_pressed(Key::Enter)));
                                        if send_clicked && !self.ime_draft_input.is_empty() {
                                            let committed = std::mem::take(&mut self.ime_draft_input);
                                            if let Some(act) = self
                                                .ime_sm
                                                .handle_event(HostImeEvent::Commit(committed))
                                            {
                                                pending_ime_action = Some(act);
                                            }
                                        }
                                        if ui.button("退格（Backspace）").clicked() {
                                            if let Some(act) =
                                                self.ime_sm.handle_event(HostImeEvent::Backspace)
                                            {
                                                pending_ime_action = Some(act);
                                            }
                                        }
                                    });
                                    if !self.ime_sm.active_preedit().is_empty() {
                                        ui.label(
                                            RichText::new(format!(
                                                "macOS 本機組字中（尚未送往 Android）：{}",
                                                self.ime_sm.active_preedit()
                                            ))
                                            .size(12.)
                                            .color(WARN_AMBER),
                                        );
                                    }
                                    if let Some(act) = pending_ime_action {
                                        self.ime_draft_input.clear();
                                        self.start_deliver_ime_action(act);
                                    }
                                });

                                ui.separator();
                                ui.label(RichText::new("階段執行紀錄").strong());
                                let logs = self.progress.lock().unwrap().logs.clone();
                                if logs.is_empty() {
                                    ui.label(RichText::new("尚無啟動紀錄").color(SUBTLE));
                                } else {
                                    for line in &logs {
                                        ui.label(RichText::new(line).size(12.).color(SUBTLE));
                                    }
                                }
                            });
                    }
                });
            });

        // Deterministic `--screenshot <path>` capture and clean immediate exit (no 10s hang!)
        if let Some(path) = self.shot.clone() {
            self.frames += 1;
            ctx.request_repaint();
            if !self.shot_requested && self.frames >= 8 {
                self.shot_requested = true;
                ctx.send_viewport_cmd(ViewportCommand::Screenshot(Default::default()));
            }
            let mut captured_image = None;
            ctx.input(|i| {
                for ev in &i.events {
                    if let Event::Screenshot { image, .. } = ev {
                        captured_image = Some(Arc::clone(image));
                    }
                }
            });
            if let Some(image) = captured_image {
                match image::save_buffer(
                    &path,
                    image.as_raw(),
                    image.width() as u32,
                    image.height() as u32,
                    image::ColorType::Rgba8,
                ) {
                    Ok(()) => {
                        ctx.send_viewport_cmd(ViewportCommand::Close);
                        std::process::exit(0);
                    }
                    Err(e) => {
                        eprintln!("SCREENSHOT_FAIL: {e}");
                        std::process::exit(1);
                    }
                }
            }
            if self.shot_started_at.elapsed() >= Duration::from_secs(8) {
                eprintln!("SCREENSHOT_FAIL: timed out waiting for viewport screenshot event");
                std::process::exit(1);
            }
        }
    }
}

fn parse_flag_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn run_cli_mode(args: &[String]) -> Option<i32> {
    if has_flag(args, "--version") {
        println!(
            "{APP_NAME} v{APP_VERSION} (commit={BUILD_GIT_SHA}, state={BUILD_GIT_DIRTY}, channel={BUILD_CHANNEL})"
        );
        return Some(0);
    }

    let data_dir = parse_flag_value(args, "--data-dir").map(PathBuf::from);
    let avd_id = parse_flag_value(args, "--avd-id")
        .unwrap_or_else(|| instance::DEFAULT_INSTANCE_ID.into());
    let cli_adb_port = parse_flag_value(args, "--adb-port").and_then(|s| s.parse::<u16>().ok());

    if has_flag(args, "--probe-runtime") {
        let probe = RuntimeProbe::detect_with_data_dir(data_dir.as_deref());
        println!("app={APP_NAME} version={APP_VERSION} commit={BUILD_GIT_SHA} dirty={BUILD_GIT_DIRTY} channel={BUILD_CHANNEL}");
        println!("runtime_origin={:?}", probe.origin);
        println!("runtime_label={}", probe.origin.display_label());
        println!("bootable={}", probe.is_bootable());
        println!("has_adb={}", probe.adb.is_some());
        println!("has_emulator={}", probe.emulator.is_some());
        println!("has_avdmanager={}", probe.avdmanager.is_some());
        println!("has_sdkmanager={}", probe.sdkmanager.is_some());
        println!("searched_roots_count={}", probe.searched_roots.len());
        println!("play_images_count={}", probe.play_images.len());
        if let Some(img) = probe.preferred_play_image() {
            println!(
                "preferred_play_image={} rev={}",
                img.api_dir,
                img.pkg_revision.as_deref().unwrap_or("unknown")
            );
        }
        for d in &probe.diagnostics {
            println!("diagnostic={:?}:{} {}", d.severity, d.code, d.message);
        }
        return Some(if probe.is_bootable() { 0 } else { 2 });
    }

    if has_flag(args, "--list-instances") {
        let store = match IsolatedStore::resolve(data_dir) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("FAIL: {e}");
                return Some(1);
            }
        };
        for id in store.list_managed_instances() {
            let gib = store
                .load_profile_for(&id)
                .map(|p| p.disk_data_gib)
                .unwrap_or(0);
            let sparse = store
                .avd_dir(&id)
                .map(|d| avd_sparse_disk_usage_bytes(&d))
                .unwrap_or(0);
            println!("instance={id} configured_disk_gib={gib} host_sparse_bytes={sparse}");
        }
        return Some(0);
    }

    if let Some(new_id) = parse_flag_value(args, "--create-instance") {
        let store = match IsolatedStore::resolve(data_dir) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("CREATE_INSTANCE_FAIL: {e}");
                return Some(1);
            }
        };
        let disk_gib = parse_flag_value(args, "--disk-gib")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(DEFAULT_DISK_DATA_GIB);
        let display_name = parse_flag_value(args, "--display-name").unwrap_or_default();
        match store.create_side_by_side_instance(&new_id, &display_name, disk_gib) {
            Ok(p) => {
                println!("CREATE_INSTANCE_OK=true");
                println!("avd_id={}", p.id);
                println!("configured_disk_gib={}", p.disk_data_gib);
                println!("notice={SIDE_BY_SIDE_NON_INHERITANCE_NOTICE}");
                return Some(0);
            }
            Err(e) => {
                eprintln!("CREATE_INSTANCE_FAIL: {e}");
                return Some(1);
            }
        }
    }

    if has_flag(args, "--storage-info") {
        let probe = RuntimeProbe::detect_with_data_dir(data_dir.as_deref());
        let store = match IsolatedStore::resolve(data_dir) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("STORAGE_INFO_FAIL: {e}");
                return Some(1);
            }
        };
        let profile = match store.load_profile_for(&avd_id) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("STORAGE_INFO_FAIL: {e}");
                return Some(1);
            }
        };
        let avd_dir = match store.avd_dir(&avd_id) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("STORAGE_INFO_FAIL: {e}");
                return Some(1);
            }
        };
        let host_free = host_disk_free_bytes(&store.data_root).unwrap_or(0);
        let sparse = avd_sparse_disk_usage_bytes(&avd_dir);
        println!("avd_id={avd_id}");
        println!("configured_disk_gib={}", profile.disk_data_gib);
        println!("host_free_bytes={host_free}");
        println!("avd_host_sparse_bytes={sparse}");
        if let Ok(tools) = SystemResizeTools::from_probe(&probe) {
            if let Ok(state) = tools.inspect_userdata(&avd_dir) {
                println!("userdata_state={state:?}");
            }
        }
        return Some(0);
    }

    if let Some(target_str) = parse_flag_value(args, "--expand-storage") {
        let target_gib = match target_str.parse::<u32>() {
            Ok(v) => v,
            Err(_) => {
                eprintln!("EXPAND_STORAGE_FAIL: 無效的 --expand-storage 容量值：{target_str}");
                return Some(1);
            }
        };
        let probe = RuntimeProbe::detect_with_data_dir(data_dir.as_deref());
        let store = match IsolatedStore::resolve(data_dir) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("EXPAND_STORAGE_FAIL: {e}");
                return Some(1);
            }
        };
        let tools = match SystemResizeTools::from_probe(&probe) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("EXPAND_STORAGE_FAIL: {e}");
                return Some(1);
            }
        };
        match expand_managed_storage(
            &store,
            &avd_id,
            target_gib,
            &tools,
            instance::inspect_system_process,
        ) {
            Ok(res) => {
                println!("EXPAND_STORAGE_OK=true");
                println!("avd_id={}", res.avd_id);
                println!("previous_gib={}", res.previous_gib);
                println!("target_gib={}", res.target_gib);
                println!("mode={}", res.mode);
                println!("summary={}", res.summary);
                return Some(0);
            }
            Err(e) => {
                eprintln!("EXPAND_STORAGE_FAIL: {e}");
                return Some(1);
            }
        }
    }

    if has_flag(args, "--apply-tablet-profile") {
        let store = match IsolatedStore::resolve(data_dir) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("TABLET_MIGRATE_FAIL: {e}");
                return Some(1);
            }
        };
        let clear_wm_overrides = has_flag(args, "--clear-wm-overrides");
        match store.migrate_to_tablet_profile(
            &avd_id,
            clear_wm_overrides,
            instance::inspect_system_process,
        ) {
            Ok(res) => {
                println!("TABLET_MIGRATE_OK=true");
                println!("avd_id={}", res.avd_id);
                println!(
                    "previous={}x{}@{}dpi",
                    res.previous_width, res.previous_height, res.previous_dpi
                );
                println!(
                    "new={}x{}@{}dpi",
                    res.new_width, res.new_height, res.new_dpi
                );
                println!("expected_smallest_screen_width_dp={}", res.expected_sw_dp);
                println!("clear_wm_overrides={clear_wm_overrides}");
                println!("backup_created={}", res.backup_created);
                return Some(0);
            }
            Err(e) => {
                eprintln!("TABLET_MIGRATE_FAIL: {e}");
                return Some(1);
            }
        }
    }

    if let Some(apk_arg) = parse_flag_value(args, "--ime-setup") {
        let probe = RuntimeProbe::detect_with_data_dir(data_dir.as_deref());
        let store = match IsolatedStore::resolve(data_dir) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("IME_SETUP_FAIL: {e}");
                return Some(1);
            }
        };
        let Some(adb) = probe.adb.as_deref() else {
            eprintln!("IME_SETUP_FAIL: 找不到 ADB 執行檔");
            return Some(1);
        };
        let Ok(Some(lock)) = store.read_lock(&avd_id) else {
            eprintln!("IME_SETUP_FAIL: 找不到執行中受管裝置 {avd_id} 的鎖檔");
            return Some(1);
        };
        let adb_port = IsolatedStore::resolve_adb_server_port(
            cli_adb_port,
            probe.runtime_mode == RuntimeMode::BundledStandalone,
        );
        let runner = ScopedSystemRunner::for_runtime(&store, &probe, adb_port);
        match ensure_managed_ime_ready(
            &runner,
            adb,
            &store,
            &lock,
            &PathBuf::from(apk_arg),
            Duration::from_secs(30),
        ) {
            Ok(msg) => {
                println!("IME_SETUP_OK: {msg}");
                return Some(0);
            }
            Err(e) => {
                eprintln!("IME_SETUP_FAIL: {e}");
                return Some(1);
            }
        }
    }

    if let Some(commit_text) = parse_flag_value(args, "--ime-commit-text") {
        let probe = RuntimeProbe::detect_with_data_dir(data_dir.as_deref());
        let store = match IsolatedStore::resolve(data_dir) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("IME_COMMIT_FAIL: {e}");
                return Some(1);
            }
        };
        let Some(adb) = probe.adb.as_deref() else {
            eprintln!("IME_COMMIT_FAIL: 找不到 ADB 執行檔");
            return Some(1);
        };
        let Ok(Some(lock)) = store.read_lock(&avd_id) else {
            eprintln!("IME_COMMIT_FAIL: 找不到執行中受管裝置 {avd_id} 的鎖檔");
            return Some(1);
        };
        let adb_port = IsolatedStore::resolve_adb_server_port(
            cli_adb_port,
            probe.runtime_mode == RuntimeMode::BundledStandalone,
        );
        let runner = ScopedSystemRunner::for_runtime(&store, &probe, adb_port);
        match deliver_managed_ime_action(
            &runner,
            adb,
            &store,
            &lock,
            &GuestImeAction::CommitUtf8(commit_text),
            LifecycleTimeouts::default().command_timeout,
        ) {
            Ok(msg) => {
                println!("IME_COMMIT_OK: {msg}");
                return Some(0);
            }
            Err(e) => {
                eprintln!("IME_COMMIT_FAIL: {e}");
                return Some(1);
            }
        }
    }

    if has_flag(args, "--ime-backspace") {
        let probe = RuntimeProbe::detect_with_data_dir(data_dir.as_deref());
        let store = match IsolatedStore::resolve(data_dir) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("IME_BACKSPACE_FAIL: {e}");
                return Some(1);
            }
        };
        let Some(adb) = probe.adb.as_deref() else {
            eprintln!("IME_BACKSPACE_FAIL: 找不到 ADB 執行檔");
            return Some(1);
        };
        let Ok(Some(lock)) = store.read_lock(&avd_id) else {
            eprintln!("IME_BACKSPACE_FAIL: 找不到執行中受管裝置 {avd_id} 的鎖檔");
            return Some(1);
        };
        let adb_port = IsolatedStore::resolve_adb_server_port(
            cli_adb_port,
            probe.runtime_mode == RuntimeMode::BundledStandalone,
        );
        let runner = ScopedSystemRunner::for_runtime(&store, &probe, adb_port);
        match deliver_managed_ime_action(
            &runner,
            adb,
            &store,
            &lock,
            &GuestImeAction::DeleteBackward(1),
            LifecycleTimeouts::default().command_timeout,
        ) {
            Ok(msg) => {
                println!("IME_BACKSPACE_OK: {msg}");
                return Some(0);
            }
            Err(e) => {
                eprintln!("IME_BACKSPACE_FAIL: {e}");
                return Some(1);
            }
        }
    }

    if has_flag(args, "--revert-tablet-profile") {
        let store = match IsolatedStore::resolve(data_dir) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("TABLET_REVERT_FAIL: {e}");
                return Some(1);
            }
        };
        match store.revert_tablet_profile(&avd_id, instance::inspect_system_process) {
            Ok(p) => {
                println!("TABLET_REVERT_OK=true");
                println!("avd_id={}", p.id);
                println!("restored={}x{}@{}dpi", p.width, p.height, p.dpi);
                return Some(0);
            }
            Err(e) => {
                eprintln!("TABLET_REVERT_FAIL: {e}");
                return Some(1);
            }
        }
    }

    if has_flag(args, "--recover") {
        let probe = RuntimeProbe::detect_with_data_dir(data_dir.as_deref());
        let store = match IsolatedStore::resolve(data_dir) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("FAIL: {e}");
                return Some(1);
            }
        };
        let adb_port = IsolatedStore::resolve_adb_server_port(
            cli_adb_port,
            probe.runtime_mode == RuntimeMode::BundledStandalone,
        );
        let runner = ScopedSystemRunner::for_runtime(&store, &probe, adb_port);
        match safe_recover(&runner, &probe, &store, &avd_id, &LifecycleTimeouts::default()) {
            Ok(msg) => {
                println!("RECOVER_OK: {msg}");
                return Some(0);
            }
            Err(e) => {
                eprintln!("RECOVER_FAIL: {e}");
                return Some(1);
            }
        }
    }

    if has_flag(args, "--stop") {
        let probe = RuntimeProbe::detect_with_data_dir(data_dir.as_deref());
        let store = match IsolatedStore::resolve(data_dir) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("FAIL: {e}");
                return Some(1);
            }
        };
        let adb_port = IsolatedStore::resolve_adb_server_port(
            cli_adb_port,
            probe.runtime_mode == RuntimeMode::BundledStandalone,
        );
        let runner = ScopedSystemRunner::for_runtime(&store, &probe, adb_port);
        match safe_shutdown(&runner, &probe, &store, &avd_id, &LifecycleTimeouts::default()) {
            Ok(msg) => {
                println!("STOP_OK: {msg}");
                return Some(0);
            }
            Err(e) => {
                eprintln!("STOP_FAIL: {e}");
                return Some(1);
            }
        }
    }

    if has_flag(args, "--bootstrap-play") {
        let probe = RuntimeProbe::detect_with_data_dir(data_dir.as_deref());
        let store = match IsolatedStore::resolve(data_dir) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("BOOTSTRAP_FAIL: {e}");
                return Some(1);
            }
        };
        // Load saved profile so CLI without display flags NEVER overwrites saved display settings or pinned image!
        let mut profile = match store.load_profile_for(&avd_id) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("BOOTSTRAP_FAIL: {e}");
                return Some(1);
            }
        };
        if let Some(req_gib) = parse_flag_value(args, "--disk-gib").and_then(|s| s.parse::<u32>().ok()) {
            let avd_exists = store
                .avd_dir(&avd_id)
                .map(|d| d.join("config.ini").is_file())
                .unwrap_or(false);
            if !avd_exists {
                profile.disk_data_gib = req_gib;
            } else if req_gib < profile.disk_data_gib {
                eprintln!(
                    "BOOTSTRAP_FAIL: SHRINK_REFUSED: 拒絕透過 --disk-gib 縮小既有受管裝置（現為 {} GiB，指定 {} GiB）。",
                    profile.disk_data_gib, req_gib
                );
                return Some(1);
            }
        }
        let headless = has_flag(args, "--headless");
        let shutdown_after = has_flag(args, "--shutdown-after");

        let mut timeouts = LifecycleTimeouts::default();
        if let Some(secs) =
            parse_flag_value(args, "--timeout-secs").and_then(|s| s.parse::<u64>().ok())
        {
            timeouts.boot_completed_timeout = Duration::from_secs(secs);
        }

        let adb_port = IsolatedStore::resolve_adb_server_port(
            cli_adb_port,
            probe.runtime_mode == RuntimeMode::BundledStandalone,
        );
        let runner = ScopedSystemRunner::for_runtime(&store, &probe, adb_port);
        println!("app={APP_NAME} version={APP_VERSION} commit={BUILD_GIT_SHORT} dirty={BUILD_GIT_DIRTY} channel={BUILD_CHANNEL}");
        println!("runtime_origin={:?}", probe.origin);
        println!("runtime_mode={}", probe.runtime_mode.as_str());
        if let Some(p) = adb_port {
            println!("adb_server_port={p}");
        }

        match bootstrap_and_open_play(
            &runner,
            &probe,
            &store,
            &profile,
            headless,
            &timeouts,
            |stage, msg| {
                println!("STAGE[{:?}]: {}", stage, msg);
            },
        ) {
            Ok(report) => {
                println!("BOOTSTRAP_OK=true");
                println!("instance_uid={}", report.instance_uid);
                println!("avd_id={}", report.avd_id);
                println!("serial={}", report.serial);
                println!("api_dir={}", report.api_dir);
                println!("reconnected={}", report.reconnected);
                println!(
                    "provision={}",
                    match report.provision {
                        ProvisionOutcome::CreatedFresh => "created_fresh",
                        ProvisionOutcome::ReusedExisting => "reused_existing",
                    }
                );
                println!("boot_elapsed_ms={}", report.boot_elapsed_ms);
                println!("wm_size={}", report.wm_size);
                println!("wm_density={}", report.wm_density);
                if let Some(sw) = report.display_metrics.smallest_screen_width_dp {
                    println!("smallest_screen_width_dp={sw}");
                }
                println!("screen_layout_size={}", report.display_metrics.screen_layout_size);
                println!(
                    "is_tablet_large_screen={}",
                    report.display_metrics.is_tablet_large_screen
                );
                println!(
                    "hardware_changes_pending_restart={}",
                    report.hardware_changes_pending_restart
                );
                if !report.display_metrics.raw_am_config.is_empty() {
                    println!("am_config={}", report.display_metrics.raw_am_config);
                }
                println!("play_store_path={}", report.play.play_store_path);
                println!("play_store_enabled={}", report.play.play_store_enabled);
                println!("play_services_path={}", report.play.play_services_path);
                println!("play_services_enabled={}", report.play.play_services_enabled);
                println!("foreground_window={}", report.foreground_window);
                println!("configured_disk_gib={}", report.storage.configured_disk_gib);
                if let Some(g) = &report.storage.guest_data {
                    println!("guest_data_filesystem={}", g.filesystem);
                    println!("guest_data_total_kib={}", g.total_kib);
                    println!("guest_data_used_kib={}", g.used_kib);
                    println!("guest_data_avail_kib={}", g.available_kib);
                }
                if let Some(hf) = report.storage.host_free_bytes {
                    println!("host_free_bytes={hf}");
                }
                println!("avd_host_sparse_bytes={}", report.storage.avd_host_sparse_bytes);

                if shutdown_after {
                    match safe_shutdown(&runner, &probe, &store, &report.avd_id, &timeouts) {
                        Ok(msg) => {
                            println!("SHUTDOWN_OK={msg}");
                            return Some(0);
                        }
                        Err(err) => {
                            eprintln!("SHUTDOWN_FAIL={err}");
                            return Some(1);
                        }
                    }
                }
                return Some(0);
            }
            Err(err) => {
                // NEVER blindly kill a pre-existing running VM on CLI failure!
                eprintln!("BOOTSTRAP_FAIL={err}");
                eprintln!("VM_STILL_RUNNING={}", err.vm_still_running);
                return Some(1);
            }
        }
    }

    None
}

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().collect();
    if let Some(code) = run_cli_mode(&args) {
        std::process::exit(code);
    }

    let shot = parse_flag_value(&args, "--screenshot");
    let vm = if has_flag(&args, "--ime-window") {
        let avd = parse_flag_value(&args, "--avd-id").unwrap_or_default();
        let root = parse_flag_value(&args, "--data-dir").map(PathBuf::from);
        let port = parse_flag_value(&args, "--adb-port").and_then(|s| s.parse().ok()).unwrap_or(0);
        match ime_transport::Target::new(root, &avd, port) {
            Ok(target) => Some(target),
            Err(_) => {
                eprintln!("IME window requires a verified running --avd-id, --data-dir and private --adb-port.");
                std::process::exit(1);
            }
        }
    } else {
        None
    };
    let mut opt = eframe::NativeOptions::default();
    opt.viewport = ViewportBuilder::default()
        .with_inner_size([680., 480.])
        .with_min_inner_size([560., 380.]);
    if vm.is_some() {
        opt.viewport = ViewportBuilder::default().with_inner_size([450., 800.]);
    }
    if shot.is_some() || vm.is_some() {
        opt.viewport = opt.viewport.with_active(false);
        #[cfg(target_os = "macos")]
        {
            opt.event_loop_builder = Some(Box::new(|b| {
                use winit::platform::macos::EventLoopBuilderExtMacOS;
                b.with_activate_ignoring_other_apps(false);
            }));
        }
    }

    eframe::run_native(
        APP_NAME,
        opt,
        Box::new(move |cc| {
            let mut fonts = FontDefinitions::default();
            if let Ok(bytes) = std::fs::read("/System/Library/Fonts/Hiragino Sans GB.ttc") {
                fonts
                    .font_data
                    .insert("han".into(), FontData::from_owned(bytes).into());
                fonts
                    .families
                    .get_mut(&FontFamily::Proportional)
                    .unwrap()
                    .push("han".into());
            }
            cc.egui_ctx.set_fonts(fonts);
            if let Some(target) = vm {
                return Ok(Box::new(native_ime::Window::new(target, cc.egui_ctx.clone())));
            }
            cc.egui_ctx
                .style_mut(|s| s.override_text_style = Some(TextStyle::Body));
            Ok(Box::new(MandroiPlayerApp::new(shot)))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apk_picker_distinguishes_selected_user_cancel_and_execution_error() {
        assert_eq!(
            classify_apk_picker_output(true, Some(0), "/tmp/sample.apk\n", ""),
            ApkPickerOutcome::Selected(PathBuf::from("/tmp/sample.apk"))
        );
        assert_eq!(
            classify_apk_picker_output(false, Some(1), "", "execution error: User canceled. (-128)"),
            ApkPickerOutcome::Cancelled
        );
        let non_cancel = classify_apk_picker_output(
            false,
            Some(1),
            "",
            "execution error: Not authorized to send Apple events to System Events. (-1743)",
        );
        assert!(
            matches!(non_cancel, ApkPickerOutcome::Failed(ref m) if m.contains("-1743")),
            "{non_cancel:?}"
        );
        let empty_ok = classify_apk_picker_output(true, Some(0), "   \n", "");
        assert!(matches!(empty_ok, ApkPickerOutcome::Failed(_)), "{empty_ok:?}");
    }

    #[test]
    fn live_state_badge_clearly_separates_checking_not_ready_operational_and_play_foreground() {
        let lock = InstanceLock::new(
            instance::DEFAULT_INSTANCE_ID,
            PathBuf::from("/tmp/root"),
            PathBuf::from("/tmp/root/avd/mandroiplayer-isolated-default.avd"),
            100,
            "Mon Dec 22 23:00:00 2026".into(),
            5620,
        );
        let (_, checking) = live_state_badge(BootStage::WaitingForAdbTarget, &LiveInstanceState::Checking);
        assert!(checking.contains("檢查中"), "{checking}");

        let (_, not_ready) = live_state_badge(
            BootStage::WaitingForBootCompleted,
            &LiveInstanceState::RunningNotReady {
                lock: lock.clone(),
                reason: "offline".into(),
            },
        );
        assert!(not_ready.contains("已在運行（未就緒）"), "{not_ready}");

        let (_, op) = live_state_badge(
            BootStage::Ready,
            &LiveInstanceState::Operational {
                lock: lock.clone(),
                foreground: "com.example.game/.Main".into(),
            },
        );
        assert!(op.contains("可操作"), "{op}");

        let (_, play) = live_state_badge(
            BootStage::Ready,
            &LiveInstanceState::PlayStoreForeground {
                lock,
                foreground: "com.android.vending/.AssetBrowserActivity".into(),
            },
        );
        assert!(play.contains("Play 在前景"), "{play}");

        // Shared CLI/GUI predicate rejects fake Play packages and accepts exact com.android.vending
        assert!(!lifecycle::is_play_store_foreground(
            "mCurrentFocus=Window{1 u0 com.android.vending.fake/.Battle}"
        ));
        assert!(!lifecycle::is_play_store_foreground(
            "mCurrentFocus=Window{2 u0 fake.com.android.vending/.Main}"
        ));
        assert!(lifecycle::is_play_store_foreground(
            "mFocusedApp=ActivityRecord{3 u0 com.android.vending/.AssetBrowserActivity t9}"
        ));
    }
}
