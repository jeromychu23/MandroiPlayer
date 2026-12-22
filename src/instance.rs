//! Isolated MandroiPlayer VM instance management, dedicated `ANDROID_AVD_HOME`,
//! landscape Google Play AVD provisioning, managed port allocation, and stale-lock recovery.
//!
//! Safety guarantee: refuses to operate on `~/.android/avd` or any AVD whose name
//! does not begin with `mandroiplayer-isolated-`.

use crate::runtime::PlaySystemImage;
use std::env;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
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

    pub fn save_atomic(&self, path: &Path) -> Result<(), String> {
        self.validate()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("無法建立實例設定目錄：{e}"))?;
        }
        let body = format!(
            "schema_version=1\nid={}\ndisplay_name={}\nvcpu={}\nram_mib={}\nwidth={}\nheight={}\ndpi={}\ndisk_data_gib={}\n",
            self.id,
            self.display_name,
            self.vcpu,
            self.ram_mib,
            self.width,
            self.height,
            self.dpi,
            self.disk_data_gib
        );
        atomic_write(path, &body)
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
pub struct InstanceLock {
    pub avd_id: String,
    pub pid: u32,
    pub console_port: u16,
    pub serial: String,
    pub started_epoch: u64,
}

impl InstanceLock {
    pub fn new(avd_id: &str, pid: u32, console_port: u16) -> Self {
        let started_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        Self {
            avd_id: avd_id.to_owned(),
            pid,
            console_port,
            serial: format!("emulator-{console_port}"),
            started_epoch,
        }
    }

    pub fn serialize(&self) -> String {
        format!(
            "avd_id={}\npid={}\nconsole_port={}\nserial={}\nstarted_epoch={}\n",
            self.avd_id, self.pid, self.console_port, self.serial, self.started_epoch
        )
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let mut avd_id = None;
        let mut pid = None;
        let mut console_port = None;
        let mut serial = None;
        let mut started_epoch = 0u64;
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let v = v.trim();
            match k.trim() {
                "avd_id" => avd_id = Some(v.to_owned()),
                "pid" => pid = v.parse::<u32>().ok(),
                "console_port" => console_port = v.parse::<u16>().ok(),
                "serial" => serial = Some(v.to_owned()),
                "started_epoch" => started_epoch = v.parse::<u64>().unwrap_or(0),
                _ => {}
            }
        }
        let avd_id = avd_id.ok_or("鎖檔缺少 avd_id")?;
        validate_isolated_avd_id(&avd_id)?;
        let pid = pid.ok_or("鎖檔缺少 pid")?;
        let console_port = console_port.ok_or("鎖檔缺少 console_port")?;
        let serial = serial.unwrap_or_else(|| format!("emulator-{console_port}"));
        Ok(Self {
            avd_id,
            pid,
            console_port,
            serial,
            started_epoch,
        })
    }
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
    StaleRecovered { previous_pid: u32, removed_files: usize },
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

        let avd_home = data_root.join("avd");
        ensure_isolated_avd_home(&avd_home, home_dir.as_deref())?;

        Ok(Self {
            data_root,
            avd_home,
            home_dir,
        })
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

    /// Creates a brand-new isolated Play-enabled landscape AVD or updates the
    /// hardware config of an existing isolated AVD while preserving its userdata.
    pub fn ensure_avd_provisioned(
        &self,
        profile: &InstanceProfile,
        image: &PlaySystemImage,
    ) -> Result<ProvisionOutcome, String> {
        profile.validate()?;
        ensure_isolated_avd_home(&self.avd_home, self.home_dir.as_deref())?;

        let avd_dir = self.avd_dir(&profile.id)?;
        let ini_path = self.avd_ini_path(&profile.id)?;
        let config_path = avd_dir.join("config.ini");
        let inst_dir = self.instance_dir(&profile.id)?;

        let existed = config_path.is_file() && ini_path.is_file();

        fs::create_dir_all(&avd_dir)
            .map_err(|e| format!("無法建立隔離 AVD 目錄：{e}"))?;
        fs::create_dir_all(&inst_dir)
            .map_err(|e| format!("無法建立實例狀態目錄：{e}"))?;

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

        profile.save_atomic(&self.profile_path(&profile.id)?)?;

        Ok(if existed {
            ProvisionOutcome::ReusedExisting
        } else {
            ProvisionOutcome::CreatedFresh
        })
    }

    pub fn read_lock(&self, avd_id: &str) -> Result<Option<InstanceLock>, String> {
        let path = self.lock_path(avd_id)?;
        if !path.is_file() {
            return Ok(None);
        }
        let text = fs::read_to_string(&path).map_err(|e| format!("讀取實例鎖檔失敗：{e}"))?;
        InstanceLock::parse(&text).map(Some)
    }

    pub fn write_lock(&self, lock: &InstanceLock) -> Result<(), String> {
        validate_isolated_avd_id(&lock.avd_id)?;
        let path = self.lock_path(&lock.avd_id)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("無法建立鎖檔目錄：{e}"))?;
        }
        atomic_write(&path, &lock.serialize())
    }

    pub fn clear_lock_and_avd_stale_locks(&self, avd_id: &str) -> Result<usize, String> {
        validate_isolated_avd_id(avd_id)?;
        ensure_isolated_avd_home(&self.avd_home, self.home_dir.as_deref())?;
        let mut removed = 0usize;

        let lock_file = self.lock_path(avd_id)?;
        if lock_file.is_file() {
            fs::remove_file(&lock_file).map_err(|e| format!("無法移除殘留鎖檔：{e}"))?;
            removed += 1;
        }

        // Remove stale QEMU/AVD *.lock files strictly inside this isolated AVD dir
        let avd_dir = self.avd_dir(avd_id)?;
        if avd_dir.is_dir() {
            if let Ok(entries) = fs::read_dir(&avd_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let name = entry.file_name();
                    let name_str = name.to_string_lossy();
                    if name_str.ends_with(".lock") {
                        if path.is_dir() {
                            if fs::remove_dir_all(&path).is_ok() {
                                removed += 1;
                            }
                        } else if fs::remove_file(&path).is_ok() {
                            removed += 1;
                        }
                    }
                }
            }
        }
        Ok(removed)
    }

    pub fn inspect_and_recover_stale_lock<F>(
        &self,
        avd_id: &str,
        is_managed_pid_alive: F,
    ) -> Result<LockInspection, String>
    where
        F: Fn(u32, &str) -> bool,
    {
        let Some(lock) = self.read_lock(avd_id)? else {
            return Ok(LockInspection::NoLock);
        };
        if is_managed_pid_alive(lock.pid, &lock.avd_id) {
            return Ok(LockInspection::ActiveManaged(lock));
        }
        let removed_files = self.clear_lock_and_avd_stale_locks(avd_id)?;
        Ok(LockInspection::StaleRecovered {
            previous_pid: lock.pid,
            removed_files,
        })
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

/// Allocates an even console port in `[MANAGED_PORT_START, MANAGED_PORT_END]` whose
/// `(port, port + 1)` pair are both currently unbound on localhost.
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

/// Checks via `ps` whether `pid` is alive and appears to be an emulator/qemu process
/// associated with `avd_id`.
pub fn is_system_managed_pid_alive(pid: u32, avd_id: &str) -> bool {
    let output = Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "command="])
        .output();
    let Ok(out) = output else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let cmd = String::from_utf8_lossy(&out.stdout);
    let lower = cmd.to_ascii_lowercase();
    (lower.contains("qemu") || lower.contains("emulator")) && cmd.contains(avd_id)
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

    fn fake_play_image() -> PlaySystemImage {
        PlaySystemImage {
            api_dir: "android-37.0".into(),
            api_sort_key: (37, 0),
            rel_sysdir: "system-images/android-37.0/google_apis_playstore/arm64-v8a/".into(),
            abs_dir: PathBuf::from("/fake/sdk/system-images/android-37.0/google_apis_playstore/arm64-v8a"),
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
        assert!(validate_isolated_avd_id("Medium_Phone_API_37.0").is_err());
        assert!(validate_isolated_avd_id("Orbit_35").is_err());
        assert!(validate_isolated_avd_id(ISOLATED_AVD_PREFIX).is_err());
        assert!(validate_isolated_avd_id(DEFAULT_INSTANCE_ID).is_ok());
    }

    #[test]
    fn first_create_and_reopen_preserves_userdata_and_writes_landscape_play_config() {
        let root = temp_root("provision");
        let store = IsolatedStore::resolve(Some(root.clone())).unwrap();
        let profile = InstanceProfile::default();
        let img = fake_play_image();

        let first = store.ensure_avd_provisioned(&profile, &img).unwrap();
        assert_eq!(first, ProvisionOutcome::CreatedFresh);

        let avd_dir = store.avd_dir(&profile.id).unwrap();
        let cfg = fs::read_to_string(avd_dir.join("config.ini")).unwrap();
        assert!(cfg.contains("PlayStore.enabled=true"));
        assert!(cfg.contains("hw.initialOrientation=landscape"));
        assert!(cfg.contains("showDeviceFrame=no"));
        assert!(cfg.contains("hw.lcd.width=1920"));
        assert!(cfg.contains("hw.lcd.height=1080"));
        assert!(cfg.contains("hw.lcd.density=270"));

        // Simulate persisted userdata file created on first boot
        let userdata_marker = avd_dir.join("userdata-qemu.img");
        fs::write(&userdata_marker, b"persisted-data").unwrap();

        let second = store.ensure_avd_provisioned(&profile, &img).unwrap();
        assert_eq!(second, ProvisionOutcome::ReusedExisting);
        assert_eq!(fs::read(&userdata_marker).unwrap(), b"persisted-data");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn stale_lock_recovery_cleans_only_isolated_locks_and_preserves_userdata() {
        let root = temp_root("stale-lock");
        let store = IsolatedStore::resolve(Some(root.clone())).unwrap();
        let profile = InstanceProfile::default();
        let img = fake_play_image();
        store.ensure_avd_provisioned(&profile, &img).unwrap();

        let avd_dir = store.avd_dir(&profile.id).unwrap();
        fs::write(avd_dir.join("userdata-qemu.img"), b"keep-me").unwrap();
        fs::write(avd_dir.join("hardware-qemu.ini.lock"), b"stale").unwrap();
        store
            .write_lock(&InstanceLock::new(&profile.id, 999_999, 5620))
            .unwrap();

        let outcome = store
            .inspect_and_recover_stale_lock(&profile.id, |_pid, _id| false)
            .unwrap();
        assert!(matches!(
            outcome,
            LockInspection::StaleRecovered {
                previous_pid: 999_999,
                removed_files: 2
            }
        ));
        assert!(!store.lock_path(&profile.id).unwrap().exists());
        assert!(!avd_dir.join("hardware-qemu.ini.lock").exists());
        assert_eq!(fs::read(avd_dir.join("userdata-qemu.img")).unwrap(), b"keep-me");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn active_lock_is_preserved_when_managed_pid_is_alive() {
        let root = temp_root("active-lock");
        let store = IsolatedStore::resolve(Some(root.clone())).unwrap();
        let lock = InstanceLock::new(DEFAULT_INSTANCE_ID, 4242, 5622);
        store.write_lock(&lock).unwrap();

        let outcome = store
            .inspect_and_recover_stale_lock(DEFAULT_INSTANCE_ID, |pid, id| {
                pid == 4242 && id == DEFAULT_INSTANCE_ID
            })
            .unwrap();
        assert_eq!(outcome, LockInspection::ActiveManaged(lock));

        let _ = fs::remove_dir_all(&root);
    }
}
