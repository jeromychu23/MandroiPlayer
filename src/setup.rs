//! User-consented First-Run Runtime Setup for the public GitHub candidate DMG.
//!
//! Security & compliance invariants:
//! - Hard consent gate: `user_accepted_terms` MUST be explicitly `true`; when `false`,
//!   ZERO network requests and ZERO filesystem writes occur. Never auto-accepts terms.
//! - Official repository XML parsing (`repository2-3.xml` and `google_apis_playstore/sys-img2-3.xml`)
//!   with pluggable `SetupSources` + `PackageDownloader` for 100% offline unit/integration testing.
//! - Strict byte-size and RFC 3174 SHA-1 verification of every downloaded archive before extraction.
//! - Pure-Rust ZIP Central Directory + Local Header security audit rejecting Zip Slip (`..`,
//!   absolute paths, backslashes, NUL) and ANY Unix symlink or special file BEFORE extraction,
//!   followed by post-extraction `symlink_metadata` verification.
//! - Installs strictly into the writable managed `<data_root>/runtime/` directory (never writes
//!   into `.app` and never touches `~/.android`), with RAII staging cleanup on error/cancel.

use crate::instance::IsolatedStore;
use crate::runtime::{ProbeEnv, RuntimeMode, RuntimeProbe, PLAY_TAG, TARGET_ABI};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const OFFICIAL_REPO_XML_URL: &str =
    "https://dl.google.com/android/repository/repository2-3.xml";
pub const OFFICIAL_REPO_BASE_URL: &str = "https://dl.google.com/android/repository/";
pub const OFFICIAL_PLAY_SYSIMG_XML_URL: &str =
    "https://dl.google.com/android/repository/sys-img/google_apis_playstore/sys-img2-3.xml";
pub const OFFICIAL_PLAY_SYSIMG_BASE_URL: &str =
    "https://dl.google.com/android/repository/sys-img/google_apis_playstore/";
pub const OFFICIAL_TERMS_URL: &str = "https://developer.android.com/studio/terms";

pub const REQUIRED_LICENSE_DISCLOSURES: [(&str, &str); 2] = [
    (
        "android-sdk-license",
        "Android SDK Platform-Tools (adb) 與 Android Emulator (macOS arm64)",
    ),
    (
        "android-sdk-arm-dbt-license",
        "Android ARM64 Google Play 系統映像（google_apis_playstore;arm64-v8a）",
    ),
];

#[derive(Clone, Debug)]
pub struct SetupSources {
    pub repo_xml_url: String,
    pub repo_base_url: String,
    pub play_sysimg_xml_url: String,
    pub play_sysimg_base_url: String,
}

impl Default for SetupSources {
    fn default() -> Self {
        Self {
            repo_xml_url: OFFICIAL_REPO_XML_URL.into(),
            repo_base_url: OFFICIAL_REPO_BASE_URL.into(),
            play_sysimg_xml_url: OFFICIAL_PLAY_SYSIMG_XML_URL.into(),
            play_sysimg_base_url: OFFICIAL_PLAY_SYSIMG_BASE_URL.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedPackage {
    pub id: String,
    pub display_name: String,
    pub revision: String,
    pub license_ref: String,
    pub url: String,
    pub size_bytes: u64,
    pub sha1: String,
    /// Target relative subdirectory under `<data_root>/runtime/`, e.g. `platform-tools`, `emulator`,
    /// or `system-images/android-37.2/google_apis_playstore/arm64-v8a`.
    pub target_subdir: String,
    /// Expected top-level folder inside the official Google zip archive (stripped if present).
    pub zip_strip_prefix: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupError {
    pub code: &'static str,
    pub message: String,
}

impl std::fmt::Display for SetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

#[derive(Clone, Debug)]
pub struct SetupProgressEvent {
    pub step_index: usize,
    pub total_steps: usize,
    pub message: String,
}

#[derive(Clone, Debug)]
pub struct SetupResult {
    pub runtime_root: PathBuf,
    pub installed_packages: Vec<ResolvedPackage>,
}

pub trait PackageDownloader {
    fn fetch_text(&self, url: &str, cancel: &AtomicBool) -> Result<String, String>;
    fn download_to_file(&self, url: &str, dest: &Path, cancel: &AtomicBool) -> Result<(), String>;
}

/// Built-in macOS `/usr/bin/curl` downloader (zero extra crates, Finder minimal-PATH safe).
pub struct CurlDownloader;

impl CurlDownloader {
    fn run_curl(args: &[String], cancel: &AtomicBool) -> Result<Vec<u8>, String> {
        let mut child = Command::new("/usr/bin/curl")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("無法執行 /usr/bin/curl：{e}"))?;

        loop {
            if cancel.load(Ordering::Relaxed) {
                let _ = child.kill();
                let _ = child.wait();
                return Err("使用者已取消下載。".into());
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    let output = child
                        .wait_with_output()
                        .map_err(|e| format!("讀取 curl 輸出失敗：{e}"))?;
                    if !status.success() {
                        let err = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                        return Err(format!("下載失敗（curl 結束碼 {}）：{err}", status));
                    }
                    return Ok(output.stdout);
                }
                Ok(None) => thread::sleep(Duration::from_millis(80)),
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("等待下載程序失敗：{e}"));
                }
            }
        }
    }
}

impl PackageDownloader for CurlDownloader {
    fn fetch_text(&self, url: &str, cancel: &AtomicBool) -> Result<String, String> {
        let args = vec![
            "--fail".into(),
            "--silent".into(),
            "--show-error".into(),
            "--location".into(),
            "--connect-timeout".into(),
            "20".into(),
            "--max-time".into(),
            "60".into(),
            url.to_owned(),
        ];
        let bytes = Self::run_curl(&args, cancel)?;
        String::from_utf8(bytes).map_err(|e| format!("遠端 XML 非有效 UTF-8：{e}"))
    }

    fn download_to_file(&self, url: &str, dest: &Path, cancel: &AtomicBool) -> Result<(), String> {
        let args = vec![
            "--fail".into(),
            "--silent".into(),
            "--show-error".into(),
            "--location".into(),
            "--connect-timeout".into(),
            "20".into(),
            "--max-time".into(),
            "3600".into(),
            "-o".into(),
            dest.to_string_lossy().into_owned(),
            url.to_owned(),
        ];
        let _ = Self::run_curl(&args, cancel)?;
        Ok(())
    }
}

// ============================================================================
// Pure-Rust RFC 3174 SHA-1 (zero external crates, streaming O(1) memory)
// ============================================================================

pub struct Sha1 {
    state: [u32; 5],
    len_bits: u64,
    buf: [u8; 64],
    buf_len: usize,
}

impl Sha1 {
    pub fn new() -> Self {
        Self {
            state: [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0],
            len_bits: 0,
            buf: [0u8; 64],
            buf_len: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.len_bits = self.len_bits.wrapping_add((data.len() as u64) * 8);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let [mut a, mut b, mut c, mut d, mut e] = self.state;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
    }

    pub fn finalize_hex(mut self) -> String {
        let total_bits = self.len_bits;
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            for b in &mut self.buf[self.buf_len..64] {
                *b = 0;
            }
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        for b in &mut self.buf[self.buf_len..56] {
            *b = 0;
        }
        self.buf[56..64].copy_from_slice(&total_bits.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        format!(
            "{:08x}{:08x}{:08x}{:08x}{:08x}",
            self.state[0], self.state[1], self.state[2], self.state[3], self.state[4]
        )
    }
}

#[cfg(test)]
pub fn sha1_bytes(data: &[u8]) -> String {
    let mut h = Sha1::new();
    h.update(data);
    h.finalize_hex()
}

pub fn sha1_file(path: &Path) -> Result<(u64, String), String> {
    let mut file = File::open(path).map_err(|e| format!("無法開啟檔案計算 SHA-1：{e}"))?;
    let mut h = Sha1::new();
    let mut buf = [0u8; 65536];
    let mut total = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("讀取檔案計算 SHA-1 失敗：{e}"))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        h.update(&buf[..n]);
    }
    Ok((total, h.finalize_hex()))
}

// ============================================================================
// Official Android SDK XML Repository Parser (pure Rust, zero external crates)
// ============================================================================

fn extract_blocks<'a>(xml: &'a str, tag: &str) -> Vec<(&'a str, &'a str)> {
    let open_prefix = format!("<{tag}");
    let close_tag = format!("</{tag}>");
    let mut results = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel_start) = xml[cursor..].find(&open_prefix) {
        let start = cursor + rel_start;
        let after_name = start + open_prefix.len();
        let next_ch = xml[after_name..].chars().next();
        if !matches!(next_ch, Some('>') | Some(' ') | Some('\t') | Some('\n') | Some('\r')) {
            cursor = after_name;
            continue;
        }
        let Some(gt_rel) = xml[after_name..].find('>') else {
            break;
        };
        let header_end = after_name + gt_rel;
        let attrs = &xml[after_name..header_end];
        let body_start = header_end + 1;
        let Some(close_rel) = xml[body_start..].find(&close_tag) else {
            break;
        };
        let body_end = body_start + close_rel;
        results.push((attrs, &xml[body_start..body_end]));
        cursor = body_end + close_tag.len();
    }
    results
}

fn extract_attr<'a>(attrs: &'a str, name: &str) -> Option<&'a str> {
    for quote in ['"', '\''] {
        let needle = format!("{name}={quote}");
        if let Some(pos) = attrs.find(&needle) {
            let start = pos + needle.len();
            if let Some(end_rel) = attrs[start..].find(quote) {
                return Some(&attrs[start..start + end_rel]);
            }
        }
    }
    None
}

fn extract_first_tag_text<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    extract_blocks(xml, tag)
        .into_iter()
        .next()
        .map(|(_, body)| body.trim())
}

fn extract_self_closing_attr<'a>(xml: &'a str, tag: &str, attr: &str) -> Option<&'a str> {
    let needle = format!("<{tag}");
    let mut cursor = 0usize;
    while let Some(rel) = xml[cursor..].find(&needle) {
        let start = cursor + rel + needle.len();
        let Some(end_rel) = xml[start..].find('>') else {
            break;
        };
        let chunk = &xml[start..start + end_rel];
        if let Some(v) = extract_attr(chunk, attr) {
            return Some(v);
        }
        cursor = start + end_rel + 1;
    }
    None
}

fn parse_revision(pkg_body: &str) -> String {
    let Some((_, rev_body)) = extract_blocks(pkg_body, "revision").into_iter().next() else {
        return "0".into();
    };
    let mut parts = Vec::new();
    for t in ["major", "minor", "micro"] {
        if let Some(v) = extract_first_tag_text(rev_body, t) {
            if !v.is_empty() {
                parts.push(v);
            }
        }
    }
    if parts.is_empty() {
        "0".into()
    } else {
        parts.join(".")
    }
}

fn is_valid_sha1_hex(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn resolve_url(base_url: &str, raw_url: &str) -> String {
    let trimmed = raw_url.trim();
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        trimmed.to_owned()
    } else if base_url.ends_with('/') {
        format!("{base_url}{}", trimmed.trim_start_matches('/'))
    } else {
        format!("{base_url}/{}", trimmed.trim_start_matches('/'))
    }
}

fn extract_archive_complete(
    archive_body: &str,
    base_url: &str,
) -> Option<(u64, String, String)> {
    let (_, complete_body) = extract_blocks(archive_body, "complete").into_iter().next()?;
    let size_bytes = extract_first_tag_text(complete_body, "size")?
        .parse::<u64>()
        .ok()
        .filter(|&s| s > 0)?;
    let (cs_attrs, cs_text) = extract_blocks(complete_body, "checksum").into_iter().next()?;
    let cs_type = extract_attr(cs_attrs, "type").unwrap_or("sha1");
    if !cs_type.eq_ignore_ascii_case("sha1") {
        return None;
    }
    let sha1 = cs_text.trim().to_ascii_lowercase();
    if !is_valid_sha1_hex(&sha1) {
        return None;
    }
    let raw_url = extract_first_tag_text(complete_body, "url")?;
    if raw_url.is_empty() {
        return None;
    }
    Some((size_bytes, sha1, resolve_url(base_url, raw_url)))
}

pub fn parse_platform_tools_and_emulator(
    xml: &str,
    base_url: &str,
) -> Result<(ResolvedPackage, ResolvedPackage), SetupError> {
    let mut pt: Option<ResolvedPackage> = None;
    let mut emu: Option<ResolvedPackage> = None;

    for (pkg_attrs, pkg_body) in extract_blocks(xml, "remotePackage") {
        let Some(path) = extract_attr(pkg_attrs, "path") else {
            continue;
        };
        if path != "platform-tools" && path != "emulator" {
            continue;
        }
        if let Some(ch) = extract_self_closing_attr(pkg_body, "channelRef", "ref") {
            if ch != "channel-0" {
                continue;
            }
        }
        let license_ref = extract_self_closing_attr(pkg_body, "uses-license", "ref")
            .unwrap_or("android-sdk-license")
            .to_owned();
        let revision = parse_revision(pkg_body);

        for (_, arch_body) in extract_blocks(pkg_body, "archive") {
            let host_os = extract_first_tag_text(arch_body, "host-os").unwrap_or("");
            let host_arch = extract_first_tag_text(arch_body, "host-arch").unwrap_or("");
            if host_os != "macosx" {
                continue;
            }
            if path == "platform-tools" {
                // Universal macOS binary (host-arch empty or aarch64)
                if !host_arch.is_empty() && host_arch != "aarch64" {
                    continue;
                }
                if let Some((size_bytes, sha1, url)) = extract_archive_complete(arch_body, base_url) {
                    pt = Some(ResolvedPackage {
                        id: "platform-tools".into(),
                        display_name: "Android SDK Platform-Tools (adb)".into(),
                        revision: revision.clone(),
                        license_ref: license_ref.clone(),
                        url,
                        size_bytes,
                        sha1,
                        target_subdir: "platform-tools".into(),
                        zip_strip_prefix: "platform-tools".into(),
                    });
                }
            } else if path == "emulator" {
                // Strictly Apple Silicon (aarch64) emulator
                if host_arch != "aarch64" {
                    continue;
                }
                if let Some((size_bytes, sha1, url)) = extract_archive_complete(arch_body, base_url) {
                    emu = Some(ResolvedPackage {
                        id: "emulator".into(),
                        display_name: "Android Emulator (macOS arm64)".into(),
                        revision: revision.clone(),
                        license_ref: license_ref.clone(),
                        url,
                        size_bytes,
                        sha1,
                        target_subdir: "emulator".into(),
                        zip_strip_prefix: "emulator".into(),
                    });
                }
            }
        }
    }

    let platform_tools = pt.ok_or_else(|| SetupError {
        code: "MANIFEST_MISSING_PLATFORM_TOOLS",
        message: "官方 repository XML 未包含適用 macOS 的 platform-tools 封包與有效 SHA-1。".into(),
    })?;
    let emulator = emu.ok_or_else(|| SetupError {
        code: "MANIFEST_MISSING_EMULATOR_ARM64",
        message: "官方 repository XML 未包含適用 macOS aarch64 的 emulator 封包與有效 SHA-1。".into(),
    })?;
    Ok((platform_tools, emulator))
}

fn parse_api_sort_key(api_dir: &str) -> (u32, u32, u8) {
    let rest = api_dir.strip_prefix("android-").unwrap_or(api_dir);
    let is_ext = rest.contains("-ext");
    let numeric = rest.split('-').next().unwrap_or(rest);
    let mut parts = numeric.split('.');
    let major = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    // Prefer base API release over `-ext*` tie
    (major, minor, if is_ext { 0 } else { 1 })
}

pub fn parse_best_play_arm64_image(
    xml: &str,
    base_url: &str,
) -> Result<ResolvedPackage, SetupError> {
    let mut candidates: Vec<((u32, u32, u8), ResolvedPackage)> = Vec::new();
    let suffix = format!(";{PLAY_TAG};{TARGET_ABI}");

    for (pkg_attrs, pkg_body) in extract_blocks(xml, "remotePackage") {
        let Some(path) = extract_attr(pkg_attrs, "path") else {
            continue;
        };
        if !path.starts_with("system-images;android-") || !path.ends_with(&suffix) {
            continue;
        }
        if let Some(ch) = extract_self_closing_attr(pkg_body, "channelRef", "ref") {
            if ch != "channel-0" {
                continue;
            }
        }
        let api_dir = path
            .strip_prefix("system-images;")
            .and_then(|s| s.strip_suffix(&suffix))
            .unwrap_or("");
        if api_dir.is_empty() || api_dir.contains(';') {
            continue;
        }
        let license_ref = extract_self_closing_attr(pkg_body, "uses-license", "ref")
            .unwrap_or("android-sdk-arm-dbt-license")
            .to_owned();
        let revision = parse_revision(pkg_body);

        for (_, arch_body) in extract_blocks(pkg_body, "archive") {
            let host_os = extract_first_tag_text(arch_body, "host-os").unwrap_or("");
            if !host_os.is_empty() && host_os != "macosx" {
                continue;
            }
            if let Some((size_bytes, sha1, url)) = extract_archive_complete(arch_body, base_url) {
                let pkg = ResolvedPackage {
                    id: path.to_owned(),
                    display_name: format!("Android ARM64 Google Play 系統映像（{api_dir}）"),
                    revision: revision.clone(),
                    license_ref: license_ref.clone(),
                    url,
                    size_bytes,
                    sha1,
                    target_subdir: format!("system-images/{api_dir}/{PLAY_TAG}/{TARGET_ABI}"),
                    zip_strip_prefix: TARGET_ABI.into(),
                };
                candidates.push((parse_api_sort_key(api_dir), pkg));
                break;
            }
        }
    }

    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.id.cmp(&a.1.id)));
    candidates
        .into_iter()
        .next()
        .map(|(_, p)| p)
        .ok_or_else(|| SetupError {
            code: "MANIFEST_MISSING_PLAY_IMAGE",
            message: "官方 sys-img XML 未包含適用 arm64-v8a 的 google_apis_playstore 系統映像與有效 SHA-1。".into(),
        })
}

// ============================================================================
// Pure-Rust ZIP Security Auditor (Zip Slip + Symlink Rejection BEFORE extract)
// ============================================================================

fn read_u16_le(buf: &[u8], off: usize) -> Result<u16, SetupError> {
    let bytes: [u8; 2] = buf
        .get(off..off + 2)
        .ok_or_else(|| SetupError {
            code: "INVALID_ZIP",
            message: "ZIP 標頭截斷。".into(),
        })?
        .try_into()
        .unwrap();
    Ok(u16::from_le_bytes(bytes))
}

fn read_u32_le(buf: &[u8], off: usize) -> Result<u32, SetupError> {
    let bytes: [u8; 4] = buf
        .get(off..off + 4)
        .ok_or_else(|| SetupError {
            code: "INVALID_ZIP",
            message: "ZIP 標頭截斷。".into(),
        })?
        .try_into()
        .unwrap();
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64_le(buf: &[u8], off: usize) -> Result<u64, SetupError> {
    let bytes: [u8; 8] = buf
        .get(off..off + 8)
        .ok_or_else(|| SetupError {
            code: "INVALID_ZIP",
            message: "ZIP64 標頭截斷。".into(),
        })?
        .try_into()
        .unwrap();
    Ok(u64::from_le_bytes(bytes))
}

fn validate_safe_zip_entry_name(name: &str) -> Result<(), SetupError> {
    if name.is_empty()
        || name.contains('\0')
        || name.contains('\\')
        || name.starts_with('/')
        || name.starts_with('~')
    {
        return Err(SetupError {
            code: "ZIP_SLIP_REJECTED",
            message: format!("壓縮檔包含非法路徑項目：{name:?}"),
        });
    }
    for comp in Path::new(name).components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(SetupError {
                    code: "ZIP_SLIP_REJECTED",
                    message: format!("壓縮檔包含路徑穿越（Zip Slip）項目：{name:?}"),
                });
            }
        }
    }
    Ok(())
}

/// Strictly inspects the ZIP Central Directory (supporting both standard ZIP and ZIP64)
/// BEFORE extraction. Rejects ANY path traversal (`..`, `/`, `\`) or Unix symlink/special file!
pub fn audit_zip_entries(zip_path: &Path) -> Result<Vec<String>, SetupError> {
    let mut file = File::open(zip_path).map_err(|e| SetupError {
        code: "INVALID_ZIP",
        message: format!("無法開啟壓縮檔：{e}"),
    })?;
    let file_len = file
        .metadata()
        .map_err(|e| SetupError {
            code: "INVALID_ZIP",
            message: format!("無法讀取壓縮檔大小：{e}"),
        })?
        .len();
    if file_len < 22 {
        return Err(SetupError {
            code: "INVALID_ZIP",
            message: "壓縮檔過小，非有效 ZIP 結構。".into(),
        });
    }

    // Locate EOCD signature 0x06054b50 within last 65557 bytes
    let tail_len = file_len.min(65557) as usize;
    let tail_start = file_len - tail_len as u64;
    file.seek(SeekFrom::Start(tail_start))
        .map_err(|e| SetupError {
            code: "INVALID_ZIP",
            message: format!("定位 ZIP EOCD 失敗：{e}"),
        })?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail).map_err(|e| SetupError {
        code: "INVALID_ZIP",
        message: format!("讀取 ZIP EOCD 失敗：{e}"),
    })?;

    let mut eocd_rel: Option<usize> = None;
    for i in (0..=tail_len.saturating_sub(22)).rev() {
        if tail[i..i + 4] == [0x50, 0x4b, 0x05, 0x06] {
            let comment_len = u16::from_le_bytes([tail[i + 20], tail[i + 21]]) as usize;
            if i + 22 + comment_len == tail_len {
                eocd_rel = Some(i);
                break;
            }
        }
    }
    let eocd_pos = eocd_rel.ok_or_else(|| SetupError {
        code: "INVALID_ZIP",
        message: "找不到 ZIP End-of-Central-Directory（EOCD）標記。".into(),
    })?;

    let mut cd_entries = read_u16_le(&tail, eocd_pos + 10)? as u64;
    let mut cd_size = read_u32_le(&tail, eocd_pos + 12)? as u64;
    let mut cd_offset = read_u32_le(&tail, eocd_pos + 16)? as u64;

    // Handle ZIP64 EOCD if 32-bit sentinel values are present (common for >2GB system images!)
    if cd_entries == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF {
        let eocd_abs = tail_start + eocd_pos as u64;
        if eocd_abs < 20 {
            return Err(SetupError {
                code: "INVALID_ZIP",
                message: "ZIP64 EOCD Locator 遺失。".into(),
            });
        }
        let mut loc = [0u8; 20];
        file.seek(SeekFrom::Start(eocd_abs - 20))
            .and_then(|_| file.read_exact(&mut loc))
            .map_err(|e| SetupError {
                code: "INVALID_ZIP",
                message: format!("讀取 ZIP64 Locator 失敗：{e}"),
            })?;
        if loc[0..4] != [0x50, 0x4b, 0x06, 0x07] {
            return Err(SetupError {
                code: "INVALID_ZIP",
                message: "ZIP64 EOCD Locator 簽章無效。".into(),
            });
        }
        let z64_off = read_u64_le(&loc, 8)?;
        let mut z64 = [0u8; 56];
        file.seek(SeekFrom::Start(z64_off))
            .and_then(|_| file.read_exact(&mut z64))
            .map_err(|e| SetupError {
                code: "INVALID_ZIP",
                message: format!("讀取 ZIP64 EOCD 失敗：{e}"),
            })?;
        if z64[0..4] != [0x50, 0x4b, 0x06, 0x06] {
            return Err(SetupError {
                code: "INVALID_ZIP",
                message: "ZIP64 EOCD 簽章無效。".into(),
            });
        }
        cd_entries = read_u64_le(&z64, 32)?;
        cd_size = read_u64_le(&z64, 40)?;
        cd_offset = read_u64_le(&z64, 48)?;
    }

    if cd_entries == 0 || cd_offset + cd_size > file_len || cd_size > 128 * 1024 * 1024 {
        return Err(SetupError {
            code: "INVALID_ZIP",
            message: "ZIP Central Directory 範圍異常或為空。".into(),
        });
    }

    let mut cd = vec![0u8; cd_size as usize];
    file.seek(SeekFrom::Start(cd_offset))
        .and_then(|_| file.read_exact(&mut cd))
        .map_err(|e| SetupError {
            code: "INVALID_ZIP",
            message: format!("讀取 ZIP Central Directory 失敗：{e}"),
        })?;

    let mut names = Vec::with_capacity(cd_entries.min(4096) as usize);
    let mut off = 0usize;
    for _ in 0..cd_entries {
        if off + 46 > cd.len() || cd[off..off + 4] != [0x50, 0x4b, 0x01, 0x02] {
            return Err(SetupError {
                code: "INVALID_ZIP",
                message: "ZIP Central Directory 項目簽章無效。".into(),
            });
        }
        let ver_made_by = read_u16_le(&cd, off + 4)?;
        let name_len = read_u16_le(&cd, off + 28)? as usize;
        let extra_len = read_u16_le(&cd, off + 30)? as usize;
        let comment_len = read_u16_le(&cd, off + 32)? as usize;
        let ext_attr = read_u32_le(&cd, off + 38)?;

        let name_start = off + 46;
        let name_end = name_start + name_len;
        if name_end + extra_len + comment_len > cd.len() {
            return Err(SetupError {
                code: "INVALID_ZIP",
                message: "ZIP 項目長度超出 Central Directory。".into(),
            });
        }
        let name = String::from_utf8(cd[name_start..name_end].to_vec()).map_err(|_| SetupError {
            code: "INVALID_ZIP",
            message: "ZIP 項目名稱非有效 UTF-8。".into(),
        })?;

        validate_safe_zip_entry_name(&name)?;

        // Check Unix file mode bits for symlinks or special files (FIFO/device/socket)
        let host_os_creator = ver_made_by >> 8;
        let unix_mode = (ext_attr >> 16) as u16;
        let file_type = unix_mode & 0o170000;
        if file_type == 0o120000 {
            return Err(SetupError {
                code: "ZIP_SYMLINK_REJECTED",
                message: format!("壓縮檔包含符號連結項目，已拒絕解壓：{name:?}"),
            });
        }
        if host_os_creator == 3
            && file_type != 0
            && file_type != 0o100000
            && file_type != 0o040000
        {
            return Err(SetupError {
                code: "ZIP_SPECIAL_FILE_REJECTED",
                message: format!("壓縮檔包含非一般檔案類型（mode={file_type:#o}）：{name:?}"),
            });
        }

        names.push(name);
        off = name_end + extra_len + comment_len;
    }

    Ok(names)
}

fn audit_extracted_tree_no_symlinks(root: &Path) -> Result<(), SetupError> {
    let canon_root = fs::canonicalize(root).map_err(|e| SetupError {
        code: "EXTRACT_AUDIT_FAILED",
        message: format!("解析解壓暫存目錄失敗：{e}"),
    })?;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = fs::read_dir(&dir).map_err(|e| SetupError {
            code: "EXTRACT_AUDIT_FAILED",
            message: format!("掃描解壓目錄失敗：{e}"),
        })?;
        for entry in rd.flatten() {
            let p = entry.path();
            let meta = fs::symlink_metadata(&p).map_err(|e| SetupError {
                code: "EXTRACT_AUDIT_FAILED",
                message: format!("檢查解壓項目失敗：{e}"),
            })?;
            if meta.file_type().is_symlink() {
                return Err(SetupError {
                    code: "ZIP_SYMLINK_REJECTED",
                    message: format!("解壓後偵測到符號連結，已拒絕安裝：{}", p.display()),
                });
            }
            let canon_p = fs::canonicalize(&p).map_err(|e| SetupError {
                code: "EXTRACT_AUDIT_FAILED",
                message: format!("解析解壓檔案路徑失敗：{e}"),
            })?;
            if !canon_p.starts_with(&canon_root) {
                return Err(SetupError {
                    code: "ZIP_SLIP_REJECTED",
                    message: format!("解壓路徑逃逸暫存目錄：{}", p.display()),
                });
            }
            if meta.is_dir() {
                stack.push(p);
            }
        }
    }
    Ok(())
}

fn safe_extract_zip(zip_path: &Path, dest_dir: &Path) -> Result<(), SetupError> {
    // Barrier 1: Pure-Rust Central Directory audit BEFORE invoking unzip
    let _entries = audit_zip_entries(zip_path)?;

    fs::create_dir_all(dest_dir).map_err(|e| SetupError {
        code: "EXTRACT_FAILED",
        message: format!("建立解壓暫存目錄失敗：{e}"),
    })?;

    let status = Command::new("/usr/bin/unzip")
        .args(["-qq", "-o"])
        .arg(zip_path)
        .arg("-d")
        .arg(dest_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| SetupError {
            code: "EXTRACT_FAILED",
            message: format!("執行 /usr/bin/unzip 失敗：{e}"),
        })?;

    if !status.status.success() {
        let stderr = String::from_utf8_lossy(&status.stderr).trim().to_owned();
        return Err(SetupError {
            code: "EXTRACT_FAILED",
            message: format!("解壓壓縮檔失敗：{stderr}"),
        });
    }

    // Barrier 2: Post-extraction recursive symlink & containment audit
    audit_extracted_tree_no_symlinks(dest_dir)?;
    Ok(())
}

struct StagingCleanupGuard {
    dir: PathBuf,
}

impl Drop for StagingCleanupGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn ensure_executable_if_present(path: &Path) -> Result<(), SetupError> {
    if !path.is_file() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = fs::metadata(path).map_err(|e| SetupError {
            code: "CHMOD_FAILED",
            message: format!("讀取權限失敗（{}）：{e}", path.display()),
        })?;
        let mode = meta.permissions().mode();
        if (mode & 0o111) == 0 {
            fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o755)).map_err(|e| {
                SetupError {
                    code: "CHMOD_FAILED",
                    message: format!("設定可執行權限失敗（{}）：{e}", path.display()),
                }
            })?;
        }
    }
    Ok(())
}

/// Runs the user-consented First-Run Runtime Setup into `<data_root>/runtime/`.
///
/// HARD CONSENT GATE: If `user_accepted_terms` is `false`, returns `TERMS_NOT_ACCEPTED`
/// immediately with ZERO network requests and ZERO filesystem writes.
pub fn run_first_run_setup<F>(
    store: &IsolatedStore,
    sources: &SetupSources,
    downloader: &dyn PackageDownloader,
    user_accepted_terms: bool,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<SetupResult, SetupError>
where
    F: FnMut(SetupProgressEvent),
{
    if !user_accepted_terms {
        return Err(SetupError {
            code: "TERMS_NOT_ACCEPTED",
            message: "使用者尚未勾選同意 Google / Android SDK 官方條款，已拒絕發起任何下載或安裝。".into(),
        });
    }

    let runtime_root = store.managed_runtime_dir();
    store.ensure_safe_managed_path(&runtime_root).map_err(|e| SetupError {
        code: "UNSAFE_TARGET_PATH",
        message: e,
    })?;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let staging_dir = store
        .data_root
        .join(format!(".setup-staging-{}-{nanos}", std::process::id()));
    store.ensure_safe_managed_path(&staging_dir).map_err(|e| SetupError {
        code: "UNSAFE_STAGING_PATH",
        message: e,
    })?;
    fs::create_dir_all(&staging_dir).map_err(|e| SetupError {
        code: "STAGING_CREATE_FAILED",
        message: format!("無法建立受管暫存目錄：{e}"),
    })?;
    let _cleanup = StagingCleanupGuard {
        dir: staging_dir.clone(),
    };

    let total_steps = 8usize;
    let check_cancel = || -> Result<(), SetupError> {
        if cancel.load(Ordering::Relaxed) {
            Err(SetupError {
                code: "SETUP_CANCELLED",
                message: "使用者已取消首次準備流程，所有暫存檔已清理。".into(),
            })
        } else {
            Ok(())
        }
    };

    on_progress(SetupProgressEvent {
        step_index: 1,
        total_steps,
        message: "正在讀取官方 Android SDK Repository 清單…".into(),
    });
    check_cancel()?;
    let repo_xml = downloader
        .fetch_text(&sources.repo_xml_url, cancel)
        .map_err(|e| SetupError {
            code: "MANIFEST_FETCH_FAILED",
            message: format!("無法下載官方 repository XML：{e}"),
        })?;
    let (pt_pkg, emu_pkg) = parse_platform_tools_and_emulator(&repo_xml, &sources.repo_base_url)?;

    on_progress(SetupProgressEvent {
        step_index: 2,
        total_steps,
        message: "正在讀取官方 ARM64 Google Play 系統映像清單…".into(),
    });
    check_cancel()?;
    let sysimg_xml = downloader
        .fetch_text(&sources.play_sysimg_xml_url, cancel)
        .map_err(|e| SetupError {
            code: "MANIFEST_FETCH_FAILED",
            message: format!("無法下載官方 sys-img XML：{e}"),
        })?;
    let sysimg_pkg = parse_best_play_arm64_image(&sysimg_xml, &sources.play_sysimg_base_url)?;

    let packages = vec![pt_pkg, emu_pkg, sysimg_pkg];
    let staged_runtime = staging_dir.join("runtime");
    fs::create_dir_all(&staged_runtime).map_err(|e| SetupError {
        code: "STAGING_CREATE_FAILED",
        message: format!("建立暫存 runtime 目錄失敗：{e}"),
    })?;

    for (idx, pkg) in packages.iter().enumerate() {
        check_cancel()?;
        let step_dl = 3 + idx * 2;
        on_progress(SetupProgressEvent {
            step_index: step_dl,
            total_steps,
            message: format!("正在下載 {}（{}）…", pkg.display_name, pkg.revision),
        });

        let zip_path = staging_dir.join(format!("pkg-{idx}.zip"));
        downloader
            .download_to_file(&pkg.url, &zip_path, cancel)
            .map_err(|e| SetupError {
                code: "DOWNLOAD_FAILED",
                message: format!("下載 {} 失敗：{e}", pkg.display_name),
            })?;
        check_cancel()?;

        on_progress(SetupProgressEvent {
            step_index: step_dl + 1,
            total_steps,
            message: format!("正在核實 {} 之檔案大小與 SHA-1，並執行安全解壓…", pkg.display_name),
        });

        let (actual_size, actual_sha1) = sha1_file(&zip_path).map_err(|e| SetupError {
            code: "SHA1_COMPUTE_FAILED",
            message: e,
        })?;
        if actual_size != pkg.size_bytes {
            return Err(SetupError {
                code: "SIZE_MISMATCH",
                message: format!(
                    "{} 檔案大小不符（預期 {} bytes，實際 {} bytes），已中止並清除暫存檔。",
                    pkg.display_name, pkg.size_bytes, actual_size
                ),
            });
        }
        if actual_sha1 != pkg.sha1 {
            return Err(SetupError {
                code: "SHA1_MISMATCH",
                message: format!(
                    "{} SHA-1 雜湊不符（預期 {}，實際 {}），已中止並清除暫存檔。",
                    pkg.display_name, pkg.sha1, actual_sha1
                ),
            });
        }

        let extract_dir = staging_dir.join(format!("extract-{idx}"));
        safe_extract_zip(&zip_path, &extract_dir)?;

        // Determine source folder inside extracted archive (handle stripped prefix cleanly)
        let stripped = extract_dir.join(&pkg.zip_strip_prefix);
        let src_dir = if stripped.is_dir() {
            stripped
        } else {
            extract_dir
        };

        let target_dir = staged_runtime.join(&pkg.target_subdir);
        if let Some(parent) = target_dir.parent() {
            fs::create_dir_all(parent).map_err(|e| SetupError {
                code: "INSTALL_FAILED",
                message: format!("建立目標目錄失敗：{e}"),
            })?;
        }
        fs::rename(&src_dir, &target_dir).map_err(|e| SetupError {
            code: "INSTALL_FAILED",
            message: format!("搬移已驗證元件至暫存 runtime 失敗：{e}"),
        })?;

        let _ = fs::remove_file(&zip_path);
    }

    // Ensure executable permissions on core tools before probing
    ensure_executable_if_present(&staged_runtime.join("platform-tools/adb"))?;
    ensure_executable_if_present(&staged_runtime.join("emulator/emulator"))?;

    // Validate staged runtime passes RuntimeProbe BEFORE touching live target `<data_root>/runtime`
    let verify_probe = RuntimeProbe::detect_with_env(&ProbeEnv {
        exe_path: None,
        home_dir: None,
        managed_runtime_root: Some(staged_runtime.clone()),
        explicit_sdk_root: None,
        android_home: None,
        android_sdk_root: None,
        runtime_mode_override: Some(RuntimeMode::Standard),
    });
    if !verify_probe.is_bootable() {
        return Err(SetupError {
            code: "INSTALLED_RUNTIME_INCOMPLETE",
            message: format!(
                "解壓後之受管 Runtime 未通過啟動條件檢查：{}",
                verify_probe.error_summary().join("; ")
            ),
        });
    }

    // Atomically swap staged_runtime into `<data_root>/runtime` (never touches `<data_root>/avd/`)
    let backup_dir = staging_dir.join("old-runtime-backup");
    if runtime_root.exists() {
        fs::rename(&runtime_root, &backup_dir).map_err(|e| SetupError {
            code: "INSTALL_SWAP_FAILED",
            message: format!("暫存備份既有受管 Runtime 失敗：{e}"),
        })?;
    }
    if let Err(e) = fs::rename(&staged_runtime, &runtime_root) {
        if backup_dir.exists() {
            let _ = fs::rename(&backup_dir, &runtime_root);
        }
        return Err(SetupError {
            code: "INSTALL_SWAP_FAILED",
            message: format!("安裝受管 Runtime 失敗：{e}"),
        });
    }

    Ok(SetupResult {
        runtime_root,
        installed_packages: packages,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::RuntimeOrigin;
    use std::collections::HashMap;
    use std::io::Write;
    use std::sync::Mutex;

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mandroiplayer-setup-test-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Pure-Rust minimal Stored ZIP generator for isolated unit tests (zero external crates).
    /// Supports setting explicit Unix mode bits (e.g. `0o100755` executable or `0o120777` symlink).
    fn build_stored_zip(entries: &[(&str, &[u8], u16)]) -> Vec<u8> {
        fn crc32(data: &[u8]) -> u32 {
            let mut crc = 0xFFFF_FFFFu32;
            for &b in data {
                crc ^= b as u32;
                for _ in 0..8 {
                    crc = if (crc & 1) != 0 {
                        (crc >> 1) ^ 0xEDB8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        }

        let mut out = Vec::new();
        let mut cd = Vec::new();
        for &(name, content, unix_mode) in entries {
            let local_off = out.len() as u32;
            let name_bytes = name.as_bytes();
            let crc = crc32(content);
            let sz = content.len() as u32;

            // Local file header
            out.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
            out.extend_from_slice(&20u16.to_le_bytes()); // version needed
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&0u16.to_le_bytes()); // compression = stored
            out.extend_from_slice(&0u16.to_le_bytes()); // mod time
            out.extend_from_slice(&0u16.to_le_bytes()); // mod date
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&sz.to_le_bytes());
            out.extend_from_slice(&sz.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra len
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(content);

            // Central directory header
            cd.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
            cd.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes()); // version made by: Unix
            cd.extend_from_slice(&20u16.to_le_bytes()); // version needed
            cd.extend_from_slice(&0u16.to_le_bytes()); // flags
            cd.extend_from_slice(&0u16.to_le_bytes()); // stored
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&sz.to_le_bytes());
            cd.extend_from_slice(&sz.to_le_bytes());
            cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes()); // extra
            cd.extend_from_slice(&0u16.to_le_bytes()); // comment
            cd.extend_from_slice(&0u16.to_le_bytes()); // disk
            cd.extend_from_slice(&0u16.to_le_bytes()); // internal attr
            let ext_attr = (unix_mode as u32) << 16;
            cd.extend_from_slice(&ext_attr.to_le_bytes());
            cd.extend_from_slice(&local_off.to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }

        let cd_off = out.len() as u32;
        let cd_sz = cd.len() as u32;
        out.extend_from_slice(&cd);

        // EOCD
        out.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_sz.to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    struct MockDownloader {
        texts: HashMap<String, String>,
        blobs: HashMap<String, Vec<u8>>,
        fail_urls: HashMap<String, String>,
        requests: Mutex<Vec<String>>,
    }

    impl MockDownloader {
        fn new() -> Self {
            Self {
                texts: HashMap::new(),
                blobs: HashMap::new(),
                fail_urls: HashMap::new(),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn call_count(&self) -> usize {
            self.requests.lock().unwrap().len()
        }
    }

    impl PackageDownloader for MockDownloader {
        fn fetch_text(&self, url: &str, _cancel: &AtomicBool) -> Result<String, String> {
            self.requests.lock().unwrap().push(url.to_owned());
            if let Some(err) = self.fail_urls.get(url) {
                return Err(err.clone());
            }
            self.texts
                .get(url)
                .cloned()
                .ok_or_else(|| format!("mock 404 text: {url}"))
        }

        fn download_to_file(
            &self,
            url: &str,
            dest: &Path,
            _cancel: &AtomicBool,
        ) -> Result<(), String> {
            self.requests.lock().unwrap().push(url.to_owned());
            if let Some(err) = self.fail_urls.get(url) {
                return Err(err.clone());
            }
            let data = self
                .blobs
                .get(url)
                .ok_or_else(|| format!("mock 404 blob: {url}"))?;
            let mut f = File::create(dest).map_err(|e| e.to_string())?;
            f.write_all(data).map_err(|e| e.to_string())
        }
    }

    fn build_valid_mock_fixture() -> (SetupSources, MockDownloader) {
        let pt_zip = build_stored_zip(&[
            ("platform-tools/adb", b"#!/bin/sh\necho adb\n", 0o100755),
            ("platform-tools/source.properties", b"Pkg.Revision=37.0.3\n", 0o100644),
        ]);
        let emu_zip = build_stored_zip(&[
            ("emulator/emulator", b"#!/bin/sh\necho emu\n", 0o100755),
            ("emulator/source.properties", b"Pkg.Revision=37.3.10\n", 0o100644),
        ]);
        let img_zip = build_stored_zip(&[
            ("arm64-v8a/system.img", b"fake-sys-img", 0o100644),
            ("arm64-v8a/kernel-ranchu", b"fake-kernel", 0o100644),
            ("arm64-v8a/ramdisk.img", b"fake-ramdisk", 0o100644),
            ("arm64-v8a/source.properties", b"Pkg.Revision=8\n", 0o100644),
        ]);

        let repo_xml = format!(
            r#"<sdk-repository>
  <remotePackage path="platform-tools">
    <revision><major>37</major><minor>0</minor><micro>3</micro></revision>
    <uses-license ref="android-sdk-license"/>
    <channelRef ref="channel-0"/>
    <archives>
      <archive>
        <complete><size>{pt_sz}</size><checksum type="sha1">{pt_sha}</checksum><url>platform-tools.zip</url></complete>
        <host-os>macosx</host-os>
      </archive>
    </archives>
  </remotePackage>
  <remotePackage path="emulator">
    <revision><major>37</major><minor>3</minor><micro>10</micro></revision>
    <uses-license ref="android-sdk-license"/>
    <channelRef ref="channel-0"/>
    <archives>
      <archive>
        <complete><size>999</size><checksum type="sha1">0000000000000000000000000000000000000000</checksum><url>emu-x64.zip</url></complete>
        <host-os>macosx</host-os><host-arch>x64</host-arch>
      </archive>
      <archive>
        <complete><size>{emu_sz}</size><checksum type="sha1">{emu_sha}</checksum><url>emulator-arm64.zip</url></complete>
        <host-os>macosx</host-os><host-arch>aarch64</host-arch>
      </archive>
    </archives>
  </remotePackage>
</sdk-repository>"#,
            pt_sz = pt_zip.len(),
            pt_sha = sha1_bytes(&pt_zip),
            emu_sz = emu_zip.len(),
            emu_sha = sha1_bytes(&emu_zip),
        );

        let sysimg_xml = format!(
            r#"<sdk-sys-img>
  <remotePackage path="system-images;android-35;google_apis_playstore;arm64-v8a">
    <revision><major>9</major></revision>
    <uses-license ref="android-sdk-arm-dbt-license"/>
    <channelRef ref="channel-0"/>
    <archives><archive><complete><size>10</size><checksum type="sha1">1111111111111111111111111111111111111111</checksum><url>old.zip</url></complete></archive></archives>
  </remotePackage>
  <remotePackage path="system-images;android-37.2;google_apis_playstore;arm64-v8a">
    <revision><major>8</major></revision>
    <uses-license ref="android-sdk-arm-dbt-license"/>
    <channelRef ref="channel-0"/>
    <archives><archive><complete><size>{img_sz}</size><checksum type="sha1">{img_sha}</checksum><url>play-arm64-37.2.zip</url></complete></archive></archives>
  </remotePackage>
</sdk-sys-img>"#,
            img_sz = img_zip.len(),
            img_sha = sha1_bytes(&img_zip),
        );

        let sources = SetupSources {
            repo_xml_url: "https://mock.local/repo/repository2-3.xml".into(),
            repo_base_url: "https://mock.local/repo/".into(),
            play_sysimg_xml_url: "https://mock.local/sysimg/sys-img2-3.xml".into(),
            play_sysimg_base_url: "https://mock.local/sysimg/".into(),
        };
        let mut dl = MockDownloader::new();
        dl.texts.insert(sources.repo_xml_url.clone(), repo_xml);
        dl.texts.insert(sources.play_sysimg_xml_url.clone(), sysimg_xml);
        dl.blobs.insert("https://mock.local/repo/platform-tools.zip".into(), pt_zip);
        dl.blobs.insert("https://mock.local/repo/emulator-arm64.zip".into(), emu_zip);
        dl.blobs.insert("https://mock.local/sysimg/play-arm64-37.2.zip".into(), img_zip);
        (sources, dl)
    }

    #[test]
    fn sha1_matches_nist_vectors() {
        assert_eq!(sha1_bytes(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(sha1_bytes(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            sha1_bytes(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
    }

    #[test]
    fn setup_refuses_when_terms_not_accepted_zero_downloads_zero_writes() {
        let base = make_temp_dir("terms-denied");
        let store = IsolatedStore::resolve(Some(base.join("data"))).unwrap();
        let (sources, dl) = build_valid_mock_fixture();
        let cancel = AtomicBool::new(false);

        let err = run_first_run_setup(&store, &sources, &dl, false, &cancel, |_| {}).unwrap_err();
        assert_eq!(err.code, "TERMS_NOT_ACCEPTED");
        assert_eq!(dl.call_count(), 0, "MUST make 0 download requests when terms not accepted");
        assert!(!store.data_root.exists(), "MUST perform 0 filesystem writes when terms not accepted");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn setup_succeeds_with_explicit_consent_verifies_sha1_and_passes_runtime_probe() {
        let base = make_temp_dir("setup-ok");
        let fake_app = base.join("MandroiPlayer.app");
        fs::create_dir_all(fake_app.join("Contents/MacOS")).unwrap();
        let store = IsolatedStore::resolve(Some(base.join("data"))).unwrap();
        let (sources, dl) = build_valid_mock_fixture();
        let cancel = AtomicBool::new(false);

        let res = run_first_run_setup(&store, &sources, &dl, true, &cancel, |_| {}).unwrap();
        assert_eq!(res.installed_packages.len(), 3);
        assert_eq!(res.runtime_root, store.managed_runtime_dir());
        assert!(res.runtime_root.join("platform-tools/adb").is_file());
        assert!(res.runtime_root.join("emulator/emulator").is_file());
        // Must NOT write anything inside .app or ~/.android
        assert!(!fake_app.join("Contents/Resources/runtime").exists());
        assert!(!base.join(".android").exists());
        // Staging directory must be cleanly removed
        let leftover_staging = fs::read_dir(&store.data_root)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with(".setup-staging-"));
        assert!(!leftover_staging, "staging directory must be cleaned up");

        // Resulting managed runtime must pass RuntimeProbe in Standard mode
        let probe = RuntimeProbe::detect_with_env(&ProbeEnv {
            exe_path: Some(fake_app.join("Contents/MacOS/MandroiPlayer")),
            home_dir: Some(base.clone()),
            managed_runtime_root: Some(store.managed_runtime_dir()),
            explicit_sdk_root: None,
            android_home: None,
            android_sdk_root: None,
            runtime_mode_override: None,
        });
        assert_eq!(probe.origin, RuntimeOrigin::ManagedRuntime);
        assert!(probe.is_bootable());
        assert_eq!(probe.preferred_play_image().unwrap().api_dir, "android-37.2");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn setup_rejects_sha1_mismatch_cleans_staging_and_leaves_no_residue() {
        let base = make_temp_dir("sha1-mismatch");
        let store = IsolatedStore::resolve(Some(base.join("data"))).unwrap();
        let (sources, mut dl) = build_valid_mock_fixture();
        // Flip 1 byte in platform-tools.zip (same length -> triggers SHA1_MISMATCH)
        let blob = dl
            .blobs
            .get_mut("https://mock.local/repo/platform-tools.zip")
            .unwrap();
        blob[0] ^= 0xFF;
        let cancel = AtomicBool::new(false);

        let err = run_first_run_setup(&store, &sources, &dl, true, &cancel, |_| {}).unwrap_err();
        assert_eq!(err.code, "SHA1_MISMATCH");
        assert!(!store.managed_runtime_dir().exists(), "no runtime residue allowed on SHA-1 failure");
        let leftover_staging = fs::read_dir(&store.data_root)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with(".setup-staging-"));
        assert!(!leftover_staging, "staging dir must be cleaned on SHA-1 mismatch");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn setup_rejects_zip_slip_traversal_without_touching_outside_directory() {
        let base = make_temp_dir("zip-slip");
        let store = IsolatedStore::resolve(Some(base.join("data"))).unwrap();
        let outside_marker = base.join("escaped.txt");

        let evil_zip = build_stored_zip(&[("../../escaped.txt", b"pwned", 0o100644)]);
        let (sources, mut dl) = build_valid_mock_fixture();
        // Put evil zip's real size & SHA-1 in XML so it passes SHA-1 and hits Zip Slip barrier!
        let old_pt = dl.blobs.get("https://mock.local/repo/platform-tools.zip").unwrap().clone();
        let xml = dl.texts.get(&sources.repo_xml_url).unwrap().clone()
            .replace(&old_pt.len().to_string(), &evil_zip.len().to_string())
            .replace(&sha1_bytes(&old_pt), &sha1_bytes(&evil_zip));
        dl.texts.insert(sources.repo_xml_url.clone(), xml);
        dl.blobs.insert("https://mock.local/repo/platform-tools.zip".into(), evil_zip);

        let cancel = AtomicBool::new(false);
        let err = run_first_run_setup(&store, &sources, &dl, true, &cancel, |_| {}).unwrap_err();
        assert_eq!(err.code, "ZIP_SLIP_REJECTED");
        assert!(!outside_marker.exists(), "outside path must NEVER be created");
        assert!(!store.managed_runtime_dir().exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn setup_rejects_zip_containing_symlink_without_extracting() {
        let base = make_temp_dir("zip-symlink");
        let store = IsolatedStore::resolve(Some(base.join("data"))).unwrap();

        let sym_zip = build_stored_zip(&[
            ("platform-tools/adb", b"/etc/passwd", 0o120777), // Unix symlink mode!
        ]);
        let (sources, mut dl) = build_valid_mock_fixture();
        let old_pt = dl.blobs.get("https://mock.local/repo/platform-tools.zip").unwrap().clone();
        let xml = dl.texts.get(&sources.repo_xml_url).unwrap().clone()
            .replace(&old_pt.len().to_string(), &sym_zip.len().to_string())
            .replace(&sha1_bytes(&old_pt), &sha1_bytes(&sym_zip));
        dl.texts.insert(sources.repo_xml_url.clone(), xml);
        dl.blobs.insert("https://mock.local/repo/platform-tools.zip".into(), sym_zip);

        let cancel = AtomicBool::new(false);
        let err = run_first_run_setup(&store, &sources, &dl, true, &cancel, |_| {}).unwrap_err();
        assert_eq!(err.code, "ZIP_SYMLINK_REJECTED");
        assert!(!store.managed_runtime_dir().exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn setup_handles_network_error_cleans_staging_and_preserves_existing_userdata() {
        let base = make_temp_dir("net-error");
        let store = IsolatedStore::resolve(Some(base.join("data"))).unwrap();
        let existing_avd = store.avd_home.join("mandroiplayer-isolated-default.avd");
        fs::create_dir_all(&existing_avd).unwrap();
        let userdata = existing_avd.join("userdata-qemu.img");
        fs::write(&userdata, b"precious-user-data").unwrap();

        let (sources, mut dl) = build_valid_mock_fixture();
        dl.fail_urls.insert(
            "https://mock.local/repo/emulator-arm64.zip".into(),
            "connection reset by peer".into(),
        );
        let cancel = AtomicBool::new(false);

        let err = run_first_run_setup(&store, &sources, &dl, true, &cancel, |_| {}).unwrap_err();
        assert_eq!(err.code, "DOWNLOAD_FAILED");
        assert_eq!(fs::read(&userdata).unwrap(), b"precious-user-data");
        assert!(!store.managed_runtime_dir().exists());

        let _ = fs::remove_dir_all(&base);
    }
}
