//! Isolated MandroiPlayer VM instance management:
//! - Dedicated `ANDROID_AVD_HOME` (hard guard against `~/.android` / `~/.android/avd`)
//! - Strict anti-symlink escape checks for all managed writes and lock removals
//! - Atomic cross-process operation mutex (`.op.lock` via `create_new`)
//! - 4-dimensional instance lock metadata (instance_uid, canonical paths, pid + lstart, serial/port)
//! - Pinned system image persistence (prevents silent image swaps on SDK updates)

use crate::runtime::PlaySystemImage;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::TcpListener;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

pub const ISOLATED_AVD_PREFIX: &str = "mandroiplayer-isolated-";
pub const DEFAULT_INSTANCE_ID: &str = "mandroiplayer-isolated-default";
pub const MANAGED_PORT_START: u16 = 5620;
pub const MANAGED_PORT_END: u16 = 5698;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayPreset {
    pub label: &'static str,
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
}

pub const DISPLAY_PRESETS: [DisplayPreset; 2] = [
    DisplayPreset {
        label: "1080p 橫向（1920 × 1080 · 270 DPI）",
        width: 1920,
        height: 1080,
        dpi: 270,
    },
    DisplayPreset {
        label: "2K 橫向（2560 × 1440 · 360 DPI）",
        width: 2560,
        height: 1440,
        dpi: 360,
    },
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstanceProfile {
    pub id: String,
    pub display_name: String,
    pub vcpu: u32,
    pub ram_mib: u32,
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
    pub disk_data_gib: u32,
    /// Pinned relative system image directory (e.g. `system-images/android-35/google_apis_playstore/arm64-v8a/`).
    /// Once provisioned, an existing AVD stays pinned to this image even if newer SDK images are installed.
    pub pinned_sysdir: Option<String>,
    pub pinned_api_dir: Option<String>,
}

impl Default for InstanceProfile {
    fn default() -> Self {
        Self {
            id: DEFAULT_INSTANCE_ID.into(),
            display_name: "MandroiPlayer Android".into(),
            vcpu: 4,
            ram_mib: 6144,
            width: 1920,
            height: 1080,
            dpi: 270,
            disk_data_gib: 10,
            pinned_sysdir: None,
            pinned_api_dir: None,
        }
    }
}

impl InstanceProfile {
    pub fn validate(&self) -> Result<(), String> {
        validate_isolated_avd_id(&self.id)?;
        if !(2..=12).contains(&self.vcpu) {
            return Err(format!("vCPU 核心數必須介於 2 到 12（目前：{}）", self.vcpu));
        }
        if !(2048..=16384).contains(&self.ram_mib) {
            return Err(format!(
                "記憶體容量必須介於 2048 到 16384 MiB（目前：{}）",
                self.ram_mib
            ));
        }
        if !(640..=4096).contains(&self.width)
            || !(480..=4096).contains(&self.height)
            || self.width <= self.height
        {
            return Err("受管橫向裝置的解析度寬度必須大於高度，且介於安全範圍內。".into());
        }
        if !(120..=640).contains(&self.dpi) {
            return Err(format!("DPI 必須介於 120 到 640（目前：{}）", self.dpi));
        }
        Ok(())
    }

    pub fn serialize(&self) -> String {
        let mut body = format!(
            "schema_version=2\nid={}\ndisplay_name={}\nvcpu={}\nram_mib={}\nwidth={}\nheight={}\ndpi={}\ndisk_data_gib={}\n",
            self.id,
            self.display_name,
            self.vcpu,
            self.ram_mib,
            self.width,
            self.height,
            self.dpi,
            self.disk_data_gib
        );
        if let Some(sysdir) = &self.pinned_sysdir {
            body.push_str(&format!("pinned_sysdir={sysdir}\n"));
        }
        if let Some(api) = &self.pinned_api_dir {
            body.push_str(&format!("pinned_api_dir={api}\n"));
        }
        body
    }

    pub fn load_or_default(path: &Path) -> Self {
        let Ok(text) = fs::read_to_string(path) else {
            return Self::default();
        };
        let mut p = Self::default();
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let v = v.trim();
            match k.trim() {
                "id" if validate_isolated_avd_id(v).is_ok() => p.id = v.to_owned(),
                "display_name" if !v.is_empty() => p.display_name = v.to_owned(),
                "vcpu" => {
                    if let Ok(n) = v.parse() {
                        p.vcpu = n;
                    }
                }
                "ram_mib" => {
                    if let Ok(n) = v.parse() {
                        p.ram_mib = n;
                    }
                }
                "width" => {
                    if let Ok(n) = v.parse() {
                        p.width = n;
                    }
                }
                "height" => {
                    if let Ok(n) = v.parse() {
                        p.height = n;
                    }
                }
                "dpi" => {
                    if let Ok(n) = v.parse() {
                        p.dpi = n;
                    }
                }
                "disk_data_gib" => {
                    if let Ok(n) = v.parse() {
                        p.disk_data_gib = n;
                    }
                }
                "pinned_sysdir" if !v.is_empty() => p.pinned_sysdir = Some(v.to_owned()),
                "pinned_api_dir" if !v.is_empty() => p.pinned_api_dir = Some(v.to_owned()),
                _ => {}
            }
        }
        if p.validate().is_ok() {
            p
        } else {
            Self::default()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessSnapshot {
    pub pid: u32,
    pub lstart: String,
    pub command: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessIdentityStatus {
    AliveVerified(ProcessSnapshot),
    Dead,
    IdentityMismatch(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstanceLock {
    pub instance_uid: String,
    pub avd_id: String,
    pub canonical_data_root: PathBuf,
    pub canonical_avd_dir: PathBuf,
    pub pid: u32,
    pub process_lstart: String,
    pub console_port: u16,
    pub serial: String,
    pub started_epoch: u64,
}

impl InstanceLock {
    pub fn new(
        avd_id: &str,
        canonical_data_root: PathBuf,
        canonical_avd_dir: PathBuf,
        pid: u32,
        process_lstart: String,
        console_port: u16,
    ) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let started_epoch = now.as_secs();
        let instance_uid = format!("mp-{}-{pid}", now.as_nanos());
        Self {
            instance_uid,
            avd_id: avd_id.to_owned(),
            canonical_data_root,
            canonical_avd_dir,
            pid,
            process_lstart,
            console_port,
            serial: format!("emulator-{console_port}"),
            started_epoch,
        }
    }

    pub fn serialize(&self) -> String {
        format!(
            "schema_version=2\n\
             instance_uid={}\n\
             avd_id={}\n\
             canonical_data_root={}\n\
             canonical_avd_dir={}\n\
             pid={}\n\
             process_lstart={}\n\
             console_port={}\n\
             serial={}\n\
             started_epoch={}\n",
            self.instance_uid,
            self.avd_id,
            self.canonical_data_root.display(),
            self.canonical_avd_dir.display(),
            self.pid,
            self.process_lstart,
            self.console_port,
            self.serial,
            self.started_epoch
        )
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let mut instance_uid = None;
        let mut avd_id = None;
        let mut canonical_data_root = None;
        let mut canonical_avd_dir = None;
        let mut pid = None;
        let mut process_lstart = String::new();
        let mut console_port = None;
        let mut serial = None;
        let mut started_epoch = 0u64;

        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let v = v.trim();
            match k.trim() {
                "instance_uid" if !v.is_empty() => instance_uid = Some(v.to_owned()),
                "avd_id" => avd_id = Some(v.to_owned()),
                "canonical_data_root" if !v.is_empty() => {
                    canonical_data_root = Some(PathBuf::from(v))
                }
                "canonical_avd_dir" if !v.is_empty() => {
                    canonical_avd_dir = Some(PathBuf::from(v))
                }
                "pid" => pid = v.parse::<u32>().ok(),
                "process_lstart" => process_lstart = v.to_owned(),
                "console_port" => console_port = v.parse::<u16>().ok(),
                "serial" if !v.is_empty() => serial = Some(v.to_owned()),
                "started_epoch" => started_epoch = v.parse::<u64>().unwrap_or(0),
                _ => {}
            }
        }

        let avd_id = avd_id.ok_or("鎖檔缺少 avd_id")?;
        validate_isolated_avd_id(&avd_id)?;
        let instance_uid = instance_uid.ok_or("鎖檔缺少 instance_uid（疑似舊版或損毀鎖檔）")?;
        let canonical_data_root =
            canonical_data_root.ok_or("鎖檔缺少 canonical_data_root（無法驗證資料目錄歸屬）")?;
        let canonical_avd_dir =
            canonical_avd_dir.ok_or("鎖檔缺少 canonical_avd_dir（無法驗證 AVD 路徑歸屬）")?;
        let pid = pid.ok_or("鎖檔缺少有效 pid")?;
        let console_port = console_port.ok_or("鎖檔缺少有效 console_port")?;
        let expected_serial = format!("emulator-{console_port}");
        let serial = serial.unwrap_or_else(|| expected_serial.clone());
        if serial != expected_serial {
            return Err(format!(
                "鎖檔端點不一致：serial={serial} 與 console_port={console_port} 矛盾"
            ));
        }

        Ok(Self {
            instance_uid,
            avd_id,
            canonical_data_root,
            canonical_avd_dir,
            pid,
            process_lstart,
            console_port,
            serial,
            started_epoch,
        })
    }
}

/// Verifies whether `snapshot` matches the exact managed emulator process recorded in `lock`.
pub fn evaluate_process_identity(
    lock: &InstanceLock,
    snapshot: Option<ProcessSnapshot>,
) -> ProcessIdentityStatus {
    let Some(proc_info) = snapshot else {
        return ProcessIdentityStatus::Dead;
    };
    if proc_info.pid != lock.pid {
        return ProcessIdentityStatus::IdentityMismatch(format!(
            "PID 不符（預期 {}，實際 {}）",
            lock.pid, proc_info.pid
        ));
    }
    if !lock.process_lstart.is_empty() && proc_info.lstart.trim() != lock.process_lstart.trim() {
        return ProcessIdentityStatus::IdentityMismatch(format!(
            "PID {} 已被重用（啟動時間不符：預期 '{}'，實際 '{}'）",
            lock.pid, lock.process_lstart, proc_info.lstart
        ));
    }
    let lower = proc_info.command.to_ascii_lowercase();
    if !(lower.contains("qemu") || lower.contains("emulator")) {
        return ProcessIdentityStatus::IdentityMismatch(format!(
            "PID {} 非模擬器行程（{}）",
            lock.pid, proc_info.command
        ));
    }
    if !proc_info.command.contains(&lock.avd_id) {
        return ProcessIdentityStatus::IdentityMismatch(format!(
            "PID {} 命令列未包含受管裝置名稱 '{}'",
            lock.pid, lock.avd_id
        ));
    }
    let port_flag = format!("-port {}", lock.console_port);
    let port_eq_flag = format!("-port={}", lock.console_port);
    let port_alt = format!(" {}", lock.console_port);
    if !proc_info.command.contains(&port_flag)
        && !proc_info.command.contains(&port_eq_flag)
        && !proc_info.command.contains(&port_alt)
    {
        return ProcessIdentityStatus::IdentityMismatch(format!(
            "PID {} 命令列未對應受管埠 {}",
            lock.pid, lock.console_port
        ));
    }
    ProcessIdentityStatus::AliveVerified(proc_info)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProvisionOutcome {
    CreatedFresh,
    ReusedExisting,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LockInspection {
    NoLock,
    ActiveManaged(InstanceLock),
    StaleDead {
        lock: InstanceLock,
    },
    IdentityConflict {
        lock: InstanceLock,
        reason: String,
    },
    UnreadableOrCorrupt(String),
}

/// Cross-process atomic mutex guard preventing concurrent GUI/CLI start or recovery races.
pub struct OperationMutexGuard {
    path: PathBuf,
}

impl OperationMutexGuard {
    pub fn try_acquire<F>(
        store: &IsolatedStore,
        avd_id: &str,
        op_name: &str,
        is_owner_pid_alive: F,
    ) -> Result<Self, String>
    where
        F: Fn(u32) -> bool,
    {
        let inst_dir = store.ensure_safe_instance_dir(avd_id)?;
        let op_lock_path = inst_dir.join(".op.lock");
        store.ensure_safe_managed_path(&op_lock_path)?;

        let my_pid = std::process::id();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let payload = format!("owner_pid={my_pid}\nop={op_name}\nepoch={now}\n");

        for attempt in 0..2 {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&op_lock_path)
            {
                Ok(mut f) => {
                    f.write_all(payload.as_bytes())
                        .map_err(|e| format!("寫入互斥鎖失敗：{e}"))?;
                    return Ok(Self { path: op_lock_path });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    store.ensure_safe_managed_path(&op_lock_path)?;
                    let existing = fs::read_to_string(&op_lock_path).unwrap_or_default();
                    let owner_pid = existing
                        .lines()
                        .find_map(|l| l.strip_prefix("owner_pid="))
                        .and_then(|v| v.trim().parse::<u32>().ok());
                    let existing_op = existing
                        .lines()
                        .find_map(|l| l.strip_prefix("op="))
                        .unwrap_or("unknown");

                    if let Some(pid) = owner_pid {
                        if is_owner_pid_alive(pid) {
                            return Err(format!(
                                "已有另一個 MandroiPlayer 操作正在執行中（操作：{existing_op}，PID {pid}），請等候完成後再試。"
                            ));
                        }
                        if attempt == 0 {
                            let _ = fs::remove_file(&op_lock_path);
                            continue;
                        }
                    }
                    return Err(format!(
                        "偵測到受管操作互斥鎖（{}），無法確認持有者已退出，已拒絕併發操作。",
                        op_lock_path.display()
                    ));
                }
                Err(e) => {
                    return Err(format!("無法取得操作互斥鎖：{e}"));
                }
            }
        }
        Err("取得操作互斥鎖重試失敗。".into())
    }
}

impl Drop for OperationMutexGuard {
    fn drop(&mut self) {
        if let Ok(meta) = fs::symlink_metadata(&self.path) {
            if !meta.file_type().is_symlink() {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct IsolatedStore {
    pub data_root: PathBuf,
    pub avd_home: PathBuf,
    pub home_dir: Option<PathBuf>,
}

impl IsolatedStore {
    pub fn resolve(override_root: Option<PathBuf>) -> Result<Self, String> {
        let home_dir = env::var_os("HOME").map(PathBuf::from);
        let data_root = if let Some(custom) = override_root {
            custom
        } else if let Some(env_root) = env::var_os("MANDROIPLAYER_HOME").filter(|v| !v.is_empty()) {
            PathBuf::from(env_root)
        } else {
            let home = home_dir
                .as_ref()
                .ok_or("無法取得使用者家目錄（HOME），無法建立隔離資料路徑")?;
            home.join("Library/Application Support/MandroiPlayer")
        };

        // Reject if data_root itself is a symlink
        if let Ok(meta) = fs::symlink_metadata(&data_root) {
            if meta.file_type().is_symlink() {
                return Err("SYMLINK_ESCAPE_REJECTED: 受管資料根目錄不可為符號連結。".into());
            }
        }

        let avd_home = data_root.join("avd");
        ensure_isolated_avd_home(&avd_home, home_dir.as_deref())?;

        Ok(Self {
            data_root,
            avd_home,
            home_dir,
        })
    }

    pub fn canonical_data_root(&self) -> Result<PathBuf, String> {
        if let Ok(meta) = fs::symlink_metadata(&self.data_root) {
            if meta.file_type().is_symlink() {
                return Err("SYMLINK_ESCAPE_REJECTED: 受管資料根目錄不可為符號連結。".into());
            }
        }
        fs::create_dir_all(&self.data_root)
            .map_err(|e| format!("無法建立受管資料根目錄：{e}"))?;
        fs::canonicalize(&self.data_root)
            .map_err(|e| format!("無法解析受管資料根目錄：{e}"))
    }

    /// Strict anti-symlink escape guard: verifies no path component under `data_root`
    /// (including target itself if present) is a symlink and that resolved parent stays inside `data_root`.
    pub fn ensure_safe_managed_path(&self, target: &Path) -> Result<(), String> {
        let rel = target.strip_prefix(&self.data_root).map_err(|_| {
            format!(
                "SYMLINK_ESCAPE_REJECTED: 目標路徑不在受管資料目錄內（{}）。",
                target.display()
            )
        })?;

        if let Ok(meta) = fs::symlink_metadata(&self.data_root) {
            if meta.file_type().is_symlink() {
                return Err("SYMLINK_ESCAPE_REJECTED: 受管資料根目錄為符號連結。".into());
            }
        }

        let mut cursor = self.data_root.clone();
        for comp in rel.components() {
            match comp {
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err("SYMLINK_ESCAPE_REJECTED: 路徑包含非法越界元件。".into());
                }
                Component::CurDir => continue,
                Component::Normal(part) => {
                    cursor.push(part);
                    if let Ok(meta) = fs::symlink_metadata(&cursor) {
                        if meta.file_type().is_symlink() {
                            return Err(format!(
                                "SYMLINK_ESCAPE_REJECTED: 拒絕經由符號連結操作受管路徑（{}）。",
                                cursor.display()
                            ));
                        }
                    }
                }
            }
        }

        // Canonical containment verification against existing ancestor
        if self.data_root.exists() {
            let canon_root = fs::canonicalize(&self.data_root)
                .map_err(|e| format!("解析受管根目錄失敗：{e}"))?;
            let mut ancestor = target.to_path_buf();
            while !ancestor.exists() {
                let Some(p) = ancestor.parent() else {
                    break;
                };
                ancestor = p.to_path_buf();
            }
            if ancestor.exists() {
                let canon_anc = fs::canonicalize(&ancestor)
                    .map_err(|e| format!("解析受管路徑失敗：{e}"))?;
                if !canon_anc.starts_with(&canon_root) {
                    return Err(format!(
                        "SYMLINK_ESCAPE_REJECTED: 路徑逃逸受管資料目錄（{}）。",
                        target.display()
                    ));
                }
            }
        }

        Ok(())
    }

    pub fn ensure_safe_instance_dir(&self, avd_id: &str) -> Result<PathBuf, String> {
        let dir = self.instance_dir(avd_id)?;
        self.ensure_safe_managed_path(&dir)?;
        fs::create_dir_all(&dir).map_err(|e| format!("無法建立實例目錄：{e}"))?;
        self.ensure_safe_managed_path(&dir)?;
        Ok(dir)
    }

    pub fn instance_dir(&self, avd_id: &str) -> Result<PathBuf, String> {
        validate_isolated_avd_id(avd_id)?;
        Ok(self.data_root.join("instances").join(avd_id))
    }

    pub fn profile_path(&self, avd_id: &str) -> Result<PathBuf, String> {
        Ok(self.instance_dir(avd_id)?.join("profile.ini"))
    }

    pub fn lock_path(&self, avd_id: &str) -> Result<PathBuf, String> {
        Ok(self.instance_dir(avd_id)?.join("runtime.lock"))
    }

    pub fn log_path(&self, avd_id: &str) -> Result<PathBuf, String> {
        Ok(self.instance_dir(avd_id)?.join("emulator.log"))
    }

    pub fn avd_ini_path(&self, avd_id: &str) -> Result<PathBuf, String> {
        validate_isolated_avd_id(avd_id)?;
        Ok(self.avd_home.join(format!("{avd_id}.ini")))
    }

    pub fn avd_dir(&self, avd_id: &str) -> Result<PathBuf, String> {
        validate_isolated_avd_id(avd_id)?;
        Ok(self.avd_home.join(format!("{avd_id}.avd")))
    }

    pub fn save_profile(&self, profile: &InstanceProfile) -> Result<(), String> {
        profile.validate()?;
        let path = self.profile_path(&profile.id)?;
        self.ensure_safe_instance_dir(&profile.id)?;
        self.ensure_safe_managed_path(&path)?;
        atomic_write(&path, &profile.serialize())
    }

    pub fn load_profile_for(&self, avd_id: &str) -> Result<InstanceProfile, String> {
        validate_isolated_avd_id(avd_id)?;
        let path = self.profile_path(avd_id)?;
        self.ensure_safe_managed_path(&path)?;
        let mut profile = InstanceProfile::load_or_default(&path);
        profile.id = avd_id.to_owned();

        // Also inspect existing config.ini for pinned image.sysdir.1 if profile didn't have it yet
        if profile.pinned_sysdir.is_none() {
            let cfg_path = self.avd_dir(avd_id)?.join("config.ini");
            if self.ensure_safe_managed_path(&cfg_path).is_ok() {
                if let Ok(cfg) = fs::read_to_string(&cfg_path) {
                    if let Some(sysdir) = cfg
                        .lines()
                        .find_map(|l| l.strip_prefix("image.sysdir.1="))
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        profile.pinned_sysdir = Some(sysdir.to_owned());
                    }
                }
            }
        }
        Ok(profile)
    }

    /// Resolves which Play system image to use for this instance without silently
    /// switching an existing provisioned AVD to a newer API level when SDK updates.
    pub fn resolve_image_for_profile<'a>(
        &self,
        profile: &InstanceProfile,
        available_images: &'a [PlaySystemImage],
    ) -> Result<&'a PlaySystemImage, String> {
        if let Some(pinned) = &profile.pinned_sysdir {
            let norm_pinned = pinned.trim_end_matches('/');
            if let Some(matched) = available_images
                .iter()
                .find(|img| img.rel_sysdir.trim_end_matches('/') == norm_pinned)
            {
                return Ok(matched);
            }
            return Err(format!(
                "PINNED_IMAGE_MISSING: 既有隔離裝置 '{}' 綁定的系統映像 '{}' 已不存在於目前 SDK（不自動偷換其他 API 映像以避免資料損毀）。",
                profile.id, pinned
            ));
        }

        if let Some(pinned_api) = &profile.pinned_api_dir {
            if let Some(matched) = available_images.iter().find(|img| &img.api_dir == pinned_api) {
                return Ok(matched);
            }
            return Err(format!(
                "PINNED_IMAGE_MISSING: 既有隔離裝置 '{}' 綁定的系統版本 '{}' 已不存在於目前 SDK。",
                profile.id, pinned_api
            ));
        }

        available_images
            .first()
            .ok_or_else(|| "找不到可用的 ARM64 Google Play 系統映像。".to_owned())
    }

    /// Creates a brand-new isolated Play-enabled landscape AVD or updates the
    /// hardware config of an existing isolated AVD while preserving its userdata and pinned image.
    pub fn ensure_avd_provisioned(
        &self,
        profile: &mut InstanceProfile,
        image: &PlaySystemImage,
    ) -> Result<ProvisionOutcome, String> {
        profile.validate()?;
        ensure_isolated_avd_home(&self.avd_home, self.home_dir.as_deref())?;

        let avd_dir = self.avd_dir(&profile.id)?;
        let ini_path = self.avd_ini_path(&profile.id)?;
        let config_path = avd_dir.join("config.ini");
        let inst_dir = self.instance_dir(&profile.id)?;

        // Anti-symlink checks before creating/writing any file
        self.ensure_safe_managed_path(&self.avd_home)?;
        self.ensure_safe_managed_path(&avd_dir)?;
        self.ensure_safe_managed_path(&ini_path)?;
        self.ensure_safe_managed_path(&config_path)?;
        self.ensure_safe_managed_path(&inst_dir)?;

        let existed = config_path.is_file() && ini_path.is_file();

        // Pin system image on creation (or preserve existing pin)
        if profile.pinned_sysdir.is_none() {
            profile.pinned_sysdir = Some(image.rel_sysdir.clone());
        }
        if profile.pinned_api_dir.is_none() {
            profile.pinned_api_dir = Some(image.api_dir.clone());
        }

        fs::create_dir_all(&avd_dir)
            .map_err(|e| format!("無法建立隔離 AVD 目錄：{e}"))?;
        fs::create_dir_all(&inst_dir)
            .map_err(|e| format!("無法建立實例狀態目錄：{e}"))?;

        // Re-verify after directory creation
        self.ensure_safe_managed_path(&config_path)?;
        self.ensure_safe_managed_path(&ini_path)?;

        let abs_avd_dir = fs::canonicalize(&avd_dir).unwrap_or(avd_dir);
        let root_ini = format!(
            "avd.ini.encoding=UTF-8\npath={}\npath.rel=avd/{}.avd\ntarget={}\n",
            abs_avd_dir.display(),
            profile.id,
            image.api_dir
        );
        atomic_write(&ini_path, &root_ini)?;

        let config_ini = render_landscape_play_config(profile, image);
        atomic_write(&config_path, &config_ini)?;

        self.save_profile(profile)?;

        Ok(if existed {
            ProvisionOutcome::ReusedExisting
        } else {
            ProvisionOutcome::CreatedFresh
        })
    }

    pub fn read_lock(&self, avd_id: &str) -> Result<Option<InstanceLock>, String> {
        let path = self.lock_path(avd_id)?;
        self.ensure_safe_managed_path(&path)?;
        if !path.is_file() {
            return Ok(None);
        }
        let text = fs::read_to_string(&path).map_err(|e| format!("讀取實例鎖檔失敗：{e}"))?;
        let lock = InstanceLock::parse(&text)?;
        // Verify lock belongs to this exact managed store & AVD
        let expected_root = self.canonical_data_root()?;
        if lock.avd_id != avd_id || lock.canonical_data_root != expected_root {
            return Err(format!(
                "鎖檔歸屬不符（avd_id={}，data_root={}，預期={}）",
                lock.avd_id,
                lock.canonical_data_root.display(),
                expected_root.display()
            ));
        }
        Ok(Some(lock))
    }

    pub fn write_lock(&self, lock: &InstanceLock) -> Result<(), String> {
        validate_isolated_avd_id(&lock.avd_id)?;
        let path = self.lock_path(&lock.avd_id)?;
        self.ensure_safe_instance_dir(&lock.avd_id)?;
        self.ensure_safe_managed_path(&path)?;
        atomic_write(&path, &lock.serialize())
    }

    /// Removes ONLY our verified `runtime.lock` and non-symlink `*.lock` files inside our isolated AVD dir.
    pub fn clear_lock_and_avd_stale_locks(&self, avd_id: &str) -> Result<usize, String> {
        validate_isolated_avd_id(avd_id)?;
        ensure_isolated_avd_home(&self.avd_home, self.home_dir.as_deref())?;
        let mut removed = 0usize;

        let lock_file = self.lock_path(avd_id)?;
        self.ensure_safe_managed_path(&lock_file)?;
        if lock_file.is_file() {
            fs::remove_file(&lock_file).map_err(|e| format!("無法移除殘留鎖檔：{e}"))?;
            removed += 1;
        }

        let avd_dir = self.avd_dir(avd_id)?;
        self.ensure_safe_managed_path(&avd_dir)?;
        if avd_dir.is_dir() {
            if let Ok(entries) = fs::read_dir(&avd_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let name_str = entry.file_name().to_string_lossy().into_owned();
                    if !name_str.ends_with(".lock") {
                        continue;
                    }
                    // Reject any symlink inside .avd before deleting!
                    self.ensure_safe_managed_path(&path)?;
                    let meta = fs::symlink_metadata(&path)
                        .map_err(|e| format!("檢查鎖檔屬性失敗：{e}"))?;
                    if meta.file_type().is_symlink() {
                        return Err(format!(
                            "SYMLINK_ESCAPE_REJECTED: 拒絕移除符號連結鎖檔（{}）。",
                            path.display()
                        ));
                    }
                    if meta.is_dir() {
                        fs::remove_dir_all(&path)
                            .map_err(|e| format!("移除鎖檔目錄失敗：{e}"))?;
                        removed += 1;
                    } else {
                        fs::remove_file(&path)
                            .map_err(|e| format!("移除鎖檔失敗：{e}"))?;
                        removed += 1;
                    }
                }
            }
        }
        Ok(removed)
    }

    /// Inspects the lockfile WITHOUT auto-deleting unreadable/corrupt or identity-conflicting locks.
    pub fn inspect_lock<F>(&self, avd_id: &str, inspect_process: F) -> LockInspection
    where
        F: Fn(u32) -> Option<ProcessSnapshot>,
    {
        match self.read_lock(avd_id) {
            Ok(None) => LockInspection::NoLock,
            Err(e) => LockInspection::UnreadableOrCorrupt(e),
            Ok(Some(lock)) => match evaluate_process_identity(&lock, inspect_process(lock.pid)) {
                ProcessIdentityStatus::AliveVerified(_) => LockInspection::ActiveManaged(lock),
                ProcessIdentityStatus::Dead => LockInspection::StaleDead { lock },
                ProcessIdentityStatus::IdentityMismatch(reason) => {
                    LockInspection::IdentityConflict { lock, reason }
                }
            },
        }
    }
}

pub fn validate_isolated_avd_id(value: &str) -> Result<(), String> {
    if !value.starts_with(ISOLATED_AVD_PREFIX) || value.len() <= ISOLATED_AVD_PREFIX.len() {
        return Err(format!(
            "安全保護拒絕操作：受管裝置名稱必須以 '{ISOLATED_AVD_PREFIX}' 開頭（禁止操作私人 AVD）。"
        ));
    }
    if value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        Ok(())
    } else {
        Err("受管裝置名稱僅允許英數字、底線、連字號與句點。".into())
    }
}

/// Hard safety check: MandroiPlayer MUST NEVER use `~/.android/avd` or `~/.android`.
pub fn ensure_isolated_avd_home(avd_home: &Path, home_dir: Option<&Path>) -> Result<(), String> {
    let norm_avd = normalize_path_for_check(avd_home);
    if let Some(home) = home_dir {
        let forbidden_android = normalize_path_for_check(&home.join(".android"));
        let forbidden_avd = normalize_path_for_check(&home.join(".android/avd"));
        if norm_avd == forbidden_android
            || norm_avd == forbidden_avd
            || norm_avd.starts_with(&forbidden_avd)
        {
            return Err("安全保護拒絕：禁止使用使用者預設私人 ~/.android/avd 目錄，必須使用 MandroiPlayer 專屬隔離路徑。".into());
        }
    }
    Ok(())
}

fn normalize_path_for_check(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

pub fn render_landscape_play_config(profile: &InstanceProfile, image: &PlaySystemImage) -> String {
    let skin = format!("{}x{}", profile.width, profile.height);
    format!(
        "AvdId={id}\n\
         avd.ini.displayname={name}\n\
         avd.ini.encoding=UTF-8\n\
         abi.type=arm64-v8a\n\
         hw.cpu.arch=arm64\n\
         hw.cpu.ncore={vcpu}\n\
         hw.ramSize={ram}\n\
         vm.heapSize=576\n\
         disk.dataPartition.size={disk}G\n\
         image.sysdir.1={sysdir}\n\
         tag.id=google_apis_playstore\n\
         tag.display=Google Play\n\
         PlayStore.enabled=true\n\
         hw.gpu.enabled=yes\n\
         hw.gpu.mode=auto\n\
         hw.initialOrientation=landscape\n\
         hw.lcd.width={w}\n\
         hw.lcd.height={h}\n\
         hw.lcd.density={dpi}\n\
         hw.keyboard=yes\n\
         hw.mainKeys=no\n\
         hw.dPad=no\n\
         hw.trackBall=no\n\
         hw.sensors.orientation=yes\n\
         hw.sensors.proximity=yes\n\
         hw.camera.back=none\n\
         hw.camera.front=none\n\
         hw.audioInput=no\n\
         hw.audioOutput=yes\n\
         hw.sdCard=yes\n\
         fastboot.forceColdBoot=yes\n\
         fastboot.forceFastBoot=no\n\
         skin.dynamic=yes\n\
         skin.name={skin}\n\
         skin.path={skin}\n\
         showDeviceFrame=no\n",
        id = profile.id,
        name = profile.display_name,
        vcpu = profile.vcpu,
        ram = profile.ram_mib,
        disk = profile.disk_data_gib,
        sysdir = image.rel_sysdir,
        w = profile.width,
        h = profile.height,
        dpi = profile.dpi,
        skin = skin
    )
}

pub fn allocate_managed_port() -> Result<u16, String> {
    for port in (MANAGED_PORT_START..=MANAGED_PORT_END).step_by(2) {
        let console_ok = TcpListener::bind(("127.0.0.1", port)).is_ok();
        let adb_ok = TcpListener::bind(("127.0.0.1", port + 1)).is_ok();
        if console_ok && adb_ok {
            return Ok(port);
        }
    }
    Err(format!(
        "受管連接埠區間 {MANAGED_PORT_START}–{MANAGED_PORT_END} 已全部占用，無法分配隔離實例連接埠。"
    ))
}

/// Queries macOS `/bin/ps` for `lstart` and full command line of `pid`.
pub fn inspect_system_process(pid: u32) -> Option<ProcessSnapshot> {
    let pid_s = pid.to_string();
    let lstart_out = Command::new("/bin/ps")
        .args(["-p", &pid_s, "-o", "lstart="])
        .output()
        .ok()?;
    if !lstart_out.status.success() {
        return None;
    }
    let lstart = String::from_utf8_lossy(&lstart_out.stdout).trim().to_owned();
    if lstart.is_empty() {
        return None;
    }
    let cmd_out = Command::new("/bin/ps")
        .args(["-p", &pid_s, "-o", "command="])
        .output()
        .ok()?;
    if !cmd_out.status.success() {
        return None;
    }
    let command = String::from_utf8_lossy(&cmd_out.stdout).trim().to_owned();
    if command.is_empty() {
        return None;
    }
    Some(ProcessSnapshot {
        pid,
        lstart,
        command,
    })
}

pub fn is_system_pid_exists(pid: u32) -> bool {
    Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "pid="])
        .output()
        .is_ok_and(|o| o.status.success() && !String::from_utf8_lossy(&o.stdout).trim().is_empty())
}

fn atomic_write(path: &Path, content: &str) -> Result<(), String> {
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, content).map_err(|e| format!("寫入暫存檔失敗（{}）：{e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("原子寫入檔案失敗（{}）：{e}", path.display())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!(
            "mandroiplayer-inst-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fake_play_image(api: &str, sort: (u32, u32)) -> PlaySystemImage {
        PlaySystemImage {
            api_dir: api.into(),
            api_sort_key: sort,
            rel_sysdir: format!("system-images/{api}/google_apis_playstore/arm64-v8a/"),
            abs_dir: PathBuf::from(format!("/fake/sdk/system-images/{api}/google_apis_playstore/arm64-v8a")),
            pkg_revision: Some("8".into()),
        }
    }

    #[test]
    fn rejects_private_android_avd_directory() {
        let home = PathBuf::from("/Users/example");
        assert!(ensure_isolated_avd_home(&home.join(".android/avd"), Some(&home)).is_err());
        assert!(ensure_isolated_avd_home(&home.join(".android"), Some(&home)).is_err());
        assert!(ensure_isolated_avd_home(&home.join(".android/avd/sub"), Some(&home)).is_err());
        assert!(ensure_isolated_avd_home(
            &home.join("Library/Application Support/MandroiPlayer/avd"),
            Some(&home)
        )
        .is_ok());
    }

    #[test]
    fn rejects_non_isolated_avd_names() {
        assert!(validate_isolated_avd_id("Other_User_AVD").is_err());
        assert!(validate_isolated_avd_id("Orbit_35").is_err());
        assert!(validate_isolated_avd_id(ISOLATED_AVD_PREFIX).is_err());
        assert!(validate_isolated_avd_id(DEFAULT_INSTANCE_ID).is_ok());
    }

    #[test]
    fn first_create_and_reopen_preserves_userdata_and_pins_system_image() {
        let root = temp_root("provision-pin");
        let store = IsolatedStore::resolve(Some(root.clone())).unwrap();
        let mut profile = InstanceProfile::default();
        profile.width = 2560;
        profile.height = 1440;
        profile.dpi = 360;

        let img35 = fake_play_image("android-35", (35, 0));
        let img37 = fake_play_image("android-37.0", (37, 0));

        let first = store.ensure_avd_provisioned(&mut profile, &img35).unwrap();
        assert_eq!(first, ProvisionOutcome::CreatedFresh);
        assert_eq!(profile.pinned_api_dir.as_deref(), Some("android-35"));

        let avd_dir = store.avd_dir(&profile.id).unwrap();
        let userdata = avd_dir.join("userdata-qemu.img");
        fs::write(&userdata, b"persisted-data").unwrap();

        // Reload saved profile (simulating CLI without display flags + newer SDK image added)
        let mut reloaded = store.load_profile_for(&profile.id).unwrap();
        assert_eq!((reloaded.width, reloaded.height, reloaded.dpi), (2560, 1440, 360));
        let imgs = [img37.clone(), img35.clone()];
        let chosen = store
            .resolve_image_for_profile(&reloaded, &imgs)
            .unwrap();
        assert_eq!(chosen.api_dir, "android-35", "must not silently upgrade pinned image");

        // If pinned image disappears from SDK, fail loudly rather than swapping silently
        let err = store
            .resolve_image_for_profile(&reloaded, &[img37])
            .unwrap_err();
        assert!(err.contains("PINNED_IMAGE_MISSING"), "{err}");

        let second = store.ensure_avd_provisioned(&mut reloaded, &img35).unwrap();
        assert_eq!(second, ProvisionOutcome::ReusedExisting);
        assert_eq!(fs::read(&userdata).unwrap(), b"persisted-data");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_symlink_escape_for_config_write_and_lock_cleanup() {
        let root = temp_root("symlink");
        let outside = temp_root("outside-victim");
        let victim_file = outside.join("victim.lock");
        fs::write(&victim_file, b"do-not-delete").unwrap();

        let store = IsolatedStore::resolve(Some(root.clone())).unwrap();
        let mut profile = InstanceProfile::default();
        let img = fake_play_image("android-37.0", (37, 0));
        store.ensure_avd_provisioned(&mut profile, &img).unwrap();

        // Place a symlink *.lock inside isolated AVD pointing outside managed root
        let evil_lock = store.avd_dir(&profile.id).unwrap().join("escape.lock");
        symlink(&victim_file, &evil_lock).unwrap();

        let err = store.clear_lock_and_avd_stale_locks(&profile.id).unwrap_err();
        assert!(err.contains("SYMLINK_ESCAPE_REJECTED"), "{err}");
        assert!(victim_file.exists(), "outside victim file must remain untouched");

        // Also reject symlinked profile.ini
        let profile_path = store.profile_path(&profile.id).unwrap();
        fs::remove_file(&profile_path).unwrap();
        symlink(outside.join("outside-profile.ini"), &profile_path).unwrap();
        let write_err = store.save_profile(&profile).unwrap_err();
        assert!(write_err.contains("SYMLINK_ESCAPE_REJECTED"), "{write_err}");

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn operation_mutex_blocks_concurrent_start_and_reclaims_dead_owner() {
        let root = temp_root("op-mutex");
        let store = IsolatedStore::resolve(Some(root.clone())).unwrap();

        let guard1 = OperationMutexGuard::try_acquire(&store, DEFAULT_INSTANCE_ID, "start", |_| true)
            .unwrap();
        let err = OperationMutexGuard::try_acquire(&store, DEFAULT_INSTANCE_ID, "recover", |_| true)
            .err()
            .expect("concurrent operation must be rejected");
        assert!(err.contains("正在執行中"), "{err}");
        drop(guard1);

        // After drop, acquiring succeeds again
        let guard2 = OperationMutexGuard::try_acquire(&store, DEFAULT_INSTANCE_ID, "recover", |_| true)
            .unwrap();
        drop(guard2);

        // Simulate stale .op.lock owned by dead PID -> reclaimed safely
        let op_lock = store.instance_dir(DEFAULT_INSTANCE_ID).unwrap().join(".op.lock");
        fs::write(&op_lock, "owner_pid=999999\nop=start\nepoch=1\n").unwrap();
        let guard3 =
            OperationMutexGuard::try_acquire(&store, DEFAULT_INSTANCE_ID, "start", |_| false)
                .unwrap();
        drop(guard3);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn corrupt_lock_and_pid_reuse_are_never_treated_as_dead() {
        let root = temp_root("lock-safety");
        let store = IsolatedStore::resolve(Some(root.clone())).unwrap();
        store.ensure_safe_instance_dir(DEFAULT_INSTANCE_ID).unwrap();

        // Corrupt lock must report UnreadableOrCorrupt, NOT NoLock or StaleDead
        fs::write(store.lock_path(DEFAULT_INSTANCE_ID).unwrap(), "corrupted=garbage\n").unwrap();
        let insp = store.inspect_lock(DEFAULT_INSTANCE_ID, |_| None);
        assert!(matches!(insp, LockInspection::UnreadableOrCorrupt(_)), "{insp:?}");

        // PID reuse (different lstart) must report IdentityConflict
        let canon_root = store.canonical_data_root().unwrap();
        let lock = InstanceLock::new(
            DEFAULT_INSTANCE_ID,
            canon_root.clone(),
            canon_root.join("avd/mandroiplayer-isolated-default.avd"),
            4242,
            "Mon Dec 22 10:00:00 2026".into(),
            5620,
        );
        store.write_lock(&lock).unwrap();
        let reused = store.inspect_lock(DEFAULT_INSTANCE_ID, |pid| {
            Some(ProcessSnapshot {
                pid,
                lstart: "Mon Dec 22 11:59:59 2026".into(),
                command: "qemu-system-aarch64 -avd mandroiplayer-isolated-default -port 5620".into(),
            })
        });
        assert!(matches!(reused, LockInspection::IdentityConflict { .. }), "{reused:?}");

        let _ = fs::remove_dir_all(&root);
    }
}
