//! MandroiPlayer native macOS desktop app + CLI lifecycle probe harness.
//!
//! Architecture:
//! - `runtime`: Finder-safe runtime / local dev SDK discovery (no shell PATH dependency)
//! - `instance`: Dedicated isolated `ANDROID_AVD_HOME`, anti-symlink checks, atomic mutex, 4D locks, pinned images
//! - `lifecycle`: 4D target verification, concurrent pipe draining, safe reconnect, verified advanced controls
//! - `engine`: Preserved legacy SDK controller & unit tests for regression compatibility

#[allow(dead_code)]
mod engine;
mod instance;
mod lifecycle;
mod runtime;

use eframe::egui::*;
use instance::{
    inspect_system_process, DisplayPreset, InstanceLock, InstanceProfile, IsolatedStore,
    LockInspection, ProvisionOutcome, DISPLAY_PRESETS,
};
use lifecycle::{
    apply_managed_display, bootstrap_and_open_play, install_managed_apk,
    open_play_store_and_verify, reset_managed_display, safe_recover, safe_shutdown,
    send_managed_key, toggle_managed_fullscreen, BootStage, LifecycleTimeouts, ReadyReport,
    SystemRunner,
};
use runtime::{DiagnosticSeverity, RuntimeOrigin, RuntimeProbe};
use std::path::PathBuf;
use std::process::Command;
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
    Booted(ReadyReport, Option<InstanceLock>),
    ActionMessage(String),
    Stopped(String),
    Recovered(String),
    Failed { message: String, vm_still_running: bool },
}

struct MandroiPlayerApp {
    probe: RuntimeProbe,
    store: Result<IsolatedStore, String>,
    profile: InstanceProfile,
    stage: BootStage,
    active_lock: Option<InstanceLock>,
    active_report: Option<ReadyReport>,
    status_msg: String,
    error_msg: Option<String>,
    show_advanced: bool,
    // Restored legacy advanced display inputs (applied ONLY to verified managed VM)
    custom_width: u32,
    custom_height: u32,
    custom_landscape: bool,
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

        let custom_width = profile.width;
        let custom_height = profile.height;

        let mut app = Self {
            probe,
            store,
            profile,
            stage: BootStage::Stopped,
            active_lock: None,
            active_report: None,
            status_msg: String::new(),
            error_msg: None,
            show_advanced: false,
            custom_width,
            custom_height,
            custom_landscape: true,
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
        app.sync_live_state();
        app
    }

    fn is_vm_running(&self) -> bool {
        self.active_lock.is_some()
    }

    /// Reconciles GUI state against the actual managed lockfile and OS process table
    /// so GUI reopen or partial failure always preserves truthful running state & safe shutdown.
    fn sync_live_state(&mut self) {
        self.probe = RuntimeProbe::detect();
        if let Ok(store) = &self.store {
            match store.inspect_lock(&self.profile.id, inspect_system_process) {
                LockInspection::ActiveManaged(lock) => {
                    self.status_msg = format!(
                        "偵測到執行中的受管隔離裝置（{}，PID {}），可直接開啟 Play、使用進階控制或安全關機。",
                        lock.serial, lock.pid
                    );
                    self.active_lock = Some(lock);
                    if self.stage == BootStage::Stopped {
                        self.stage = BootStage::Ready;
                    }
                }
                LockInspection::NoLock => {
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
                }
                LockInspection::StaleDead { lock } => {
                    self.active_lock = None;
                    self.active_report = None;
                    self.stage = BootStage::Stopped;
                    self.status_msg = format!(
                        "偵測到前次受管行程（PID {}）殘留失效鎖檔，請按「異常安全復原」或直接啟動自動清理。",
                        lock.pid
                    );
                }
                LockInspection::IdentityConflict { lock, reason } => {
                    self.active_lock = None;
                    self.active_report = None;
                    self.stage = BootStage::Failed;
                    self.error_msg = Some(format!(
                        "鎖檔 PID {} 發生身分衝突（{reason}），已拒絕操作該行程；請點選「異常安全復原」。",
                        lock.pid
                    ));
                }
                LockInspection::UnreadableOrCorrupt(reason) => {
                    self.active_lock = None;
                    self.active_report = None;
                    self.stage = BootStage::Failed;
                    self.error_msg = Some(format!(
                        "受管鎖檔無法讀取或已損毀（{reason}），已保留鎖檔避免誤判存活實例。"
                    ));
                }
            }
        }
    }

    fn refresh_env(&mut self) {
        self.error_msg = None;
        self.status_msg.clear();
        self.sync_live_state();
        if self.error_msg.is_none() && self.active_lock.is_none() {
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

        self.job = Some(thread::spawn(move || {
            let runner = SystemRunner;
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
        f: impl FnOnce(&SystemRunner, PathBuf, IsolatedStore, InstanceLock) -> Result<String, lifecycle::LifecycleError>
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
        self.error_msg = None;
        self.status_msg = status_label.to_owned();
        self.job = Some(thread::spawn(move || {
            let runner = SystemRunner;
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
                    message: format!("開啟檔案選取器失敗：{e}"),
                    remediation: "確認 macOS 檔案對話框可用後重試。".into(),
                    vm_still_running: true,
                })?;
            if !o.status.success() {
                return Ok("已取消安裝 APK。".into());
            }
            let apk = PathBuf::from(String::from_utf8_lossy(&o.stdout).trim());
            install_managed_apk(
                runner,
                &adb,
                &store,
                &lock,
                &apk,
                Duration::from_secs(90),
            )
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
        self.job = Some(thread::spawn(move || {
            let runner = SystemRunner;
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
        self.job = Some(thread::spawn(move || {
            let runner = SystemRunner;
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
            {
                let p = self.progress.lock().unwrap();
                if self.stage != BootStage::Stopping {
                    self.stage = p.stage;
                    if !p.detail.is_empty() {
                        self.status_msg = p.detail.clone();
                    }
                }
            }
            ctx.request_repaint_after(Duration::from_millis(200));
        }

        if self.job.as_ref().is_some_and(|j| j.is_finished()) {
            let outcome = match self.job.take().unwrap().join() {
                Ok(o) => o,
                Err(_) => JobOutcome::Failed {
                    message: "背景工作執行緒異常中斷".into(),
                    vm_still_running: false,
                },
            };
            match outcome {
                JobOutcome::Booted(report, lock) => {
                    self.stage = BootStage::Ready;
                    self.status_msg = if report.reconnected {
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
                    self.active_lock = lock;
                    self.active_report = Some(report);
                    self.error_msg = None;
                }
                JobOutcome::ActionMessage(msg) => {
                    self.status_msg = msg;
                    self.error_msg = None;
                }
                JobOutcome::Stopped(msg) => {
                    self.stage = BootStage::Stopped;
                    self.active_lock = None;
                    self.active_report = None;
                    self.status_msg = msg;
                    self.error_msg = None;
                }
                JobOutcome::Recovered(msg) => {
                    self.stage = BootStage::Stopped;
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
                    // Re-sync truth from disk/OS so running VM stays controllable & safely stoppable!
                    self.sync_live_state();
                    if !vm_still_running && self.active_lock.is_none() {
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
                            RuntimeOrigin::Bundled => (MINT, "內建 Runtime"),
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
                                            "{} vCPU · {} MiB · {} × {} · {} DPI · Google Play ({})",
                                            self.profile.vcpu,
                                            self.profile.ram_mib,
                                            self.profile.width,
                                            self.profile.height,
                                            self.profile.dpi,
                                            api_label
                                        ))
                                        .color(SUBTLE),
                                    );
                                });
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let badge_col = match self.stage {
                                        BootStage::Ready => MINT,
                                        BootStage::Failed => ERR_RED,
                                        BootStage::Stopped => SUBTLE,
                                        _ => WARN_AMBER,
                                    };
                                    ui.label(
                                        RichText::new(format!("● {}", self.stage.label()))
                                            .color(badge_col)
                                            .strong(),
                                    );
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
                                    if primary_button(ui, !busy, "開啟 Google Play") {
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
                                ui.label(
                                    RichText::new(format!(
                                        "顯示：{} / {} · Play 商店：已啟用 · Play 服務：已啟用",
                                        report.wm_size, report.wm_density
                                    ))
                                    .size(12.)
                                    .color(SUBTLE),
                                );
                                ui.label(
                                    RichText::new(format!("前景狀態：{}", report.foreground_window))
                                        .size(12.)
                                        .color(SUBTLE),
                                );
                            }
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
                                    });
                                });

                                ui.separator();
                                ui.label(
                                    RichText::new(
                                        "進階控制（僅對四維驗明身分之受管隔離裝置生效）",
                                    )
                                    .strong(),
                                );
                                ui.add_enabled_ui(!busy && is_running, |ui| {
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

    if has_flag(args, "--probe-runtime") {
        let probe = RuntimeProbe::detect();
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

    let data_dir = parse_flag_value(args, "--data-dir").map(PathBuf::from);
    let avd_id = parse_flag_value(args, "--avd-id")
        .unwrap_or_else(|| instance::DEFAULT_INSTANCE_ID.into());

    if has_flag(args, "--recover") {
        let probe = RuntimeProbe::detect();
        let store = match IsolatedStore::resolve(data_dir) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("FAIL: {e}");
                return Some(1);
            }
        };
        let runner = SystemRunner;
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
        let probe = RuntimeProbe::detect();
        let store = match IsolatedStore::resolve(data_dir) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("FAIL: {e}");
                return Some(1);
            }
        };
        let runner = SystemRunner;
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
        let probe = RuntimeProbe::detect();
        let store = match IsolatedStore::resolve(data_dir) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("BOOTSTRAP_FAIL: {e}");
                return Some(1);
            }
        };
        // Load saved profile so CLI without display flags NEVER overwrites saved display settings or pinned image!
        let profile = match store.load_profile_for(&avd_id) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("BOOTSTRAP_FAIL: {e}");
                return Some(1);
            }
        };
        let headless = has_flag(args, "--headless");
        let shutdown_after = has_flag(args, "--shutdown-after");

        let mut timeouts = LifecycleTimeouts::default();
        if let Some(secs) =
            parse_flag_value(args, "--timeout-secs").and_then(|s| s.parse::<u64>().ok())
        {
            timeouts.boot_completed_timeout = Duration::from_secs(secs);
        }

        let runner = SystemRunner;
        println!("app={APP_NAME} version={APP_VERSION} commit={BUILD_GIT_SHORT} dirty={BUILD_GIT_DIRTY} channel={BUILD_CHANNEL}");
        println!("runtime_origin={:?}", probe.origin);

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
                println!("play_store_path={}", report.play.play_store_path);
                println!("play_store_enabled={}", report.play.play_store_enabled);
                println!("play_services_path={}", report.play.play_services_path);
                println!("play_services_enabled={}", report.play.play_services_enabled);
                println!("foreground_window={}", report.foreground_window);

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
    let mut opt = eframe::NativeOptions::default();
    opt.viewport = ViewportBuilder::default()
        .with_inner_size([680., 480.])
        .with_min_inner_size([560., 380.]);
    if shot.is_some() {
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
            cc.egui_ctx
                .style_mut(|s| s.override_text_style = Some(TextStyle::Body));
            Ok(Box::new(MandroiPlayerApp::new(shot)))
        }),
    )
}
