//! MandroiPlayer native macOS desktop app + CLI lifecycle probe harness.
//!
//! Architecture:
//! - `runtime`: Finder-safe runtime / local dev SDK discovery (no shell PATH dependency)
//! - `instance`: Dedicated isolated `ANDROID_AVD_HOME`, landscape Play profile, PID/port locks
//! - `lifecycle`: Verified target selection, real staged boot/HOME/Play readiness, safe shutdown/recovery
//! - `engine`: Preserved legacy SDK controller & unit tests for regression compatibility

#[allow(dead_code)]
mod engine;
mod instance;
mod lifecycle;
mod runtime;

use eframe::egui::*;
use instance::{
    DisplayPreset, InstanceProfile, IsolatedStore, ProvisionOutcome, DISPLAY_PRESETS,
};
use lifecycle::{
    bootstrap_and_open_play, open_play_store_and_verify, safe_recover, safe_shutdown, BootStage,
    LifecycleTimeouts, ReadyReport, SystemRunner,
};
use runtime::{DiagnosticSeverity, RuntimeOrigin, RuntimeProbe};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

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
    Booted(ReadyReport),
    PlayOpened(String),
    Stopped(String),
    Recovered(String),
    Failed(String),
}

struct MandroiPlayerApp {
    probe: RuntimeProbe,
    store: Result<IsolatedStore, String>,
    profile: InstanceProfile,
    stage: BootStage,
    active_report: Option<ReadyReport>,
    status_msg: String,
    error_msg: Option<String>,
    show_advanced: bool,
    progress: Arc<Mutex<LiveProgress>>,
    job: Option<thread::JoinHandle<JobOutcome>>,
    shot: Option<String>,
    frames: u32,
}

impl MandroiPlayerApp {
    fn new(shot: Option<String>) -> Self {
        let probe = RuntimeProbe::detect();
        let store = IsolatedStore::resolve(None);
        let profile = match &store {
            Ok(s) => s
                .profile_path(instance::DEFAULT_INSTANCE_ID)
                .map(|p| InstanceProfile::load_or_default(&p))
                .unwrap_or_default(),
            Err(_) => InstanceProfile::default(),
        };

        let status_msg = if probe.is_bootable() {
            "環境就緒，按「啟動並開啟 Google Play」即可建立或重開受管隔離 Android。".into()
        } else {
            "偵測到缺少必要元件，請先展開下方診斷項目確認。".into()
        };

        Self {
            probe,
            store,
            profile,
            stage: BootStage::Stopped,
            active_report: None,
            status_msg,
            error_msg: None,
            show_advanced: false,
            progress: Arc::new(Mutex::new(LiveProgress {
                stage: BootStage::Stopped,
                detail: String::new(),
                logs: Vec::new(),
            })),
            job: None,
            shot,
            frames: 0,
        }
    }

    fn refresh_env(&mut self) {
        self.probe = RuntimeProbe::detect();
        if let Ok(store) = &self.store {
            if let Ok(Some(lock)) = store.read_lock(&self.profile.id) {
                if !instance::is_system_managed_pid_alive(lock.pid, &lock.avd_id) {
                    self.stage = BootStage::Stopped;
                    self.active_report = None;
                }
            } else if self.job.is_none() {
                self.stage = BootStage::Stopped;
                self.active_report = None;
            }
        }
        self.status_msg = "已完成環境與隔離裝置狀態重新偵測。".into();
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
            p.detail = "準備啟動受管隔離 Android…".into();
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
                Ok(report) => JobOutcome::Booted(report),
                Err(err) => JobOutcome::Failed(err.to_string()),
            }
        }));
    }

    fn start_open_play(&mut self) {
        let Some(report) = self.active_report.clone() else {
            return;
        };
        let Some(adb) = self.probe.adb.clone() else {
            self.error_msg = Some("找不到 ADB 執行檔。".into());
            return;
        };
        self.error_msg = None;
        self.status_msg = "正在開啟 Google Play 商店…".into();
        self.job = Some(thread::spawn(move || {
            let runner = SystemRunner;
            let timeouts = LifecycleTimeouts::default();
            match open_play_store_and_verify(&runner, &adb, &report.serial, &report.avd_id, &timeouts) {
                Ok(focus) => JobOutcome::PlayOpened(format!("已驗證前景視窗：{focus}")),
                Err(err) => JobOutcome::Failed(err.to_string()),
            }
        }));
    }

    fn start_shutdown(&mut self) {
        let Ok(store) = self.store.clone() else {
            return;
        };
        let probe = self.probe.clone();
        let avd_id = self.profile.id.clone();
        self.stage = BootStage::Stopping;
        self.error_msg = None;
        self.status_msg = "正在安全關閉受管隔離裝置…".into();
        self.job = Some(thread::spawn(move || {
            let runner = SystemRunner;
            let timeouts = LifecycleTimeouts::default();
            match safe_shutdown(&runner, &probe, &store, &avd_id, &timeouts) {
                Ok(msg) => JobOutcome::Stopped(msg),
                Err(err) => JobOutcome::Failed(err.to_string()),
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
                Err(err) => JobOutcome::Failed(err.to_string()),
            }
        }));
    }

    fn apply_preset(&mut self, preset: &DisplayPreset) {
        self.profile.width = preset.width;
        self.profile.height = preset.height;
        self.profile.dpi = preset.dpi;
        if let Ok(store) = &self.store {
            if let Ok(path) = store.profile_path(&self.profile.id) {
                match self.profile.save_atomic(&path) {
                    Ok(()) => self.status_msg = format!("已保存顯示設定：{}", preset.label),
                    Err(e) => self.error_msg = Some(e),
                }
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
                Err(_) => JobOutcome::Failed("背景工作執行緒異常中斷".into()),
            };
            match outcome {
                JobOutcome::Booted(report) => {
                    self.stage = BootStage::Ready;
                    self.status_msg = format!(
                        "啟動完成（{}，耗時 {:.1} 秒），請於 Android 視窗內自行登入 Google Play。",
                        report.serial,
                        report.boot_elapsed_ms as f64 / 1000.0
                    );
                    self.active_report = Some(report);
                    self.error_msg = None;
                }
                JobOutcome::PlayOpened(msg) => {
                    self.status_msg = msg;
                    self.error_msg = None;
                }
                JobOutcome::Stopped(msg) => {
                    self.stage = BootStage::Stopped;
                    self.active_report = None;
                    self.status_msg = msg;
                    self.error_msg = None;
                }
                JobOutcome::Recovered(msg) => {
                    self.stage = BootStage::Stopped;
                    self.active_report = None;
                    self.status_msg = msg;
                    self.error_msg = None;
                }
                JobOutcome::Failed(err) => {
                    self.stage = BootStage::Failed;
                    self.error_msg = Some(err);
                }
            }
            self.probe = RuntimeProbe::detect();
        }

        CentralPanel::default()
            .frame(Frame::new().fill(INK).inner_margin(24))
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing = vec2(10., 10.);
                ui.spacing_mut().button_padding = vec2(14., 8.);

                // Header bar
                ui.horizontal(|ui| {
                    ui.label(RichText::new(APP_NAME).size(24.).color(MINT).strong());
                    ui.label(
                        RichText::new(format!(
                            "v{APP_VERSION} · {BUILD_GIT_SHORT} ({BUILD_GIT_DIRTY}) · {BUILD_CHANNEL}"
                        ))
                        .size(12.)
                        .color(SUBTLE),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let busy = self.job.is_some();
                        if ui.add_enabled(!busy, Button::new("重新偵測")).clicked() {
                            self.refresh_env();
                        }
                        let origin_col = match self.probe.origin {
                            RuntimeOrigin::Bundled => MINT,
                            RuntimeOrigin::LocalDevEnvironment => WARN_AMBER,
                            RuntimeOrigin::Missing => ERR_RED,
                        };
                        ui.colored_label(origin_col, self.probe.origin.display_label());
                    });
                });

                ui.separator();

                ScrollArea::vertical().show(ui, |ui| {
                    let busy = self.job.is_some();
                    let is_running = self.active_report.is_some();

                    // Main MuMu-inspired single VM card
                    Frame::new()
                        .fill(CARD_BG)
                        .inner_margin(18)
                        .corner_radius(12)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    ui.label(
                                        RichText::new(&self.profile.display_name)
                                            .size(19.)
                                            .color(Color32::WHITE)
                                            .strong(),
                                    );
                                    let api_label = self
                                        .probe
                                        .preferred_play_image()
                                        .map(|img| img.api_dir.as_str())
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
                                if ui.button(if self.show_advanced { "收合進階與診斷" } else { "進階與診斷" }).clicked() {
                                    self.show_advanced = !self.show_advanced;
                                }
                            });

                            if let Some(report) = &self.active_report {
                                ui.add_space(6.);
                                ui.separator();
                                ui.horizontal_wrapped(|ui| {
                                    ui.colored_label(
                                        MINT,
                                        format!("已驗證目標：{} ({})", report.serial, report.avd_id),
                                    );
                                    if ui.button("複製 ADB Serial").clicked() {
                                        ctx.copy_text(report.serial.clone());
                                        self.status_msg = format!("已複製 {}", report.serial);
                                    }
                                });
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

                    // Status & error banner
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
                    } else {
                        ui.colored_label(MINT, &self.status_msg);
                    }

                    // Diagnostics card (always shown if missing components, or in advanced view)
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
                                ui.label(RichText::new("顯示配置（僅關機時可調整）").strong());
                                ui.add_enabled_ui(!busy && !is_running, |ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        for preset in &DISPLAY_PRESETS {
                                            let selected = self.profile.width == preset.width
                                                && self.profile.height == preset.height
                                                && self.profile.dpi == preset.dpi;
                                            if ui.selectable_label(selected, preset.label).clicked() {
                                                self.apply_preset(preset);
                                            }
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

        if let Some(path) = &self.shot {
            self.frames += 1;
            ctx.request_repaint();
            if self.frames == 90 {
                ctx.send_viewport_cmd(ViewportCommand::Screenshot(Default::default()));
            }
            ctx.input(|i| {
                for ev in &i.events {
                    if let Event::Screenshot { image, .. } = ev {
                        let _ = image::save_buffer(
                            path,
                            image.as_raw(),
                            image.width() as u32,
                            image.height() as u32,
                            image::ColorType::Rgba8,
                        );
                        ctx.send_viewport_cmd(ViewportCommand::Close);
                    }
                }
            });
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
        let mut profile = InstanceProfile::default();
        profile.id = avd_id;
        let headless = has_flag(args, "--headless");
        let shutdown_after = has_flag(args, "--shutdown-after");

        let mut timeouts = LifecycleTimeouts::default();
        if let Some(secs) = parse_flag_value(args, "--timeout-secs").and_then(|s| s.parse::<u64>().ok()) {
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
                println!("avd_id={}", report.avd_id);
                println!("serial={}", report.serial);
                println!("api_dir={}", report.api_dir);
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
                eprintln!("BOOTSTRAP_FAIL={err}");
                let _ = safe_recover(&runner, &probe, &store, &profile.id, &timeouts);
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
        .with_inner_size([680., 460.])
        .with_min_inner_size([560., 360.]);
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
