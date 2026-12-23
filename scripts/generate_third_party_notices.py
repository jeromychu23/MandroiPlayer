#!/usr/bin/env python3
"""Reproducible generator and offline checker for MandroiPlayer launcher third-party OSS notices.

Scope (arm64 macOS release build of the MandroiPlayer launcher binary only):
  - Conservative baseline: all normal non-proc-macro dependencies resolved for
    `aarch64-apple-darwin` from `Cargo.lock` + `cargo tree` + `cargo metadata`.
  - All 7 embedded assets bundled inside normal dependencies (4 fonts in
    `epaint_default_fonts`, `eframe` icon PNG, and 2 `egui_glow` GLSL shaders).
  - Rust standard library / toolchain notices (`COPYRIGHT-library.html` and
    applicable sysroot license texts for the statically linked toolchain rlibs).

Explicitly EXCLUDED:
  - External local developer Android SDK (platform-tools / emulator),
    Android system images, and Google Play Store / Google Play Services (GMS),
    which are NOT bundled in MandroiPlayer.app or MandroiPlayer.dmg.

Modes:
  --generate [--fetch-upstream]   Rebuild `third_party/` deterministically.
  --check                         100% offline verification that `third_party/`
                                  matches `Cargo.lock`, local crate license
                                  texts, embedded assets, toolchain notices,
                                  and contains zero local/private paths.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import pathlib
import re
import shutil
import subprocess
import sys
import tomllib
import urllib.request
from typing import Any

REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent
DEFAULT_THIRD_PARTY_DIR = REPO_ROOT / "third_party"
TARGET_TRIPLE = "aarch64-apple-darwin"
ROOT_PACKAGE_NAME = "orbit"

# Exact upstream license files for crates whose published `.crate` archive omits
# root license text files (or for `epaint_default_fonts`, omits its Rust wrapper
# root license while shipping font licenses in `fonts/`).
# NEVER guess copyright holders or fabricate notices: only verbatim files from
# the exact `.cargo_vcs_info.json` commit SHA are allowed.
UPSTREAM_LICENSE_MAP: dict[tuple[str, str], dict[str, Any]] = {
    # AccessKit/accesskit @ 405d578cdfd8496ee79020d24cfaac8c29a8a48f
    ("accesskit", "0.17.1"): {
        "repo": "AccessKit/accesskit",
        "sha": "405d578cdfd8496ee79020d24cfaac8c29a8a48f",
        "files": ["LICENSE-APACHE", "LICENSE-MIT", "LICENSE.chromium"],
        "status": "upstream-verbatim",
    },
    ("accesskit_consumer", "0.26.0"): {
        "repo": "AccessKit/accesskit",
        "sha": "405d578cdfd8496ee79020d24cfaac8c29a8a48f",
        "files": ["LICENSE-APACHE", "LICENSE-MIT", "LICENSE.chromium"],
        "status": "upstream-verbatim",
    },
    ("accesskit_macos", "0.18.1"): {
        "repo": "AccessKit/accesskit",
        "sha": "405d578cdfd8496ee79020d24cfaac8c29a8a48f",
        "files": ["LICENSE-APACHE", "LICENSE-MIT", "LICENSE.chromium"],
        "status": "upstream-verbatim",
    },
    ("accesskit_winit", "0.23.1"): {
        "repo": "AccessKit/accesskit",
        "sha": "405d578cdfd8496ee79020d24cfaac8c29a8a48f",
        "files": ["LICENSE-APACHE", "LICENSE.chromium"],
        "status": "upstream-verbatim",
    },
    # emilk/egui @ 1669e52a7ccfc3489c1b0999b9ed48894a0b3887
    ("ecolor", "0.31.1"): {
        "repo": "emilk/egui",
        "sha": "1669e52a7ccfc3489c1b0999b9ed48894a0b3887",
        "files": ["LICENSE-APACHE", "LICENSE-MIT"],
        "status": "upstream-verbatim",
    },
    ("eframe", "0.31.1"): {
        "repo": "emilk/egui",
        "sha": "1669e52a7ccfc3489c1b0999b9ed48894a0b3887",
        "files": ["LICENSE-APACHE", "LICENSE-MIT"],
        "status": "upstream-verbatim",
    },
    ("egui", "0.31.1"): {
        "repo": "emilk/egui",
        "sha": "1669e52a7ccfc3489c1b0999b9ed48894a0b3887",
        "files": ["LICENSE-APACHE", "LICENSE-MIT"],
        "status": "upstream-verbatim",
    },
    ("egui-winit", "0.31.1"): {
        "repo": "emilk/egui",
        "sha": "1669e52a7ccfc3489c1b0999b9ed48894a0b3887",
        "files": ["LICENSE-APACHE", "LICENSE-MIT"],
        "status": "upstream-verbatim",
    },
    ("egui_glow", "0.31.1"): {
        "repo": "emilk/egui",
        "sha": "1669e52a7ccfc3489c1b0999b9ed48894a0b3887",
        "files": ["LICENSE-APACHE", "LICENSE-MIT"],
        "status": "upstream-verbatim",
    },
    ("emath", "0.31.1"): {
        "repo": "emilk/egui",
        "sha": "1669e52a7ccfc3489c1b0999b9ed48894a0b3887",
        "files": ["LICENSE-APACHE", "LICENSE-MIT"],
        "status": "upstream-verbatim",
    },
    ("epaint", "0.31.1"): {
        "repo": "emilk/egui",
        "sha": "1669e52a7ccfc3489c1b0999b9ed48894a0b3887",
        "files": ["LICENSE-APACHE", "LICENSE-MIT"],
        "status": "upstream-verbatim",
    },
    # epaint_default_fonts already ships its 4 font licenses in `.crate`; fetch
    # workspace root MIT/Apache-2.0 for the Rust wrapper crate itself.
    ("epaint_default_fonts", "0.31.1"): {
        "repo": "emilk/egui",
        "sha": "1669e52a7ccfc3489c1b0999b9ed48894a0b3887",
        "files": ["LICENSE-APACHE", "LICENSE-MIT"],
        "status": "crate-and-upstream-verbatim",
    },
    # aclysma/profiling @ 8271551172eb6fa4cba47369aedd93790c623df9
    ("profiling", "1.0.18"): {
        "repo": "aclysma/profiling",
        "sha": "8271551172eb6fa4cba47369aedd93790c623df9",
        "files": ["LICENSE-APACHE", "LICENSE-MIT"],
        "status": "upstream-verbatim",
    },
    # madsmtm/objc2 older commits with verbatim LICENSE.txt (MIT, Steven Sheldon)
    ("block2", "0.5.1"): {
        "repo": "madsmtm/objc2",
        "sha": "4fc083f1c6d6784577e38b0ee8dbd344481e2fd2",
        "files": ["LICENSE.txt"],
        "status": "upstream-verbatim",
    },
    ("objc-sys", "0.3.5"): {
        "repo": "madsmtm/objc2",
        "sha": "4fc083f1c6d6784577e38b0ee8dbd344481e2fd2",
        "files": ["LICENSE.txt"],
        "status": "upstream-verbatim",
    },
    ("objc2", "0.5.3"): {
        "repo": "madsmtm/objc2",
        "sha": "5237cbf081d04ef75a1f6a207b4018e7c1ae7438",
        "files": ["LICENSE.txt"],
        "status": "upstream-verbatim",
    },
    ("objc2-app-kit", "0.2.2"): {
        "repo": "madsmtm/objc2",
        "sha": "e282618be4c3a3b9542957e0c8540e9588472ce8",
        "files": ["LICENSE.txt"],
        "status": "upstream-verbatim",
    },
    ("objc2-foundation", "0.2.2"): {
        "repo": "madsmtm/objc2",
        "sha": "e282618be4c3a3b9542957e0c8540e9588472ce8",
        "files": ["LICENSE.txt"],
        "status": "upstream-verbatim",
    },
    # madsmtm/objc2 newer commits ship LICENSE.md (SPDX summary + Apple Xcode SDK note)
    # without standalone full MIT/Apache-2.0/Zlib text files in the repository tree.
    ("dispatch2", "0.3.1"): {
        "repo": "madsmtm/objc2",
        "sha": "8852b424193ca41602281b3d7540d7c8ed51e49a",
        "files": ["LICENSE.md"],
        "status": "upstream-summary-only",
        "gap_note": "Upstream repo at locked commit provides LICENSE.md (SPDX links + Apple Xcode SDK notice) without standalone full Zlib/Apache-2.0/MIT text files.",
    },
    ("objc2", "0.6.5"): {
        "repo": "madsmtm/objc2",
        "sha": "d7d2fa23ceaa5e6096c923b081040e5d81b3b9df",
        "files": ["LICENSE.md"],
        "status": "upstream-summary-only",
        "gap_note": "Upstream repo at locked commit provides LICENSE.md (SPDX links + Apple Xcode SDK notice) without a standalone full MIT text file.",
    },
    ("objc2-app-kit", "0.3.2"): {
        "repo": "madsmtm/objc2",
        "sha": "7b1abfd750a2cacaea71d6a56ecfb83cb7de560b",
        "files": ["LICENSE.md"],
        "status": "upstream-summary-only",
        "gap_note": "Upstream repo at locked commit provides LICENSE.md (SPDX links + Apple Xcode SDK notice) without standalone full Zlib/Apache-2.0/MIT text files.",
    },
    ("objc2-core-foundation", "0.3.2"): {
        "repo": "madsmtm/objc2",
        "sha": "7b1abfd750a2cacaea71d6a56ecfb83cb7de560b",
        "files": ["LICENSE.md"],
        "status": "upstream-summary-only",
        "gap_note": "Upstream repo at locked commit provides LICENSE.md (SPDX links + Apple Xcode SDK notice) without standalone full Zlib/Apache-2.0/MIT text files.",
    },
    ("objc2-core-graphics", "0.3.2"): {
        "repo": "madsmtm/objc2",
        "sha": "7b1abfd750a2cacaea71d6a56ecfb83cb7de560b",
        "files": ["LICENSE.md"],
        "status": "upstream-summary-only",
        "gap_note": "Upstream repo at locked commit provides LICENSE.md (SPDX links + Apple Xcode SDK notice) without standalone full Zlib/Apache-2.0/MIT text files.",
    },
    ("objc2-encode", "4.1.0"): {
        "repo": "madsmtm/objc2",
        "sha": "8d214f5477365ffcbcbb7de058c86ed9a518efb7",
        "files": ["LICENSE.md"],
        "status": "upstream-summary-only",
        "gap_note": "Upstream repo at locked commit provides LICENSE.md (SPDX links + Apple Xcode SDK notice) without a standalone full MIT text file.",
    },
    ("objc2-foundation", "0.3.2"): {
        "repo": "madsmtm/objc2",
        "sha": "7b1abfd750a2cacaea71d6a56ecfb83cb7de560b",
        "files": ["LICENSE.md"],
        "status": "upstream-summary-only",
        "gap_note": "Upstream repo at locked commit provides LICENSE.md (SPDX links + Apple Xcode SDK notice) without a standalone full MIT text file.",
    },
    # SSheldon/rust-dispatch @ 82d6c7a5b75dc0c71c3f46f87bb6c16a476f7748
    # Neither `.crate` nor upstream GitHub repo contains any LICENSE/COPYRIGHT file!
    ("dispatch", "0.2.0"): {
        "repo": "SSheldon/rust-dispatch",
        "sha": "82d6c7a5b75dc0c71c3f46f87bb6c16a476f7748",
        "files": [],
        "status": "upstream-missing",
        "gap_note": "Cargo.toml declares license='MIT' and authors=['Steven Sheldon'], but neither the published .crate archive nor upstream github.com/SSheldon/rust-dispatch (at locked commit 82d6c7a5b75dc0c71c3f46f87bb6c16a476f7748 or default branch) contains any LICENSE or COPYRIGHT file; no text fabricated.",
    },
}

# Exact 7 embedded assets compiled/included into the arm64 release binary
EMBEDDED_ASSETS_SPEC: list[dict[str, Any]] = [
    {
        "crate": "epaint_default_fonts",
        "version": "0.31.1",
        "asset_path": "fonts/Hack-Regular.ttf",
        "asset_kind": "embedded-font",
        "license_expression": "MIT AND Bitstream-Vera",
        "license_source_files": ["fonts/Hack-Regular.txt"],
        "notes": "Embedded monospace font bundled by epaint_default_fonts via include_bytes!.",
    },
    {
        "crate": "epaint_default_fonts",
        "version": "0.31.1",
        "asset_path": "fonts/emoji-icon-font.ttf",
        "asset_kind": "embedded-font",
        "license_expression": "MIT",
        "license_source_files": ["fonts/emoji-icon-font-mit-license.txt"],
        "notes": "Embedded emoji icon font bundled by epaint_default_fonts via include_bytes!.",
    },
    {
        "crate": "epaint_default_fonts",
        "version": "0.31.1",
        "asset_path": "fonts/NotoEmoji-Regular.ttf",
        "asset_kind": "embedded-font",
        "license_expression": "OFL-1.1",
        "license_source_files": ["fonts/OFL.txt"],
        "notes": "Embedded Noto Emoji font bundled by epaint_default_fonts via include_bytes!.",
    },
    {
        "crate": "epaint_default_fonts",
        "version": "0.31.1",
        "asset_path": "fonts/Ubuntu-Light.ttf",
        "asset_kind": "embedded-font",
        "license_expression": "Ubuntu-font-1.0",
        "license_source_files": ["fonts/UFL.txt"],
        "notes": "Embedded Ubuntu Light font bundled by epaint_default_fonts via include_bytes!.",
    },
    {
        "crate": "eframe",
        "version": "0.31.1",
        "asset_path": "data/icon.png",
        "asset_kind": "embedded-icon-png",
        "license_expression": "MIT OR Apache-2.0",
        "license_source_files": ["LICENSE-APACHE", "LICENSE-MIT"],
        "notes": "Default eframe window icon PNG embedded via include_bytes! (separate from MandroiPlayer's generated AppIcon.icns).",
    },
    {
        "crate": "egui_glow",
        "version": "0.31.1",
        "asset_path": "src/shader/fragment.glsl",
        "asset_kind": "embedded-shader",
        "license_expression": "MIT OR Apache-2.0",
        "license_source_files": ["LICENSE-APACHE", "LICENSE-MIT"],
        "notes": "OpenGL fragment shader embedded by egui_glow via include_str!.",
    },
    {
        "crate": "egui_glow",
        "version": "0.31.1",
        "asset_path": "src/shader/vertex.glsl",
        "asset_kind": "embedded-shader",
        "license_expression": "MIT OR Apache-2.0",
        "license_source_files": ["LICENSE-APACHE", "LICENSE-MIT"],
        "notes": "OpenGL vertex shader embedded by egui_glow via include_str!.",
    },
]

# Statically linked Rust standard library / toolchain rlibs observed in arm64 release build
RUST_TOOLCHAIN_RLIBS: list[str] = [
    "addr2line",
    "alloc",
    "compiler_builtins",
    "core",
    "gimli",
    "hashbrown",
    "object",
    "panic_unwind",
    "rustc_demangle",
    "std",
]

# Applicable license text files shipped in `$(rustc --print sysroot)/share/doc/rust/licenses/`
RUST_SYSROOT_LICENSE_FILES: list[str] = [
    "Apache-2.0.txt",
    "BSD-2-Clause.txt",
    "LLVM-exception.txt",
    "MIT.txt",
    "Unicode-3.0.txt",
]

EXCLUDED_EXTERNAL_COMPONENTS: list[dict[str, str]] = [
    {
        "component": "Android SDK Platform-Tools (adb)",
        "bundled": "no",
        "reason": "Local developer environment dependency only; not bundled in MandroiPlayer.app or MandroiPlayer.dmg and governed by its own Android SDK license terms.",
    },
    {
        "component": "Android SDK Emulator (arm64)",
        "bundled": "no",
        "reason": "Local developer environment dependency only; not bundled in MandroiPlayer.app or MandroiPlayer.dmg and governed by its own upstream/Android SDK license terms.",
    },
    {
        "component": "Android ARM64 System Images (google_apis_playstore;arm64-v8a)",
        "bundled": "no",
        "reason": "Not bundled in MandroiPlayer.app or MandroiPlayer.dmg; governed by Android SDK / Google terms.",
    },
    {
        "component": "Google Play Store and Google Play Services (GMS)",
        "bundled": "no",
        "reason": "Proprietary Google software; not bundled in MandroiPlayer.app or MandroiPlayer.dmg and NOT covered by MandroiPlayer's MIT license or this open-source notice.",
    },
    {
        "component": "macOS system fonts (e.g. /System/Library/Fonts/Hiragino Sans GB.ttc)",
        "bundled": "no",
        "reason": "Loaded dynamically from the host macOS operating system at runtime if present; not bundled.",
    },
]


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: pathlib.Path) -> str:
    return sha256_bytes(path.read_bytes())


def sanitize_filename(name: str) -> str:
    clean = re.sub(r"[^A-Za-z0-9._-]+", "_", name).strip("_")
    return clean or "LICENSE"


def check_no_private_paths(data: bytes, label: str) -> list[str]:
    text = data.decode("utf-8", errors="replace")
    errs: list[str] = []
    for forbidden in ("/Users/", "/home/", "/tmp/"):
        if forbidden in text:
            errs.append(f"{label} contains forbidden local path substring {forbidden!r}")
    return errs


def compute_normal_deps_fingerprint(normal_deps: list[dict[str, Any]]) -> str:
    """Canonical SHA-256 over sorted (name, version, checksum) tuples of all normal deps."""
    lines = [
        f"{d['name']}=={d['version']}=={d['cargo_lock_checksum']}"
        for d in sorted(normal_deps, key=lambda x: (x["name"], x["version"]))
    ]
    return sha256_bytes(("\n".join(lines) + "\n").encode("utf-8"))


def load_cargo_lock(lock_path: pathlib.Path) -> dict[tuple[str, str], dict[str, Any]]:
    data = tomllib.loads(lock_path.read_text(encoding="utf-8"))
    out: dict[tuple[str, str], dict[str, Any]] = {}
    for pkg in data.get("package", []):
        out[(pkg["name"], pkg["version"])] = pkg
    return out


def resolve_normal_crates(repo_root: pathlib.Path) -> list[tuple[str, str]]:
    out = subprocess.check_output(
        [
            "cargo",
            "tree",
            "--locked",
            "--offline",
            "--target",
            TARGET_TRIPLE,
            "-e",
            "normal,no-proc-macro",
            "--prefix",
            "none",
        ],
        cwd=str(repo_root),
        text=True,
    )
    nvs: set[tuple[str, str]] = set()
    for line in out.splitlines():
        m = re.match(r"^([A-Za-z0-9_-]+)\s+v([^\s]+)", line.strip())
        if m and m.group(1) != ROOT_PACKAGE_NAME:
            nvs.add((m.group(1), m.group(2)))
    return sorted(nvs)


def load_cargo_metadata(repo_root: pathlib.Path) -> dict[tuple[str, str], dict[str, Any]]:
    raw = subprocess.check_output(
        [
            "cargo",
            "metadata",
            "--offline",
            "--locked",
            "--format-version",
            "1",
            "--filter-platform",
            TARGET_TRIPLE,
        ],
        cwd=str(repo_root),
        text=True,
    )
    meta = json.loads(raw)
    return {(p["name"], p["version"]): p for p in meta.get("packages", [])}


def find_crate_license_files(pkg_dir: pathlib.Path) -> list[pathlib.Path]:
    """Find verbatim license/copyright/notice files inside an unpacked crate directory."""
    matched: list[pathlib.Path] = []
    explicit_rel = {
        "fonts/Hack-Regular.txt",
        "fonts/OFL.txt",
        "fonts/UFL.txt",
        "fonts/emoji-icon-font-mit-license.txt",
    }
    skip_suffixes = {".rs", ".c", ".h", ".py", ".sh", ".toml", ".json", ".lock", ".ttf", ".png", ".glsl"}
    for f in sorted(pkg_dir.rglob("*")):
        if not f.is_file():
            continue
        rel = f.relative_to(pkg_dir).as_posix()
        # Exclude test fixture directories (e.g. tiff/tests/COPYRIGHT, ttf-parser/tests/fonts/*)
        if rel.startswith("tests/") or "/tests/" in rel:
            continue
        if f.suffix.lower() in skip_suffixes:
            continue
        up = f.name.upper()
        if rel in explicit_rel or any(
            tok in up for tok in ("LICENSE", "LICENCE", "COPYING", "COPYRIGHT", "NOTICE", "UNLICENSE")
        ):
            matched.append(f)
    return matched


def fetch_github_raw(repo: str, sha: str, path: str) -> bytes:
    url = f"https://raw.githubusercontent.com/{repo}/{sha}/{path}"
    req = urllib.request.Request(url, headers={"User-Agent": "MandroiPlayer-OSS-Notice-Generator"})
    with urllib.request.urlopen(req, timeout=20) as resp:
        return resp.read()


def get_rustc_info() -> dict[str, str]:
    ver_out = subprocess.check_output(["rustc", "--version", "--verbose"], text=True)
    info: dict[str, str] = {"version_line": ver_out.splitlines()[0].strip()}
    for line in ver_out.splitlines()[1:]:
        if ":" in line:
            k, v = line.split(":", 1)
            info[k.strip()] = v.strip()
    return info


def render_notices_markdown(inventory: dict[str, Any]) -> str:
    lines: list[str] = []
    lines.append("# Third-Party Open-Source Notices (MandroiPlayer Launcher)")
    lines.append("")
    lines.append("## Scope and Explicit Exclusions")
    lines.append("")
    lines.append(
        "- **Own source code**: MandroiPlayer original source code is licensed under the **MIT License** (see repository root `LICENSE` and `MandroiPlayer.app/Contents/Resources/LICENSE`)."
    )
    lines.append(
        "- **Covered here**: All third-party Rust normal dependencies resolved for the `aarch64-apple-darwin` release binary "
        f"({inventory['summary']['normal_dependencies_count']} locked crates), all {inventory['summary']['embedded_assets_count']} embedded assets "
        "(4 fonts, 1 eframe icon PNG, 2 GLSL shaders), and the Rust standard library / toolchain notices."
    )
    lines.append(
        "- **Explicitly NOT covered / NOT bundled**: External local developer Android SDK (`adb`, `emulator`), "
        "Android ARM64 system images, Google Play Store, Google Play Services (GMS), and host macOS system fonts "
        "are **NOT** bundled in `MandroiPlayer.app` or `MandroiPlayer.dmg`, and are NOT covered by MandroiPlayer's MIT license."
    )
    lines.append("")

    # Honest upstream license-text gaps
    gaps = inventory.get("license_text_gaps", [])
    lines.append("## Upstream License Text Gaps (Honest Public Release Blockers)")
    lines.append("")
    lines.append(
        "No copyright holders or license texts were guessed or fabricated. The following upstream crates lack standalone "
        "full verbatim license text files at their locked commits and are recorded honestly as public-release blockers:"
    )
    lines.append("")
    lines.append("| Crate | Version | Declared SPDX | Status | Upstream Source | Detail |")
    lines.append("|---|---|---|---|---|---|")
    for g in gaps:
        lines.append(
            f"| `{g['name']}` | `{g['version']}` | `{g['spdx']}` | `{g['status']}` | {g['source_url']} | {g['note']} |"
        )
    lines.append("")

    # Embedded assets
    lines.append("## Embedded Assets (7 Assets in arm64 Release Binary)")
    lines.append("")
    lines.append("| Crate | Version | Asset Path | Kind | SHA-256 | License | Verbatim License File(s) |")
    lines.append("|---|---|---|---|---|---|---|")
    for a in inventory["embedded_assets"]:
        lic_links = ", ".join(f"`{lf['bundled_path']}`" for lf in a["license_files"])
        lines.append(
            f"| `{a['crate']}` | `{a['version']}` | `{a['asset_path']}` | `{a['asset_kind']}` | "
            f"`{a['sha256']}` | `{a['license_expression']}` | {lic_links} |"
        )
    lines.append("")

    # Rust toolchain / stdlib
    tc = inventory["rust_toolchain"]
    lines.append("## Rust Standard Library & Toolchain Notices")
    lines.append("")
    lines.append(f"- **Toolchain**: `{tc['rustc_version']}` (commit `{tc['rustc_commit_hash']}`, target `{tc['target']}`)")
    lines.append(f"- **Linked toolchain rlibs ({len(tc['linked_rlibs'])})**: " + ", ".join(f"`{r}`" for r in tc["linked_rlibs"]))
    lines.append(f"- **Primary stdlib copyright notice**: `{tc['copyright_library_file']['bundled_path']}` (SHA-256 `{tc['copyright_library_file']['sha256']}`)")
    lines.append(
        "- **Applicable sysroot license texts**: "
        + ", ".join(f"`{f['bundled_path']}`" for f in tc["sysroot_license_files"])
    )
    lines.append("")

    # 116 Normal Dependencies
    lines.append(f"## Normal Dependencies ({len(inventory['normal_dependencies'])} Locked Crates for `{TARGET_TRIPLE}`)")
    lines.append("")
    lines.append(f"- `Cargo.lock` normal-dependencies SHA-256 fingerprint: `{inventory['cargo_lock_normal_deps_sha256']}`")
    lines.append("")
    lines.append("| Crate | Version | Declared SPDX | Source | License Status | Verbatim License / Notice Files |")
    lines.append("|---|---|---|---|---|---|")
    for dep in inventory["normal_dependencies"]:
        if dep["license_files"]:
            lf_str = ", ".join(f"`{lf['bundled_path']}` ({lf['origin']})" for lf in dep["license_files"])
        else:
            lf_str = "_NONE (upstream missing; see gaps above)_"
        src = dep["repository"] or dep["crates_io_url"]
        lines.append(
            f"| `{dep['name']}` | `{dep['version']}` | `{dep['license']}` | {src} | `{dep['license_text_status']}` | {lf_str} |"
        )
    lines.append("")
    return "\n".join(lines)


def generate_third_party(
    repo_root: pathlib.Path,
    out_dir: pathlib.Path,
    fetch_upstream: bool,
) -> dict[str, Any]:
    lock_by_nv = load_cargo_lock(repo_root / "Cargo.lock")
    normal_nvs = resolve_normal_crates(repo_root)
    meta_by_nv = load_cargo_metadata(repo_root)

    # Index existing files in out_dir/licenses by sha256 so offline regeneration can reuse verbatim upstream files
    existing_by_sha: dict[str, bytes] = {}
    existing_inv_path = out_dir / "inventory.json"
    existing_upstream_cache: dict[tuple[str, str, str], bytes] = {}
    if existing_inv_path.is_file():
        old_inv = json.loads(existing_inv_path.read_text(encoding="utf-8"))
        for dep in old_inv.get("normal_dependencies", []):
            for lf in dep.get("license_files", []):
                p = out_dir / lf["bundled_path"]
                if p.is_file():
                    raw = p.read_bytes()
                    existing_by_sha[sha256_bytes(raw)] = raw
                    if lf.get("origin") == "upstream-vcs":
                        existing_upstream_cache[(dep["name"], dep["version"], lf["source_path"])] = raw

    # Deduplicated store: sha256 -> (bundled_rel_path, bytes)
    dedup_files: dict[str, tuple[str, bytes]] = {}

    def register_license_blob(raw: bytes, orig_filename: str) -> tuple[str, str]:
        h = sha256_bytes(raw)
        if h not in dedup_files:
            clean = sanitize_filename(pathlib.Path(orig_filename).name)
            rel = f"licenses/{h[:16]}-{clean}"
            dedup_files[h] = (rel, raw)
        return dedup_files[h][0], h

    normal_deps: list[dict[str, Any]] = []
    license_text_gaps: list[dict[str, Any]] = []
    upstream_download_cache: dict[tuple[str, str, str], bytes] = {}

    for name, ver in normal_nvs:
        if (name, ver) not in lock_by_nv:
            raise RuntimeError(f"Crate {name} {ver} missing from Cargo.lock")
        lock_pkg = lock_by_nv[(name, ver)]
        checksum = lock_pkg.get("checksum", "")
        if not checksum:
            raise RuntimeError(f"Crate {name} {ver} has no checksum in Cargo.lock")

        meta_pkg = meta_by_nv[(name, ver)]
        pkg_dir = pathlib.Path(meta_pkg["manifest_path"]).parent
        vcs_path = pkg_dir / ".cargo_vcs_info.json"
        vcs = json.loads(vcs_path.read_text(encoding="utf-8")) if vcs_path.is_file() else {}
        vcs_sha = vcs.get("git", {}).get("sha1", "")
        path_in_vcs = vcs.get("path_in_vcs", "")

        crate_lic_paths = find_crate_license_files(pkg_dir)
        lic_entries: list[dict[str, Any]] = []

        for f in crate_lic_paths:
            rel = f.relative_to(pkg_dir).as_posix()
            raw = f.read_bytes()
            bundled_rel, h = register_license_blob(raw, rel)
            lic_entries.append(
                {
                    "origin": "crate-archive",
                    "source_path": rel,
                    "bundled_path": bundled_rel,
                    "sha256": h,
                    "size_bytes": len(raw),
                }
            )

        upstream_spec = UPSTREAM_LICENSE_MAP.get((name, ver))
        if upstream_spec is not None:
            if vcs_sha and vcs_sha != upstream_spec["sha"]:
                raise RuntimeError(
                    f"VCS SHA mismatch for {name} {ver}: local={vcs_sha}, expected={upstream_spec['sha']}"
                )
            for up_file in upstream_spec["files"]:
                cache_key = (upstream_spec["repo"], upstream_spec["sha"], up_file)
                if cache_key in upstream_download_cache:
                    raw = upstream_download_cache[cache_key]
                elif (name, ver, up_file) in existing_upstream_cache:
                    raw = existing_upstream_cache[(name, ver, up_file)]
                    upstream_download_cache[cache_key] = raw
                elif fetch_upstream:
                    raw = fetch_github_raw(upstream_spec["repo"], upstream_spec["sha"], up_file)
                    upstream_download_cache[cache_key] = raw
                else:
                    raise RuntimeError(
                        f"Missing cached upstream license file {up_file} for {name} {ver}; run with --fetch-upstream"
                    )
                bundled_rel, h = register_license_blob(raw, up_file)
                lic_entries.append(
                    {
                        "origin": "upstream-vcs",
                        "source_path": up_file,
                        "source_url": f"https://github.com/{upstream_spec['repo']}/blob/{upstream_spec['sha']}/{up_file}",
                        "bundled_path": bundled_rel,
                        "sha256": h,
                        "size_bytes": len(raw),
                    }
                )
            status = upstream_spec["status"]
            if "gap_note" in upstream_spec:
                license_text_gaps.append(
                    {
                        "name": name,
                        "version": ver,
                        "spdx": meta_pkg.get("license") or "",
                        "status": status,
                        "source_url": f"https://github.com/{upstream_spec['repo']}/tree/{upstream_spec['sha']}",
                        "note": upstream_spec["gap_note"],
                    }
                )
        else:
            if not lic_entries:
                raise RuntimeError(
                    f"Crate {name} {ver} has no license text in .crate and no entry in UPSTREAM_LICENSE_MAP"
                )
            status = "crate-verbatim"

        repo_url = (meta_pkg.get("repository") or "").strip()
        if repo_url.startswith("http://github.com/"):
            repo_url = "https://" + repo_url[len("http://"):]

        normal_deps.append(
            {
                "name": name,
                "version": ver,
                "license": meta_pkg.get("license") or "",
                "repository": repo_url,
                "crates_io_url": f"https://crates.io/crates/{name}/{ver}",
                "cargo_lock_checksum": checksum,
                "vcs_sha1": vcs_sha,
                "path_in_vcs": path_in_vcs,
                "license_text_status": status,
                "license_files": lic_entries,
            }
        )

    dep_by_nv = {(d["name"], d["version"]): d for d in normal_deps}

    # Build embedded assets inventory
    embedded_assets: list[dict[str, Any]] = []
    for spec in EMBEDDED_ASSETS_SPEC:
        key = (spec["crate"], spec["version"])
        meta_pkg = meta_by_nv[key]
        dep_entry = dep_by_nv[key]
        pkg_dir = pathlib.Path(meta_pkg["manifest_path"]).parent
        asset_file = pkg_dir / spec["asset_path"]
        if not asset_file.is_file():
            raise RuntimeError(f"Embedded asset missing from crate cache: {key} {spec['asset_path']}")
        asset_bytes = asset_file.read_bytes()
        asset_sha = sha256_bytes(asset_bytes)

        matched_lics = [
            {
                "source_path": lf["source_path"],
                "bundled_path": lf["bundled_path"],
                "sha256": lf["sha256"],
            }
            for lf in dep_entry["license_files"]
            if lf["source_path"] in spec["license_source_files"]
        ]
        if len(matched_lics) != len(spec["license_source_files"]):
            raise RuntimeError(
                f"Embedded asset {spec['crate']} {spec['asset_path']} missing license mapping: "
                f"expected {spec['license_source_files']}, got {[m['source_path'] for m in matched_lics]}"
            )

        embedded_assets.append(
            {
                "crate": spec["crate"],
                "version": spec["version"],
                "asset_path": spec["asset_path"],
                "asset_kind": spec["asset_kind"],
                "size_bytes": len(asset_bytes),
                "sha256": asset_sha,
                "license_expression": spec["license_expression"],
                "license_files": matched_lics,
                "notes": spec["notes"],
            }
        )

    # Collect Rust toolchain / stdlib notices from sysroot
    rustc_info = get_rustc_info()
    sysroot = pathlib.Path(subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip())
    tc_files_to_write: dict[str, bytes] = {}

    copyright_lib_src = sysroot / "share" / "doc" / "rust" / "COPYRIGHT-library.html"
    if not copyright_lib_src.is_file():
        raise RuntimeError(f"Rust sysroot COPYRIGHT-library.html not found at {copyright_lib_src}")
    copyright_lib_bytes = copyright_lib_src.read_bytes()
    tc_files_to_write["toolchain/COPYRIGHT-library.html"] = copyright_lib_bytes

    sysroot_lic_entries: list[dict[str, Any]] = []
    for fname in RUST_SYSROOT_LICENSE_FILES:
        src = sysroot / "share" / "doc" / "rust" / "licenses" / fname
        if not src.is_file():
            raise RuntimeError(f"Rust sysroot license file not found: {src}")
        raw = src.read_bytes()
        rel = f"toolchain/licenses/{fname}"
        tc_files_to_write[rel] = raw
        sysroot_lic_entries.append(
            {
                "name": fname,
                "bundled_path": rel,
                "sha256": sha256_bytes(raw),
                "size_bytes": len(raw),
            }
        )

    rust_toolchain = {
        "rustc_version": rustc_info.get("version_line", ""),
        "rustc_release": rustc_info.get("release", ""),
        "rustc_commit_hash": rustc_info.get("commit-hash", ""),
        "target": TARGET_TRIPLE,
        "linked_rlibs": RUST_TOOLCHAIN_RLIBS,
        "copyright_library_file": {
            "bundled_path": "toolchain/COPYRIGHT-library.html",
            "sha256": sha256_bytes(copyright_lib_bytes),
            "size_bytes": len(copyright_lib_bytes),
        },
        "sysroot_license_files": sysroot_lic_entries,
        "notes": "Covers the Rust standard library and toolchain rlibs statically linked into the arm64 launcher binary; tracked separately from crates.io registry dependencies.",
    }

    # Assemble all content files (excluding inventory.json itself which records them)
    all_output_files: dict[str, bytes] = {}
    for _, (rel, raw) in sorted(dedup_files.items(), key=lambda item: item[1][0]):
        all_output_files[rel] = raw
    for rel, raw in sorted(tc_files_to_write.items()):
        all_output_files[rel] = raw

    inventory: dict[str, Any] = {
        "schema_version": 1,
        "scope": "MandroiPlayer macOS arm64 release launcher binary open-source dependencies, embedded assets, and Rust toolchain notices only.",
        "own_source_license": "MIT",
        "target_triple": TARGET_TRIPLE,
        "cargo_lock_normal_deps_sha256": compute_normal_deps_fingerprint(normal_deps),
        "summary": {
            "normal_dependencies_count": len(normal_deps),
            "embedded_assets_count": len(embedded_assets),
            "rust_toolchain_rlibs_count": len(RUST_TOOLCHAIN_RLIBS),
            "deduplicated_crate_license_files_count": len(dedup_files),
            "license_text_gaps_count": len(license_text_gaps),
        },
        "excluded_external_components": EXCLUDED_EXTERNAL_COMPONENTS,
        "license_text_gaps": license_text_gaps,
        "embedded_assets": embedded_assets,
        "rust_toolchain": rust_toolchain,
        "normal_dependencies": normal_deps,
        "files": {},
    }

    notices_md_bytes = render_notices_markdown(inventory).encode("utf-8")
    all_output_files["THIRD_PARTY_NOTICES.md"] = notices_md_bytes

    # Record every file's size & sha256 (all files except inventory.json itself)
    files_manifest: dict[str, dict[str, Any]] = {}
    for rel, raw in sorted(all_output_files.items()):
        priv_errs = check_no_private_paths(raw, rel)
        if priv_errs:
            raise RuntimeError("; ".join(priv_errs))
        files_manifest[rel] = {
            "size_bytes": len(raw),
            "sha256": sha256_bytes(raw),
        }
    inventory["files"] = files_manifest

    inventory_bytes = (json.dumps(inventory, indent=2, ensure_ascii=False) + "\n").encode("utf-8")
    priv_errs = check_no_private_paths(inventory_bytes, "inventory.json")
    if priv_errs:
        raise RuntimeError("; ".join(priv_errs))

    # Write cleanly into out_dir (remove stale files)
    if out_dir.exists():
        shutil.rmtree(out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    for rel, raw in sorted(all_output_files.items()):
        dest = out_dir / rel
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_bytes(raw)
    (out_dir / "inventory.json").write_bytes(inventory_bytes)

    return inventory


def check_third_party(repo_root: pathlib.Path, third_party_dir: pathlib.Path) -> list[str]:
    """100% offline verification of `third_party/` against `Cargo.lock` & local crate sources."""
    errors: list[str] = []
    inv_path = third_party_dir / "inventory.json"
    notices_path = third_party_dir / "THIRD_PARTY_NOTICES.md"

    if not inv_path.is_file():
        return [f"Missing third-party inventory: {inv_path}"]
    if not notices_path.is_file():
        errors.append(f"Missing third-party notices markdown: {notices_path}")

    raw_inv = inv_path.read_bytes()
    errors.extend(check_no_private_paths(raw_inv, "third_party/inventory.json"))
    try:
        inv = json.loads(raw_inv.decode("utf-8"))
    except Exception as exc:
        return [f"Failed to parse {inv_path}: {exc}"]

    if not isinstance(inv, dict):
        return ["third_party/inventory.json must be a JSON object"]

    # 1. Verify Cargo.lock normal dependencies match exactly (zero version/checksum drift)
    lock_by_nv = load_cargo_lock(repo_root / "Cargo.lock")
    normal_nvs = resolve_normal_crates(repo_root)
    meta_by_nv = load_cargo_metadata(repo_root)

    inv_deps = inv.get("normal_dependencies")
    if not isinstance(inv_deps, list):
        errors.append("inventory.json missing 'normal_dependencies' list")
        return errors

    inv_dep_by_nv = {(d.get("name"), d.get("version")): d for d in inv_deps if isinstance(d, dict)}
    expected_nvs = set(normal_nvs)
    actual_nvs = set(inv_dep_by_nv.keys())
    if expected_nvs != actual_nvs:
        missing = sorted(expected_nvs - actual_nvs)
        extra = sorted(actual_nvs - expected_nvs)
        errors.append(f"normal_dependencies set mismatch vs cargo tree: missing={missing[:10]}, extra={extra[:10]}")

    for name, ver in normal_nvs:
        dep = inv_dep_by_nv.get((name, ver))
        if dep is None:
            continue
        lock_pkg = lock_by_nv.get((name, ver))
        if lock_pkg is None:
            errors.append(f"Crate {name} {ver} missing from Cargo.lock")
            continue
        if dep.get("cargo_lock_checksum") != lock_pkg.get("checksum"):
            errors.append(
                f"Cargo.lock checksum drift for {name} {ver}: inventory={dep.get('cargo_lock_checksum')!r}, lock={lock_pkg.get('checksum')!r}"
            )
        meta_pkg = meta_by_nv.get((name, ver))
        if meta_pkg is not None:
            if (dep.get("license") or "") != (meta_pkg.get("license") or ""):
                errors.append(
                    f"SPDX license mismatch for {name} {ver}: inventory={dep.get('license')!r}, metadata={meta_pkg.get('license')!r}"
                )
            # Verify local crate license files match bundled files byte-for-byte
            pkg_dir = pathlib.Path(meta_pkg["manifest_path"]).parent
            if pkg_dir.is_dir():
                crate_lics = find_crate_license_files(pkg_dir)
                recorded_crate_lics = {
                    lf["source_path"]: lf
                    for lf in dep.get("license_files", [])
                    if lf.get("origin") == "crate-archive"
                }
                for f in crate_lics:
                    rel = f.relative_to(pkg_dir).as_posix()
                    rec = recorded_crate_lics.get(rel)
                    if rec is None:
                        errors.append(f"Crate {name} {ver} local license file not recorded: {rel}")
                    else:
                        bundled = third_party_dir / rec["bundled_path"]
                        if not bundled.is_file():
                            errors.append(f"Missing bundled license file for {name} {ver}: {rec['bundled_path']}")
                        elif sha256_file(bundled) != sha256_file(f):
                            errors.append(f"Bundled license file differs from crate archive for {name} {ver}: {rel}")

    recomputed_fp = compute_normal_deps_fingerprint(inv_deps)
    if inv.get("cargo_lock_normal_deps_sha256") != recomputed_fp:
        errors.append(
            f"cargo_lock_normal_deps_sha256 mismatch: recorded={inv.get('cargo_lock_normal_deps_sha256')!r}, recomputed={recomputed_fp!r}"
        )

    # 2. Verify all 7 embedded assets exist, match crate source SHA-256, and reference valid license files
    assets = inv.get("embedded_assets")
    if not isinstance(assets, list):
        errors.append("inventory.json missing 'embedded_assets' list")
    else:
        asset_by_key = {(a.get("crate"), a.get("asset_path")): a for a in assets if isinstance(a, dict)}
        for spec in EMBEDDED_ASSETS_SPEC:
            key = (spec["crate"], spec["asset_path"])
            a = asset_by_key.get(key)
            if a is None:
                errors.append(f"Missing required embedded asset in inventory.json: {key}")
                continue
            meta_pkg = meta_by_nv.get((spec["crate"], spec["version"]))
            if meta_pkg is not None:
                src_file = pathlib.Path(meta_pkg["manifest_path"]).parent / spec["asset_path"]
                if src_file.is_file() and sha256_file(src_file) != a.get("sha256"):
                    errors.append(f"Embedded asset SHA-256 mismatch for {key}")
            for lf in a.get("license_files", []):
                bp = third_party_dir / lf["bundled_path"]
                if not bp.is_file():
                    errors.append(f"Missing license file for embedded asset {key}: {lf['bundled_path']}")
                elif sha256_file(bp) != lf.get("sha256"):
                    errors.append(f"License SHA-256 mismatch for embedded asset {key}: {lf['bundled_path']}")

    # 3. Verify Rust toolchain notices
    tc = inv.get("rust_toolchain")
    if not isinstance(tc, dict):
        errors.append("inventory.json missing 'rust_toolchain' object")
    else:
        if tc.get("linked_rlibs") != RUST_TOOLCHAIN_RLIBS:
            errors.append(f"rust_toolchain.linked_rlibs mismatch: {tc.get('linked_rlibs')!r}")
        clib = tc.get("copyright_library_file", {})
        clib_path = third_party_dir / str(clib.get("bundled_path", ""))
        if not clib_path.is_file():
            errors.append(f"Missing Rust toolchain COPYRIGHT-library file: {clib_path}")
        elif sha256_file(clib_path) != clib.get("sha256"):
            errors.append("Rust toolchain COPYRIGHT-library.html SHA-256 mismatch")
        slics = tc.get("sysroot_license_files", [])
        if len(slics) < len(RUST_SYSROOT_LICENSE_FILES):
            errors.append("rust_toolchain.sysroot_license_files incomplete")
        for sl in slics:
            p = third_party_dir / str(sl.get("bundled_path", ""))
            if not p.is_file():
                errors.append(f"Missing Rust sysroot license file: {p}")
            elif sha256_file(p) != sl.get("sha256"):
                errors.append(f"Rust sysroot license SHA-256 mismatch: {sl.get('bundled_path')}")

    # 4. Verify all files under third_party/ match inventory["files"] exactly (no missing, extra, or tampered files)
    files_map = inv.get("files")
    if not isinstance(files_map, dict) or not files_map:
        errors.append("inventory.json missing non-empty 'files' map")
    else:
        actual_rels = {
            f.relative_to(third_party_dir).as_posix()
            for f in third_party_dir.rglob("*")
            if f.is_file() and f.relative_to(third_party_dir).as_posix() != "inventory.json"
        }
        expected_rels = set(files_map.keys())
        if actual_rels != expected_rels:
            errors.append(
                f"third_party/ file set mismatch: missing={sorted(expected_rels - actual_rels)[:10]}, "
                f"extra={sorted(actual_rels - expected_rels)[:10]}"
            )
        for rel, meta_f in sorted(files_map.items()):
            p = third_party_dir / rel
            if not p.is_file():
                continue
            raw = p.read_bytes()
            errors.extend(check_no_private_paths(raw, f"third_party/{rel}"))
            if len(raw) != meta_f.get("size_bytes"):
                errors.append(f"File size mismatch for third_party/{rel}: actual={len(raw)}, expected={meta_f.get('size_bytes')}")
            if sha256_bytes(raw) != meta_f.get("sha256"):
                errors.append(f"File SHA-256 mismatch for third_party/{rel}")

    # 5. Verify THIRD_PARTY_NOTICES.md matches deterministic rendering
    if notices_path.is_file():
        expected_md = render_notices_markdown(inv).encode("utf-8")
        if notices_path.read_bytes() != expected_md:
            errors.append("third_party/THIRD_PARTY_NOTICES.md is out of sync with inventory.json; re-run --generate")

    return errors


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="Generate or offline-verify MandroiPlayer third-party OSS notices.")
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--generate", action="store_true", help="Generate third_party/ inventory and verbatim license texts.")
    mode.add_argument("--check", action="store_true", help="Offline verify third_party/ matches Cargo.lock and crate texts.")
    parser.add_argument(
        "--fetch-upstream",
        action="store_true",
        help="With --generate, download verbatim upstream license texts at exact locked VCS SHAs when not cached.",
    )
    parser.add_argument(
        "--out-dir",
        type=pathlib.Path,
        default=DEFAULT_THIRD_PARTY_DIR,
        help="Output directory (default: third_party/)",
    )
    args = parser.parse_args(argv)

    if args.generate:
        inv = generate_third_party(REPO_ROOT, args.out_dir, fetch_upstream=args.fetch_upstream)
        s = inv["summary"]
        print(
            f"GENERATED: {args.out_dir} "
            f"(normal_deps={s['normal_dependencies_count']}, "
            f"embedded_assets={s['embedded_assets_count']}, "
            f"toolchain_rlibs={s['rust_toolchain_rlibs_count']}, "
            f"dedup_license_files={s['deduplicated_crate_license_files_count']}, "
            f"gaps={s['license_text_gaps_count']}, "
            f"fingerprint={inv['cargo_lock_normal_deps_sha256']})"
        )
        return 0

    errs = check_third_party(REPO_ROOT, args.out_dir)
    if errs:
        for e in errs:
            print(f"FAIL: {e}")
        return 1
    inv = json.loads((args.out_dir / "inventory.json").read_text(encoding="utf-8"))
    s = inv["summary"]
    print(
        f"PASS: Offline third-party notices check passed "
        f"(normal_deps={s['normal_dependencies_count']}, "
        f"embedded_assets={s['embedded_assets_count']}, "
        f"toolchain_rlibs={s['rust_toolchain_rlibs_count']}, "
        f"total_files={len(inv['files']) + 1}, "
        f"gaps={s['license_text_gaps_count']}, "
        f"fingerprint={inv['cargo_lock_normal_deps_sha256']})."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
