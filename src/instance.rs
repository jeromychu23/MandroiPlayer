//! Isolated MandroiPlayer VM instance management:
//! - Dedicated `ANDROID_AVD_HOME` (hard guard against `~/.android` / `~/.android/avd`)
//! - Strict anti-symlink escape checks for all managed writes and lock removals
//! - OS-level atomic cross-process operation mutex (`.op.lock` via `flock(LOCK_EX | LOCK_NB)` + `O_NOFOLLOW`)
//! - 4-dimensional instance lock metadata (instance_uid, canonical paths, pid + mandatory lstart, serial/port)
//! - Exact CLI token matching (no substring/prefix collisions) and tri-state process query (Found / ConfirmedDead / Unavailable)
//! - Pinned system image persistence (prevents silent image swaps on SDK updates)

use crate::runtime::PlaySystemImage;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::net::TcpListener;
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
mod os_posix {
    use std::ffi::c_int;
    pub const LOCK_EX: c_int = 0x02;
    pub const LOCK_NB: c_int = 0x04;
    pub const LOCK_UN: c_int = 0x08;
    #[cfg(target_os = "macos")]
    pub const O_NOFOLLOW: c_int = 0x0100;
    #[cfg(not(target_os = "macos"))]
    pub const O_NOFOLLOW: c_int = 0x20000;
    pub const ESRCH: i32 = 3;

    extern "C" {
        pub fn flock(fd: c_int, operation: c_int) -> c_int;
        pub fn kill(pid: c_int, sig: c_int) -> c_int;
    }
}

pub const ISOLATED_AVD_PREFIX: &str = "mandroiplayer-isolated-";
pub const DEFAULT_INSTANCE_ID: &str = "mandroiplayer-isolated-default";
pub const MANAGED_PORT_START: u16 = 5620;
pub const MANAGED_PORT_END: u16 = 5698;
pub const DEFAULT_STANDALONE_ADB_PORT: u16 = 5047;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayPreset {
    pub label: &'static str,
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
}

pub const DISPLAY_PRESETS: [DisplayPreset; 2] = [
    DisplayPreset {
        label: "1080p 桌面／平板寬版（1920 × 1080 · 240 DPI · sw720dp）",
        width: 1920,
        height: 1080,
        dpi: 240,
    },
    DisplayPreset {
        label: "2K 桌面／平板寬版（2560 × 1440 · 280 DPI · sw822dp）",
        width: 2560,
        height: 1440,
        dpi: 280,
    },
];

pub const TABLET_DEFAULT_WIDTH: u32 = 1920;
pub const TABLET_DEFAULT_HEIGHT: u32 = 1080;
pub const TABLET_DEFAULT_DPI: u32 = 240;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabletMigrationResult {
    pub avd_id: String,
    pub previous_width: u32,
    pub previous_height: u32,
    pub previous_dpi: u32,
    pub new_width: u32,
    pub new_height: u32,
    pub new_dpi: u32,
    pub expected_sw_dp: u32,
    pub backup_created: bool,
}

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
    /// When true (set by reversible tablet migration), the next cold boot clears stale
    /// `wm size` / `wm density` overrides so the tablet `sw>=600dp` profile actually takes effect.
    pub pending_wm_override_reset: bool,
}

impl Default for InstanceProfile {
    fn default() -> Self {
        Self {
            id: DEFAULT_INSTANCE_ID.into(),
            display_name: "MandroiPlayer Android".into(),
            vcpu: 4,
            ram_mib: 6144,
            width: TABLET_DEFAULT_WIDTH,
            height: TABLET_DEFAULT_HEIGHT,
            dpi: TABLET_DEFAULT_DPI,
            disk_data_gib: crate::storage::DEFAULT_DISK_DATA_GIB,
            pinned_sysdir: None,
            pinned_api_dir: None,
            pending_wm_override_reset: false,
        }
    }
}

impl InstanceProfile {
    pub fn expected_smallest_screen_width_dp(&self) -> u32 {
        self.width.min(self.height).saturating_mul(160) / self.dpi.max(1)
    }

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
        if !(crate::storage::MIN_DISK_DATA_GIB..=crate::storage::MAX_DISK_DATA_GIB)
            .contains(&self.disk_data_gib)
        {
            return Err(format!(
                "資料分區容量必須介於 {} 到 {} GiB（目前：{} GiB）",
                crate::storage::MIN_DISK_DATA_GIB,
                crate::storage::MAX_DISK_DATA_GIB,
                self.disk_data_gib
            ));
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
        if self.pending_wm_override_reset {
            body.push_str("pending_wm_override_reset=true\n");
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
                "pending_wm_override_reset" => p.pending_wm_override_reset = v == "true",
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
pub enum ProcessQuery {
    /// OS confirmed process exists and returned full metadata (lstart + command).
    Found(ProcessSnapshot),
    /// OS confirmed process does not exist (`ESRCH`).
    ConfirmedDead,
    /// Unable to confirm process liveness or inspect metadata (e.g. `ps` failed or empty output).
    Unavailable(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessIdentityStatus {
    AliveVerified(ProcessSnapshot),
    ConfirmedDead,
    /// PID now belongs to a different process (`lstart` is non-empty and differs from lock's `process_lstart`).
    PidReused(String),
    /// Same PID & same `lstart` (or missing lock `process_lstart`), but executable/args/tokens do not match or are ambiguous.
    IdentityMismatch(String),
    QueryUnavailable(String),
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
        if process_lstart.trim().is_empty() {
            return Err("鎖檔缺少有效 process_lstart（程序啟動時間），禁止跳過身分核對".into());
        }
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

/// Tokenizes a process command line respecting single/double quotes and backslash escapes.
pub fn parse_command_tokens(cmd: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for ch in cmd.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && !in_single {
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if ch.is_whitespace() && !in_single && !in_double {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            continue;
        }
        current.push(ch);
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn is_emulator_executable_token(tok: &str) -> bool {
    let base = Path::new(tok)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(tok)
        .to_ascii_lowercase();
    base == "emulator"
        || base == "emulator-arm64"
        || base.starts_with("qemu-system-")
        || base == "qemu-system"
}

fn extract_all_avd_tokens(tokens: &[String]) -> Result<Vec<String>, String> {
    let mut values = Vec::new();
    let mut i = 1;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        if tok == "-avd" || tok == "--avd" {
            let Some(val) = tokens.get(i + 1) else {
                return Err("命令列出現孤立的 -avd/--avd 旗標（缺少參數值）".into());
            };
            if val.is_empty() || val.starts_with('-') {
                return Err(format!("命令列 -avd 參數值無效：'{val}'"));
            }
            values.push(val.clone());
            i += 2;
            continue;
        }
        if let Some(val) = tok
            .strip_prefix("-avd=")
            .or_else(|| tok.strip_prefix("--avd="))
        {
            if val.is_empty() {
                return Err("命令列 -avd= 參數值為空".into());
            }
            values.push(val.to_owned());
            i += 1;
            continue;
        }
        if let Some(val) = tok.strip_prefix('@') {
            if val.is_empty() {
                return Err("命令列 @AVD 參數值為空".into());
            }
            values.push(val.to_owned());
            i += 1;
            continue;
        }
        i += 1;
    }
    Ok(values)
}

fn parse_ports_pair(spec: &str) -> Result<String, String> {
    let Some((console, adb)) = spec.split_once(',') else {
        return Err(format!("命令列 -ports 格式錯誤：'{spec}'"));
    };
    if console.is_empty()
        || adb.is_empty()
        || console.parse::<u16>().is_err()
        || adb.parse::<u16>().is_err()
    {
        return Err(format!("命令列 -ports 埠號無效：'{spec}'"));
    }
    Ok(console.to_owned())
}

fn extract_all_console_ports(tokens: &[String]) -> Result<Vec<String>, String> {
    let mut ports = Vec::new();
    let mut i = 1;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        if tok == "-port" || tok == "--port" {
            let Some(val) = tokens.get(i + 1) else {
                return Err("命令列出現孤立的 -port/--port 旗標（缺少參數值）".into());
            };
            if val.parse::<u16>().is_err() {
                return Err(format!("命令列 -port 埠號無效：'{val}'"));
            }
            ports.push(val.clone());
            i += 2;
            continue;
        }
        if let Some(val) = tok
            .strip_prefix("-port=")
            .or_else(|| tok.strip_prefix("--port="))
        {
            if val.parse::<u16>().is_err() {
                return Err(format!("命令列 -port= 埠號無效：'{val}'"));
            }
            ports.push(val.to_owned());
            i += 1;
            continue;
        }
        if tok == "-ports" || tok == "--ports" {
            let Some(val) = tokens.get(i + 1) else {
                return Err("命令列出現孤立的 -ports/--ports 旗標（缺少參數值）".into());
            };
            ports.push(parse_ports_pair(val)?);
            i += 2;
            continue;
        }
        if let Some(val) = tok
            .strip_prefix("-ports=")
            .or_else(|| tok.strip_prefix("--ports="))
        {
            ports.push(parse_ports_pair(val)?);
            i += 1;
            continue;
        }
        i += 1;
    }
    Ok(ports)
}

/// Verifies whether `query` matches the exact managed emulator process recorded in `lock`.
/// Requires mandatory non-empty `process_lstart`, exact token equality for AVD name and port,
/// and rejects any ambiguous or conflicting `-avd` / `-port` / `-ports` flags in the same command line.
pub fn evaluate_process_identity(
    lock: &InstanceLock,
    query: ProcessQuery,
) -> ProcessIdentityStatus {
    if lock.process_lstart.trim().is_empty() {
        return ProcessIdentityStatus::IdentityMismatch(
            "鎖檔缺少程序啟動時間（process_lstart），禁止跳過身分核對".into(),
        );
    }
    let proc_info = match query {
        ProcessQuery::ConfirmedDead => return ProcessIdentityStatus::ConfirmedDead,
        ProcessQuery::Unavailable(reason) => {
            return ProcessIdentityStatus::QueryUnavailable(reason);
        }
        ProcessQuery::Found(info) => info,
    };
    if proc_info.pid != lock.pid {
        return ProcessIdentityStatus::IdentityMismatch(format!(
            "PID 不符（預期 {}，實際 {}）",
            lock.pid, proc_info.pid
        ));
    }
    if proc_info.lstart.trim().is_empty() {
        return ProcessIdentityStatus::QueryUnavailable(format!(
            "PID {} 無法取得程序啟動時間（lstart 為空）",
            lock.pid
        ));
    }
    if proc_info.lstart.trim() != lock.process_lstart.trim() {
        return ProcessIdentityStatus::PidReused(format!(
            "PID {} 已被重用（啟動時間不符：預期 '{}'，實際 '{}'）",
            lock.pid, lock.process_lstart, proc_info.lstart
        ));
    }
    let tokens = parse_command_tokens(&proc_info.command);
    let Some(exe_tok) = tokens.first() else {
        return ProcessIdentityStatus::QueryUnavailable(format!(
            "PID {} 命令列為空，無法驗證行程身分",
            lock.pid
        ));
    };
    if !is_emulator_executable_token(exe_tok) {
        return ProcessIdentityStatus::IdentityMismatch(format!(
            "PID {} 非模擬器行程（{}）",
            lock.pid, proc_info.command
        ));
    }
    let avd_tokens = match extract_all_avd_tokens(&tokens) {
        Ok(v) => v,
        Err(reason) => {
            return ProcessIdentityStatus::IdentityMismatch(format!(
                "PID {} AVD 命令列參數無效（{reason}）",
                lock.pid
            ));
        }
    };
    if avd_tokens.is_empty() || avd_tokens.iter().any(|v| v != &lock.avd_id) {
        return ProcessIdentityStatus::IdentityMismatch(format!(
            "PID {} 命令列 AVD 參數不符或存在矛盾值（預期 '{}'，實際 {:?}）",
            lock.pid, lock.avd_id, avd_tokens
        ));
    }
    let port_tokens = match extract_all_console_ports(&tokens) {
        Ok(v) => v,
        Err(reason) => {
            return ProcessIdentityStatus::IdentityMismatch(format!(
                "PID {} 連接埠命令列參數無效（{reason}）",
                lock.pid
            ));
        }
    };
    let expected_port = lock.console_port.to_string();
    if port_tokens.is_empty() || port_tokens.iter().any(|p| p != &expected_port) {
        return ProcessIdentityStatus::IdentityMismatch(format!(
            "PID {} 命令列連接埠參數不符或存在矛盾值（預期 {}，實際 {:?}）",
            lock.pid, lock.console_port, port_tokens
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
    QueryUnavailable {
        lock: InstanceLock,
        reason: String,
    },
    UnreadableOrCorrupt(String),
}

/// Cross-process OS-level atomic mutex guard (`flock(LOCK_EX | LOCK_NB)` + `O_NOFOLLOW`).
/// Never unlinks the lock file while active or on drop, eliminating stale-lock reclaim races
/// and automatically releasing when an owner process exits or crashes.
pub struct OperationMutexGuard {
    file: File,
}

impl OperationMutexGuard {
    pub fn try_acquire(
        store: &IsolatedStore,
        avd_id: &str,
        op_name: &str,
    ) -> Result<Self, String> {
        let inst_dir = store.ensure_safe_instance_dir(avd_id)?;
        let op_lock_path = inst_dir.join(".op.lock");
        store.ensure_safe_managed_path(&op_lock_path)?;

        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true);
        #[cfg(unix)]
        opts.custom_flags(os_posix::O_NOFOLLOW);

        let mut file = opts
            .open(&op_lock_path)
            .map_err(|e| format!("無法開啟操作互斥鎖（{}）：{e}", op_lock_path.display()))?;

        // Re-verify anti-symlink after open
        store.ensure_safe_managed_path(&op_lock_path)?;

        #[cfg(unix)]
        {
            let rc = unsafe { os_posix::flock(file.as_raw_fd(), os_posix::LOCK_EX | os_posix::LOCK_NB) };
            if rc != 0 {
                let existing = fs::read_to_string(&op_lock_path).unwrap_or_default();
                let owner_pid = existing
                    .lines()
                    .find_map(|l| l.strip_prefix("owner_pid="))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("unknown");
                let existing_op = existing
                    .lines()
                    .find_map(|l| l.strip_prefix("op="))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("unknown");
                return Err(format!(
                    "已有另一個 MandroiPlayer 操作正在執行中（操作：{existing_op}，PID {owner_pid}），請等候完成後再試。"
                ));
            }
        }

        let my_pid = std::process::id();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let payload = format!("owner_pid={my_pid}\nop={op_name}\nepoch={now}\n");
        let _ = file.set_len(0);
        let _ = file.seek(SeekFrom::Start(0));
        file.write_all(payload.as_bytes())
            .map_err(|e| format!("寫入操作互斥鎖 metadata 失敗：{e}"))?;
        let _ = file.flush();

        Ok(Self { file })
    }
}

impl Drop for OperationMutexGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            let _ = os_posix::flock(self.file.as_raw_fd(), os_posix::LOCK_UN);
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

    /// Writable isolated directory for `ANDROID_USER_HOME` / `ANDROID_EMULATOR_HOME`
    /// (holds `adbkey`, emulator settings, etc. — strictly inside `data_root`, never `.app` or `~/.android`).
    pub fn android_home_dir(&self) -> PathBuf {
        self.data_root.join("android-home")
    }

    /// Writable isolated directory for user-consented First-Run Runtime Setup installation.
    #[allow(dead_code)]
    pub fn managed_runtime_dir(&self) -> PathBuf {
        self.data_root.join("runtime")
    }

    pub fn ensure_writable_android_home(&self) -> Result<PathBuf, String> {
        let dir = self.android_home_dir();
        self.ensure_safe_managed_path(&dir)?;
        fs::create_dir_all(&dir)
            .map_err(|e| format!("無法建立受管隔離 android-home 目錄（{}）：{e}", dir.display()))?;
        self.ensure_safe_managed_path(&dir)?;
        fs::canonicalize(&dir)
            .map_err(|e| format!("無法解析受管隔離 android-home 目錄：{e}"))
    }

    /// Resolves dedicated loopback ADB server port without colliding with system default 5037.
    /// Precedence: CLI `--adb-port` > `MANDROIPLAYER_ADB_SERVER_PORT` > `ANDROID_ADB_SERVER_PORT`
    /// > `Some(DEFAULT_STANDALONE_ADB_PORT)` in `BundledStandalone` mode > `None` in standard mode.
    pub fn resolve_adb_server_port(cli_port: Option<u16>, standalone_mode: bool) -> Option<u16> {
        if let Some(p) = cli_port.filter(|&p| p >= 1024) {
            return Some(p);
        }
        for key in ["MANDROIPLAYER_ADB_SERVER_PORT", "ANDROID_ADB_SERVER_PORT"] {
            if let Ok(raw) = env::var(key) {
                if let Ok(p) = raw.trim().parse::<u16>() {
                    if p >= 1024 {
                        return Some(p);
                    }
                }
            }
        }
        if standalone_mode {
            Some(DEFAULT_STANDALONE_ADB_PORT)
        } else {
            None
        }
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

    /// Independently derives the canonical managed AVD directory from `self.canonical_data_root()` and `avd_id`.
    pub fn canonical_avd_dir(&self, avd_id: &str) -> Result<PathBuf, String> {
        validate_isolated_avd_id(avd_id)?;
        let avd_dir = self.avd_dir(avd_id)?;
        self.ensure_safe_managed_path(&avd_dir)?;
        let canon_root = self.canonical_data_root()?;
        if avd_dir.exists() {
            let canon = fs::canonicalize(&avd_dir)
                .map_err(|e| format!("解析受管 AVD 目錄失敗：{e}"))?;
            if !canon.starts_with(&canon_root) {
                return Err("SYMLINK_ESCAPE_REJECTED: 受管 AVD 目錄逃逸受管根目錄。".into());
            }
            Ok(canon)
        } else {
            Ok(canon_root.join("avd").join(format!("{avd_id}.avd")))
        }
    }

    pub fn save_profile(&self, profile: &InstanceProfile) -> Result<(), String> {
        profile.validate()?;
        let path = self.profile_path(&profile.id)?;
        self.ensure_safe_instance_dir(&profile.id)?;
        self.ensure_safe_managed_path(&path)?;
        // Monotonic non-shrinking guard: NEVER shrink an existing saved profile or config.ini disk size!
        if path.is_file() {
            let existing = InstanceProfile::load_or_default(&path);
            if profile.disk_data_gib < existing.disk_data_gib {
                return Err(format!(
                    "SHRINK_REFUSED: 拒絕縮小既有受管裝置 '{}' 的儲存上限（原 {} GiB，不可降為 {} GiB）。",
                    profile.id, existing.disk_data_gib, profile.disk_data_gib
                ));
            }
        }
        if let Ok(avd_dir) = self.avd_dir(&profile.id) {
            let cfg_path = avd_dir.join("config.ini");
            if let Some(cfg_gib) = parse_config_disk_data_gib(&cfg_path) {
                if profile.disk_data_gib < cfg_gib {
                    return Err(format!(
                        "SHRINK_REFUSED: 拒絕縮小既有 AVD config.ini 的儲存上限（原 {} GiB，不可降為 {} GiB）。",
                        cfg_gib, profile.disk_data_gib
                    ));
                }
            }
        }
        atomic_write(&path, &profile.serialize())
    }

    /// Lists all valid managed isolated instance IDs present under `instances/` or `avd/`.
    /// Preserves all existing instances so users can explicitly switch back and forth.
    pub fn list_managed_instances(&self) -> Vec<String> {
        let mut ids = std::collections::BTreeSet::new();
        for dir in [self.data_root.join("instances"), self.avd_home.clone()] {
            if let Ok(rd) = fs::read_dir(&dir) {
                for entry in rd.flatten() {
                    let raw = entry.file_name().to_string_lossy().into_owned();
                    let candidate = raw
                        .strip_suffix(".avd")
                        .or_else(|| raw.strip_suffix(".ini"))
                        .unwrap_or(&raw)
                        .to_owned();
                    if validate_isolated_avd_id(&candidate).is_ok() {
                        ids.insert(candidate);
                    }
                }
            }
        }
        if ids.is_empty() {
            ids.insert(DEFAULT_INSTANCE_ID.to_owned());
        }
        ids.into_iter().collect()
    }

    /// Creates a brand-new side-by-side managed isolated instance profile with `disk_data_gib`
    /// WITHOUT replacing, modifying, or deleting any existing managed instance.
    pub fn create_side_by_side_instance(
        &self,
        new_avd_id: &str,
        display_name: &str,
        disk_data_gib: u32,
    ) -> Result<InstanceProfile, String> {
        validate_isolated_avd_id(new_avd_id)?;
        if disk_data_gib < crate::storage::DEFAULT_DISK_DATA_GIB {
            return Err(format!(
                "並存新建裝置的儲存容量至少需為 {} GiB（指定：{} GiB）。",
                crate::storage::DEFAULT_DISK_DATA_GIB,
                disk_data_gib
            ));
        }
        let inst_dir = self.instance_dir(new_avd_id)?;
        let profile_path = self.profile_path(new_avd_id)?;
        let avd_dir = self.avd_dir(new_avd_id)?;
        let avd_ini = self.avd_ini_path(new_avd_id)?;
        for p in [&inst_dir, &profile_path, &avd_dir, &avd_ini] {
            self.ensure_safe_managed_path(p)?;
        }
        if profile_path.exists() || avd_dir.exists() || avd_ini.exists() {
            return Err(format!(
                "INSTANCE_ALREADY_EXISTS: 受管裝置 '{}' 已存在；嚴禁自動覆蓋或替換既有裝置，請指定新的裝置識別碼。",
                new_avd_id
            ));
        }
        let mut profile = InstanceProfile::default();
        profile.id = new_avd_id.to_owned();
        if !display_name.trim().is_empty() {
            profile.display_name = display_name.trim().to_owned();
        } else {
            profile.display_name = format!("MandroiPlayer Android ({disk_data_gib} GiB)");
        }
        profile.disk_data_gib = disk_data_gib;
        profile.validate()?;
        self.save_profile(&profile)?;
        Ok(profile)
    }

    /// Generates a unique side-by-side instance ID that never collides with existing instances.
    pub fn next_side_by_side_instance_id(&self, disk_data_gib: u32) -> String {
        let base = format!("{ISOLATED_AVD_PREFIX}{disk_data_gib}g");
        let existing: std::collections::BTreeSet<String> =
            self.list_managed_instances().into_iter().collect();
        if !existing.contains(&base) {
            return base;
        }
        for idx in 2..=999 {
            let candidate = format!("{base}-{idx}");
            if !existing.contains(&candidate) {
                return candidate;
            }
        }
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        format!("{base}-{secs}")
    }

    pub fn tablet_migration_backup_dir(&self, avd_id: &str) -> Result<PathBuf, String> {
        Ok(self.instance_dir(avd_id)?.join("pre-tablet-backup"))
    }

    pub fn has_tablet_migration_backup(&self, avd_id: &str) -> bool {
        self.tablet_migration_backup_dir(avd_id)
            .map(|d| d.join("profile.ini").is_file() || d.join("config.ini").is_file())
            .unwrap_or(false)
    }

    /// Reversibly applies the desktop/tablet large-screen profile (`1920x1080 @ 240 DPI`, `sw720dp >= 600dp`)
    /// to an existing offline managed AVD WITHOUT wiping `userdata-qemu.img` or changing the pinned image.
    /// Saves original `profile.ini` and `config.ini` under `pre-tablet-backup/` so it can be reverted.
    pub fn migrate_to_tablet_profile<F>(
        &self,
        avd_id: &str,
        clear_wm_overrides: bool,
        inspect_process: F,
    ) -> Result<TabletMigrationResult, String>
    where
        F: Fn(u32) -> ProcessQuery,
    {
        validate_isolated_avd_id(avd_id)?;
        let _op_guard = OperationMutexGuard::try_acquire(self, avd_id, "tablet-migrate")?;
        match self.inspect_lock(avd_id, inspect_process) {
            LockInspection::NoLock | LockInspection::StaleDead { .. } => {}
            LockInspection::ActiveManaged(lock) => {
                return Err(format!(
                    "VM_RUNNING_REFUSE_MIGRATE: 受管裝置 {}（{}，PID {}）仍在執行中；請先安全關機再套用桌面／平板硬體設定（避免在活機重連時誤報已生效）。",
                    lock.avd_id, lock.serial, lock.pid
                ));
            }
            LockInspection::QueryUnavailable { lock, reason } => {
                return Err(format!(
                    "PROCESS_QUERY_UNAVAILABLE: 無法確認 PID {} 是否已關機（{reason}），已拒絕修改硬體設定。",
                    lock.pid
                ));
            }
            LockInspection::IdentityConflict { lock, reason } => {
                return Err(format!(
                    "PROCESS_IDENTITY_MISMATCH: PID {} 身分衝突（{reason}），已拒絕修改硬體設定。",
                    lock.pid
                ));
            }
            LockInspection::UnreadableOrCorrupt(reason) => {
                return Err(format!(
                    "LOCK_CORRUPTED_OR_UNREADABLE: 鎖檔無法讀取（{reason}），已拒絕修改硬體設定。"
                ));
            }
        }

        let profile_path = self.profile_path(avd_id)?;
        let avd_dir = self.avd_dir(avd_id)?;
        let config_path = avd_dir.join("config.ini");
        let backup_dir = self.tablet_migration_backup_dir(avd_id)?;
        let bkp_profile = backup_dir.join("profile.ini");
        let bkp_config = backup_dir.join("config.ini");
        for p in [
            &profile_path,
            &avd_dir,
            &config_path,
            &backup_dir,
            &bkp_profile,
            &bkp_config,
        ] {
            self.ensure_safe_managed_path(p)?;
        }

        let mut profile = self.load_profile_for(avd_id)?;
        let (prev_w, prev_h, prev_dpi) = (profile.width, profile.height, profile.dpi);

        // Preserve original pre-migration backup once (never overwrite first backup on repeated calls)
        let mut backup_created = false;
        if !self.has_tablet_migration_backup(avd_id) {
            fs::create_dir_all(&backup_dir)
                .map_err(|e| format!("建立平板遷移備份目錄失敗：{e}"))?;
            if profile_path.is_file() {
                fs::copy(&profile_path, &bkp_profile)
                    .map_err(|e| format!("備份 profile.ini 失敗：{e}"))?;
                backup_created = true;
            }
            if config_path.is_file() {
                fs::copy(&config_path, &bkp_config)
                    .map_err(|e| format!("備份 config.ini 失敗：{e}"))?;
                backup_created = true;
            }
        }

        profile.width = TABLET_DEFAULT_WIDTH;
        profile.height = TABLET_DEFAULT_HEIGHT;
        profile.dpi = TABLET_DEFAULT_DPI;
        // NEVER auto-reset user's custom `wm size`/`wm density` overrides unless explicitly requested!
        profile.pending_wm_override_reset = clear_wm_overrides;
        self.write_display(&profile, &config_path, None)?;

        Ok(TabletMigrationResult {
            avd_id: avd_id.to_owned(),
            previous_width: prev_w,
            previous_height: prev_h,
            previous_dpi: prev_dpi,
            new_width: profile.width,
            new_height: profile.height,
            new_dpi: profile.dpi,
            expected_sw_dp: profile.expected_smallest_screen_width_dp(),
            backup_created,
        })
    }

    /// Reverts the reversible tablet profile migration back to the pre-migration `profile.ini` & `config.ini`
    /// WITHOUT touching `userdata-qemu.img*`.
    pub fn revert_tablet_profile<F>(
        &self,
        avd_id: &str,
        inspect_process: F,
    ) -> Result<InstanceProfile, String>
    where
        F: Fn(u32) -> ProcessQuery,
    {
        validate_isolated_avd_id(avd_id)?;
        let _op_guard = OperationMutexGuard::try_acquire(self, avd_id, "tablet-revert")?;
        match self.inspect_lock(avd_id, inspect_process) {
            LockInspection::NoLock | LockInspection::StaleDead { .. } => {}
            LockInspection::ActiveManaged(lock) => {
                return Err(format!(
                    "VM_RUNNING_REFUSE_REVERT: 受管裝置 {}（{}，PID {}）仍在執行中，請先安全關機再回復顯示設定。",
                    lock.avd_id, lock.serial, lock.pid
                ));
            }
            _ => {
                return Err("無法確認裝置已安全關機，已拒絕回復顯示設定。".into());
            }
        }

        let backup_dir = self.tablet_migration_backup_dir(avd_id)?;
        let bkp_profile = backup_dir.join("profile.ini");
        let bkp_config = backup_dir.join("config.ini");
        let profile_path = self.profile_path(avd_id)?;
        let config_path = self.avd_dir(avd_id)?.join("config.ini");
        for p in [&backup_dir, &bkp_profile, &bkp_config, &profile_path, &config_path] {
            self.ensure_safe_managed_path(p)?;
        }
        if !bkp_profile.is_file() && !bkp_config.is_file() {
            return Err("找不到先前的平板遷移備份，無法執行回復。".into());
        }
        let mut current = self.load_profile_for(avd_id)?;
        if bkp_profile.is_file() {
            fs::read_to_string(&bkp_profile).map_err(|e| e.to_string())?;
            let old = InstanceProfile::load_or_default(&bkp_profile);
            current.width = old.width;
            current.height = old.height;
            current.dpi = old.dpi;
            current.pending_wm_override_reset = old.pending_wm_override_reset;
        }
        let saved = if bkp_config.is_file() {
            Some(fs::read_to_string(&bkp_config).map_err(|e| e.to_string())?)
        } else { None };
        self.write_display(&current, &config_path, saved.as_deref())?;
        fs::remove_dir_all(&backup_dir).map_err(|e| e.to_string())?;
        Ok(current)
    }

    fn write_display(&self, profile: &InstanceProfile, path: &Path, saved: Option<&str>) -> Result<(), String> {
        if !path.try_exists().map_err(|e| e.to_string())? {
            if saved.is_some() { return Err("Missing current config.ini".into()); }
            return self.save_profile(profile);
        }
        let before = fs::read_to_string(path).map_err(|e| e.to_string())?;
        let after = if let Some(old) = saved {
            let display = |line: &&str| line.split_once('=').is_some_and(|(k, _)| matches!(k.trim(),
                "hw.device.name" | "hw.device.manufacturer" | "hw.screen" | "hw.initialOrientation" |
                "hw.lcd.width" | "hw.lcd.height" | "hw.lcd.density" | "skin.name" | "skin.path" | "showDeviceFrame"));
            before.lines().filter(|l| !display(l)).chain(old.lines().filter(display))
                .map(|line| format!("{line}\n")).collect()
        } else { patch_tablet_config_ini(&before, profile) };
        atomic_write(path, &after)?;
        if let Err(e) = self.save_profile(profile) {
            atomic_write(path, &before).map_err(|err| format!("{e}; config rollback failed: {err}"))?;
            return Err(e);
        }
        Ok(())
    }

    fn check_recovery(&self, id: &str) -> Result<(), String> {
        let dir = self.instance_dir(id)?;
        self.ensure_safe_managed_path(&dir)?;
        if dir.try_exists().map_err(|e| e.to_string())? {
            for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
                let path = entry.map_err(|e| e.to_string())?.path();
                if path.file_name().unwrap().to_string_lossy().starts_with(".storage-backup-") {
                    return Err(format!("STORAGE_RECOVERY_REQUIRED: {}", path.display()));
                }
            }
        }
        Ok(())
    }

    pub fn load_profile_for(&self, avd_id: &str) -> Result<InstanceProfile, String> {
        self.check_recovery(avd_id)?;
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
        self.check_recovery(&profile.id)?;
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
        // Independently derive BOTH expected data root AND expected AVD directory from store + avd_id
        let expected_root = self.canonical_data_root()?;
        let expected_avd_dir = self.canonical_avd_dir(avd_id)?;
        let lock_root = normalize_path_for_check(&lock.canonical_data_root);
        let lock_avd = normalize_path_for_check(&lock.canonical_avd_dir);
        if lock.avd_id != avd_id || lock_root != expected_root {
            return Err(format!(
                "鎖檔歸屬不符（avd_id={}，data_root={}，預期={}）",
                lock.avd_id,
                lock_root.display(),
                expected_root.display()
            ));
        }
        if lock_avd != expected_avd_dir || !lock_avd.starts_with(&expected_root) {
            return Err(format!(
                "鎖檔 AVD 路徑與受管目錄不一致（lock={}，預期={}）",
                lock_avd.display(),
                expected_avd_dir.display()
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

    /// Inspects the lockfile WITHOUT auto-deleting unreadable/corrupt, query-unavailable, or identity-conflicting locks.
    pub fn inspect_lock<F>(&self, avd_id: &str, inspect_process: F) -> LockInspection
    where
        F: Fn(u32) -> ProcessQuery,
    {
        match self.read_lock(avd_id) {
            Ok(None) => LockInspection::NoLock,
            Err(e) => LockInspection::UnreadableOrCorrupt(e),
            Ok(Some(lock)) => match evaluate_process_identity(&lock, inspect_process(lock.pid)) {
                ProcessIdentityStatus::AliveVerified(_) => LockInspection::ActiveManaged(lock),
                ProcessIdentityStatus::ConfirmedDead => LockInspection::StaleDead { lock },
                ProcessIdentityStatus::PidReused(reason)
                | ProcessIdentityStatus::IdentityMismatch(reason) => {
                    LockInspection::IdentityConflict { lock, reason }
                }
                ProcessIdentityStatus::QueryUnavailable(reason) => {
                    LockInspection::QueryUnavailable { lock, reason }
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
         hw.device.name=tablet\n\
         hw.device.manufacturer=Generic\n\
         hw.screen=multi-touch\n\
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
         skin.path=_no_skin\n\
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

fn patch_tablet_config_ini(existing: &str, profile: &InstanceProfile) -> String {
    let skin = format!("{}x{}", profile.width, profile.height);
    let overrides: [(&str, String); 10] = [
        ("hw.device.name", "tablet".into()),
        ("hw.device.manufacturer", "Generic".into()),
        ("hw.screen", "multi-touch".into()),
        ("hw.initialOrientation", "landscape".into()),
        ("hw.lcd.width", profile.width.to_string()),
        ("hw.lcd.height", profile.height.to_string()),
        ("hw.lcd.density", profile.dpi.to_string()),
        ("skin.name", skin),
        ("skin.path", "_no_skin".into()),
        ("showDeviceFrame", "no".into()),
    ];
    let mut seen = std::collections::BTreeSet::new();
    let mut out = String::with_capacity(existing.len() + 256);
    for line in existing.lines() {
        if let Some((k, _)) = line.split_once('=') {
            let kt = k.trim();
            if let Some((_, new_v)) = overrides.iter().find(|(ok, _)| *ok == kt) {
                out.push_str(&format!("{kt}={new_v}\n"));
                seen.insert(kt);
                continue;
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    for (k, v) in &overrides {
        if !seen.contains(k) {
            out.push_str(&format!("{k}={v}\n"));
        }
    }
    out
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

#[cfg(unix)]
fn check_os_pid_existence(pid: u32) -> Result<bool, String> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Ok(false);
    }
    let rc = unsafe { os_posix::kill(pid as std::ffi::c_int, 0) };
    if rc == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(os_posix::ESRCH) => Ok(false),
        Some(1) => Ok(true), // EPERM: process exists (owned by another user)
        _ => Err(format!("kill(pid, 0) 查詢失敗：{err}")),
    }
}

/// Queries OS liveness (`kill(pid, 0)`) and `/bin/ps` for `lstart` and full command line of `pid`.
/// Strictly distinguishes `ConfirmedDead` (`ESRCH`) from `Unavailable` (`ps` query failure / empty output).
pub fn inspect_system_process(pid: u32) -> ProcessQuery {
    #[cfg(unix)]
    {
        match check_os_pid_existence(pid) {
            Ok(false) => return ProcessQuery::ConfirmedDead,
            Ok(true) => {}
            Err(e) => return ProcessQuery::Unavailable(e),
        }
    }

    let pid_s = pid.to_string();
    let lstart_out = match Command::new("/bin/ps")
        .args(["-p", &pid_s, "-o", "lstart="])
        .output()
    {
        Ok(o) => o,
        Err(e) => return ProcessQuery::Unavailable(format!("執行 /bin/ps 失敗：{e}")),
    };
    if !lstart_out.status.success() {
        #[cfg(unix)]
        if matches!(check_os_pid_existence(pid), Ok(false)) {
            return ProcessQuery::ConfirmedDead;
        }
        return ProcessQuery::Unavailable("ps lstart 查詢失敗且無法確認行程已退出".into());
    }
    let lstart = String::from_utf8_lossy(&lstart_out.stdout).trim().to_owned();
    if lstart.is_empty() {
        #[cfg(unix)]
        if matches!(check_os_pid_existence(pid), Ok(false)) {
            return ProcessQuery::ConfirmedDead;
        }
        return ProcessQuery::Unavailable("ps lstart 回傳為空且無法確認行程已退出".into());
    }

    let cmd_out = match Command::new("/bin/ps")
        .args(["-p", &pid_s, "-o", "command="])
        .output()
    {
        Ok(o) => o,
        Err(e) => return ProcessQuery::Unavailable(format!("執行 /bin/ps command 失敗：{e}")),
    };
    if !cmd_out.status.success() {
        #[cfg(unix)]
        if matches!(check_os_pid_existence(pid), Ok(false)) {
            return ProcessQuery::ConfirmedDead;
        }
        return ProcessQuery::Unavailable("ps command 查詢失敗且無法確認行程已退出".into());
    }
    let command = String::from_utf8_lossy(&cmd_out.stdout).trim().to_owned();
    if command.is_empty() {
        #[cfg(unix)]
        if matches!(check_os_pid_existence(pid), Ok(false)) {
            return ProcessQuery::ConfirmedDead;
        }
        return ProcessQuery::Unavailable("ps command 回傳為空且無法確認行程已退出".into());
    }

    ProcessQuery::Found(ProcessSnapshot {
        pid,
        lstart,
        command,
    })
}

pub fn parse_config_disk_data_gib(config_ini_path: &Path) -> Option<u32> {
    let text = fs::read_to_string(config_ini_path).ok()?;
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        if k.trim() != "disk.dataPartition.size" {
            continue;
        }
        let val = v.trim();
        if let Some(num) = val.strip_suffix('G').or_else(|| val.strip_suffix('g')) {
            if let Ok(g) = num.trim().parse::<u32>() {
                return Some(g);
            }
        }
        if let Some(num) = val.strip_suffix('M').or_else(|| val.strip_suffix('m')) {
            if let Ok(m) = num.trim().parse::<u64>() {
                return Some(m.div_ceil(1024) as u32);
            }
        }
        if let Ok(bytes) = val.parse::<u64>() {
            return Some(bytes.div_ceil(1024 * 1024 * 1024) as u32);
        }
    }
    None
}

pub(crate) fn atomic_write(path: &Path, content: &str) -> Result<(), String> {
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
    fn operation_mutex_blocks_concurrent_start_reclaims_stale_and_prevents_race() {
        use std::sync::{Arc, Barrier};
        use std::thread;

        let root = temp_root("op-mutex");
        let store = IsolatedStore::resolve(Some(root.clone())).unwrap();

        let guard1 = OperationMutexGuard::try_acquire(&store, DEFAULT_INSTANCE_ID, "start").unwrap();
        let err = OperationMutexGuard::try_acquire(&store, DEFAULT_INSTANCE_ID, "recover")
            .err()
            .expect("concurrent operation must be rejected");
        assert!(err.contains("正在執行中"), "{err}");
        drop(guard1);

        // After drop, acquiring succeeds again
        let guard2 = OperationMutexGuard::try_acquire(&store, DEFAULT_INSTANCE_ID, "recover").unwrap();
        drop(guard2);

        // Empty .op.lock left from an interrupted crash is cleanly reclaimed via flock without deadlocking
        let op_lock = store.instance_dir(DEFAULT_INSTANCE_ID).unwrap().join(".op.lock");
        fs::write(&op_lock, "").unwrap();
        let guard_empty = OperationMutexGuard::try_acquire(&store, DEFAULT_INSTANCE_ID, "recover").unwrap();
        drop(guard_empty);

        // Stale reclaim race: pre-write dead-PID .op.lock, launch 8 threads simultaneously via Barrier
        // and verify EXACTLY ONE thread acquires the lock (zero dual-takeover possible!)
        fs::write(&op_lock, "owner_pid=999999\nop=start\nepoch=1\n").unwrap();
        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for idx in 0..8 {
            let s = store.clone();
            let b = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                b.wait();
                match OperationMutexGuard::try_acquire(&s, DEFAULT_INSTANCE_ID, &format!("race-{idx}")) {
                    Ok(g) => {
                        // Hold lock briefly so all sibling threads definitely contend against it
                        thread::sleep(std::time::Duration::from_millis(80));
                        drop(g);
                        true
                    }
                    Err(_) => false,
                }
            }));
        }
        let winners: usize = handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .filter(|&ok| ok)
            .count();
        assert_eq!(winners, 1, "EXACTLY ONE contender may acquire stale .op.lock concurrently");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn exact_token_matching_rejects_avd_and_port_prefix_collisions_and_missing_lstart() {
        let root = temp_root("exact-tokens");
        let store = IsolatedStore::resolve(Some(root.clone())).unwrap();
        let canon_root = store.canonical_data_root().unwrap();
        let avd_id = "mandroiplayer-isolated-avd-1";
        let lock = InstanceLock::new(
            avd_id,
            canon_root.clone(),
            canon_root.join(format!("avd/{avd_id}.avd")),
            777,
            "Mon Dec 22 10:00:00 2026".into(),
            5620,
        );

        // Prefix collision on AVD name (`avd-10` vs `avd-1`) MUST be rejected!
        let avd_prefix = evaluate_process_identity(
            &lock,
            ProcessQuery::Found(ProcessSnapshot {
                pid: 777,
                lstart: "Mon Dec 22 10:00:00 2026".into(),
                command: "/sdk/qemu-system-aarch64 -avd mandroiplayer-isolated-avd-10 -port 5620".into(),
            }),
        );
        assert!(matches!(avd_prefix, ProcessIdentityStatus::IdentityMismatch(_)), "{avd_prefix:?}");

        // Prefix collision on port (`56200` vs `5620`) MUST be rejected!
        let port_prefix = evaluate_process_identity(
            &lock,
            ProcessQuery::Found(ProcessSnapshot {
                pid: 777,
                lstart: "Mon Dec 22 10:00:00 2026".into(),
                command: "/sdk/qemu-system-aarch64 -avd mandroiplayer-isolated-avd-1 -port 56200".into(),
            }),
        );
        assert!(matches!(port_prefix, ProcessIdentityStatus::IdentityMismatch(_)), "{port_prefix:?}");

        // Missing process_lstart in lock MUST be rejected even if PID, AVD, port all match!
        let mut no_lstart_lock = lock.clone();
        no_lstart_lock.process_lstart.clear();
        let missing_lstart = evaluate_process_identity(
            &no_lstart_lock,
            ProcessQuery::Found(ProcessSnapshot {
                pid: 777,
                lstart: "Mon Dec 22 10:00:00 2026".into(),
                command: "/sdk/qemu-system-aarch64 -avd mandroiplayer-isolated-avd-1 -port 5620".into(),
            }),
        );
        assert!(matches!(missing_lstart, ProcessIdentityStatus::IdentityMismatch(_)), "{missing_lstart:?}");

        // Parsing a serialized lock with empty process_lstart MUST fail!
        assert!(InstanceLock::parse(&no_lstart_lock.serialize()).is_err());

        // Unavailable snapshot MUST return QueryUnavailable (NEVER ConfirmedDead!)
        let unavail = evaluate_process_identity(
            &lock,
            ProcessQuery::Unavailable("ps failed".into()),
        );
        assert!(matches!(unavail, ProcessIdentityStatus::QueryUnavailable(_)), "{unavail:?}");

        // Exact match MUST succeed!
        let exact = evaluate_process_identity(
            &lock,
            ProcessQuery::Found(ProcessSnapshot {
                pid: 777,
                lstart: "Mon Dec 22 10:00:00 2026".into(),
                command: "/sdk/qemu-system-aarch64 -avd mandroiplayer-isolated-avd-1 -port 5620 -no-snapshot".into(),
            }),
        );
        assert!(matches!(exact, ProcessIdentityStatus::AliveVerified(_)), "{exact:?}");

        // Ambiguous / contradictory tokens in same command line MUST be rejected!
        for bad_cmd in [
            "/sdk/qemu-system-aarch64 -avd mandroiplayer-isolated-avd-1 -avd other -port 5620",
            "/sdk/qemu-system-aarch64 @mandroiplayer-isolated-avd-1 --avd=other -port 5620",
            "/sdk/qemu-system-aarch64 -avd mandroiplayer-isolated-avd-1 -port 5620 -port 5630",
            "/sdk/qemu-system-aarch64 -avd mandroiplayer-isolated-avd-1 -port 5620 -ports 5630,5631",
            "/sdk/qemu-system-aarch64 -avd mandroiplayer-isolated-avd-1 -avd other -port 5620 -port 5630",
        ] {
            let res = evaluate_process_identity(
                &lock,
                ProcessQuery::Found(ProcessSnapshot {
                    pid: 777,
                    lstart: "Mon Dec 22 10:00:00 2026".into(),
                    command: bad_cmd.into(),
                }),
            );
            assert!(
                matches!(res, ProcessIdentityStatus::IdentityMismatch(_)),
                "expected IdentityMismatch for '{bad_cmd}', got {res:?}"
            );
        }

        // Distinct PidReused (different lstart) vs IdentityMismatch (same lstart, truncated args)
        let reused = evaluate_process_identity(
            &lock,
            ProcessQuery::Found(ProcessSnapshot {
                pid: 777,
                lstart: "Tue Dec 23 04:00:00 2026".into(),
                command: "/sdk/qemu-system-aarch64 -avd mandroiplayer-isolated-avd-1 -port 5620".into(),
            }),
        );
        assert!(matches!(reused, ProcessIdentityStatus::PidReused(_)), "{reused:?}");

        let truncated = evaluate_process_identity(
            &lock,
            ProcessQuery::Found(ProcessSnapshot {
                pid: 777,
                lstart: "Mon Dec 22 10:00:00 2026".into(),
                command: "/sdk/qemu-system-aarch64 -avd truncated".into(),
            }),
        );
        assert!(matches!(truncated, ProcessIdentityStatus::IdentityMismatch(_)), "{truncated:?}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn corrupt_lock_inconsistent_avd_path_and_pid_reuse_are_never_treated_as_dead() {
        let root = temp_root("lock-safety");
        let other = temp_root("other-store");
        let store = IsolatedStore::resolve(Some(root.clone())).unwrap();
        store.ensure_safe_instance_dir(DEFAULT_INSTANCE_ID).unwrap();

        // Corrupt lock must report UnreadableOrCorrupt, NOT NoLock or StaleDead
        fs::write(store.lock_path(DEFAULT_INSTANCE_ID).unwrap(), "corrupted=garbage\n").unwrap();
        let insp = store.inspect_lock(DEFAULT_INSTANCE_ID, |_| ProcessQuery::ConfirmedDead);
        assert!(matches!(insp, LockInspection::UnreadableOrCorrupt(_)), "{insp:?}");

        // Inconsistent AVD path (data_root = store A, canonical_avd_dir = store B) MUST be rejected!
        let canon_root = store.canonical_data_root().unwrap();
        let bad_path_lock = InstanceLock::new(
            DEFAULT_INSTANCE_ID,
            canon_root.clone(),
            other.join("avd/mandroiplayer-isolated-default.avd"),
            4242,
            "Mon Dec 22 10:00:00 2026".into(),
            5620,
        );
        store.write_lock(&bad_path_lock).unwrap();
        let bad_insp = store.inspect_lock(DEFAULT_INSTANCE_ID, |_| ProcessQuery::ConfirmedDead);
        assert!(matches!(bad_insp, LockInspection::UnreadableOrCorrupt(_)), "{bad_insp:?}");

        // PID reuse (different lstart) must report IdentityConflict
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
            ProcessQuery::Found(ProcessSnapshot {
                pid,
                lstart: "Mon Dec 22 11:59:59 2026".into(),
                command: "qemu-system-aarch64 -avd mandroiplayer-isolated-default -port 5620".into(),
            })
        });
        assert!(matches!(reused, LockInspection::IdentityConflict { .. }), "{reused:?}");

        // QueryUnavailable must report QueryUnavailable (never StaleDead)
        let unavail = store.inspect_lock(DEFAULT_INSTANCE_ID, |_| {
            ProcessQuery::Unavailable("ps unavailable".into())
        });
        assert!(matches!(unavail, LockInspection::QueryUnavailable { .. }), "{unavail:?}");

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&other);
    }

    #[test]
    fn default_tablet_profile_and_reversible_migration_preserve_userdata_and_pin() {
        let root = temp_root("tablet-migrate");
        let store = IsolatedStore::resolve(Some(root.clone())).unwrap();
        let img = fake_play_image("android-37.0", (37, 0));

        // 1) New default profile is tablet sw720dp >= 600dp with no phone device frame
        let def = InstanceProfile::default();
        assert_eq!((def.width, def.height, def.dpi), (1920, 1080, 240));
        assert_eq!(def.expected_smallest_screen_width_dp(), 720);
        let rendered = render_landscape_play_config(&def, &img);
        assert!(rendered.contains("hw.device.name=tablet"));
        assert!(rendered.contains("hw.initialOrientation=landscape"));
        assert!(rendered.contains("hw.lcd.width=1920"));
        assert!(rendered.contains("hw.lcd.height=1080"));
        assert!(rendered.contains("hw.lcd.density=240"));
        assert!(rendered.contains("skin.path=_no_skin"));
        assert!(rendered.contains("showDeviceFrame=no"));

        // 2) Legacy phone AVD (1280x720 @ 320dpi => sw360dp) migrates reversibly WITHOUT wiping userdata!
        let avd_id = DEFAULT_INSTANCE_ID;
        let mut phone = InstanceProfile::default();
        phone.width = 1280;
        phone.height = 720;
        phone.dpi = 320;
        phone.disk_data_gib = 10;
        phone.pinned_sysdir = Some(img.rel_sysdir.clone());
        phone.pinned_api_dir = Some(img.api_dir.clone());
        store.ensure_avd_provisioned(&mut phone, &img).unwrap();

        let avd_dir = store.avd_dir(avd_id).unwrap();
        let userdata = avd_dir.join("userdata-qemu.img");
        fs::write(&userdata, b"LEGACY_PHONE_USERDATA_INTACT").unwrap();

        let res = store
            .migrate_to_tablet_profile(avd_id, false, |_| ProcessQuery::ConfirmedDead)
            .unwrap();
        assert_eq!((res.previous_width, res.previous_height, res.previous_dpi), (1280, 720, 320));
        assert_eq!((res.new_width, res.new_height, res.new_dpi), (1920, 1080, 240));
        assert_eq!(res.expected_sw_dp, 720);
        assert!(res.backup_created);
        assert!(store.has_tablet_migration_backup(avd_id));

        let migrated = store.load_profile_for(avd_id).unwrap();
        assert_eq!((migrated.width, migrated.height, migrated.dpi), (1920, 1080, 240));
        // Default migration MUST NOT auto-reset user custom wm overrides!
        assert!(!migrated.pending_wm_override_reset);
        assert_eq!(migrated.pinned_sysdir.as_deref(), Some(img.rel_sysdir.as_str()));
        assert_eq!(fs::read(&userdata).unwrap(), b"LEGACY_PHONE_USERDATA_INTACT");
        let cfg = fs::read_to_string(avd_dir.join("config.ini")).unwrap();
        assert!(cfg.contains("hw.lcd.density=240"));
        assert!(cfg.contains("hw.device.name=tablet"));
        assert!(cfg.contains("disk.dataPartition.size=10G"));

        // 3) Revert restores exact pre-migration 1280x720@320dpi while keeping userdata 100% intact!
        let mut expanded = store.load_profile_for(avd_id).unwrap();
        expanded.disk_data_gib = 64;
        store.save_profile(&expanded).unwrap();
        let expanded_cfg = cfg.replace("size=10G", "size=64G");
        fs::write(avd_dir.join("config.ini"), &expanded_cfg).unwrap();
        let mut invalid = expanded.clone();
        invalid.disk_data_gib = 10;
        assert!(store.write_display(&invalid, &avd_dir.join("config.ini"), None).is_err());
        assert_eq!(fs::read_to_string(avd_dir.join("config.ini")).unwrap(), expanded_cfg);
        let reverted = store
            .revert_tablet_profile(avd_id, |_| ProcessQuery::ConfirmedDead)
            .unwrap();
        assert_eq!((reverted.width, reverted.height, reverted.dpi), (1280, 720, 320));
        assert!(!reverted.pending_wm_override_reset);
        assert!(!store.has_tablet_migration_backup(avd_id));
        assert_eq!(fs::read(&userdata).unwrap(), b"LEGACY_PHONE_USERDATA_INTACT");
        let cfg_rev = fs::read_to_string(avd_dir.join("config.ini")).unwrap();
        assert!(cfg_rev.contains("hw.lcd.density=320"));
        assert!(cfg_rev.contains("disk.dataPartition.size=64G"));
        assert_eq!(reverted.disk_data_gib, 64);
        assert_eq!(reverted.pinned_sysdir, expanded.pinned_sysdir);

        let _ = fs::remove_dir_all(&root);
    }
}
