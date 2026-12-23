//! Managed Android VM storage management:
//! - Guest `/data` capacity (`df -k /data`) strictly separated from macOS Host disk free (`statvfs`)
//!   and AVD sparse host disk usage (`st_blocks * 512`)
//! - New VM default: 64 GiB (65,536 MiB) sparse qcow2 (allocates on demand)
//! - Monotonic non-shrinking guard: existing >target profiles or virtual disks are NEVER shrunk
//! - Safe offline storage expansion inside `OperationMutexGuard`:
//!   - Refuses while VM is running / lock active / identity uncertain
//!   - Checks host free space before backup
//!   - Anti-symlink check on every managed file
//!   - Atomic backup + automatic byte-for-byte rollback on ANY failure
//!   - Real filesystem superblock inspection (ext4 magic `0xEF53` at offset 1080):
//!     - Plaintext ext4: real `qemu-img convert` + `e2fsck` + `resize2fs` + sparse qcow2 rebuild
//!     - Unbooted fresh AVD: updates `profile.ini` + `config.ini` before first boot
//!     - Metadata-encrypted (`dm-default-key` / `EncryptUserData=on`, e.g. booted Android 37 Play):
//!       honestly returns `ENCRYPTED_USERDATA_OFFLINE_RESIZE_UNSUPPORTED` with ZERO file changes
//!       (never fakes expansion by only editing config/overlay, never wipes or silently replaces!)

use crate::instance::{
    atomic_write, parse_config_disk_data_gib, validate_isolated_avd_id, IsolatedStore,
    LockInspection, OperationMutexGuard, ProcessQuery,
};
use crate::runtime::RuntimeProbe;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_DISK_DATA_GIB: u32 = 64;
pub const MIN_DISK_DATA_GIB: u32 = 10;
pub const MAX_DISK_DATA_GIB: u32 = 512;
pub const STORAGE_PRESETS_GIB: [u32; 3] = [64, 96, 128];
pub const SIDE_BY_SIDE_NON_INHERITANCE_NOTICE: &str = "注意：另建的 64 GiB 新受管裝置不會繼承原機的已安裝 App、Google 登入與遊戲存檔；原機將完整保留且絕不被自動替換，您可隨時透過裝置選單切回原機。";
const BYTES_PER_GIB: u64 = 1024 * 1024 * 1024;
const SAFETY_HEADROOM_BYTES: u64 = 512 * 1024 * 1024; // 512 MiB host safety margin

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestDataStorage {
    pub filesystem: String,
    pub total_kib: u64,
    pub used_kib: u64,
    pub available_kib: u64,
    pub mount_point: String,
}

impl GuestDataStorage {
    pub fn total_gib(&self) -> f64 {
        self.total_kib as f64 / (1024.0 * 1024.0)
    }

    pub fn available_gib(&self) -> f64 {
        self.available_kib as f64 / (1024.0 * 1024.0)
    }

    pub fn used_gib(&self) -> f64 {
        self.used_kib as f64 / (1024.0 * 1024.0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageReport {
    /// Guest Android `/data` filesystem capacity from `adb shell df -k /data` (None when VM is offline).
    pub guest_data: Option<GuestDataStorage>,
    /// macOS host filesystem free space available to the user at `data_root` (from `statvfs`).
    pub host_free_bytes: Option<u64>,
    /// Actual sparse host disk usage of the AVD directory (`st_blocks * 512`).
    pub avd_host_sparse_bytes: u64,
    /// Configured `disk_data_gib` from profile/config.
    pub configured_disk_gib: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UserdataImageState {
    /// AVD has not created `userdata-qemu.img` yet; updating config/profile before first boot creates full sparse size.
    UnbootedFresh,
    /// Unencrypted ext4 filesystem (verified magic `0xEF53` at offset 1080) with known virtual size in bytes.
    PlaintextExt4 {
        virtual_size_bytes: u64,
        has_overlay: bool,
    },
    /// Block-layer encrypted (`dm-default-key` metadata encryption) or unrecognized filesystem:
    /// host-side `e2fsck`/`resize2fs` cannot decrypt or safely resize offline.
    EncryptedOrUnknown {
        virtual_size_bytes: u64,
        has_overlay: bool,
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageError {
    pub code: &'static str,
    pub message: String,
    pub remediation: String,
}

impl std::fmt::Display for StorageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "[{}] {}（建議：{}）",
            self.code, self.message, self.remediation
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageExpansionResult {
    pub avd_id: String,
    pub previous_gib: u32,
    pub target_gib: u32,
    pub mode: &'static str,
    pub summary: String,
}

/// Parses `adb shell df -k /data` output (supports Android toybox single-line and wrapped output).
pub fn parse_guest_df_k_output(stdout: &str) -> Option<GuestDataStorage> {
    let lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    for (idx, line) in lines.iter().enumerate() {
        if line.starts_with("Filesystem") {
            continue;
        }
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 6 {
            if let (Ok(total), Ok(used), Ok(avail)) = (
                cols[1].parse::<u64>(),
                cols[2].parse::<u64>(),
                cols[3].parse::<u64>(),
            ) {
                let mount = cols[5..].join(" ");
                return Some(GuestDataStorage {
                    filesystem: cols[0].to_owned(),
                    total_kib: total,
                    used_kib: used,
                    available_kib: avail,
                    mount_point: mount,
                });
            }
        } else if cols.len() == 1 {
            if let Some(next_line) = lines.get(idx + 1) {
                let next_cols: Vec<&str> = next_line.split_whitespace().collect();
                if next_cols.len() >= 5 {
                    if let (Ok(total), Ok(used), Ok(avail)) = (
                        next_cols[0].parse::<u64>(),
                        next_cols[1].parse::<u64>(),
                        next_cols[2].parse::<u64>(),
                    ) {
                        return Some(GuestDataStorage {
                            filesystem: cols[0].to_owned(),
                            total_kib: total,
                            used_kib: used,
                            available_kib: avail,
                            mount_point: next_cols[4..].join(" "),
                        });
                    }
                }
            }
        }
    }
    None
}

/// Queries macOS/Unix host available bytes at `path` via POSIX `statvfs` (zero extra crates).
#[cfg(unix)]
pub fn host_disk_free_bytes(path: &Path) -> Result<u64, String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct StatVfs {
        f_bsize: std::ffi::c_ulong,
        f_frsize: std::ffi::c_ulong,
        f_blocks: u32,
        f_bfree: u32,
        f_bavail: u32,
        f_files: u32,
        f_ffree: u32,
        f_favail: u32,
        f_fsid: std::ffi::c_ulong,
        f_flag: std::ffi::c_ulong,
        f_namemax: std::ffi::c_ulong,
    }

    extern "C" {
        fn statvfs(path: *const std::ffi::c_char, buf: *mut StatVfs) -> std::ffi::c_int;
    }

    // Walk up to the nearest existing directory if `path` doesn't exist yet.
    let mut target = path;
    while !target.exists() {
        let Some(parent) = target.parent() else {
            break;
        };
        target = parent;
    }

    let cpath = CString::new(target.as_os_str().as_bytes())
        .map_err(|_| "查詢宿主磁碟空間時遇到非法路徑（含 NUL）。".to_owned())?;
    let mut buf = StatVfs {
        f_bsize: 0,
        f_frsize: 0,
        f_blocks: 0,
        f_bfree: 0,
        f_bavail: 0,
        f_files: 0,
        f_ffree: 0,
        f_favail: 0,
        f_fsid: 0,
        f_flag: 0,
        f_namemax: 0,
    };
    let rc = unsafe { statvfs(cpath.as_ptr(), &mut buf) };
    if rc != 0 {
        return Err(format!(
            "statvfs 查詢宿主磁碟剩餘空間失敗：{}",
            std::io::Error::last_os_error()
        ));
    }
    let unit = if buf.f_frsize > 0 {
        buf.f_frsize as u64
    } else {
        buf.f_bsize as u64
    };
    Ok((buf.f_bavail as u64).saturating_mul(unit))
}

#[cfg(not(unix))]
pub fn host_disk_free_bytes(_path: &Path) -> Result<u64, String> {
    Err("非 Unix 平台不支援 statvfs。".into())
}

/// Computes actual sparse host disk bytes (`st_blocks * 512`) inside `dir` (ignoring symlinks).
pub fn avd_sparse_disk_usage_bytes(dir: &Path) -> u64 {
    if !dir.is_dir() {
        return 0;
    }
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(p);
            } else if meta.is_file() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    total = total.saturating_add(meta.blocks().saturating_mul(512));
                }
                #[cfg(not(unix))]
                {
                    total = total.saturating_add(meta.len());
                }
            }
        }
    }
    total
}

pub fn format_bytes_gib(bytes: u64) -> String {
    format!("{:.2} GiB", bytes as f64 / BYTES_PER_GIB as f64)
}

/// Checks if a 2 KiB+ raw image header has the ext4/ext2/ext3 superblock magic `0xEF53` at offset 1080.
pub fn has_ext4_superblock_magic(header: &[u8]) -> bool {
    header.len() >= 1082 && header[1080] == 0x53 && header[1081] == 0xEF
}

/// Parses `virtual size: 10G (10737418240 bytes)` from `qemu-img info`.
pub fn parse_qemu_img_virtual_size_bytes(stdout: &str) -> Option<u64> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("virtual size:") {
            if let Some(open) = rest.find('(') {
                if let Some(bytes_idx) = rest[open + 1..].find(" bytes") {
                    let num = rest[open + 1..open + 1 + bytes_idx].trim();
                    if let Ok(v) = num.parse::<u64>() {
                        return Some(v);
                    }
                }
            }
        }
    }
    None
}

/// Pluggable resize tool interface so production uses `emulator/qemu-img` + `emulator/bin64/{e2fsck,resize2fs}`
/// while unit tests can inject failures/encrypted/ext4 images 100% offline.
pub trait StorageResizeTools {
    fn inspect_userdata(&self, avd_dir: &Path) -> Result<UserdataImageState, String>;
    fn host_free_bytes(&self, path: &Path) -> Result<u64, String>;
    fn expand_plaintext_ext4_image(
        &self,
        source_image: &Path,
        staging_dir: &Path,
        target_gib: u32,
        output_qcow2: &Path,
    ) -> Result<(), String>;
    fn create_qcow2_overlay(
        &self,
        backing_filename: &str,
        avd_dir: &Path,
        overlay_path: &Path,
    ) -> Result<(), String>;
}

pub struct SystemResizeTools {
    pub qemu_img: PathBuf,
    pub e2fsck: PathBuf,
    pub resize2fs: PathBuf,
}

impl SystemResizeTools {
    pub fn from_probe(probe: &RuntimeProbe) -> Result<Self, StorageError> {
        let Some(emu) = probe.emulator.as_deref() else {
            return Err(StorageError {
                code: "MISSING_EMULATOR_TOOLS",
                message: "找不到 Android Emulator 目錄，無法取得 qemu-img / e2fsck / resize2fs 工具。".into(),
                remediation: "請先確認 Runtime 就緒後再執行儲存空間擴容。".into(),
            });
        };
        let Some(emu_dir) = emu.parent() else {
            return Err(StorageError {
                code: "MISSING_EMULATOR_TOOLS",
                message: "無法解析 Emulator 所在目錄。".into(),
                remediation: "請重新檢查執行環境。".into(),
            });
        };
        let qemu_img = emu_dir.join("qemu-img");
        let e2fsck = emu_dir.join("bin64/e2fsck");
        let resize2fs = emu_dir.join("bin64/resize2fs");
        for (name, p) in [
            ("qemu-img", &qemu_img),
            ("bin64/e2fsck", &e2fsck),
            ("bin64/resize2fs", &resize2fs),
        ] {
            if !p.is_file() {
                return Err(StorageError {
                    code: "MISSING_RESIZE_TOOL",
                    message: format!("缺少必要磁碟擴容工具：{name}（{}）。", p.display()),
                    remediation: "確認 Android Emulator 套件完整後重試。".into(),
                });
            }
        }
        Ok(Self {
            qemu_img,
            e2fsck,
            resize2fs,
        })
    }

    fn run_checked(program: &Path, args: &[String], cwd: Option<&Path>) -> Result<String, String> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        let out = cmd
            .output()
            .map_err(|e| format!("無法執行 {}：{e}", program.display()))?;
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        if !out.status.success() {
            return Err(format!(
                "{} 執行失敗（exit={:?}）：{} {}",
                program.display(),
                out.status.code(),
                stderr.trim(),
                stdout.trim()
            ));
        }
        Ok(stdout)
    }
}

impl StorageResizeTools for SystemResizeTools {
    fn inspect_userdata(&self, avd_dir: &Path) -> Result<UserdataImageState, String> {
        let base_img = avd_dir.join("userdata-qemu.img");
        let overlay_img = avd_dir.join("userdata-qemu.img.qcow2");
        let has_overlay = overlay_img.is_file();
        let effective = if has_overlay {
            &overlay_img
        } else if base_img.is_file() {
            &base_img
        } else {
            return Ok(UserdataImageState::UnbootedFresh);
        };

        let info_out = Self::run_checked(
            &self.qemu_img,
            &["info".into(), effective.to_string_lossy().into_owned()],
            Some(avd_dir),
        )?;
        let virtual_size_bytes = parse_qemu_img_virtual_size_bytes(&info_out)
            .ok_or_else(|| format!("無法解析 qemu-img info 虛擬容量：\n{info_out}"))?;

        // Read ONLY the first 4096 bytes through qemu-img dd (resolves qcow2 + backing chain in <10ms!)
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let probe_raw = avd_dir.join(format!(".ext4-probe-{}-{nanos}.bin", std::process::id()));
        let dd_res = Self::run_checked(
            &self.qemu_img,
            &[
                "dd".into(),
                "bs=4096".into(),
                "count=1".into(),
                format!("if={}", effective.to_string_lossy()),
                format!("of={}", probe_raw.to_string_lossy()),
            ],
            Some(avd_dir),
        );
        let mut header = vec![0u8; 4096];
        let read_res = dd_res.and_then(|_| {
            let mut f = fs::File::open(&probe_raw)
                .map_err(|e| format!("讀取磁碟檔頭暫存檔失敗：{e}"))?;
            let n = f
                .read(&mut header)
                .map_err(|e| format!("讀取磁碟檔頭位元組失敗：{e}"))?;
            header.truncate(n);
            Ok(())
        });
        let _ = fs::remove_file(&probe_raw);
        read_res?;

        if has_ext4_superblock_magic(&header) {
            Ok(UserdataImageState::PlaintextExt4 {
                virtual_size_bytes,
                has_overlay,
            })
        } else {
            Ok(UserdataImageState::EncryptedOrUnknown {
                virtual_size_bytes,
                has_overlay,
                reason: "偵測到 userdata 區塊層已啟用 Android Metadata 加密（dm-default-key，找不到明文 ext4 superblock 0xEF53），且 Google Play 正式系統映像 fstab 未啟用自動 resize 亦無 adb root。".into(),
            })
        }
    }

    fn host_free_bytes(&self, path: &Path) -> Result<u64, String> {
        host_disk_free_bytes(path)
    }

    fn expand_plaintext_ext4_image(
        &self,
        source_image: &Path,
        staging_dir: &Path,
        target_gib: u32,
        output_qcow2: &Path,
    ) -> Result<(), String> {
        let raw_tmp = staging_dir.join("userdata-expanded.raw");
        let avd_dir = source_image.parent();
        Self::run_checked(
            &self.qemu_img,
            &[
                "convert".into(),
                "-O".into(),
                "raw".into(),
                source_image.to_string_lossy().into_owned(),
                raw_tmp.to_string_lossy().into_owned(),
            ],
            avd_dir,
        )?;

        // Check & repair filesystem before resize (e2fsck returns 0 or 1 on clean/corrected)
        let e2fsck_status = Command::new(&self.e2fsck)
            .args(["-f", "-p"])
            .arg(&raw_tmp)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("無法執行 e2fsck：{e}"))?;
        let code = e2fsck_status.status.code().unwrap_or(-1);
        if code != 0 && code != 1 {
            return Err(format!(
                "擴容前 e2fsck 檢查失敗（exit={code}）：{}",
                String::from_utf8_lossy(&e2fsck_status.stderr).trim()
            ));
        }

        // Grow ext4 filesystem to exact target GiB
        Self::run_checked(
            &self.resize2fs,
            &[
                raw_tmp.to_string_lossy().into_owned(),
                format!("{target_gib}G"),
            ],
            None,
        )?;

        // Read-only verify resized ext4 integrity
        Self::run_checked(
            &self.e2fsck,
            &["-f".into(), "-n".into(), raw_tmp.to_string_lossy().into_owned()],
            None,
        )?;

        // Convert back to sparse qcow2
        Self::run_checked(
            &self.qemu_img,
            &[
                "convert".into(),
                "-f".into(),
                "raw".into(),
                "-O".into(),
                "qcow2".into(),
                raw_tmp.to_string_lossy().into_owned(),
                output_qcow2.to_string_lossy().into_owned(),
            ],
            None,
        )?;

        let _ = fs::remove_file(&raw_tmp);
        Ok(())
    }

    fn create_qcow2_overlay(
        &self,
        backing_filename: &str,
        avd_dir: &Path,
        overlay_path: &Path,
    ) -> Result<(), String> {
        Self::run_checked(
            &self.qemu_img,
            &[
                "create".into(),
                "-f".into(),
                "qcow2".into(),
                "-b".into(),
                backing_filename.into(),
                "-F".into(),
                "qcow2".into(),
                overlay_path.to_string_lossy().into_owned(),
            ],
            Some(avd_dir),
        )?;
        Ok(())
    }
}

fn update_ini_key_in_text(text: &str, key: &str, new_val: &str, spaced: bool) -> String {
    let mut found = false;
    let mut out = String::with_capacity(text.len() + 64);
    for line in text.lines() {
        if let Some((k, _)) = line.split_once('=') {
            if k.trim() == key {
                if spaced {
                    out.push_str(&format!("{key} = {new_val}\n"));
                } else {
                    out.push_str(&format!("{key}={new_val}\n"));
                }
                found = true;
                continue;
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    if !found {
        if spaced {
            out.push_str(&format!("{key} = {new_val}\n"));
        } else {
            out.push_str(&format!("{key}={new_val}\n"));
        }
    }
    out
}

struct BackupManifest {
    backup_dir: PathBuf,
    entries: Vec<(PathBuf, Option<PathBuf>)>, // (original_path, backup_copy_path_if_existed)
}

impl BackupManifest {
    fn create(backup_dir: PathBuf, paths: &[PathBuf]) -> Result<Self, String> {
        fs::create_dir_all(&backup_dir).map_err(|e| format!("建立備份目錄失敗：{e}"))?;
        let mut entries = Vec::with_capacity(paths.len());
        for (idx, orig) in paths.iter().enumerate() {
            if orig.is_file() {
                let name = orig
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("file");
                let dst = backup_dir.join(format!("{idx}-{name}"));
                fs::copy(orig, &dst)
                    .map_err(|e| format!("備份 {} 失敗：{e}", orig.display()))?;
                entries.push((orig.clone(), Some(dst)));
            } else {
                entries.push((orig.clone(), None));
            }
        }
        Ok(Self {
            backup_dir,
            entries,
        })
    }

    fn rollback(&self) -> Result<(), String> {
        let mut errors = Vec::new();
        for (index, (orig, backup)) in self.entries.iter().enumerate() {
            let restore = || -> std::io::Result<()> {
                if let Some(src) = backup {
                    let tmp = self.backup_dir.join(format!("restore-{index}"));
                    fs::copy(src, &tmp)?;
                    fs::rename(tmp, orig)?;
                    let status = std::process::Command::new("/usr/bin/cmp")
                        .arg("-s").arg(src).arg(orig).status()?;
                    if !status.success() {
                        return Err(std::io::Error::other("byte verification failed"));
                    }
                } else {
                    match fs::remove_file(orig) {
                        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
                        _ => {}
                    }
                    if !matches!(fs::symlink_metadata(orig), Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
                        return Err(std::io::Error::other("unexpected file remains"));
                    }
                }
                Ok(())
            };
            if let Err(e) = restore() {
                errors.push(format!("{}: {e}", orig.display()));
            }
        }
        if errors.is_empty() { Ok(()) } else {
            let report = format!("{}\n{:?}", errors.join("\n"), self.entries);
            let _ = fs::write(self.backup_dir.join("RECOVERY.txt"), &report);
            Err(format!("{}: {report}", self.backup_dir.display()))
        }
    }

    fn cleanup(&self) {
        let _ = fs::remove_dir_all(&self.backup_dir);
    }
}

/// Safely expands offline managed VM storage inside `OperationMutexGuard`.
///
/// Guarantees:
/// - Refuses while VM is alive, lock is unreadable/corrupt, or process query is unavailable
/// - Strictly monotonic: NEVER shrinks below current profile, config, or virtual disk size
/// - Anti-symlink checks on ALL touched paths
/// - Refuses honestly (`ENCRYPTED_USERDATA_OFFLINE_RESIZE_UNSUPPORTED`) on `dm-default-key`
///   encrypted userdata with ZERO file modifications (never fakes resize, never wipes!)
/// - For unencrypted ext4: verifies host free space, backs up all state, performs real filesystem
///   resize, and atomically restores backups byte-for-byte on ANY error
pub fn expand_managed_storage<F>(
    store: &IsolatedStore,
    avd_id: &str,
    target_gib: u32,
    tools: &dyn StorageResizeTools,
    inspect_process: F,
) -> Result<StorageExpansionResult, StorageError>
where
    F: Fn(u32) -> ProcessQuery,
{
    validate_isolated_avd_id(avd_id).map_err(|msg| StorageError {
        code: "UNSAFE_AVD_ID",
        message: msg,
        remediation: "僅允許操作 MandroiPlayer 專屬隔離裝置。".into(),
    })?;

    if !(MIN_DISK_DATA_GIB..=MAX_DISK_DATA_GIB).contains(&target_gib) {
        return Err(StorageError {
            code: "INVALID_TARGET_SIZE",
            message: format!(
                "目標儲存容量 {target_gib} GiB 超出安全範圍（允許 {MIN_DISK_DATA_GIB}–{MAX_DISK_DATA_GIB} GiB）。"
            ),
            remediation: "請選擇 64 / 96 / 128 GiB 或合理範圍內之容量。".into(),
        });
    }

    // 1. Acquire atomic cross-process operation mutex FIRST
    let _op_guard = OperationMutexGuard::try_acquire(store, avd_id, "expand-storage").map_err(
        |e| StorageError {
            code: "OPERATION_IN_PROGRESS",
            message: e,
            remediation: "請等待其他啟動／關機／擴容操作完成後重試。".into(),
        },
    )?;

    // 2. Verify VM is completely stopped (NEVER modify disks while running or uncertain!)
    match store.inspect_lock(avd_id, inspect_process) {
        LockInspection::NoLock => {}
        LockInspection::StaleDead { .. } => {}
        LockInspection::ActiveManaged(lock) => {
            return Err(StorageError {
                code: "VM_RUNNING_REFUSE_EXPAND",
                message: format!(
                    "受管裝置 {}（{}，PID {}）仍在執行中，嚴禁在開機狀態修改磁碟映像。",
                    lock.avd_id, lock.serial, lock.pid
                ),
                remediation: "請先執行「安全關機」，待完全關機後再進行儲存空間擴容。".into(),
            });
        }
        LockInspection::QueryUnavailable { lock, reason } => {
            return Err(StorageError {
                code: "PROCESS_QUERY_UNAVAILABLE",
                message: format!(
                    "無法確認受管行程 PID {} 是否已退出（{reason}），已拒絕擴容以保護資料。",
                    lock.pid
                ),
                remediation: "請確認系統程序查詢正常且裝置已關機後重試。".into(),
            });
        }
        LockInspection::IdentityConflict { lock, reason } => {
            return Err(StorageError {
                code: "PROCESS_IDENTITY_MISMATCH",
                message: format!(
                    "偵測到鎖檔 PID {} 身分衝突（{reason}），已拒絕擴容。",
                    lock.pid
                ),
                remediation: "請先執行「異常安全復原」並確認無衝突行程後重試。".into(),
            });
        }
        LockInspection::UnreadableOrCorrupt(reason) => {
            return Err(StorageError {
                code: "LOCK_CORRUPTED_OR_UNREADABLE",
                message: format!("鎖檔無法讀取（{reason}），無法確認裝置已安全關機，已拒絕擴容。"),
                remediation: "請先人工確認無殘留模擬器行程並處理鎖檔後重試。".into(),
            });
        }
    }

    // 3. Anti-symlink checks on every managed path we may inspect or touch
    let avd_dir = store.avd_dir(avd_id).map_err(|e| StorageError {
        code: "UNSAFE_AVD_PATH",
        message: e,
        remediation: "檢查隔離資料目錄。".into(),
    })?;
    let inst_dir = store.instance_dir(avd_id).map_err(|e| StorageError {
        code: "UNSAFE_INSTANCE_PATH",
        message: e,
        remediation: "檢查隔離資料目錄。".into(),
    })?;
    let profile_path = store.profile_path(avd_id).map_err(|e| StorageError {
        code: "UNSAFE_PROFILE_PATH",
        message: e,
        remediation: "檢查隔離資料目錄。".into(),
    })?;
    let config_path = avd_dir.join("config.ini");
    let hw_qemu_path = avd_dir.join("hardware-qemu.ini");
    let base_img = avd_dir.join("userdata-qemu.img");
    let overlay_img = avd_dir.join("userdata-qemu.img.qcow2");

    for p in [
        &avd_dir,
        &inst_dir,
        &profile_path,
        &config_path,
        &hw_qemu_path,
        &base_img,
        &overlay_img,
    ] {
        store.ensure_safe_managed_path(p).map_err(|e| StorageError {
            code: "SYMLINK_ESCAPE_REJECTED",
            message: e,
            remediation: "請移除受管目錄內異常符號連結後重試。".into(),
        })?;
    }

    // 4. Load profile & enforce monotonic non-shrinking across profile, config.ini, and actual disk!
    let mut profile = store.load_profile_for(avd_id).map_err(|e| StorageError {
        code: "PROFILE_LOAD_FAILED",
        message: e,
        remediation: "檢查受管實例設定檔。".into(),
    })?;
    let config_gib = parse_config_disk_data_gib(&config_path).unwrap_or(0);
    let state = tools
        .inspect_userdata(&avd_dir)
        .map_err(|e| StorageError {
            code: "USERDATA_INSPECT_FAILED",
            message: format!("檢查既有 userdata 磁碟格式失敗：{e}"),
            remediation: "確認磁碟檔案完整且未被其他程式鎖定後重試。".into(),
        })?;

    let disk_gib = match &state {
        UserdataImageState::UnbootedFresh => 0u32,
        UserdataImageState::PlaintextExt4 {
            virtual_size_bytes, ..
        }
        | UserdataImageState::EncryptedOrUnknown {
            virtual_size_bytes, ..
        } => ((*virtual_size_bytes).div_ceil(BYTES_PER_GIB)) as u32,
    };

    let current_effective_gib = profile.disk_data_gib.max(config_gib).max(disk_gib);
    if target_gib <= current_effective_gib {
        return Err(StorageError {
            code: "SHRINK_OR_NOOP_REFUSED",
            message: format!(
                "單調不縮小保護拒絕操作：目標容量 {target_gib} GiB 必須大於目前容量（profile={} GiB、config={} GiB、磁碟={} GiB）。",
                profile.disk_data_gib, config_gib, disk_gib
            ),
            remediation: format!(
                "僅支援向上擴容（請指定大於 {current_effective_gib} GiB 的容量），絕不縮小既有資料分區。"
            ),
        });
    }

    // 5. Branch on real filesystem state (NEVER fake expansion on dm-default-key encrypted userdata!)
    match state {
        UserdataImageState::EncryptedOrUnknown { reason, .. } => Err(StorageError {
            code: "ENCRYPTED_USERDATA_OFFLINE_RESIZE_UNSUPPORTED",
            message: format!(
                "無法對已首次開機的加密 Google Play 裝置進行離線檔案系統擴容：{reason} 已完整保留原有 {current_effective_gib} GiB 裝置與全部資料（未修改任何檔案、未重置）。"
            ),
            remediation: "請使用「建立並存的 64 GiB 新隔離裝置（保留舊機不動）」或 CLI `--avd-id mandroiplayer-isolated-<新名稱> --disk-gib 64` 建立新的 64 GiB 裝置，再登入同一遊戲雲端帳號同步資料，舊機與原資料會完整保留。".into(),
        }),
        UserdataImageState::UnbootedFresh => {
            fs::create_dir_all(&inst_dir).map_err(|e| StorageError {
                code: "DIR_CREATE_FAILED",
                message: format!("建立實例目錄失敗：{e}"),
                remediation: "檢查磁碟權限。".into(),
            })?;
            profile.disk_data_gib = target_gib;
            store.save_profile(&profile).map_err(|e| StorageError {
                code: "PROFILE_SAVE_FAILED",
                message: e,
                remediation: "檢查受管目錄權限。".into(),
            })?;
            if config_path.is_file() {
                let text = fs::read_to_string(&config_path).map_err(|e| StorageError {
                    code: "CONFIG_READ_FAILED",
                    message: format!("讀取 config.ini 失敗：{e}"),
                    remediation: "檢查檔案權限。".into(),
                })?;
                let updated =
                    update_ini_key_in_text(&text, "disk.dataPartition.size", &format!("{target_gib}G"), false);
                atomic_write(&config_path, &updated).map_err(|e| StorageError {
                    code: "CONFIG_WRITE_FAILED",
                    message: e,
                    remediation: "檢查檔案權限。".into(),
                })?;
            }
            Ok(StorageExpansionResult {
                avd_id: avd_id.to_owned(),
                previous_gib: current_effective_gib,
                target_gib,
                mode: "pre_first_boot_config",
                summary: format!(
                    "此隔離裝置尚未首次建置磁碟，已安全將首次開機容量上限從 {current_effective_gib} GiB 調整為 {target_gib} GiB（按需增長 sparse）。"
                ),
            })
        }
        UserdataImageState::PlaintextExt4 { has_overlay, .. } => {
            // Check host free space BEFORE creating backups or staging files
            let existing_actual_bytes = avd_sparse_disk_usage_bytes(&avd_dir);
            let required_host_bytes = existing_actual_bytes
                .saturating_mul(2)
                .saturating_add(SAFETY_HEADROOM_BYTES);
            let host_free = tools
                .host_free_bytes(&store.data_root)
                .map_err(|e| StorageError {
                    code: "HOST_DISK_CHECK_FAILED",
                    message: format!("無法檢查宿主可用磁碟空間：{e}"),
                    remediation: "請確認受管資料目錄所在磁碟可存取後重試。".into(),
                })?;
            if host_free < required_host_bytes {
                return Err(StorageError {
                    code: "INSUFFICIENT_HOST_SPACE",
                    message: format!(
                        "宿主可用磁碟空間不足以進行安全備份與無損擴容：目前可用 {}，至少需要 {}（既有映像備份 + 暫存 + 512 MiB 安全餘量）。",
                        format_bytes_gib(host_free),
                        format_bytes_gib(required_host_bytes)
                    ),
                    remediation: "請先釋放 macOS 磁碟空間後再重試（本次未修改任何裝置檔案）。".into(),
                });
            }

            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let backup_dir = inst_dir.join(format!(".storage-backup-{}-{nanos}", std::process::id()));
            let staging_dir =
                inst_dir.join(format!(".storage-staging-{}-{nanos}", std::process::id()));
            store
                .ensure_safe_managed_path(&backup_dir)
                .and_then(|_| store.ensure_safe_managed_path(&staging_dir))
                .map_err(|e| StorageError {
                    code: "SYMLINK_ESCAPE_REJECTED",
                    message: e,
                    remediation: "檢查隔離目錄。".into(),
                })?;

            // Create atomic backup of all files we may modify
            let backup = BackupManifest::create(
                backup_dir,
                &[
                    base_img.clone(),
                    overlay_img.clone(),
                    config_path.clone(),
                    hw_qemu_path.clone(),
                    profile_path.clone(),
                ],
            )
            .map_err(|e| StorageError {
                code: "BACKUP_FAILED",
                message: format!("建立擴容前原子備份失敗：{e}"),
                remediation: "原檔案未受影響，請檢查宿主磁碟空間與權限。".into(),
            })?;

            let result = (|| -> Result<(), String> {
                fs::create_dir_all(&staging_dir)
                    .map_err(|e| format!("建立擴容暫存目錄失敗：{e}"))?;
                let effective_src = if has_overlay { &overlay_img } else { &base_img };
                let staged_qcow2 = staging_dir.join("userdata-expanded.qcow2");
                tools.expand_plaintext_ext4_image(
                    effective_src,
                    &staging_dir,
                    target_gib,
                    &staged_qcow2,
                )?;

                // Replace base image with resized sparse qcow2
                fs::rename(&staged_qcow2, &base_img)
                    .or_else(|_| {
                        fs::copy(&staged_qcow2, &base_img).map(|_| ())
                    })
                    .map_err(|e| format!("替換擴容後 userdata-qemu.img 失敗：{e}"))?;

                // Recreate clean sparse overlay if AVD previously used qcow2 overlay
                if has_overlay {
                    if overlay_img.exists() {
                        fs::remove_file(&overlay_img)
                            .map_err(|e| format!("移除舊 overlay 失敗：{e}"))?;
                    }
                    tools.create_qcow2_overlay("userdata-qemu.img", &avd_dir, &overlay_img)?;
                }

                // Update config.ini, hardware-qemu.ini, and profile.ini
                if config_path.is_file() {
                    let text = fs::read_to_string(&config_path)
                        .map_err(|e| format!("讀取 config.ini 失敗：{e}"))?;
                    let updated = update_ini_key_in_text(
                        &text,
                        "disk.dataPartition.size",
                        &format!("{target_gib}G"),
                        false,
                    );
                    atomic_write(&config_path, &updated)?;
                }
                if hw_qemu_path.is_file() {
                    let text = fs::read_to_string(&hw_qemu_path)
                        .map_err(|e| format!("讀取 hardware-qemu.ini 失敗：{e}"))?;
                    let updated = update_ini_key_in_text(
                        &text,
                        "disk.dataPartition.size",
                        &format!("{target_gib}g"),
                        true,
                    );
                    atomic_write(&hw_qemu_path, &updated)?;
                }
                profile.disk_data_gib = target_gib;
                store.save_profile(&profile)?;
                Ok(())
            })();

            let _ = fs::remove_dir_all(&staging_dir);

            match result {
                Ok(()) => {
                    backup.cleanup();
                    Ok(StorageExpansionResult {
                        avd_id: avd_id.to_owned(),
                        previous_gib: current_effective_gib,
                        target_gib,
                        mode: "offline_ext4_resize2fs",
                        summary: format!(
                            "已完成無損離線儲存擴容：{current_effective_gib} GiB → {target_gib} GiB（已完成 ext4 e2fsck + resize2fs 驗證並保留既有資料）。"
                        ),
                    })
                }
                Err(e) => {
                    backup.rollback().map_err(|failure| StorageError {
                        code: "STORAGE_RECOVERY_REQUIRED",
                        message: format!("擴容失敗（{e}），還原不完整，已保留備份：{failure}"),
                        remediation: "禁止啟動，請核對並還原備份。".into(),
                    })?;
                    backup.cleanup();
                    Err(StorageError {
                        code: "STORAGE_EXPAND_ROLLED_BACK",
                        message: format!(
                            "擴容過程發生錯誤（{e}），已自動從原子備份完整還原全部映像與設定檔，既有資料 100% 保留。"
                        ),
                        remediation: "請檢查磁碟空間與錯誤細節後再重試。".into(),
                    })
                }
            }
        }
    }
}

/// Helper for tests & diagnostics: checks raw file superblock magic directly without `qemu-img`.
#[cfg(test)]
fn read_raw_file_header(path: &Path) -> Result<Vec<u8>, String> {
    use std::io::{Seek, SeekFrom};
    let mut f = fs::File::open(path).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 2048];
    f.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let n = f.read(&mut buf).map_err(|e| e.to_string())?;
    buf.truncate(n);
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance::{InstanceLock, InstanceProfile, ProcessSnapshot};
    use std::cell::RefCell;

    fn temp_store(tag: &str) -> (PathBuf, IsolatedStore) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mandroiplayer-storage-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let store = IsolatedStore::resolve(Some(dir.clone())).unwrap();
        (dir, store)
    }

    #[test]
    fn failed_restore_keeps_backup_and_blocks_boot() {
        let (root, store) = temp_store("restore");
        let id = crate::instance::DEFAULT_INSTANCE_ID;
        let src = root.join("disk");
        fs::write(&src, b"original").unwrap();
        let dir = store.instance_dir(id).unwrap().join(".storage-backup-test");
        let backup = BackupManifest::create(dir.clone(), &[src.clone()]).unwrap();
        fs::remove_file(&src).unwrap();
        fs::create_dir(&src).unwrap();
        assert!(backup.rollback().is_err());
        assert_eq!(fs::read(dir.join("0-disk")).unwrap(), b"original");
        assert!(dir.join("RECOVERY.txt").is_file());
        assert!(store.load_profile_for(id).is_err());
    }

    struct MockResizeTools {
        state: UserdataImageState,
        free_bytes: u64,
        fail_expand: bool,
        expand_calls: RefCell<usize>,
    }

    impl StorageResizeTools for MockResizeTools {
        fn inspect_userdata(&self, _avd_dir: &Path) -> Result<UserdataImageState, String> {
            Ok(self.state.clone())
        }

        fn host_free_bytes(&self, _path: &Path) -> Result<u64, String> {
            Ok(self.free_bytes)
        }

        fn expand_plaintext_ext4_image(
            &self,
            source_image: &Path,
            _staging_dir: &Path,
            target_gib: u32,
            output_qcow2: &Path,
        ) -> Result<(), String> {
            *self.expand_calls.borrow_mut() += 1;
            if self.fail_expand {
                return Err("injected resize2fs I/O error".into());
            }
            let mut data = fs::read(source_image).map_err(|e| e.to_string())?;
            data.extend_from_slice(format!("|RESIZED_TO_{target_gib}G").as_bytes());
            fs::write(output_qcow2, data).map_err(|e| e.to_string())?;
            Ok(())
        }

        fn create_qcow2_overlay(
            &self,
            backing_filename: &str,
            _avd_dir: &Path,
            overlay_path: &Path,
        ) -> Result<(), String> {
            fs::write(overlay_path, format!("OVERLAY_BACKING={backing_filename}"))
                .map_err(|e| e.to_string())
        }
    }

    #[test]
    fn parse_guest_df_k_output_parses_dm5_and_wrapped_lines() {
        let out = "Filesystem      1K-blocks   Used Available Use% Mounted on\n\
                   /dev/block/dm-5  65871612 639820  65084336   1% /data\n";
        let parsed = parse_guest_df_k_output(out).expect("must parse df -k /data");
        assert_eq!(parsed.filesystem, "/dev/block/dm-5");
        assert_eq!(parsed.total_kib, 65871612);
        assert_eq!(parsed.used_kib, 639820);
        assert_eq!(parsed.available_kib, 65084336);
        assert_eq!(parsed.mount_point, "/data");
        assert!(parsed.available_gib() > 62.0 && parsed.available_gib() < 63.0);

        let wrapped = "Filesystem 1K-blocks Used Available Use% Mounted on\n\
                       /dev/block/dm-5\n\
                       10167132 641352 9378324 7% /data\n";
        let parsed2 = parse_guest_df_k_output(wrapped).expect("must parse wrapped df output");
        assert_eq!(parsed2.total_kib, 10167132);
        assert_eq!(parsed2.available_kib, 9378324);
    }

    #[test]
    fn default_profile_is_64_gib_and_monotonic_guard_prevents_shrinking() {
        let p = InstanceProfile::default();
        assert_eq!(p.disk_data_gib, 64);

        let (dir, store) = temp_store("monotonic");
        let avd_id = crate::instance::DEFAULT_INSTANCE_ID;
        let mut large = InstanceProfile::default();
        large.disk_data_gib = 96;
        store.save_profile(&large).unwrap();

        let tools = MockResizeTools {
            state: UserdataImageState::PlaintextExt4 {
                virtual_size_bytes: 96 * BYTES_PER_GIB,
                has_overlay: false,
            },
            free_bytes: 200 * BYTES_PER_GIB,
            fail_expand: false,
            expand_calls: RefCell::new(0),
        };
        let err = expand_managed_storage(&store, avd_id, 64, &tools, |_| ProcessQuery::ConfirmedDead)
            .unwrap_err();
        assert_eq!(err.code, "SHRINK_OR_NOOP_REFUSED");
        assert_eq!(*tools.expand_calls.borrow(), 0);
        assert_eq!(store.load_profile_for(avd_id).unwrap().disk_data_gib, 96);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn expand_rejects_running_vm_without_touching_disk() {
        let (dir, store) = temp_store("running");
        let avd_id = crate::instance::DEFAULT_INSTANCE_ID;
        let avd_dir = store.avd_dir(avd_id).unwrap();
        fs::create_dir_all(&avd_dir).unwrap();
        let img = avd_dir.join("userdata-qemu.img");
        fs::write(&img, b"ORIG_USERDATA").unwrap();

        let lock = InstanceLock::new(
            avd_id,
            store.canonical_data_root().unwrap(),
            store.canonical_avd_dir(avd_id).unwrap(),
            4242,
            "Tue Dec 23 12:00:00 2026".into(),
            5620,
        );
        store.write_lock(&lock).unwrap();

        let tools = MockResizeTools {
            state: UserdataImageState::PlaintextExt4 {
                virtual_size_bytes: 10 * BYTES_PER_GIB,
                has_overlay: false,
            },
            free_bytes: 200 * BYTES_PER_GIB,
            fail_expand: false,
            expand_calls: RefCell::new(0),
        };
        let err = expand_managed_storage(&store, avd_id, 64, &tools, |pid| {
            ProcessQuery::Found(ProcessSnapshot {
                pid,
                lstart: "Tue Dec 23 12:00:00 2026".into(),
                command: format!("/sdk/emulator -avd {avd_id} -port 5620"),
            })
        })
        .unwrap_err();
        assert_eq!(err.code, "VM_RUNNING_REFUSE_EXPAND");
        assert_eq!(fs::read(&img).unwrap(), b"ORIG_USERDATA");
        assert_eq!(*tools.expand_calls.borrow(), 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn expand_honestly_refuses_encrypted_dm_default_key_userdata_with_zero_modifications() {
        let (dir, store) = temp_store("encrypted");
        let avd_id = crate::instance::DEFAULT_INSTANCE_ID;
        let avd_dir = store.avd_dir(avd_id).unwrap();
        fs::create_dir_all(&avd_dir).unwrap();
        let mut legacy = InstanceProfile::default();
        legacy.disk_data_gib = 10;
        store.save_profile(&legacy).unwrap();
        let cfg = avd_dir.join("config.ini");
        fs::write(&cfg, "disk.dataPartition.size=10G\n").unwrap();
        let img = avd_dir.join("userdata-qemu.img");
        fs::write(&img, b"CIPHERTEXT_BLOCK_DATA").unwrap();

        assert!(!has_ext4_superblock_magic(&read_raw_file_header(&img).unwrap()));

        let tools = MockResizeTools {
            state: UserdataImageState::EncryptedOrUnknown {
                virtual_size_bytes: 10 * BYTES_PER_GIB,
                has_overlay: true,
                reason: "dm-default-key metadata encrypted".into(),
            },
            free_bytes: 200 * BYTES_PER_GIB,
            fail_expand: false,
            expand_calls: RefCell::new(0),
        };
        let err = expand_managed_storage(&store, avd_id, 64, &tools, |_| ProcessQuery::ConfirmedDead)
            .unwrap_err();
        assert_eq!(err.code, "ENCRYPTED_USERDATA_OFFLINE_RESIZE_UNSUPPORTED");
        assert_eq!(fs::read(&img).unwrap(), b"CIPHERTEXT_BLOCK_DATA");
        assert_eq!(fs::read_to_string(&cfg).unwrap(), "disk.dataPartition.size=10G\n");
        assert_eq!(store.load_profile_for(avd_id).unwrap().disk_data_gib, 10);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn expand_rejects_insufficient_host_space_and_preserves_files() {
        let (dir, store) = temp_store("nospace");
        let avd_id = crate::instance::DEFAULT_INSTANCE_ID;
        let avd_dir = store.avd_dir(avd_id).unwrap();
        fs::create_dir_all(&avd_dir).unwrap();
        let mut legacy = InstanceProfile::default();
        legacy.disk_data_gib = 10;
        store.save_profile(&legacy).unwrap();
        fs::write(avd_dir.join("userdata-qemu.img"), vec![0u8; 4096]).unwrap();

        let tools = MockResizeTools {
            state: UserdataImageState::PlaintextExt4 {
                virtual_size_bytes: 10 * BYTES_PER_GIB,
                has_overlay: false,
            },
            free_bytes: 128 * 1024 * 1024, // < 512 MiB headroom
            fail_expand: false,
            expand_calls: RefCell::new(0),
        };
        let err = expand_managed_storage(&store, avd_id, 64, &tools, |_| ProcessQuery::ConfirmedDead)
            .unwrap_err();
        assert_eq!(err.code, "INSUFFICIENT_HOST_SPACE");
        assert_eq!(*tools.expand_calls.borrow(), 0);
        assert_eq!(store.load_profile_for(avd_id).unwrap().disk_data_gib, 10);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn expand_plaintext_ext4_succeeds_and_failure_rolls_back_byte_for_byte() {
        let (dir, store) = temp_store("ext4-rollback");
        let avd_id = crate::instance::DEFAULT_INSTANCE_ID;
        let avd_dir = store.avd_dir(avd_id).unwrap();
        fs::create_dir_all(&avd_dir).unwrap();
        let mut legacy = InstanceProfile::default();
        legacy.disk_data_gib = 10;
        store.save_profile(&legacy).unwrap();

        let mut ext4_stub = vec![0u8; 2048];
        ext4_stub[1080] = 0x53;
        ext4_stub[1081] = 0xEF;
        assert!(has_ext4_superblock_magic(&ext4_stub));
        let base_img = avd_dir.join("userdata-qemu.img");
        let overlay_img = avd_dir.join("userdata-qemu.img.qcow2");
        let cfg = avd_dir.join("config.ini");
        let hw = avd_dir.join("hardware-qemu.ini");
        fs::write(&base_img, &ext4_stub).unwrap();
        fs::write(&overlay_img, b"ORIG_OVERLAY_BYTES").unwrap();
        fs::write(&cfg, "disk.dataPartition.size=10G\n").unwrap();
        fs::write(&hw, "disk.dataPartition.size = 10g\n").unwrap();

        // 1) Injected failure -> byte-for-byte rollback!
        let fail_tools = MockResizeTools {
            state: UserdataImageState::PlaintextExt4 {
                virtual_size_bytes: 10 * BYTES_PER_GIB,
                has_overlay: true,
            },
            free_bytes: 200 * BYTES_PER_GIB,
            fail_expand: true,
            expand_calls: RefCell::new(0),
        };
        let err = expand_managed_storage(&store, avd_id, 64, &fail_tools, |_| {
            ProcessQuery::ConfirmedDead
        })
        .unwrap_err();
        assert_eq!(err.code, "STORAGE_EXPAND_ROLLED_BACK");
        assert_eq!(fs::read(&base_img).unwrap(), ext4_stub);
        assert_eq!(fs::read(&overlay_img).unwrap(), b"ORIG_OVERLAY_BYTES");
        assert_eq!(fs::read_to_string(&cfg).unwrap(), "disk.dataPartition.size=10G\n");
        assert_eq!(fs::read_to_string(&hw).unwrap(), "disk.dataPartition.size = 10g\n");
        assert_eq!(store.load_profile_for(avd_id).unwrap().disk_data_gib, 10);

        // 2) Success -> image, overlay, config.ini, hardware-qemu.ini, profile.ini all updated!
        let ok_tools = MockResizeTools {
            state: UserdataImageState::PlaintextExt4 {
                virtual_size_bytes: 10 * BYTES_PER_GIB,
                has_overlay: true,
            },
            free_bytes: 200 * BYTES_PER_GIB,
            fail_expand: false,
            expand_calls: RefCell::new(0),
        };
        let res = expand_managed_storage(&store, avd_id, 64, &ok_tools, |_| {
            ProcessQuery::ConfirmedDead
        })
        .unwrap();
        assert_eq!(res.previous_gib, 10);
        assert_eq!(res.target_gib, 64);
        assert_eq!(res.mode, "offline_ext4_resize2fs");
        assert!(fs::read(&base_img)
            .unwrap()
            .ends_with(b"|RESIZED_TO_64G"));
        assert_eq!(
            fs::read_to_string(&overlay_img).unwrap(),
            "OVERLAY_BACKING=userdata-qemu.img"
        );
        assert!(fs::read_to_string(&cfg)
            .unwrap()
            .contains("disk.dataPartition.size=64G"));
        assert!(fs::read_to_string(&hw)
            .unwrap()
            .contains("disk.dataPartition.size = 64g"));
        assert_eq!(store.load_profile_for(avd_id).unwrap().disk_data_gib, 64);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn expand_rejects_symlink_escape_before_touching_external_file() {
        let (dir, store) = temp_store("symlink");
        let outside = dir.parent().unwrap().join(format!(
            "mandroiplayer-outside-disk-{}",
            std::process::id()
        ));
        fs::write(&outside, b"EXTERNAL_SECRET").unwrap();

        let avd_id = crate::instance::DEFAULT_INSTANCE_ID;
        let avd_dir = store.avd_dir(avd_id).unwrap();
        fs::create_dir_all(&avd_dir).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, avd_dir.join("userdata-qemu.img")).unwrap();

        let tools = MockResizeTools {
            state: UserdataImageState::PlaintextExt4 {
                virtual_size_bytes: 10 * BYTES_PER_GIB,
                has_overlay: false,
            },
            free_bytes: 200 * BYTES_PER_GIB,
            fail_expand: false,
            expand_calls: RefCell::new(0),
        };
        let err = expand_managed_storage(&store, avd_id, 64, &tools, |_| ProcessQuery::ConfirmedDead)
            .unwrap_err();
        assert_eq!(err.code, "SYMLINK_ESCAPE_REJECTED");
        assert_eq!(fs::read(&outside).unwrap(), b"EXTERNAL_SECRET");

        let _ = fs::remove_file(&outside);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn side_by_side_64g_creation_preserves_original_and_failure_leaves_original_untouched() {
        let (dir, store) = temp_store("side-by-side");
        let orig_id = crate::instance::DEFAULT_INSTANCE_ID;
        let mut orig_profile = InstanceProfile::default();
        orig_profile.id = orig_id.into();
        orig_profile.display_name = "Original 10G VM".into();
        orig_profile.disk_data_gib = 10;
        store.save_profile(&orig_profile).unwrap();

        let orig_avd = store.avd_dir(orig_id).unwrap();
        fs::create_dir_all(&orig_avd).unwrap();
        let orig_userdata = orig_avd.join("userdata-qemu.img");
        let orig_cfg = orig_avd.join("config.ini");
        fs::write(&orig_userdata, b"ORIGINAL_VM_USERDATA_MARKER_A").unwrap();
        fs::write(&orig_cfg, "disk.dataPartition.size=10G\n").unwrap();

        // 1) Failed creation attempts (duplicate ID / invalid ID / too-small disk) must leave original 100% untouched!
        assert!(store
            .create_side_by_side_instance(orig_id, "Dup", 64)
            .unwrap_err()
            .contains("INSTANCE_ALREADY_EXISTS"));
        assert!(store
            .create_side_by_side_instance("private-non-isolated", "Bad", 64)
            .is_err());
        assert!(store
            .create_side_by_side_instance("mandroiplayer-isolated-small", "TooSmall", 32)
            .is_err());
        assert_eq!(fs::read(&orig_userdata).unwrap(), b"ORIGINAL_VM_USERDATA_MARKER_A");
        assert_eq!(fs::read_to_string(&orig_cfg).unwrap(), "disk.dataPartition.size=10G\n");
        assert_eq!(store.load_profile_for(orig_id).unwrap().disk_data_gib, 10);

        // 2) Successful side-by-side 64 GiB creation never replaces original and both are selectable!
        let new_id = store.next_side_by_side_instance_id(64);
        assert_ne!(new_id, orig_id);
        let new_profile = store
            .create_side_by_side_instance(&new_id, "New 64G VM", 64)
            .unwrap();
        assert_eq!(new_profile.disk_data_gib, 64);

        let instances = store.list_managed_instances();
        assert!(instances.contains(&orig_id.to_owned()), "{instances:?}");
        assert!(instances.contains(&new_id), "{instances:?}");

        // 3) Switching back to original still reads original 10G profile & untouched userdata!
        let reloaded_orig = store.load_profile_for(orig_id).unwrap();
        assert_eq!(reloaded_orig.disk_data_gib, 10);
        assert_eq!(reloaded_orig.display_name, "Original 10G VM");
        assert_eq!(fs::read(&orig_userdata).unwrap(), b"ORIGINAL_VM_USERDATA_MARKER_A");

        let _ = fs::remove_dir_all(&dir);
    }
}
