#!/usr/bin/env python3
"""Reproducible generator, offline verifier, and self-test suite for MandroiPlayer third-party OSS notices.

Scope (arm64 macOS release build of the MandroiPlayer launcher binary only):
  - Conservative baseline: all 116 normal non-proc-macro dependencies resolved for
    `aarch64-apple-darwin` from `Cargo.lock` + `cargo tree` + `cargo metadata`.
  - All 7 embedded assets compiled/included in normal dependencies (4 fonts in
    `epaint_default_fonts`, `eframe` icon PNG, and 2 `egui_glow` GLSL shaders).
  - Rust standard library / toolchain notices (`COPYRIGHT-library.html` and
    applicable sysroot license texts for the 10 statically linked toolchain rlibs).
  - Independent authoritative pinned upstream source manifest
    (`scripts/third_party_pinned_sources.json`), which is NEVER modified by `--generate`.

Explicitly EXCLUDED:
  - External local developer Android SDK (`adb`, `emulator`), Android ARM64 system images,
    Google Play Store, Google Play Services (GMS), and host macOS system fonts.

Offline reconstruction prerequisites:
  - Local Cargo registry cache containing the locked `Cargo.lock` crates
    (running `--generate` or `--check` with an empty `CARGO_HOME` will fail offline).
  - Local `rustc` toolchain with `share/doc/rust/COPYRIGHT-library.html` and `licenses/`.
  - Cached verbatim upstream files matching `scripts/third_party_pinned_sources.json`
    (or pass `--generate --fetch-upstream` with network access to download and verify
    each file against its pinned SHA-256).

Modes:
  --generate [--fetch-upstream]   Rebuild `third_party/` deterministically, verifying
                                  every cached or fetched upstream file against its
                                  independent pinned SHA-256.
  --check                         100% offline authoritative verification against
                                  `Cargo.lock`, `cargo tree`, `cargo metadata`,
                                  `scripts/third_party_pinned_sources.json`, and
                                  actual `rustc -vV` / sysroot.
  --test                          Run isolated positive & negative self-tests in a
                                  temporary directory (never modifies `third_party/`).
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
import tempfile
import tomllib
import unittest
import urllib.request
from typing import Any

REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent
DEFAULT_THIRD_PARTY_DIR = REPO_ROOT / "third_party"
DEFAULT_PINNED_SOURCES = REPO_ROOT / "scripts" / "third_party_pinned_sources.json"
DEFAULT_CARGO_LOCK = REPO_ROOT / "Cargo.lock"
TARGET_TRIPLE = "aarch64-apple-darwin"
ROOT_PACKAGE_NAME = "orbit"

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


def load_pinned_sources(path: pathlib.Path = DEFAULT_PINNED_SOURCES) -> dict[str, Any]:
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, dict):
        raise ValueError(f"Pinned sources manifest must be a JSON object: {path}")
    return data


def choose_license_option(declared_spdx: str) -> str:
    """Explicitly record the chosen license option for OR expressions while preserving AND obligations.

    Does NOT alter or hide the original declared SPDX expression (`license` field preserves it verbatim).
    """
    expr = declared_spdx.strip()
    if not expr:
        return ""
    if expr == "(MIT OR Apache-2.0) AND OFL-1.1 AND Ubuntu-font-1.0":
        return "MIT AND OFL-1.1 AND Ubuntu-font-1.0"
    if " AND " in expr:
        return expr
    # Normalize slash separators used by older crates (e.g. "MIT/Apache-2.0", "MIT / Apache-2.0")
    if " OR " in expr:
        opts = [o.strip() for o in expr.split(" OR ") if o.strip()]
    elif "/" in expr:
        opts = [o.strip() for o in expr.split("/") if o.strip()]
    else:
        return expr
    for pref in ("MIT", "Apache-2.0", "Zlib", "ISC", "BSD-2-Clause", "BSD-3-Clause", "0BSD", "Unlicense"):
        if pref in opts:
            return pref
    return opts[0]


def compute_normal_deps_fingerprint(normal_deps: list[dict[str, Any]]) -> str:
    """Canonical SHA-256 over sorted (name, version, checksum) tuples of all normal deps."""
    lines = [
        f"{d['name']}=={d['version']}=={d['cargo_lock_checksum']}"
        for d in sorted(normal_deps, key=lambda x: (str(x.get("name", "")), str(x.get("version", ""))))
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


def get_rustc_sysroot() -> pathlib.Path:
    return pathlib.Path(subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip())


def build_pinned_indexes(pinned: dict[str, Any]) -> tuple[
    dict[tuple[str, str, str], dict[str, Any]],
    dict[tuple[str, str], dict[str, Any]],
]:
    up_files_by_key: dict[tuple[str, str, str], dict[str, Any]] = {}
    for uf in pinned.get("upstream_files", []):
        up_files_by_key[(uf["repo"], uf["commit"], uf["path"])] = uf
    up_crates_by_nv: dict[tuple[str, str], dict[str, Any]] = {}
    for uc in pinned.get("upstream_crates", []):
        up_crates_by_nv[(uc["name"], uc["version"])] = uc
    return up_files_by_key, up_crates_by_nv


def expected_license_text_gaps(
    pinned: dict[str, Any],
    dep_spdx_by_nv: dict[tuple[str, str], str],
) -> list[dict[str, str]]:
    gaps: list[dict[str, str]] = []
    for uc in sorted(pinned.get("upstream_crates", []), key=lambda x: (x["name"], x["version"])):
        if "gap_note" not in uc:
            continue
        nv = (uc["name"], uc["version"])
        spdx = dep_spdx_by_nv.get(nv, "")
        gaps.append(
            {
                "name": uc["name"],
                "version": uc["version"],
                "spdx": spdx,
                "chosen_license": choose_license_option(spdx),
                "status": uc["status"],
                "source_url": f"https://github.com/{uc['repo']}/tree/{uc['commit']}",
                "note": uc["gap_note"],
            }
        )
    return gaps


def render_notices_markdown(inventory: dict[str, Any]) -> str:
    lines: list[str] = []
    lines.append("# Third-Party Open-Source Notices (MandroiPlayer Launcher)")
    lines.append("")
    lines.append("## Scope, Terminology, Offline Prerequisites, and Exclusions")
    lines.append("")
    lines.append(
        "- **Own source code**: MandroiPlayer original source code is licensed under the **MIT License** "
        "(see repository root `LICENSE` and `MandroiPlayer.app/Contents/Resources/LICENSE`)."
    )
    lines.append(
        "- **Covered here**: All third-party Rust normal dependencies resolved for the `aarch64-apple-darwin` release binary "
        f"({inventory['summary']['normal_dependencies_count']} locked crates), all {inventory['summary']['embedded_assets_count']} embedded assets "
        "(4 fonts, 1 `eframe` icon PNG, 2 `egui_glow` GLSL shaders), and the Rust standard library / toolchain notices."
    )
    lines.append(
        "- **Terminology distinction**:"
    )
    lines.append(
        "  - **Declared SPDX vs. Chosen license**: Every crate retains its original `Cargo.toml` SPDX expression (`OR` / `AND`) verbatim, alongside the explicit chosen option recorded for `OR` expressions."
    )
    lines.append(
        "  - **Verbatim license (`verbatim-license`)**: Exact full license text copied byte-for-byte from the verified `.crate` archive or pinned upstream VCS commit."
    )
    lines.append(
        "  - **Upstream authors (`upstream-authors`)**: Exact upstream `AUTHORS` file from the pinned VCS commit (e.g. AccessKit `AUTHORS` paired with AccessKit's license files and source copyright headers)."
    )
    lines.append(
        "  - **Upstream summary (`upstream-summary`)**: Exact upstream `LICENSE.md` summary file from the pinned VCS commit (e.g. newer `madsmtm/objc2` commits); NOT treated as a standalone full license text and explicitly tracked as a gap."
    )
    lines.append(
        "  - **Generic template (`generic-template`)**: Standard SPDX template text without upstream copyright lines — **NOT** fabricated or substituted for missing upstream verbatim texts."
    )
    lines.append(
        "- **Offline reconstruction prerequisites**: Running `python3 scripts/generate_third_party_notices.py --check` or `--generate` offline requires (1) a populated local Cargo registry cache (`CARGO_HOME`) containing the crates locked in `Cargo.lock`, (2) the local `rustc` sysroot (`share/doc/rust/COPYRIGHT-library.html` and `licenses/`), and (3) cached verbatim upstream files matching `scripts/third_party_pinned_sources.json` (or `--generate --fetch-upstream` with network access). Running with an empty `CARGO_HOME` fails offline as expected."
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
        "No copyright holders or license texts were guessed, fabricated, or borrowed from other commits; `Cargo.toml` `authors` are not assumed to be copyright holders. "
        "The following locked upstream crates lack standalone full verbatim license text files and are recorded honestly as public-release blockers:"
    )
    lines.append("")
    lines.append("| Crate | Version | Declared SPDX | Chosen Option | Status | Upstream Source | Detail |")
    lines.append("|---|---|---|---|---|---|---|")
    for g in gaps:
        lines.append(
            f"| `{g['name']}` | `{g['version']}` | `{g['spdx']}` | `{g.get('chosen_license', '')}` | `{g['status']}` | {g['source_url']} | {g['note']} |"
        )
    lines.append("")

    # Embedded assets
    lines.append("## Embedded Assets (7 Assets in arm64 Release Binary)")
    lines.append("")
    lines.append("| Crate | Version | Asset Path | Kind | SHA-256 | Declared License | Chosen Option | Embedded Copyright Notice | Verbatim License File(s) |")
    lines.append("|---|---|---|---|---|---|---|---|---|")
    for a in inventory["embedded_assets"]:
        lic_links = ", ".join(f"`{lf['bundled_path']}`" for lf in a["license_files"])
        emb_copy = a.get("embedded_copyright_notice", "—")
        lines.append(
            f"| `{a['crate']}` | `{a['version']}` | `{a['asset_path']}` | `{a['asset_kind']}` | "
            f"`{a['sha256']}` | `{a['license_expression']}` | `{a.get('chosen_license', '')}` | {emb_copy} | {lic_links} |"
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
    lines.append("| Crate | Version | Declared SPDX | Chosen Option | Source | License Status | Verbatim License / Notice Files |")
    lines.append("|---|---|---|---|---|---|---|")
    for dep in inventory["normal_dependencies"]:
        if dep["license_files"]:
            lf_str = ", ".join(
                f"`{lf['bundled_path']}` ({lf['origin']}, {lf.get('file_role', 'verbatim-license')})"
                for lf in dep["license_files"]
            )
        else:
            lf_str = "_NONE (upstream missing at locked commit; see gaps above)_"
        if dep.get("source_copyright_notice"):
            lf_str += f"; source notice: {dep['source_copyright_notice']}"
        src = dep["repository"] or dep["crates_io_url"]
        lines.append(
            f"| `{dep['name']}` | `{dep['version']}` | `{dep['license']}` | `{dep.get('chosen_license', '')}` | "
            f"{src} | `{dep['license_text_status']}` | {lf_str} |"
        )
    lines.append("")
    return "\n".join(lines)


def _load_verified_upstream_blob(
    uf: dict[str, Any],
    out_dir: pathlib.Path,
    repo_third_party_dir: pathlib.Path,
    fetch_upstream: bool,
    download_cache: dict[tuple[str, str, str], bytes],
) -> bytes:
    """Strictly verify cached or downloaded upstream bytes against the independent pinned SHA-256.

    NEVER re-certifies a corrupted cache file! If an expected cached path exists in `out_dir/licenses/`
    with mismatched bytes, immediately fails with an explicit corruption error.
    """
    cache_key = (uf["repo"], uf["commit"], uf["path"])
    if cache_key in download_cache:
        return download_cache[cache_key]

    pinned_sha = uf["sha256"]
    pinned_size = uf["size_bytes"]
    clean = sanitize_filename(pathlib.Path(uf["path"]).name)
    expected_rel = f"licenses/{pinned_sha[:16]}-{clean}"

    # Step 1: If the exact expected file path exists in out_dir, it MUST match pinned_sha byte-for-byte!
    candidate_in_out = out_dir / expected_rel
    if candidate_in_out.is_file():
        raw = candidate_in_out.read_bytes()
        actual_sha = sha256_bytes(raw)
        if actual_sha != pinned_sha or len(raw) != pinned_size:
            raise RuntimeError(
                f"Corrupted cached upstream file {candidate_in_out}: "
                f"expected sha256={pinned_sha} ({pinned_size} bytes), got sha256={actual_sha} ({len(raw)} bytes)"
            )
        download_cache[cache_key] = raw
        return raw

    # Step 2: Check if out_dir/inventory.json points to a corrupted cache file for this upstream entry!
    inv_in_out = out_dir / "inventory.json"
    if inv_in_out.is_file():
        try:
            old_inv = json.loads(inv_in_out.read_text(encoding="utf-8"))
        except Exception:
            old_inv = {}
        for dep in old_inv.get("normal_dependencies", []):
            for lf in dep.get("license_files", []):
                if lf.get("origin") == "upstream-vcs" and lf.get("source_url") == uf["url"]:
                    bp = out_dir / str(lf.get("bundled_path", ""))
                    if bp.is_file():
                        raw = bp.read_bytes()
                        actual_sha = sha256_bytes(raw)
                        if actual_sha != pinned_sha or len(raw) != pinned_size:
                            raise RuntimeError(
                                f"Corrupted cached upstream file {bp} referenced by {inv_in_out}: "
                                f"expected sha256={pinned_sha} ({pinned_size} bytes), got sha256={actual_sha} ({len(raw)} bytes)"
                            )
                        download_cache[cache_key] = raw
                        return raw

    # Step 3: If out_dir is a fresh output directory (e.g., regen copy) and repo third_party/ has a verified blob,
    # reuse it ONLY if its SHA-256 matches pinned_sha!
    if out_dir.resolve() != repo_third_party_dir.resolve():
        candidate_in_repo = repo_third_party_dir / expected_rel
        if candidate_in_repo.is_file():
            raw = candidate_in_repo.read_bytes()
            if sha256_bytes(raw) == pinned_sha and len(raw) == pinned_size:
                download_cache[cache_key] = raw
                return raw

    # Step 4: Fetch from pinned GitHub raw URL if --fetch-upstream is set, and strictly verify SHA-256
    if fetch_upstream:
        raw = fetch_github_raw(uf["repo"], uf["commit"], uf["path"])
        actual_sha = sha256_bytes(raw)
        if actual_sha != pinned_sha or len(raw) != pinned_size:
            raise RuntimeError(
                f"Downloaded upstream file {uf['url']} failed pinned SHA-256 check: "
                f"expected sha256={pinned_sha} ({pinned_size} bytes), got sha256={actual_sha} ({len(raw)} bytes)"
            )
        download_cache[cache_key] = raw
        return raw

    raise RuntimeError(
        f"Missing verified cached upstream file {expected_rel} for {uf['url']} "
        f"(pinned sha256={pinned_sha}); run with --fetch-upstream"
    )


def generate_third_party(
    repo_root: pathlib.Path,
    out_dir: pathlib.Path,
    fetch_upstream: bool,
    pinned_sources_path: pathlib.Path = DEFAULT_PINNED_SOURCES,
    cargo_lock_path: pathlib.Path = DEFAULT_CARGO_LOCK,
) -> dict[str, Any]:
    pinned = load_pinned_sources(pinned_sources_path)
    up_files_by_key, up_crates_by_nv = build_pinned_indexes(pinned)

    lock_by_nv = load_cargo_lock(cargo_lock_path)
    normal_nvs = resolve_normal_crates(repo_root)
    meta_by_nv = load_cargo_metadata(repo_root)

    dedup_files: dict[str, tuple[str, bytes]] = {}

    def register_license_blob(raw: bytes, orig_filename: str) -> tuple[str, str]:
        h = sha256_bytes(raw)
        if h not in dedup_files:
            clean = sanitize_filename(pathlib.Path(orig_filename).name)
            rel = f"licenses/{h[:16]}-{clean}"
            dedup_files[h] = (rel, raw)
        return dedup_files[h][0], h

    normal_deps: list[dict[str, Any]] = []
    dep_spdx_by_nv: dict[tuple[str, str], str] = {}
    upstream_download_cache: dict[tuple[str, str, str], bytes] = {}
    repo_tp_dir = repo_root / "third_party"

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
                    "file_role": "verbatim-license",
                    "source_path": rel,
                    "bundled_path": bundled_rel,
                    "sha256": h,
                    "size_bytes": len(raw),
                }
            )

        upstream_spec = up_crates_by_nv.get((name, ver))
        if upstream_spec is not None:
            if vcs_sha != upstream_spec["commit"]:
                raise RuntimeError(
                    f"VCS SHA mismatch for {name} {ver}: local={vcs_sha!r}, pinned={upstream_spec['commit']!r}"
                )
            for up_file in upstream_spec["files"]:
                uf_key = (upstream_spec["repo"], upstream_spec["commit"], up_file)
                if uf_key not in up_files_by_key:
                    raise RuntimeError(f"Pinned upstream file spec missing for {uf_key}")
                uf = up_files_by_key[uf_key]
                raw = _load_verified_upstream_blob(
                    uf=uf,
                    out_dir=out_dir,
                    repo_third_party_dir=repo_tp_dir,
                    fetch_upstream=fetch_upstream,
                    download_cache=upstream_download_cache,
                )
                bundled_rel, h = register_license_blob(raw, up_file)
                lic_entries.append(
                    {
                        "origin": "upstream-vcs",
                        "file_role": uf["file_role"],
                        "source_path": up_file,
                        "source_url": uf["url"],
                        "bundled_path": bundled_rel,
                        "sha256": h,
                        "size_bytes": len(raw),
                    }
                )
            status = upstream_spec["status"]
        else:
            if not lic_entries:
                raise RuntimeError(
                    f"Crate {name} {ver} has no license text in .crate and no entry in {pinned_sources_path}"
                )
            status = "crate-verbatim"

        repo_url = (meta_pkg.get("repository") or "").strip()
        if repo_url.startswith("http://github.com/"):
            repo_url = "https://" + repo_url[len("http://"):]

        declared_spdx = meta_pkg.get("license") or ""
        dep_spdx_by_nv[(name, ver)] = declared_spdx

        dep_record: dict[str, Any] = {
            "name": name,
            "version": ver,
            "license": declared_spdx,
            "chosen_license": choose_license_option(declared_spdx),
            "repository": repo_url,
            "crates_io_url": f"https://crates.io/crates/{name}/{ver}",
            "cargo_lock_checksum": checksum,
            "vcs_sha1": vcs_sha,
            "path_in_vcs": path_in_vcs,
            "license_text_status": status,
            "license_files": lic_entries,
        }
        if upstream_spec and upstream_spec.get("source_copyright_notice"):
            dep_record["source_copyright_notice"] = upstream_spec["source_copyright_notice"]
        normal_deps.append(dep_record)

    dep_by_nv = {(d["name"], d["version"]): d for d in normal_deps}
    license_text_gaps = expected_license_text_gaps(pinned, dep_spdx_by_nv)

    # Build embedded assets inventory strictly verified against pinned spec + Cargo.lock + crate files
    embedded_assets: list[dict[str, Any]] = []
    for spec in pinned["embedded_assets"]:
        key = (spec["crate"], spec["version"])
        if key not in dep_by_nv or key not in lock_by_nv:
            raise RuntimeError(f"Embedded asset crate {key} not present in locked normal dependencies")
        meta_pkg = meta_by_nv[key]
        dep_entry = dep_by_nv[key]
        pkg_dir = pathlib.Path(meta_pkg["manifest_path"]).parent
        asset_file = pkg_dir / spec["asset_path"]
        if not asset_file.is_file():
            raise RuntimeError(f"Embedded asset missing from crate cache: {key} {spec['asset_path']}")
        asset_bytes = asset_file.read_bytes()
        asset_sha = sha256_bytes(asset_bytes)
        if asset_sha != spec["sha256"] or len(asset_bytes) != spec["size_bytes"]:
            raise RuntimeError(
                f"Embedded asset {key} {spec['asset_path']} mismatch vs pinned spec: "
                f"actual={asset_sha} ({len(asset_bytes)}), pinned={spec['sha256']} ({spec['size_bytes']})"
            )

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

        asset_record: dict[str, Any] = {
            "crate": spec["crate"],
            "version": spec["version"],
            "asset_path": spec["asset_path"],
            "asset_kind": spec["asset_kind"],
            "size_bytes": len(asset_bytes),
            "sha256": asset_sha,
            "license_expression": spec["license_expression"],
            "chosen_license": spec["chosen_license"],
            "license_files": matched_lics,
            "notes": spec["notes"],
        }
        if spec.get("embedded_copyright_notice"):
            asset_record["embedded_copyright_notice"] = spec["embedded_copyright_notice"]
        embedded_assets.append(asset_record)

    # Collect Rust toolchain / stdlib notices from sysroot
    rustc_info = get_rustc_info()
    sysroot = get_rustc_sysroot()
    tc_files_to_write: dict[str, bytes] = {}

    copyright_lib_src = sysroot / "share" / "doc" / "rust" / "COPYRIGHT-library.html"
    if not copyright_lib_src.is_file():
        raise RuntimeError(f"Rust sysroot COPYRIGHT-library.html not found at {copyright_lib_src}")
    copyright_lib_bytes = copyright_lib_src.read_bytes()
    tc_files_to_write["toolchain/COPYRIGHT-library.html"] = copyright_lib_bytes

    sysroot_lic_entries: list[dict[str, Any]] = []
    for fname in pinned["rust_sysroot_license_files"]:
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
        "linked_rlibs": list(pinned["rust_toolchain_rlibs"]),
        "copyright_library_file": {
            "bundled_path": "toolchain/COPYRIGHT-library.html",
            "sha256": sha256_bytes(copyright_lib_bytes),
            "size_bytes": len(copyright_lib_bytes),
        },
        "sysroot_license_files": sysroot_lic_entries,
        "notes": "Covers the Rust standard library and toolchain rlibs statically linked into the arm64 launcher binary; tracked separately from crates.io registry dependencies.",
    }

    all_output_files: dict[str, bytes] = {}
    for _, (rel, raw) in sorted(dedup_files.items(), key=lambda item: item[1][0]):
        all_output_files[rel] = raw
    for rel, raw in sorted(tc_files_to_write.items()):
        all_output_files[rel] = raw

    inventory: dict[str, Any] = {
        "schema_version": 2,
        "scope": "MandroiPlayer macOS arm64 release launcher binary open-source dependencies, embedded assets, and Rust toolchain notices only.",
        "own_source_license": "MIT",
        "target_triple": TARGET_TRIPLE,
        "pinned_sources_manifest": "scripts/third_party_pinned_sources.json",
        "license_role_definitions": pinned["license_role_definitions"],
        "cargo_lock_normal_deps_sha256": compute_normal_deps_fingerprint(normal_deps),
        "summary": {
            "normal_dependencies_count": len(normal_deps),
            "embedded_assets_count": len(embedded_assets),
            "rust_toolchain_rlibs_count": len(pinned["rust_toolchain_rlibs"]),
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

    if out_dir.exists():
        shutil.rmtree(out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    for rel, raw in sorted(all_output_files.items()):
        dest = out_dir / rel
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_bytes(raw)
    (out_dir / "inventory.json").write_bytes(inventory_bytes)

    return inventory


def verify_third_party_directory(
    third_party_dir: pathlib.Path,
    repo_root: pathlib.Path = REPO_ROOT,
    cargo_lock_path: pathlib.Path = DEFAULT_CARGO_LOCK,
    pinned_sources_path: pathlib.Path = DEFAULT_PINNED_SOURCES,
    verify_cargo_tree: bool = True,
    verify_rustc_live: bool = True,
) -> list[str]:
    """Shared authoritative offline verifier used by BOTH `generate_third_party_notices.py --check`
    AND `scripts/verify_dmg_bundle.py` Phase 1.

    Re-derives authoritative expectations from unforgeable inputs (`Cargo.lock`,
    `scripts/third_party_pinned_sources.json`, `rustc -vV`/sysroot, and optionally
    `cargo tree`/`cargo metadata`) so synchronized tampering of `inventory.json`,
    `THIRD_PARTY_NOTICES.md`, `files` hashes, and manifest can NEVER bypass validation.
    """
    errors: list[str] = []
    inv_path = third_party_dir / "inventory.json"
    notices_path = third_party_dir / "THIRD_PARTY_NOTICES.md"

    if not pinned_sources_path.is_file():
        return [f"Missing authoritative pinned sources manifest: {pinned_sources_path}"]
    try:
        pinned = load_pinned_sources(pinned_sources_path)
    except Exception as exc:
        return [f"Failed to parse pinned sources manifest {pinned_sources_path}: {exc}"]
    up_files_by_key, up_crates_by_nv = build_pinned_indexes(pinned)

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

    # Independently verify top-level target_triple against authoritative TARGET_TRIPLE
    if inv.get("target_triple") != TARGET_TRIPLE:
        errors.append(
            f"inventory.json field 'target_triple' mismatch: got {inv.get('target_triple')!r}, expected {TARGET_TRIPLE!r}"
        )

    # 1. Load Cargo.lock (mandatory) and optionally cargo tree + cargo metadata
    if not cargo_lock_path.is_file():
        return [f"Cargo.lock missing for authoritative reconciliation: {cargo_lock_path}"]
    try:
        lock_by_nv = load_cargo_lock(cargo_lock_path)
    except Exception as exc:
        return [f"Failed to parse Cargo.lock at {cargo_lock_path}: {exc}"]

    normal_nvs: list[tuple[str, str]] | None = None
    meta_by_nv: dict[tuple[str, str], dict[str, Any]] | None = None
    if verify_cargo_tree:
        try:
            normal_nvs = resolve_normal_crates(repo_root)
            meta_by_nv = load_cargo_metadata(repo_root)
        except Exception as exc:
            errors.append(f"Failed to query local Cargo tree/metadata offline: {exc}")

    # 2. Verify normal_dependencies list (no duplicates, Cargo.lock match, pinned upstream match, local crate match)
    inv_deps = inv.get("normal_dependencies")
    if not isinstance(inv_deps, list) or len(inv_deps) == 0:
        errors.append("inventory.json missing non-empty 'normal_dependencies' list")
        return errors

    inv_dep_by_nv: dict[tuple[str, str], dict[str, Any]] = {}
    for dep in inv_deps:
        if not isinstance(dep, dict):
            errors.append("Non-object entry in inventory.json normal_dependencies")
            continue
        nv = (str(dep.get("name", "")), str(dep.get("version", "")))
        if nv in inv_dep_by_nv:
            errors.append(f"Duplicate crate entry in normal_dependencies: {nv}")
        inv_dep_by_nv[nv] = dep

    if normal_nvs is not None:
        expected_nvs = set(normal_nvs)
        actual_nvs = set(inv_dep_by_nv.keys())
        if expected_nvs != actual_nvs:
            errors.append(
                f"normal_dependencies set mismatch vs cargo tree: "
                f"missing={sorted(expected_nvs - actual_nvs)[:10]}, extra={sorted(actual_nvs - expected_nvs)[:10]}"
            )

    # Every pinned upstream crate MUST exist in inventory normal_dependencies
    for pinned_nv in sorted(up_crates_by_nv.keys()):
        if pinned_nv not in inv_dep_by_nv:
            errors.append(f"Pinned upstream crate missing from inventory normal_dependencies: {pinned_nv}")

    dep_spdx_by_nv: dict[tuple[str, str], str] = {}
    unique_bundled_lic_paths: set[str] = set()

    for nv, dep in sorted(inv_dep_by_nv.items()):
        name, ver = nv
        lock_pkg = lock_by_nv.get(nv)
        if lock_pkg is None:
            errors.append(f"Cargo.lock version drift: inventory crate {name} {ver} not found in Cargo.lock")
        elif dep.get("cargo_lock_checksum") != lock_pkg.get("checksum"):
            errors.append(
                f"Cargo.lock checksum drift for {name} {ver}: "
                f"inventory={dep.get('cargo_lock_checksum')!r}, Cargo.lock={lock_pkg.get('checksum')!r}"
            )

        declared_spdx = str(dep.get("license") or "")
        dep_spdx_by_nv[nv] = declared_spdx
        expected_chosen = choose_license_option(declared_spdx)
        if dep.get("chosen_license") != expected_chosen:
            errors.append(
                f"Crate {name} {ver} chosen_license mismatch: got {dep.get('chosen_license')!r}, expected {expected_chosen!r}"
            )

        lic_files = dep.get("license_files")
        if not isinstance(lic_files, list):
            errors.append(f"Crate {name} {ver} missing 'license_files' list")
            lic_files = []

        # Validate every referenced license file exists and matches SHA-256 & size
        seen_origin_path: set[tuple[str, str]] = set()
        for lf in lic_files:
            if not isinstance(lf, dict):
                errors.append(f"Crate {name} {ver} has invalid license_files entry")
                continue
            op = (str(lf.get("origin", "")), str(lf.get("source_path", "")))
            if op in seen_origin_path:
                errors.append(f"Crate {name} {ver} has duplicate license_files entry: {op}")
            seen_origin_path.add(op)
            bp_rel = str(lf.get("bundled_path", ""))
            unique_bundled_lic_paths.add(bp_rel)
            bp = third_party_dir / bp_rel
            if not bp.is_file():
                errors.append(f"Missing bundled license file for {name} {ver}: {bp_rel!r}")
            else:
                raw = bp.read_bytes()
                if sha256_bytes(raw) != lf.get("sha256"):
                    errors.append(f"Bundled license SHA-256 mismatch for {name} {ver}: {bp_rel!r}")
                if len(raw) != lf.get("size_bytes"):
                    errors.append(f"Bundled license size mismatch for {name} {ver}: {bp_rel!r}")

        # Validate against independent pinned upstream source rules (blocks forged VCS/URL, deleted upstream refs, truncated cache!)
        uc = up_crates_by_nv.get(nv)
        expected_source_notice = uc.get("source_copyright_notice") if uc is not None else None
        if expected_source_notice:
            if "source_copyright_notice" not in dep or dep.get("source_copyright_notice") != expected_source_notice:
                errors.append(
                    f"Crate {name} {ver} field 'source_copyright_notice' mismatch vs pinned source: "
                    f"expected {expected_source_notice!r}, got {dep.get('source_copyright_notice')!r}"
                )
        elif "source_copyright_notice" in dep:
            errors.append(
                f"Crate {name} {ver} has unexpected unsupported attribution field 'source_copyright_notice': "
                f"{dep.get('source_copyright_notice')!r}"
            )

        upstream_lfs = [lf for lf in lic_files if isinstance(lf, dict) and lf.get("origin") == "upstream-vcs"]
        if uc is not None:
            if dep.get("vcs_sha1") != uc["commit"]:
                errors.append(
                    f"Crate {name} {ver} vcs_sha1 mismatch vs pinned source: "
                    f"inventory={dep.get('vcs_sha1')!r}, pinned={uc['commit']!r}"
                )
            if dep.get("license_text_status") != uc["status"]:
                errors.append(
                    f"Crate {name} {ver} license_text_status mismatch vs pinned source: "
                    f"inventory={dep.get('license_text_status')!r}, pinned={uc['status']!r}"
                )
            expected_up_files = uc["files"]
            actual_up_by_path = {lf.get("source_path"): lf for lf in upstream_lfs}
            if len(upstream_lfs) != len(expected_up_files) or set(actual_up_by_path.keys()) != set(expected_up_files):
                errors.append(
                    f"Crate {name} {ver} upstream license_files set mismatch vs pinned sources: "
                    f"actual={sorted(str(k) for k in actual_up_by_path.keys())}, pinned={sorted(expected_up_files)}"
                )
            for up_path in expected_up_files:
                uf = up_files_by_key[(uc["repo"], uc["commit"], up_path)]
                lf = actual_up_by_path.get(up_path)
                if lf is None:
                    continue
                if lf.get("source_url") != uf["url"]:
                    errors.append(
                        f"Crate {name} {ver} forged/mismatched upstream source_url for {up_path}: "
                        f"inventory={lf.get('source_url')!r}, pinned={uf['url']!r}"
                    )
                if lf.get("sha256") != uf["sha256"] or lf.get("size_bytes") != uf["size_bytes"]:
                    errors.append(
                        f"Crate {name} {ver} upstream file {up_path} SHA-256/size mismatch vs pinned source: "
                        f"inventory={lf.get('sha256')!r} ({lf.get('size_bytes')}), pinned={uf['sha256']!r} ({uf['size_bytes']})"
                    )
                if lf.get("file_role") != uf["file_role"]:
                    errors.append(
                        f"Crate {name} {ver} upstream file {up_path} file_role mismatch: "
                        f"inventory={lf.get('file_role')!r}, pinned={uf['file_role']!r}"
                    )
                bp = third_party_dir / str(lf.get("bundled_path", ""))
                if bp.is_file() and sha256_file(bp) != uf["sha256"]:
                    errors.append(
                        f"Crate {name} {ver} bundled file {lf.get('bundled_path')!r} does not match pinned SHA-256 {uf['sha256']}"
                    )
        else:
            if upstream_lfs:
                errors.append(f"Crate {name} {ver} has unexpected upstream-vcs entries not in pinned sources")
            if dep.get("license_text_status") != "crate-verbatim":
                errors.append(
                    f"Crate {name} {ver} expected license_text_status='crate-verbatim', got {dep.get('license_text_status')!r}"
                )
            if not lic_files:
                errors.append(f"Crate {name} {ver} has empty license_files")

        # Validate against local unpacked crate metadata & archive files when available
        if meta_by_nv is not None and nv in meta_by_nv:
            meta_pkg = meta_by_nv[nv]
            if declared_spdx != (meta_pkg.get("license") or ""):
                errors.append(
                    f"SPDX license mismatch for {name} {ver}: inventory={declared_spdx!r}, metadata={meta_pkg.get('license')!r}"
                )
            exp_repo = (meta_pkg.get("repository") or "").strip()
            if exp_repo.startswith("http://github.com/"):
                exp_repo = "https://" + exp_repo[len("http://"):]
            if dep.get("repository") != exp_repo:
                errors.append(
                    f"Repository URL mismatch for {name} {ver}: inventory={dep.get('repository')!r}, metadata={exp_repo!r}"
                )
            pkg_dir = pathlib.Path(meta_pkg["manifest_path"]).parent
            vcs_path = pkg_dir / ".cargo_vcs_info.json"
            if vcs_path.is_file():
                vcs = json.loads(vcs_path.read_text(encoding="utf-8"))
                if dep.get("vcs_sha1") != vcs.get("git", {}).get("sha1", ""):
                    errors.append(f"Crate {name} {ver} vcs_sha1 mismatch vs .cargo_vcs_info.json")
                if dep.get("path_in_vcs") != vcs.get("path_in_vcs", ""):
                    errors.append(f"Crate {name} {ver} path_in_vcs mismatch vs .cargo_vcs_info.json")
            if pkg_dir.is_dir():
                crate_lics = find_crate_license_files(pkg_dir)
                recorded_crate_lics = {
                    lf["source_path"]: lf
                    for lf in lic_files
                    if isinstance(lf, dict) and lf.get("origin") == "crate-archive"
                }
                expected_crate_rels = {f.relative_to(pkg_dir).as_posix() for f in crate_lics}
                if set(recorded_crate_lics.keys()) != expected_crate_rels:
                    errors.append(
                        f"Crate {name} {ver} crate-archive license set mismatch: "
                        f"recorded={sorted(recorded_crate_lics.keys())}, actual={sorted(expected_crate_rels)}"
                    )
                for f in crate_lics:
                    rel = f.relative_to(pkg_dir).as_posix()
                    rec = recorded_crate_lics.get(rel)
                    if rec is not None:
                        bp = third_party_dir / str(rec.get("bundled_path", ""))
                        if bp.is_file() and sha256_file(bp) != sha256_file(f):
                            errors.append(f"Bundled license file differs from crate archive for {name} {ver}: {rel}")

    recomputed_fp = compute_normal_deps_fingerprint(inv_deps)
    if inv.get("cargo_lock_normal_deps_sha256") != recomputed_fp:
        errors.append(
            f"cargo_lock_normal_deps_sha256 mismatch: recorded={inv.get('cargo_lock_normal_deps_sha256')!r}, recomputed={recomputed_fp!r}"
        )

    # 3. Verify all 7 embedded assets strictly against pinned spec AND Cargo.lock AND normal_dependencies!
    assets = inv.get("embedded_assets")
    pinned_assets = pinned.get("embedded_assets", [])
    if not isinstance(assets, list):
        errors.append("inventory.json missing 'embedded_assets' list")
    else:
        if len(assets) != len(pinned_assets):
            errors.append(
                f"embedded_assets count mismatch vs pinned spec: inventory={len(assets)}, pinned={len(pinned_assets)}"
            )
        asset_by_key: dict[tuple[str, str], dict[str, Any]] = {}
        for a in assets:
            if not isinstance(a, dict):
                errors.append("Non-object entry in inventory.json embedded_assets")
                continue
            k = (str(a.get("crate", "")), str(a.get("asset_path", "")))
            if k in asset_by_key:
                errors.append(f"Duplicate embedded asset entry: {k}")
            asset_by_key[k] = a

        for spec in pinned_assets:
            key = (spec["crate"], spec["asset_path"])
            a = asset_by_key.get(key)
            if a is None:
                errors.append(f"bundled third_party/inventory.json omits required embedded asset: {key}")
                continue
            # Version MUST match pinned spec AND Cargo.lock AND normal_dependencies!
            if a.get("version") != spec["version"]:
                errors.append(
                    f"Embedded asset {key} version mismatch vs pinned spec: "
                    f"inventory={a.get('version')!r}, pinned={spec['version']!r}"
                )
            if (spec["crate"], a.get("version")) not in lock_by_nv:
                errors.append(
                    f"Embedded asset {key} version {a.get('version')!r} does not exist in Cargo.lock"
                )
            if (spec["crate"], a.get("version")) not in inv_dep_by_nv:
                errors.append(
                    f"Embedded asset {key} version {a.get('version')!r} does not match locked normal_dependencies"
                )
            if a.get("sha256") != spec["sha256"] or a.get("size_bytes") != spec["size_bytes"]:
                errors.append(
                    f"Embedded asset {key} SHA-256/size mismatch vs pinned spec: "
                    f"inventory={a.get('sha256')!r} ({a.get('size_bytes')}), pinned={spec['sha256']!r} ({spec['size_bytes']})"
                )
            if a.get("license_expression") != spec["license_expression"]:
                errors.append(
                    f"Embedded asset {key} license_expression mismatch vs pinned spec: "
                    f"inventory={a.get('license_expression')!r}, pinned={spec['license_expression']!r}"
                )
            if a.get("chosen_license") != spec["chosen_license"]:
                errors.append(
                    f"Embedded asset {key} chosen_license mismatch vs pinned spec: "
                    f"inventory={a.get('chosen_license')!r}, pinned={spec['chosen_license']!r}"
                )
            expected_emb_notice = spec.get("embedded_copyright_notice")
            if expected_emb_notice:
                if "embedded_copyright_notice" not in a or a.get("embedded_copyright_notice") != expected_emb_notice:
                    errors.append(
                        f"Embedded asset {key} field 'embedded_copyright_notice' mismatch vs pinned spec: "
                        f"expected {expected_emb_notice!r}, got {a.get('embedded_copyright_notice')!r}"
                    )
            elif "embedded_copyright_notice" in a:
                errors.append(
                    f"Embedded asset {key} has unexpected unsupported attribution field 'embedded_copyright_notice': "
                    f"{a.get('embedded_copyright_notice')!r}"
                )

            # Verify non-empty exact license_files mapping
            alics = a.get("license_files")
            if not isinstance(alics, list) or len(alics) == 0:
                errors.append(f"Embedded asset {key} missing license_files entries")
            else:
                actual_src_paths = [lf.get("source_path") for lf in alics if isinstance(lf, dict)]
                if sorted(actual_src_paths) != sorted(spec["license_source_files"]):
                    errors.append(
                        f"Embedded asset {key} license_files mapping mismatch vs pinned spec: "
                        f"actual={actual_src_paths!r}, pinned={spec['license_source_files']!r}"
                    )
                dep_ref = inv_dep_by_nv.get((spec["crate"], spec["version"]))
                dep_lf_by_src = {
                    lf.get("source_path"): lf
                    for lf in (dep_ref.get("license_files", []) if dep_ref else [])
                    if isinstance(lf, dict)
                }
                for lf in alics:
                    if not isinstance(lf, dict):
                        continue
                    bp = third_party_dir / str(lf.get("bundled_path", ""))
                    if not bp.is_file():
                        errors.append(f"Embedded asset {key} missing bundled license file: {lf.get('bundled_path')!r}")
                    elif sha256_file(bp) != lf.get("sha256"):
                        errors.append(f"Embedded asset {key} license SHA-256 mismatch: {lf.get('bundled_path')!r}")
                    dep_lf = dep_lf_by_src.get(lf.get("source_path"))
                    if dep_lf is not None and lf.get("sha256") != dep_lf.get("sha256"):
                        errors.append(f"Embedded asset {key} license SHA-256 disagrees with crate entry for {lf.get('source_path')!r}")

            if meta_by_nv is not None and (spec["crate"], spec["version"]) in meta_by_nv:
                src_file = pathlib.Path(meta_by_nv[(spec["crate"], spec["version"])]["manifest_path"]).parent / spec["asset_path"]
                if src_file.is_file() and sha256_file(src_file) != spec["sha256"]:
                    errors.append(f"Embedded asset {key} local crate file SHA-256 mismatch vs pinned spec")

    # 4. Verify authoritative 8 license_text_gaps (cannot be zeroed or fabricated!)
    exp_gaps = expected_license_text_gaps(pinned, dep_spdx_by_nv)
    actual_gaps = inv.get("license_text_gaps")
    if actual_gaps != exp_gaps:
        errors.append(
            f"license_text_gaps mismatch vs authoritative pinned sources: "
            f"actual_count={len(actual_gaps) if isinstance(actual_gaps, list) else type(actual_gaps).__name__}, "
            f"expected_count={len(exp_gaps)}"
        )

    # 5. Verify Rust toolchain notices against pinned spec AND actual `rustc -vV` / sysroot!
    tc = inv.get("rust_toolchain")
    if not isinstance(tc, dict) or len(tc) == 0:
        errors.append("inventory.json missing 'rust_toolchain' notice object")
    else:
        if tc.get("target") != TARGET_TRIPLE:
            errors.append(
                f"inventory.json field 'rust_toolchain.target' mismatch: got {tc.get('target')!r}, expected {TARGET_TRIPLE!r}"
            )
        if tc.get("linked_rlibs") != pinned["rust_toolchain_rlibs"]:
            errors.append(
                f"rust_toolchain.linked_rlibs mismatch: got {tc.get('linked_rlibs')!r}, pinned={pinned['rust_toolchain_rlibs']!r}"
            )
        clib = tc.get("copyright_library_file")
        if not isinstance(clib, dict) or not clib.get("bundled_path"):
            errors.append("inventory.json missing rust_toolchain.copyright_library_file")
        else:
            cp = third_party_dir / str(clib["bundled_path"])
            if not cp.is_file():
                errors.append(f"Missing bundled Rust toolchain COPYRIGHT-library file: {clib['bundled_path']!r}")
            elif sha256_file(cp) != clib.get("sha256"):
                errors.append("Rust toolchain COPYRIGHT-library.html SHA-256 mismatch")

        slics = tc.get("sysroot_license_files")
        exp_sysroot_names = list(pinned["rust_sysroot_license_files"])
        if not isinstance(slics, list) or [sl.get("name") for sl in slics if isinstance(sl, dict)] != exp_sysroot_names:
            errors.append(
                f"rust_toolchain.sysroot_license_files mismatch: expected {exp_sysroot_names!r}"
            )
        else:
            for sl in slics:
                sp = third_party_dir / str(sl.get("bundled_path", ""))
                if not sp.is_file():
                    errors.append(f"Missing bundled Rust sysroot license file: {sl.get('bundled_path')!r}")
                elif sha256_file(sp) != sl.get("sha256"):
                    errors.append(f"Rust sysroot license SHA-256 mismatch: {sl.get('bundled_path')!r}")

        if verify_rustc_live:
            try:
                live_rustc = get_rustc_info()
                live_sysroot = get_rustc_sysroot()
            except Exception as exc:
                errors.append(f"Failed to query live rustc/sysroot: {exc}")
            else:
                if tc.get("rustc_version") != live_rustc.get("version_line", ""):
                    errors.append(
                        f"rust_toolchain.rustc_version mismatch vs live rustc: "
                        f"inventory={tc.get('rustc_version')!r}, live={live_rustc.get('version_line', '')!r}"
                    )
                if tc.get("rustc_release") != live_rustc.get("release", ""):
                    errors.append(
                        f"rust_toolchain.rustc_release mismatch vs live rustc: "
                        f"inventory={tc.get('rustc_release')!r}, live={live_rustc.get('release', '')!r}"
                    )
                if tc.get("rustc_commit_hash") != live_rustc.get("commit-hash", ""):
                    errors.append(
                        f"rust_toolchain.rustc_commit_hash mismatch vs live rustc: "
                        f"inventory={tc.get('rustc_commit_hash')!r}, live={live_rustc.get('commit-hash', '')!r}"
                    )
                live_clib = live_sysroot / "share" / "doc" / "rust" / "COPYRIGHT-library.html"
                if live_clib.is_file() and isinstance(clib, dict) and clib.get("bundled_path"):
                    cp = third_party_dir / str(clib["bundled_path"])
                    if cp.is_file() and cp.read_bytes() != live_clib.read_bytes():
                        errors.append("Bundled toolchain/COPYRIGHT-library.html differs from live rustc sysroot")
                if isinstance(slics, list):
                    for sl in slics:
                        if not isinstance(sl, dict):
                            continue
                        live_sl = live_sysroot / "share" / "doc" / "rust" / "licenses" / str(sl.get("name", ""))
                        sp = third_party_dir / str(sl.get("bundled_path", ""))
                        if live_sl.is_file() and sp.is_file() and sp.read_bytes() != live_sl.read_bytes():
                            errors.append(f"Bundled {sl.get('bundled_path')!r} differs from live rustc sysroot")

    # 6. Verify summary counts match authoritative totals
    summary = inv.get("summary")
    if not isinstance(summary, dict):
        errors.append("inventory.json missing 'summary' object")
    else:
        expected_summary = {
            "normal_dependencies_count": len(inv_deps),
            "embedded_assets_count": len(pinned_assets),
            "rust_toolchain_rlibs_count": len(pinned["rust_toolchain_rlibs"]),
            "deduplicated_crate_license_files_count": len(unique_bundled_lic_paths),
            "license_text_gaps_count": len(exp_gaps),
        }
        for k, exp_v in expected_summary.items():
            if summary.get(k) != exp_v:
                errors.append(f"inventory.json summary.{k} mismatch: got {summary.get(k)!r}, expected {exp_v!r}")

    # 7. Verify explicit exclusion of external Android SDK / system images / Google Play GMS
    excl = inv.get("excluded_external_components")
    if not isinstance(excl, list) or len(excl) == 0:
        errors.append("inventory.json missing 'excluded_external_components'")
    else:
        joined_excl = " ".join(
            f"{e.get('component', '')} {e.get('reason', '')}"
            for e in excl
            if isinstance(e, dict)
        ).lower()
        for required_term in ("android sdk", "system image", "google play"):
            if required_term not in joined_excl:
                errors.append(
                    f"inventory.json excluded_external_components missing explicit exclusion for {required_term!r}"
                )

    # 8. Verify all files under third_party_dir match inventory['files'] exactly + zero private paths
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
            if not isinstance(meta_f, dict):
                errors.append(f"Invalid files map entry for {rel}")
                continue
            if len(raw) != meta_f.get("size_bytes"):
                errors.append(
                    f"File size mismatch for third_party/{rel}: actual={len(raw)}, expected={meta_f.get('size_bytes')}"
                )
            if sha256_bytes(raw) != meta_f.get("sha256"):
                errors.append(f"File SHA-256 mismatch for third_party/{rel}")

    # 9. Verify THIRD_PARTY_NOTICES.md matches deterministic rendering byte-for-byte
    if notices_path.is_file():
        try:
            expected_md = render_notices_markdown(inv).encode("utf-8")
            if notices_path.read_bytes() != expected_md:
                errors.append("third_party/THIRD_PARTY_NOTICES.md is out of sync with inventory.json")
        except Exception as exc:
            errors.append(f"Failed to render expected THIRD_PARTY_NOTICES.md: {exc}")

    return errors


# ============================================================================
# Isolated Self-Test Suite (`--test`)
# ============================================================================


class ThirdPartyNoticesGeneratorTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = pathlib.Path(tempfile.mkdtemp(prefix="mandroiplayer-tp-test-"))
        self.copy_dir = self.tmp / "third_party"
        shutil.copytree(DEFAULT_THIRD_PARTY_DIR, self.copy_dir)

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def _sync_md_and_files(self, inv: dict[str, Any]) -> None:
        md = render_notices_markdown(inv).encode("utf-8")
        (self.copy_dir / "THIRD_PARTY_NOTICES.md").write_bytes(md)
        inv["files"]["THIRD_PARTY_NOTICES.md"] = {
            "size_bytes": len(md),
            "sha256": sha256_bytes(md),
        }
        (self.copy_dir / "inventory.json").write_text(
            json.dumps(inv, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
        )

    def test_positive_offline_regenerate_matches_committed_byte_for_byte(self) -> None:
        regen_dir = self.tmp / "regen"
        generate_third_party(REPO_ROOT, regen_dir, fetch_upstream=False)
        errs = verify_third_party_directory(regen_dir, REPO_ROOT)
        self.assertEqual(errs, [], errs)
        orig_files = {
            f.relative_to(DEFAULT_THIRD_PARTY_DIR).as_posix(): f.read_bytes()
            for f in DEFAULT_THIRD_PARTY_DIR.rglob("*")
            if f.is_file()
        }
        regen_files = {
            f.relative_to(regen_dir).as_posix(): f.read_bytes()
            for f in regen_dir.rglob("*")
            if f.is_file()
        }
        self.assertEqual(set(orig_files.keys()), set(regen_files.keys()))
        for rel in sorted(orig_files.keys()):
            self.assertEqual(orig_files[rel], regen_files[rel], f"Diff in {rel}")

    def test_negative_corrupted_upstream_cache_rejected_by_generate_and_check(self) -> None:
        # Overwrite cached objc2 LICENSE.md with Truncated.\n -> BOTH --generate and --check MUST fail!
        target = self.copy_dir / "licenses" / "7f976f7e9cb2d87d-LICENSE.md"
        self.assertTrue(target.is_file())
        target.write_bytes(b"Truncated.\n")
        with self.assertRaises(RuntimeError) as ctx:
            generate_third_party(REPO_ROOT, self.copy_dir, fetch_upstream=False)
        self.assertIn("Corrupted cached upstream file", str(ctx.exception))
        errs = verify_third_party_directory(self.copy_dir, REPO_ROOT)
        self.assertTrue(any("7f976f7e9cb2d87d" in e or "SHA-256 mismatch" in e for e in errs), errs)

    def test_negative_synced_fake_embedded_asset_version_99_rejected(self) -> None:
        inv = json.loads((self.copy_dir / "inventory.json").read_text(encoding="utf-8"))
        inv["embedded_assets"][0]["version"] = "99.99.99"
        self._sync_md_and_files(inv)
        errs = verify_third_party_directory(self.copy_dir, REPO_ROOT)
        self.assertTrue(any("99.99.99" in e and "version" in e for e in errs), errs)

    def test_negative_forged_objc2_vcs_and_url_rejected(self) -> None:
        inv = json.loads((self.copy_dir / "inventory.json").read_text(encoding="utf-8"))
        dep = next(d for d in inv["normal_dependencies"] if d["name"] == "objc2" and d["version"] == "0.6.5")
        dep["vcs_sha1"] = "0" * 40
        dep["license_files"][0]["source_url"] = "https://example.org/fake"
        self._sync_md_and_files(inv)
        errs = verify_third_party_directory(self.copy_dir, REPO_ROOT)
        self.assertTrue(any("vcs_sha1" in e for e in errs), errs)
        self.assertTrue(any("source_url" in e for e in errs), errs)

    def test_negative_deleted_objc2_upstream_reference_rejected(self) -> None:
        inv = json.loads((self.copy_dir / "inventory.json").read_text(encoding="utf-8"))
        dep = next(d for d in inv["normal_dependencies"] if d["name"] == "objc2" and d["version"] == "0.6.5")
        dep["license_files"] = []
        self._sync_md_and_files(inv)
        errs = verify_third_party_directory(self.copy_dir, REPO_ROOT)
        self.assertTrue(any("upstream license_files set mismatch" in e for e in errs), errs)

    def test_negative_zeroed_license_text_gaps_rejected(self) -> None:
        inv = json.loads((self.copy_dir / "inventory.json").read_text(encoding="utf-8"))
        inv["license_text_gaps"] = []
        inv["summary"]["license_text_gaps_count"] = 0
        self._sync_md_and_files(inv)
        errs = verify_third_party_directory(self.copy_dir, REPO_ROOT)
        self.assertTrue(any("license_text_gaps" in e for e in errs), errs)

    def test_negative_cleared_font_license_mapping_relabeled_mit_rejected(self) -> None:
        inv = json.loads((self.copy_dir / "inventory.json").read_text(encoding="utf-8"))
        inv["embedded_assets"][0].update(version="9.9.9", license_files=[], license_expression="MIT")
        self._sync_md_and_files(inv)
        errs = verify_third_party_directory(self.copy_dir, REPO_ROOT)
        self.assertTrue(any("license_expression mismatch" in e for e in errs), errs)
        self.assertTrue(any("missing license_files entries" in e for e in errs), errs)

    def test_negative_forged_rustc_commit_hash_rejected(self) -> None:
        inv = json.loads((self.copy_dir / "inventory.json").read_text(encoding="utf-8"))
        inv["rust_toolchain"]["rustc_commit_hash"] = "0" * 40
        self._sync_md_and_files(inv)
        errs = verify_third_party_directory(self.copy_dir, REPO_ROOT)
        self.assertTrue(any("rustc_commit_hash" in e for e in errs), errs)

    def test_negative_missing_bundled_license_file_rejected(self) -> None:
        inv = json.loads((self.copy_dir / "inventory.json").read_text(encoding="utf-8"))
        dep = next(d for d in inv["normal_dependencies"] if d["name"] == "objc2" and d["version"] == "0.6.5")
        (self.copy_dir / dep["license_files"][0]["bundled_path"]).unlink()
        errs = verify_third_party_directory(self.copy_dir, REPO_ROOT)
        self.assertTrue(any("Missing bundled license file" in e or "file set mismatch" in e for e in errs), errs)

    def test_negative_crate_version_drift_rejected(self) -> None:
        inv = json.loads((self.copy_dir / "inventory.json").read_text(encoding="utf-8"))
        dep = next(d for d in inv["normal_dependencies"] if d["name"] == "objc2" and d["version"] == "0.6.5")
        dep["version"] = "9.9.9"
        self._sync_md_and_files(inv)
        errs = verify_third_party_directory(self.copy_dir, REPO_ROOT)
        self.assertTrue(any("Cargo.lock version drift" in e or "set mismatch" in e for e in errs), errs)

    def test_negative_unsupported_attribution_on_dispatch_rejected(self) -> None:
        inv = json.loads((self.copy_dir / "inventory.json").read_text(encoding="utf-8"))
        dep = next(d for d in inv["normal_dependencies"] if d["name"] == "dispatch" and d["version"] == "0.2.0")
        dep["source_copyright_notice"] = "TEST-UNSUPPORTED-ATTRIBUTION"
        self._sync_md_and_files(inv)
        errs = verify_third_party_directory(self.copy_dir, REPO_ROOT)
        self.assertTrue(
            any("dispatch 0.2.0" in e and "source_copyright_notice" in e for e in errs),
            errs,
        )

    def test_negative_unsupported_attribution_on_objc2_rejected(self) -> None:
        inv = json.loads((self.copy_dir / "inventory.json").read_text(encoding="utf-8"))
        dep = next(d for d in inv["normal_dependencies"] if d["name"] == "objc2" and d["version"] == "0.6.5")
        dep["source_copyright_notice"] = "TEST-UNSUPPORTED-ATTRIBUTION"
        self._sync_md_and_files(inv)
        errs = verify_third_party_directory(self.copy_dir, REPO_ROOT)
        self.assertTrue(
            any("objc2 0.6.5" in e and "source_copyright_notice" in e for e in errs),
            errs,
        )

    def test_negative_unsupported_attribution_on_shader_asset_rejected(self) -> None:
        inv = json.loads((self.copy_dir / "inventory.json").read_text(encoding="utf-8"))
        inv["embedded_assets"][-1]["embedded_copyright_notice"] = "TEST-UNSUPPORTED-ATTRIBUTION"
        self._sync_md_and_files(inv)
        errs = verify_third_party_directory(self.copy_dir, REPO_ROOT)
        self.assertTrue(
            any("vertex.glsl" in e and "embedded_copyright_notice" in e for e in errs),
            errs,
        )

    def test_negative_wrong_top_level_target_triple_rejected(self) -> None:
        inv = json.loads((self.copy_dir / "inventory.json").read_text(encoding="utf-8"))
        inv["target_triple"] = "x86_64-apple-darwin"
        self._sync_md_and_files(inv)
        errs = verify_third_party_directory(self.copy_dir, REPO_ROOT)
        self.assertTrue(any("'target_triple'" in e for e in errs), errs)

    def test_negative_wrong_rust_toolchain_target_rejected(self) -> None:
        inv = json.loads((self.copy_dir / "inventory.json").read_text(encoding="utf-8"))
        inv["rust_toolchain"]["target"] = "x86_64-apple-darwin"
        self._sync_md_and_files(inv)
        errs = verify_third_party_directory(self.copy_dir, REPO_ROOT)
        self.assertTrue(any("'rust_toolchain.target'" in e for e in errs), errs)

    def test_negative_both_target_triple_and_toolchain_target_wrong_rejected(self) -> None:
        inv = json.loads((self.copy_dir / "inventory.json").read_text(encoding="utf-8"))
        inv["target_triple"] = "x86_64-apple-darwin"
        inv["rust_toolchain"]["target"] = "x86_64-apple-darwin"
        self._sync_md_and_files(inv)
        errs = verify_third_party_directory(self.copy_dir, REPO_ROOT)
        self.assertTrue(any("'target_triple'" in e for e in errs), errs)
        self.assertTrue(any("'rust_toolchain.target'" in e for e in errs), errs)


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="Generate, offline-verify, or self-test MandroiPlayer third-party OSS notices.")
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--generate", action="store_true", help="Generate third_party/ inventory and verbatim license texts.")
    mode.add_argument("--check", action="store_true", help="Offline verify third_party/ against authoritative pinned sources and Cargo.lock.")
    mode.add_argument("--test", action="store_true", help="Run isolated positive & negative generator/verifier self-tests.")
    parser.add_argument(
        "--fetch-upstream",
        action="store_true",
        help="With --generate, download verbatim upstream license texts at exact locked VCS SHAs when not cached (still verified against pinned SHA-256).",
    )
    parser.add_argument(
        "--out-dir",
        type=pathlib.Path,
        default=DEFAULT_THIRD_PARTY_DIR,
        help="Output/check directory (default: third_party/)",
    )
    parser.add_argument(
        "--pinned-sources",
        type=pathlib.Path,
        default=DEFAULT_PINNED_SOURCES,
        help="Independent authoritative pinned sources manifest (default: scripts/third_party_pinned_sources.json)",
    )
    args = parser.parse_args(argv)

    if args.test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(ThirdPartyNoticesGeneratorTests)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if result.wasSuccessful() else 1

    if args.generate:
        try:
            inv = generate_third_party(
                REPO_ROOT,
                args.out_dir,
                fetch_upstream=args.fetch_upstream,
                pinned_sources_path=args.pinned_sources,
            )
        except Exception as exc:
            print(f"FAIL: {exc}", file=sys.stderr)
            return 1
        s = inv["summary"]
        print(
            f"GENERATED: {args.out_dir} "
            f"(normal_deps={s['normal_dependencies_count']}, "
            f"embedded_assets={s['embedded_assets_count']}, "
            f"toolchain_rlibs={s['rust_toolchain_rlibs_count']}, "
            f"dedup_license_files={s['deduplicated_crate_license_files_count']}, "
            f"total_files={len(inv['files']) + 1}, "
            f"gaps={s['license_text_gaps_count']}, "
            f"fingerprint={inv['cargo_lock_normal_deps_sha256']})"
        )
        return 0

    errs = verify_third_party_directory(
        args.out_dir,
        repo_root=REPO_ROOT,
        pinned_sources_path=args.pinned_sources,
    )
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
