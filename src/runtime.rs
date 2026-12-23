//! Finder-safe runtime and Android SDK component discovery.
//!
//! Never relies on interactive shell PATH (e.g. zsh/Homebrew profiles). Probes
//! bundled app resources first, then explicit environment overrides and
//! standard macOS local developer SDK directories, clearly distinguishing
//! bundled runtimes from local development dependencies.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

pub const PLAY_TAG: &str = "google_apis_playstore";
pub const TARGET_ABI: &str = "arm64-v8a";
pub const STANDALONE_MARKER_FILE: &str = ".standalone-runtime";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeMode {
    /// Standard mode (public candidate / local dev prototype):
    /// searches Bundled -> ManagedRuntime -> LocalDevEnvironment.
    Standard,
    /// Standalone single-file local bundle (`Info.plist` `MandroiPlayerRuntimeMode=bundled-standalone`
    /// or `Contents/Resources/runtime/.standalone-runtime`):
    /// ONLY permits `Contents/Resources/runtime` and NEVER falls back to external SDK / PATH / env vars.
    BundledStandalone,
}

impl RuntimeMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::BundledStandalone => "bundled-standalone",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuntimeOrigin {
    /// Runtime bundled inside `MandroiPlayer.app/Contents/Resources/runtime`.
    Bundled,
    /// User-consented runtime downloaded & SHA-1 verified into writable managed directory.
    ManagedRuntime,
    /// Local developer Android SDK (dev prototype verification only; not zero-dep distribution).
    LocalDevEnvironment,
    /// No usable runtime directory discovered.
    Missing,
}

impl RuntimeOrigin {
    pub fn display_label(&self) -> &'static str {
        match self {
            Self::Bundled => "內建獨立 Runtime（本機單檔離線版）",
            Self::ManagedRuntime => "受管使用者 Runtime（經使用者同意下載並通過 SHA-1 核實）",
            Self::LocalDevEnvironment => "本機開發環境（僅供本機驗證，非零依賴公開分發）",
            Self::Missing => "未偵測到可用 Runtime",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaySystemImage {
    /// Directory name under `system-images/`, e.g. `android-37.0` or `android-35`.
    pub api_dir: String,
    /// Numeric API major/minor tuple for deterministic sorting (highest first).
    pub api_sort_key: (u32, u32),
    /// Relative sysdir written to `config.ini`, e.g. `system-images/android-37.0/google_apis_playstore/arm64-v8a/`.
    pub rel_sysdir: String,
    /// Absolute directory on disk.
    pub abs_dir: PathBuf,
    /// Optional `Pkg.Revision` parsed from `source.properties`.
    pub pkg_revision: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiagnosticSeverity {
    Error,
    Warning,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiagnosticItem {
    pub severity: DiagnosticSeverity,
    pub code: &'static str,
    pub component: &'static str,
    pub message: String,
    pub remediation: String,
}

#[derive(Clone, Debug)]
pub struct ProbeEnv {
    pub exe_path: Option<PathBuf>,
    pub home_dir: Option<PathBuf>,
    pub managed_runtime_root: Option<PathBuf>,
    pub explicit_sdk_root: Option<PathBuf>,
    pub android_home: Option<PathBuf>,
    pub android_sdk_root: Option<PathBuf>,
    pub runtime_mode_override: Option<RuntimeMode>,
}

impl ProbeEnv {
    pub fn from_process() -> Self {
        Self::from_process_with_data_dir(None)
    }

    pub fn from_process_with_data_dir(override_data_dir: Option<&Path>) -> Self {
        let home_dir = env::var_os("HOME").map(PathBuf::from);
        let managed_data_root = if let Some(d) = override_data_dir {
            Some(d.to_path_buf())
        } else if let Some(env_root) = env::var_os("MANDROIPLAYER_HOME").filter(|v| !v.is_empty()) {
            Some(PathBuf::from(env_root))
        } else {
            home_dir
                .as_ref()
                .map(|h| h.join("Library/Application Support/MandroiPlayer"))
        };
        Self {
            exe_path: env::current_exe().ok(),
            home_dir,
            managed_runtime_root: managed_data_root.map(|r| r.join("runtime")),
            explicit_sdk_root: env::var_os("MANDROIPLAYER_SDK_ROOT").map(PathBuf::from),
            android_home: env::var_os("ANDROID_HOME").map(PathBuf::from),
            android_sdk_root: env::var_os("ANDROID_SDK_ROOT").map(PathBuf::from),
            runtime_mode_override: None,
        }
    }
}

pub fn detect_bundle_runtime_mode(exe_path: Option<&Path>) -> RuntimeMode {
    if env!("MANDROIPLAYER_BUILD_CHANNEL") == "local-standalone-offline" {
        return RuntimeMode::BundledStandalone;
    }
    let Some(exe) = exe_path else {
        return RuntimeMode::Standard;
    };
    let Some(contents_dir) = exe.parent().and_then(|p| p.parent()) else {
        return RuntimeMode::Standard;
    };
    // 1. Authoritative Info.plist marker (`MandroiPlayerRuntimeMode = bundled-standalone`)
    let plist_path = contents_dir.join("Info.plist");
    if plist_path.is_file() && std::process::Command::new("/usr/bin/plutil")
        .args(["-extract", "MandroiPlayerRuntimeMode", "raw", "-o", "-"])
        .arg(&plist_path).output().is_ok_and(|o| o.status.success()
            && String::from_utf8_lossy(&o.stdout).trim() == "bundled-standalone") {
        return RuntimeMode::BundledStandalone;
    }
    if let Ok(plist_text) = fs::read_to_string(&plist_path) {
        if plist_declares_bundled_standalone(&plist_text) {
            return RuntimeMode::BundledStandalone;
        }
    }
    // 2. Fallback marker file inside bundled runtime directory
    if contents_dir
        .join("Resources")
        .join("runtime")
        .join(STANDALONE_MARKER_FILE)
        .is_file()
    {
        return RuntimeMode::BundledStandalone;
    }
    RuntimeMode::Standard
}

fn plist_declares_bundled_standalone(plist_xml: &str) -> bool {
    let key_tag = "<key>MandroiPlayerRuntimeMode</key>";
    let Some(idx) = plist_xml.find(key_tag) else {
        return false;
    };
    let rest = plist_xml[idx + key_tag.len()..].trim_start();
    rest.starts_with("<string>bundled-standalone</string>")
}

#[derive(Clone, Debug)]
pub struct RuntimeProbe {
    pub runtime_mode: RuntimeMode,
    pub origin: RuntimeOrigin,
    pub root: Option<PathBuf>,
    pub adb: Option<PathBuf>,
    pub emulator: Option<PathBuf>,
    pub avdmanager: Option<PathBuf>,
    pub sdkmanager: Option<PathBuf>,
    pub play_images: Vec<PlaySystemImage>,
    pub diagnostics: Vec<DiagnosticItem>,
    pub searched_roots: Vec<PathBuf>,
}

impl RuntimeProbe {
    pub fn detect() -> Self {
        Self::detect_with_env(&ProbeEnv::from_process())
    }

    pub fn detect_with_data_dir(override_data_dir: Option<&Path>) -> Self {
        Self::detect_with_env(&ProbeEnv::from_process_with_data_dir(override_data_dir))
    }

    pub fn detect_with_env(probe_env: &ProbeEnv) -> Self {
        let runtime_mode = probe_env
            .runtime_mode_override
            .unwrap_or_else(|| detect_bundle_runtime_mode(probe_env.exe_path.as_deref()));

        let mut searched_roots = Vec::new();
        let mut candidates: Vec<(RuntimeOrigin, PathBuf)> = Vec::new();

        // 1. Highest priority: bundled runtime inside .app bundle (`Contents/Resources/runtime`)
        if let Some(exe) = &probe_env.exe_path {
            if let Some(macos_dir) = exe.parent() {
                if let Some(contents_dir) = macos_dir.parent() {
                    let bundled = contents_dir.join("Resources").join("runtime");
                    candidates.push((RuntimeOrigin::Bundled, bundled));
                }
            }
        }

        // Strict no-fallback boundary: BundledStandalone NEVER probes ManagedRuntime or external SDKs!
        if runtime_mode == RuntimeMode::Standard {
            // 2. User-consented managed runtime (installed via First-Run Runtime Setup)
            if let Some(managed_rt) = &probe_env.managed_runtime_root {
                if !managed_rt.as_os_str().is_empty() {
                    candidates.push((RuntimeOrigin::ManagedRuntime, managed_rt.clone()));
                }
            }

            // 3. Explicit dev override and standard SDK env vars
            for path_opt in [
                &probe_env.explicit_sdk_root,
                &probe_env.android_home,
                &probe_env.android_sdk_root,
            ] {
                if let Some(p) = path_opt {
                    if !p.as_os_str().is_empty() {
                        candidates.push((RuntimeOrigin::LocalDevEnvironment, p.clone()));
                    }
                }
            }

            // 4. Standard macOS/Linux user SDK directories (Finder-safe: no shell PATH needed)
            if let Some(home) = &probe_env.home_dir {
                candidates.push((
                    RuntimeOrigin::LocalDevEnvironment,
                    home.join("Library/Android/sdk"),
                ));
                candidates.push((RuntimeOrigin::LocalDevEnvironment, home.join("Android/Sdk")));
            }
        }

        // Deduplicate while preserving priority order
        let mut unique: Vec<(RuntimeOrigin, PathBuf)> = Vec::new();
        for (origin, path) in candidates {
            if !unique.iter().any(|(_, existing)| existing == &path) {
                searched_roots.push(path.clone());
                unique.push((origin, path));
            }
        }

        // Pick first existing directory that has at least one tool or is an existing SDK root
        let mut selected: Option<(RuntimeOrigin, PathBuf)> = None;
        for (origin, path) in &unique {
            if path.is_dir()
                && (is_executable_file(&path.join("platform-tools/adb"))
                    || is_executable_file(&path.join("emulator/emulator")))
            {
                selected = Some((origin.clone(), path.clone()));
                break;
            }
        }
        if selected.is_none() {
            for (origin, path) in &unique {
                if path.is_dir()
                    && (path.join("platform-tools/adb").is_file()
                        || path.join("emulator/emulator").is_file())
                {
                    selected = Some((origin.clone(), path.clone()));
                    break;
                }
            }
        }
        if selected.is_none() {
            for (origin, path) in &unique {
                if path.is_dir() {
                    selected = Some((origin.clone(), path.clone()));
                    break;
                }
            }
        }

        let (origin, root) = match selected {
            Some((o, r)) => (o, Some(r)),
            None => (RuntimeOrigin::Missing, None),
        };

        let tool = |rel: &str| {
            root.as_ref()
                .map(|r| r.join(rel))
                .filter(|p| is_executable_file(p))
        };

        let adb = tool("platform-tools/adb");
        let emulator = tool("emulator/emulator");
        let avdmanager =
            tool("cmdline-tools/latest/bin/avdmanager").or_else(|| tool("tools/bin/avdmanager"));
        let sdkmanager =
            tool("cmdline-tools/latest/bin/sdkmanager").or_else(|| tool("tools/bin/sdkmanager"));
        let play_images = root
            .as_deref()
            .map(discover_play_arm64_images)
            .unwrap_or_default();

        let mut diagnostics = Vec::new();

        if root.is_none() {
            if runtime_mode == RuntimeMode::BundledStandalone {
                diagnostics.push(DiagnosticItem {
                    severity: DiagnosticSeverity::Error,
                    code: "MISSING_BUNDLED_RUNTIME",
                    component: "內建獨立 Runtime",
                    message: "獨立單檔封裝版缺少 Contents/Resources/runtime，且嚴格禁止靜默回退到外部 Android SDK。".into(),
                    remediation: "請重新由完整的本機單檔離線 DMG 複製 MandroiPlayer.app，勿刪除包內 runtime 目錄。".into(),
                });
            } else {
                diagnostics.push(DiagnosticItem {
                    severity: DiagnosticSeverity::Error,
                    code: "MISSING_RUNTIME_ROOT",
                    component: "Android Runtime / SDK",
                    message: "未偵測到內建 Runtime、受管使用者 Runtime 或本機 Android SDK 目錄。".into(),
                    remediation: "請使用 App 內「首次準備（First-Run Runtime Setup）」在自行同意官方條款後下載核實元件，或於開發機安裝 Android SDK。".into(),
                });
            }
        } else {
            let root_path = root.as_deref().unwrap();
            if emulator.is_none() {
                if root_path.join("emulator/emulator").is_file() {
                    diagnostics.push(DiagnosticItem {
                        severity: DiagnosticSeverity::Error,
                        code: "EMULATOR_NOT_EXECUTABLE",
                        component: "Android Emulator",
                        message: "偵測到 emulator/emulator 檔案但缺少可執行權限，不得視為可用工具。".into(),
                        remediation: "請檢查檔案完整性並授予可執行權限（chmod +x）後重新偵測。".into(),
                    });
                } else {
                    diagnostics.push(DiagnosticItem {
                        severity: DiagnosticSeverity::Error,
                        code: "MISSING_EMULATOR",
                        component: "Android Emulator",
                        message: "找不到 emulator/emulator 執行檔。".into(),
                        remediation: "請於 Android SDK 安裝 Android Emulator 元件後重新偵測。".into(),
                    });
                }
            }
            if adb.is_none() {
                if root_path.join("platform-tools/adb").is_file() {
                    diagnostics.push(DiagnosticItem {
                        severity: DiagnosticSeverity::Error,
                        code: "ADB_NOT_EXECUTABLE",
                        component: "Android Platform-Tools (ADB)",
                        message: "偵測到 platform-tools/adb 檔案但缺少可執行權限，不得視為可用工具。".into(),
                        remediation: "請檢查檔案完整性並授予可執行權限（chmod +x）後重新偵測。".into(),
                    });
                } else {
                    diagnostics.push(DiagnosticItem {
                        severity: DiagnosticSeverity::Error,
                        code: "MISSING_ADB",
                        component: "Android Platform-Tools (ADB)",
                        message: "找不到 platform-tools/adb 執行檔。".into(),
                        remediation: "請於 Android SDK 安裝 Android SDK Platform-Tools 元件後重新偵測。".into(),
                    });
                }
            }
            if play_images.is_empty() {
                diagnostics.push(DiagnosticItem {
                    severity: DiagnosticSeverity::Error,
                    code: "MISSING_PLAY_IMAGE",
                    component: "ARM64 Google Play System Image",
                    message: "找不到含 Google Play 的 ARM64 系統映像（system-images/android-*/google_apis_playstore/arm64-v8a）。".into(),
                    remediation: "請安裝支援 arm64-v8a 且附帶 Google Play 的官方系統映像（須包含 system.img、kernel-ranchu、ramdisk.img）。".into(),
                });
            }
            if origin == RuntimeOrigin::LocalDevEnvironment {
                diagnostics.push(DiagnosticItem {
                    severity: DiagnosticSeverity::Warning,
                    code: "LOCAL_DEV_RUNTIME_ONLY",
                    component: "分發範圍提醒",
                    message: "目前使用本機開發環境 Android SDK，僅供本機開發與端對端驗證，不等同全新 Mac 零依賴公開分發。".into(),
                    remediation: "公開零依賴分發須先解決 Google Play / GMS 與系統映像之合法再散佈授權（詳見 docs/dmg-play-bootstrap-prototype.md）。".into(),
                });
            }
        }

        Self {
            runtime_mode,
            origin,
            root,
            adb,
            emulator,
            avdmanager,
            sdkmanager,
            play_images,
            diagnostics,
            searched_roots,
        }
    }

    pub fn is_bootable(&self) -> bool {
        self.adb.is_some() && self.emulator.is_some() && !self.play_images.is_empty()
    }

    pub fn preferred_play_image(&self) -> Option<&PlaySystemImage> {
        self.play_images.first()
    }

    pub fn error_summary(&self) -> Vec<String> {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == DiagnosticSeverity::Error)
            .map(|d| format!("[{}] {}: {}（建議：{}）", d.code, d.component, d.message, d.remediation))
            .collect()
    }
}

pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn discover_play_arm64_images(sdk_root: &Path) -> Vec<PlaySystemImage> {
    let sys_images_dir = sdk_root.join("system-images");
    let entries = match fs::read_dir(&sys_images_dir) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };

    let mut found = Vec::new();
    for entry in entries.flatten() {
        let api_dir_name = match entry.file_name().into_string() {
            Ok(s) if s.starts_with("android-") => s,
            _ => continue,
        };
        let abi_dir = entry.path().join(PLAY_TAG).join(TARGET_ABI);
        if !abi_dir.is_dir() {
            continue;
        }
        // Verify minimal required boot files are present so half-downloaded images fail clearly
        let has_system = abi_dir.join("system.img").is_file();
        let has_kernel = abi_dir.join("kernel-ranchu").is_file()
            || abi_dir.join("kernel-ranchu-64").is_file();
        let has_ramdisk = abi_dir.join("ramdisk.img").is_file();
        if !(has_system && has_kernel && has_ramdisk) {
            continue;
        }

        let pkg_revision = read_source_property(&abi_dir.join("source.properties"), "Pkg.Revision");
        let api_sort_key = parse_api_sort_key(&api_dir_name);
        let rel_sysdir = format!("system-images/{api_dir_name}/{PLAY_TAG}/{TARGET_ABI}/");

        found.push(PlaySystemImage {
            api_dir: api_dir_name,
            api_sort_key,
            rel_sysdir,
            abs_dir: abi_dir,
            pkg_revision,
        });
    }

    // Highest API level first, then lexicographical tie-breaker
    found.sort_by(|a, b| {
        b.api_sort_key
            .cmp(&a.api_sort_key)
            .then_with(|| b.api_dir.cmp(&a.api_dir))
    });
    found
}

fn parse_api_sort_key(api_dir: &str) -> (u32, u32) {
    let rest = api_dir.strip_prefix("android-").unwrap_or(api_dir);
    let numeric_part = rest.split('-').next().unwrap_or(rest);
    let mut parts = numeric_part.split('.');
    let major = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    (major, minor)
}

fn read_source_property(path: &Path, key: &str) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            if k.trim() == key {
                return Some(v.trim().to_owned());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!(
            "mandroiplayer-runtime-test-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn populate_fake_sdk(root: &Path, apis: &[&str], with_adb: bool, with_emulator: bool) {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        if with_adb {
            fs::create_dir_all(root.join("platform-tools")).unwrap();
            let p = root.join("platform-tools/adb");
            fs::write(&p, "placeholder-adb").unwrap();
            #[cfg(unix)]
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
        if with_emulator {
            fs::create_dir_all(root.join("emulator")).unwrap();
            let p = root.join("emulator/emulator");
            fs::write(&p, "placeholder-emulator").unwrap();
            #[cfg(unix)]
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
        for api in apis {
            let img_dir = root
                .join("system-images")
                .join(api)
                .join(PLAY_TAG)
                .join(TARGET_ABI);
            fs::create_dir_all(&img_dir).unwrap();
            fs::write(img_dir.join("system.img"), b"img").unwrap();
            fs::write(img_dir.join("kernel-ranchu"), b"kern").unwrap();
            fs::write(img_dir.join("ramdisk.img"), b"ram").unwrap();
            fs::write(img_dir.join("source.properties"), "Pkg.Revision=8\n").unwrap();
        }
    }

    #[test]
    fn finder_minimal_env_discovers_standard_macos_sdk_without_path() {
        let fake_home = make_temp_dir("finder-home");
        let sdk = fake_home.join("Library/Android/sdk");
        populate_fake_sdk(&sdk, &["android-35", "android-37.0"], true, true);

        let env = ProbeEnv {
            exe_path: Some(fake_home.join("MandroiPlayer.app/Contents/MacOS/MandroiPlayer")),
            home_dir: Some(fake_home.clone()),
            managed_runtime_root: None,
            explicit_sdk_root: None,
            android_home: None,
            android_sdk_root: None,
            runtime_mode_override: None,
        };
        let probe = RuntimeProbe::detect_with_env(&env);
        assert_eq!(probe.origin, RuntimeOrigin::LocalDevEnvironment);
        assert!(probe.is_bootable());
        assert_eq!(probe.preferred_play_image().unwrap().api_dir, "android-37.0");
        assert!(probe
            .diagnostics
            .iter()
            .any(|d| d.code == "LOCAL_DEV_RUNTIME_ONLY"));

        let _ = fs::remove_dir_all(&fake_home);
    }

    #[test]
    fn bundled_runtime_takes_precedence_over_local_sdk() {
        let base = make_temp_dir("bundled");
        let app_root = base.join("MandroiPlayer.app");
        let exe = app_root.join("Contents/MacOS/MandroiPlayer");
        let bundled_rt = app_root.join("Contents/Resources/runtime");
        let local_sdk = base.join("Library/Android/sdk");

        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        populate_fake_sdk(&bundled_rt, &["android-35"], true, true);
        populate_fake_sdk(&local_sdk, &["android-37.0"], true, true);

        let env = ProbeEnv {
            exe_path: Some(exe),
            home_dir: Some(base.clone()),
            managed_runtime_root: None,
            explicit_sdk_root: None,
            android_home: None,
            android_sdk_root: None,
            runtime_mode_override: None,
        };
        let probe = RuntimeProbe::detect_with_env(&env);
        assert_eq!(probe.origin, RuntimeOrigin::Bundled);
        assert_eq!(probe.root.as_deref(), Some(bundled_rt.as_path()));
        assert!(probe.is_bootable());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn missing_components_produce_specific_diagnostics() {
        let base = make_temp_dir("missing-parts");
        let sdk = base.join("Library/Android/sdk");
        populate_fake_sdk(&sdk, &[], false, true);

        let env = ProbeEnv {
            exe_path: None,
            home_dir: Some(base.clone()),
            managed_runtime_root: None,
            explicit_sdk_root: None,
            android_home: None,
            android_sdk_root: None,
            runtime_mode_override: None,
        };
        let probe = RuntimeProbe::detect_with_env(&env);
        assert!(!probe.is_bootable());
        let codes: Vec<&str> = probe.diagnostics.iter().map(|d| d.code).collect();
        assert!(codes.contains(&"MISSING_ADB"), "{codes:?}");
        assert!(codes.contains(&"MISSING_PLAY_IMAGE"), "{codes:?}");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn missing_sdk_root_reports_missing_runtime_root() {
        let base = make_temp_dir("no-sdk");
        let env = ProbeEnv {
            exe_path: None,
            home_dir: Some(base.clone()),
            managed_runtime_root: None,
            explicit_sdk_root: None,
            android_home: None,
            android_sdk_root: None,
            runtime_mode_override: None,
        };
        let probe = RuntimeProbe::detect_with_env(&env);
        assert_eq!(probe.origin, RuntimeOrigin::Missing);
        assert!(!probe.is_bootable());
        assert!(probe
            .diagnostics
            .iter()
            .any(|d| d.code == "MISSING_RUNTIME_ROOT"));

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn non_executable_tool_placeholders_are_rejected_with_diagnostic() {
        use std::os::unix::fs::PermissionsExt;

        let base = make_temp_dir("non-exec-tools");
        let sdk = base.join("Library/Android/sdk");
        populate_fake_sdk(&sdk, &["android-37.0"], true, true);

        // Strip execute bits (0o644) on both placeholder files — NEVER execute them!
        let adb_path = sdk.join("platform-tools/adb");
        let emu_path = sdk.join("emulator/emulator");
        fs::set_permissions(&adb_path, fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(&emu_path, fs::Permissions::from_mode(0o644)).unwrap();

        let env = ProbeEnv {
            exe_path: None,
            home_dir: Some(base.clone()),
            managed_runtime_root: None,
            explicit_sdk_root: None,
            android_home: None,
            android_sdk_root: None,
            runtime_mode_override: None,
        };
        let probe = RuntimeProbe::detect_with_env(&env);
        assert!(probe.adb.is_none(), "non-executable adb must not be reported available");
        assert!(probe.emulator.is_none(), "non-executable emulator must not be reported available");
        assert!(!probe.is_bootable());
        let codes: Vec<&str> = probe.diagnostics.iter().map(|d| d.code).collect();
        assert!(codes.contains(&"ADB_NOT_EXECUTABLE"), "{codes:?}");
        assert!(codes.contains(&"EMULATOR_NOT_EXECUTABLE"), "{codes:?}");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn standalone_mode_never_falls_back_to_external_sdk_when_missing_components() {
        let base = make_temp_dir("standalone-no-fallback");
        let app_root = base.join("MandroiPlayer.app");
        let exe = app_root.join("Contents/MacOS/MandroiPlayer");
        let plist = app_root.join("Contents/Info.plist");
        let bundled_rt = app_root.join("Contents/Resources/runtime");
        let ext_sdk = base.join("external-sdk");
        let home_sdk = base.join("Library/Android/sdk");

        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(
            &plist,
            "<plist><dict><key>MandroiPlayerRuntimeMode</key>\n<string>bundled-standalone</string></dict></plist>",
        )
        .unwrap();
        // Populate complete valid external SDKs in BOTH ANDROID_SDK_ROOT and HOME/Library/Android/sdk
        populate_fake_sdk(&ext_sdk, &["android-37.0"], true, true);
        populate_fake_sdk(&home_sdk, &["android-37.0"], true, true);

        let make_env = || ProbeEnv {
            exe_path: Some(exe.clone()),
            home_dir: Some(base.clone()),
            managed_runtime_root: Some(ext_sdk.clone()),
            explicit_sdk_root: Some(ext_sdk.clone()),
            android_home: Some(ext_sdk.clone()),
            android_sdk_root: Some(ext_sdk.clone()),
            runtime_mode_override: None,
        };

        #[cfg(target_os = "macos")]
        assert!(std::process::Command::new("/usr/bin/plutil")
            .args(["-convert", "binary1"]).arg(&plist).status().unwrap().success());
        // Case 1: bundled runtime directory completely absent -> NEVER falls back to external SDK!
        let p_absent = RuntimeProbe::detect_with_env(&make_env());
        assert_eq!(p_absent.runtime_mode, RuntimeMode::BundledStandalone);
        assert_eq!(p_absent.origin, RuntimeOrigin::Missing);
        assert!(!p_absent.is_bootable());
        assert_eq!(p_absent.searched_roots, vec![bundled_rt.clone()]);
        assert!(p_absent.diagnostics.iter().any(|d| d.code == "MISSING_BUNDLED_RUNTIME"));

        // Case 2: bundled runtime missing adb -> NEVER falls back!
        populate_fake_sdk(&bundled_rt, &["android-37.0"], false, true);
        let p_no_adb = RuntimeProbe::detect_with_env(&make_env());
        assert_eq!(p_no_adb.origin, RuntimeOrigin::Bundled);
        assert_eq!(p_no_adb.root.as_deref(), Some(bundled_rt.as_path()));
        assert!(!p_no_adb.is_bootable());
        assert!(p_no_adb.diagnostics.iter().any(|d| d.code == "MISSING_ADB"));

        // Case 3: bundled runtime missing emulator -> NEVER falls back!
        let _ = fs::remove_dir_all(&bundled_rt);
        populate_fake_sdk(&bundled_rt, &["android-37.0"], true, false);
        let p_no_emu = RuntimeProbe::detect_with_env(&make_env());
        assert_eq!(p_no_emu.origin, RuntimeOrigin::Bundled);
        assert!(!p_no_emu.is_bootable());
        assert!(p_no_emu.diagnostics.iter().any(|d| d.code == "MISSING_EMULATOR"));

        // Case 4: bundled runtime missing Play system image -> NEVER falls back!
        let _ = fs::remove_dir_all(&bundled_rt);
        populate_fake_sdk(&bundled_rt, &[], true, true);
        let p_no_img = RuntimeProbe::detect_with_env(&make_env());
        assert_eq!(p_no_img.origin, RuntimeOrigin::Bundled);
        assert!(!p_no_img.is_bootable());
        assert!(p_no_img.diagnostics.iter().any(|d| d.code == "MISSING_PLAY_IMAGE"));

        // Case 5: complete bundled runtime -> boots strictly from Bundled!
        let _ = fs::remove_dir_all(&bundled_rt);
        populate_fake_sdk(&bundled_rt, &["android-37.0"], true, true);
        let p_ok = RuntimeProbe::detect_with_env(&make_env());
        assert_eq!(p_ok.runtime_mode, RuntimeMode::BundledStandalone);
        assert_eq!(p_ok.origin, RuntimeOrigin::Bundled);
        assert_eq!(p_ok.root.as_deref(), Some(bundled_rt.as_path()));
        assert!(p_ok.is_bootable());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn standard_mode_prefers_bundled_then_managed_then_local_dev() {
        let base = make_temp_dir("standard-precedence");
        let managed_rt = base.join("managed-runtime");
        let local_sdk = base.join("Library/Android/sdk");
        populate_fake_sdk(&managed_rt, &["android-36"], true, true);
        populate_fake_sdk(&local_sdk, &["android-37.0"], true, true);

        let env = ProbeEnv {
            exe_path: Some(base.join("MandroiPlayer.app/Contents/MacOS/MandroiPlayer")),
            home_dir: Some(base.clone()),
            managed_runtime_root: Some(managed_rt.clone()),
            explicit_sdk_root: None,
            android_home: None,
            android_sdk_root: None,
            runtime_mode_override: None,
        };
        let p_managed = RuntimeProbe::detect_with_env(&env);
        assert_eq!(p_managed.runtime_mode, RuntimeMode::Standard);
        assert_eq!(p_managed.origin, RuntimeOrigin::ManagedRuntime);
        assert_eq!(p_managed.root.as_deref(), Some(managed_rt.as_path()));
        assert!(p_managed.is_bootable());

        // Without local SDK, managed runtime still boots cleanly
        let _ = fs::remove_dir_all(&local_sdk);
        let p_managed_only = RuntimeProbe::detect_with_env(&env);
        assert_eq!(p_managed_only.origin, RuntimeOrigin::ManagedRuntime);
        assert!(p_managed_only.is_bootable());

        let _ = fs::remove_dir_all(&base);
    }
}
