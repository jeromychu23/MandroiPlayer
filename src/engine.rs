//! Thin, dependency-free controller for Google's Android Emulator.
//!
//! The UI owns policy and presentation.  This module only discovers the
//! official Android SDK tools and runs their documented command line APIs.

use std::env;
use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const PLAY_STORE_PACKAGE: &str = "com.android.vending";
pub const DEFAULT_IMAGE: &str = "system-images;android-35;google_apis_playstore;arm64-v8a";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Device {
    pub serial: String,
    pub state: String,
    pub description: String,
}

#[derive(Clone, Debug, Default)]
pub struct Engine {
    pub sdk_root: Option<PathBuf>,
    pub adb: Option<PathBuf>,
    pub emulator: Option<PathBuf>,
    pub avdmanager: Option<PathBuf>,
    pub sdkmanager: Option<PathBuf>,
    pub avds: Vec<String>,
    pub devices: Vec<Device>,
}

impl Engine {
    pub fn detect() -> Self {
        let sdk_root = sdk_candidates().into_iter().find(|p| p.is_dir());
        let tool = |relative: &str| {
            sdk_root
                .as_ref()
                .map(|root| root.join(relative))
                .filter(|p| p.is_file())
        };
        let adb = tool("platform-tools/adb");
        let emulator = tool("emulator/emulator");
        let avdmanager =
            tool("cmdline-tools/latest/bin/avdmanager").or_else(|| tool("tools/bin/avdmanager"));
        let sdkmanager =
            tool("cmdline-tools/latest/bin/sdkmanager").or_else(|| tool("tools/bin/sdkmanager"));
        let mut engine = Self {
            sdk_root,
            adb,
            emulator,
            avdmanager,
            sdkmanager,
            ..Self::default()
        };
        let _ = engine.refresh();
        engine
    }

    pub fn is_ready(&self) -> bool {
        self.adb.is_some() && self.emulator.is_some()
    }

    pub fn refresh(&mut self) -> Result<(), String> {
        self.avds = self.list_avds()?;
        self.devices = self.list_devices()?;
        Ok(())
    }

    pub fn list_avds(&self) -> Result<Vec<String>, String> {
        let emulator = required(&self.emulator, "Android Emulator")?;
        let out = run(emulator, ["-list-avds"])?;
        Ok(out
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect())
    }

    pub fn list_devices(&self) -> Result<Vec<Device>, String> {
        let adb = required(&self.adb, "ADB")?;
        let out = run(adb, ["devices", "-l"])?;
        Ok(out
            .lines()
            .skip(1)
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                let serial = fields.next()?.to_owned();
                let state = fields.next().unwrap_or("unknown").to_owned();
                let description = fields.collect::<Vec<_>>().join(" ");
                Some(Device {
                    serial,
                    state,
                    description,
                })
            })
            .collect())
    }

    pub fn launch(&self, avd: &str) -> Result<(), String> {
        validate_identifier(avd)?;
        let emulator = required(&self.emulator, "Android Emulator")?;
        Command::new(emulator)
            .args(["-avd", avd, "-netdelay", "none", "-netspeed", "full"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("無法啟動模擬器：{e}"))
    }

    pub fn stop(&self, serial: &str) -> Result<String, String> {
        self.adb_serial(serial, ["emu", "kill"])
    }

    pub fn install_apk(&self, serial: &str, apk: &Path) -> Result<String, String> {
        if !apk.is_file() {
            return Err("找不到選取的 APK 檔案".into());
        }
        let adb = required(&self.adb, "ADB")?;
        run(
            adb,
            [
                OsStr::new("-s"),
                OsStr::new(serial),
                OsStr::new("install"),
                OsStr::new("-r"),
                apk.as_os_str(),
            ],
        )
    }

    pub fn open_play_store(&self, serial: &str) -> Result<String, String> {
        self.adb_serial(
            serial,
            [
                "shell",
                "monkey",
                "-p",
                PLAY_STORE_PACKAGE,
                "-c",
                "android.intent.category.LAUNCHER",
                "1",
            ],
        )
    }

    pub fn key(&self, serial: &str, key: &str) -> Result<String, String> {
        self.adb_serial(serial, ["shell", "input", "keyevent", key])
    }

    pub fn text(&self, serial: &str, text: &str) -> Result<String, String> {
        // Android's input command uses %s as a portable encoding for spaces.
        let encoded = text.replace(' ', "%s");
        self.adb_serial(serial, ["shell", "input", "text", encoded.as_str()])
    }

    /// Applies a visible display size and locks the requested orientation.
    /// Android expects `wm size` in the device's natural portrait orientation.
    pub fn display(
        &self,
        serial: &str,
        width: u32,
        height: u32,
        landscape: bool,
    ) -> Result<String, String> {
        let spec = display_spec(width, height, landscape)?;
        let size = format!("{}x{}", spec.natural_width, spec.natural_height);
        let rotation = spec.rotation.to_string();
        self.adb_serial(serial, ["shell", "wm", "size", size.as_str()])?;
        self.adb_serial(
            serial,
            [
                "shell",
                "settings",
                "put",
                "system",
                "accelerometer_rotation",
                "0",
            ],
        )?;
        self.adb_serial(
            serial,
            [
                "shell",
                "settings",
                "put",
                "system",
                "user_rotation",
                rotation.as_str(),
            ],
        )?;

        let size_status = self.adb_serial(serial, ["shell", "wm", "size"])?;
        let rotation_status = self.adb_serial(
            serial,
            ["shell", "settings", "get", "system", "user_rotation"],
        )?;
        if !size_status.lines().any(|line| {
            line.trim()
                .strip_prefix("Override size:")
                .is_some_and(|value| value.trim() == size)
        }) {
            return Err(format!("解析度驗證失敗：裝置未回報 {size}"));
        }
        if rotation_status.trim() != rotation {
            return Err("方向驗證失敗：裝置未套用指定的顯示方向".into());
        }
        let visible = if landscape {
            format!("{}×{} 橫向", width.max(height), width.min(height))
        } else {
            format!("{}×{} 直向", width.min(height), width.max(height))
        };
        Ok(format!("已套用 {visible}"))
    }

    /// Restores Android's native size and automatic screen rotation.
    pub fn reset_display(&self, serial: &str) -> Result<String, String> {
        self.adb_serial(serial, ["shell", "wm", "size", "reset"])?;
        self.adb_serial(
            serial,
            ["shell", "settings", "put", "system", "user_rotation", "0"],
        )?;
        self.adb_serial(
            serial,
            [
                "shell",
                "settings",
                "put",
                "system",
                "accelerometer_rotation",
                "1",
            ],
        )?;
        let size_status = self.adb_serial(serial, ["shell", "wm", "size"])?;
        if size_status
            .lines()
            .any(|line| line.trim().starts_with("Override size:"))
        {
            return Err("解析度重設失敗：裝置仍回報自訂解析度".into());
        }
        Ok("已恢復裝置原始解析度與自動旋轉".into())
    }

    /// Downloads Google's Play-enabled ARM image and creates a new AVD.
    pub fn create_play_avd(&self, name: &str) -> Result<String, String> {
        validate_identifier(name)?;
        let sdkmanager = required(&self.sdkmanager, "Android SDK command-line tools")?;
        run(sdkmanager, [DEFAULT_IMAGE])?;
        let avdmanager = required(&self.avdmanager, "AVD Manager")?;
        let mut child = Command::new(avdmanager)
            .args([
                "create",
                "avd",
                "--name",
                name,
                "--package",
                DEFAULT_IMAGE,
                "--device",
                "pixel_7",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("無法啟動 AVD Manager：{e}"))?;
        if let Some(input) = child.stdin.as_mut() {
            input
                .write_all(b"no\n")
                .map_err(|e| format!("無法設定 AVD：{e}"))?;
        }
        output_result(
            child
                .wait_with_output()
                .map_err(|e| format!("AVD Manager 執行失敗：{e}"))?,
        )
    }

    fn adb_serial<I, S>(&self, serial: &str, args: I) -> Result<String, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let adb = required(&self.adb, "ADB")?;
        let mut command = Command::new(adb);
        command.args(["-s", serial]).args(args);
        output_result(command.output().map_err(|e| format!("ADB 執行失敗：{e}"))?)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DisplaySpec {
    natural_width: u32,
    natural_height: u32,
    rotation: u8,
}

fn display_spec(width: u32, height: u32, landscape: bool) -> Result<DisplaySpec, String> {
    const MIN_EDGE: u32 = 320;
    const MAX_EDGE: u32 = 8192;
    if !(MIN_EDGE..=MAX_EDGE).contains(&width) || !(MIN_EDGE..=MAX_EDGE).contains(&height) {
        return Err(format!(
            "解析度的寬和高必須介於 {MIN_EDGE} 到 {MAX_EDGE} 像素"
        ));
    }
    if width == height {
        return Err("請使用寬高不同的解析度，才能判斷橫向或直向".into());
    }
    Ok(DisplaySpec {
        natural_width: width.min(height),
        natural_height: width.max(height),
        rotation: u8::from(landscape),
    })
}

fn sdk_candidates() -> Vec<PathBuf> {
    let mut result = Vec::new();
    for key in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(path) = env::var_os(key) {
            result.push(PathBuf::from(path));
        }
    }
    if let Some(home) = env::var_os("HOME") {
        let home = PathBuf::from(home);
        result.push(home.join("Library/Android/sdk"));
        result.push(home.join("Android/Sdk"));
    }
    result
}

fn required<'a>(path: &'a Option<PathBuf>, label: &str) -> Result<&'a Path, String> {
    path.as_deref()
        .ok_or_else(|| format!("尚未找到 {label}，請先安裝 Android Studio 與 SDK Tools"))
}

fn validate_identifier(value: &str) -> Result<(), String> {
    if !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        Ok(())
    } else {
        Err("名稱只可使用英文字母、數字、底線、連字號和句點".into())
    }
}

fn run<P, I, S>(program: P, args: I) -> Result<String, String>
where
    P: AsRef<OsStr>,
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("命令執行失敗：{e}"))?;
    output_result(output)
}

fn output_result(output: std::process::Output) -> Result<String, String> {
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if output.status.success() {
        Ok(if stdout.is_empty() { stderr } else { stdout })
    } else {
        Err(if stderr.is_empty() { stdout } else { stderr })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn landscape_uses_natural_portrait_size_and_quarter_turn() {
        assert_eq!(
            display_spec(1920, 1080, true).unwrap(),
            DisplaySpec {
                natural_width: 1080,
                natural_height: 1920,
                rotation: 1,
            }
        );
    }

    #[test]
    fn portrait_uses_natural_size_without_rotation() {
        assert_eq!(
            display_spec(1080, 1920, false).unwrap(),
            DisplaySpec {
                natural_width: 1080,
                natural_height: 1920,
                rotation: 0,
            }
        );
    }

    #[test]
    fn display_size_validation_rejects_unsafe_values() {
        assert!(display_spec(319, 1080, true).is_err());
        assert!(display_spec(1920, 8193, true).is_err());
        assert!(display_spec(1080, 1080, true).is_err());
    }
}
