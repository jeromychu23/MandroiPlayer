#!/usr/bin/env python3
"""Strict two-phase verifier for MandroiPlayer.app and MandroiPlayer.dmg.

Phase 1 (Static & Integrity Gate — ZERO execution of bundle binary):
  1. `hdiutil verify <dmg>`
  2. Verified mount provenance (attached by this verifier or verified via `hdiutil info -plist`)
  3. Applications symlink and .app bundle structure
  4. `codesign --verify --deep --strict`
  5. Full byte-for-byte LICENSE equality against repo root LICENSE + `cargo metadata` SPDX check
  6. Cross-check actual DMG size/SHA-256, actual mounted executable SHA-256, Info.plist,
     build-manifest.json, and `--expected-commit` (`source_commit`, `git_dirty`, `app_version`,
     `build_channel`, `executable_sha256`).

Phase 2 (Controlled Execution — ONLY runs if Phase 1 passed with 0 errors):
  7. Execute mounted `MandroiPlayer --version` & `--probe-runtime` under minimal Finder PATH
     and cross-check CLI output fields against manifest and Info.plist.

Run `--test` to execute isolated negative & positive regression tests without touching real `dist/`.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import pathlib
import plistlib
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import time
import tomllib
import unittest
from unittest import mock

REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent
SCRIPTS_DIR = pathlib.Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))
sys.dont_write_bytecode = True
import generate_third_party_notices as tp_notices

DEFAULT_REPO_LICENSE = REPO_ROOT / "LICENSE"
DEFAULT_REPO_THIRD_PARTY = REPO_ROOT / "third_party"
DEFAULT_CARGO_LOCK = REPO_ROOT / "Cargo.lock"
DEFAULT_SIGNING_SPEC = REPO_ROOT / "scripts" / "signing_notarization_spec.json"
DEFAULT_PINNED_SOURCES = REPO_ROOT / "scripts" / "third_party_pinned_sources.json"
VERSION_OUT_RE = re.compile(
    r"^MandroiPlayer v([^\s]+)\s+\(commit=([0-9a-f]{40}|unknown),\s*state=([^,]+),\s*channel=([^)]+)\)$"
)
PROBE_HEADER_RE = re.compile(
    r"^app=MandroiPlayer\s+version=([^\s]+)\s+commit=([0-9a-f]{40}|unknown)\s+dirty=([^\s]+)\s+channel=([^\s]+)$"
)
SHA1_40_RE = re.compile(r"^[0-9a-f]{40}$")
SHA256_64_RE = re.compile(r"^[0-9a-f]{64}$")
ALLOWED_BUILD_CHANNELS = {"local-dev-prototype", "local-standalone-offline", "public-release"}
ALLOWED_RUNTIME_ORIGINS = {"Bundled", "ManagedRuntime", "LocalDevEnvironment", "Missing"}
STANDALONE_FORBIDDEN_PRIVATE_NAMES = {
    "adbkey",
    "adbkey.pub",
    "userdata-qemu.img",
    "userdata-qemu.img.qcow2",
    "emulator-user.ini",
    "analytics.settings",
    "hardware-qemu.ini",
}


def has_hypervisor(data: bytes) -> bool:
    try:
        value = plistlib.loads(data)
    except (ValueError, plistlib.InvalidFileException):
        return False
    return isinstance(value, dict) and value.get("com.apple.security.hypervisor") is True


def verify_standalone_runtime_static(
    app_path: pathlib.Path,
    plist: dict[str, object],
    manifest: dict[str, object],
) -> list[str]:
    """Phase 1 zero-execution audit for `local-standalone-offline` bundles."""
    errors: list[str] = []
    if plist.get("MandroiPlayerRuntimeMode") != "bundled-standalone":
        errors.append(
            f"standalone Info.plist missing MandroiPlayerRuntimeMode='bundled-standalone' "
            f"(got {plist.get('MandroiPlayerRuntimeMode')!r})"
        )

    rt_dir = app_path / "Contents" / "Resources" / "runtime"
    if not rt_dir.is_dir():
        errors.append(f"standalone runtime directory missing: {rt_dir}")
        return errors

    if not (rt_dir / ".standalone-runtime").is_file():
        errors.append("standalone runtime missing .standalone-runtime marker file")

    adb = rt_dir / "platform-tools" / "adb"
    emu = rt_dir / "emulator" / "emulator"
    if not adb.is_file() or not os.access(adb, os.X_OK):
        errors.append(f"standalone runtime missing executable platform-tools/adb: {adb}")
    if not emu.is_file() or not os.access(emu, os.X_OK):
        errors.append(f"standalone runtime missing executable emulator/emulator: {emu}")

    # Verify at least one ARM64 Google Play system image is bundled
    sysimg_root = rt_dir / "system-images"
    valid_play_imgs = []
    if sysimg_root.is_dir():
        for api_dir in sorted(sysimg_root.iterdir()):
            img = api_dir / "google_apis_playstore" / "arm64-v8a"
            if (
                (img / "system.img").is_file()
                and (img / "kernel-ranchu").is_file()
                and (img / "ramdisk.img").is_file()
            ):
                valid_play_imgs.append(api_dir.name)
    if not valid_play_imgs:
        errors.append("standalone runtime missing complete ARM64 google_apis_playstore system image")

    # Zero symlinks & zero private files inside bundled runtime
    for p in rt_dir.rglob("*"):
        rel = p.relative_to(rt_dir).as_posix()
        if p.is_symlink():
            errors.append(f"standalone runtime contains forbidden symlink: {rel}")
        if (
            p.name in STANDALONE_FORBIDDEN_PRIVATE_NAMES
            or p.name.endswith(".avd")
            or p.name.endswith(".lock")
        ):
            errors.append(f"standalone runtime contains forbidden private/state file: {rel}")

    # Verify real Mach-O qemu-system-aarch64 retains com.apple.security.hypervisor entitlement
    qemu_bin = rt_dir / "emulator" / "qemu" / "darwin-aarch64" / "qemu-system-aarch64"
    if errors:
        return errors
    for binary in (adb, emu, qemu_bin, qemu_bin.with_name("qemu-system-aarch64-headless")):
        if not binary.is_file() or not binary.stat().st_size or not os.access(binary, os.X_OK):
            errors.append(f"missing or empty executable: {binary}")
            continue
        for command in (["/usr/bin/lipo", "-verify_arch", "arm64"],
                        ["/usr/bin/codesign", "--verify", "--strict"]):
            if subprocess.run([*command, str(binary)], capture_output=True).returncode:
                errors.append(f"{command[0]} rejected {binary}")
        if binary.parent == qemu_bin.parent:
            ent = subprocess.run(["/usr/bin/codesign", "-d", "--entitlements", "-", "--xml", str(binary)],
                                 capture_output=True)
            if ent.returncode or not has_hypervisor(ent.stdout):
                errors.append(f"missing true hypervisor entitlement: {binary}")
    for api in valid_play_imgs:
        image = sysimg_root / api / "google_apis_playstore/arm64-v8a"
        for name in ("system.img", "kernel-ranchu", "ramdisk.img"):
            if not (image / name).stat().st_size:
                errors.append(f"empty image: {name}")
        props = image / "source.properties"
        if not props.is_file() or "SystemImage.Abi=arm64-v8a" not in props.read_text().splitlines():
            errors.append("invalid image ABI")
    sr = manifest.get("standalone_runtime")
    if isinstance(sr, dict) and not errors:
        actual = {p.relative_to(rt_dir).as_posix(): sha256_file(p)
                  for p in rt_dir.rglob("*") if p.is_file()}
        if sr.get("files_sha256") != actual:
            errors.append("standalone runtime hash mismatch")
    if not isinstance(sr, dict) or sr.get("runtime_mode") != "bundled-standalone":
        errors.append("standalone manifest missing standalone_runtime.runtime_mode='bundled-standalone'")
    elif sr.get("no_external_fallback") is not True:
        errors.append("standalone manifest must declare standalone_runtime.no_external_fallback=true")

    return errors


def current_repo_head() -> str | None:
    res = subprocess.run(
        ["git", "rev-parse", "HEAD"],
        cwd=str(REPO_ROOT),
        capture_output=True,
        text=True,
        check=False,
    )
    sha = res.stdout.strip()
    if res.returncode == 0 and SHA1_40_RE.match(sha):
        return sha
    return None


def sha256_file(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def inspect_app_signature_status(app_path: pathlib.Path) -> tuple[str, str]:
    """Inspects actual `.app` code signature via `codesign -dvv`.

    Returns `(status, detail)` where status is one of:
    `"ad-hoc-signed"`, `"developer-id-signed"`, `"signed-other"`, `"unsigned"`, or `"error"`.
    """
    res = subprocess.run(
        ["codesign", "-dvv", str(app_path)],
        capture_output=True,
        text=True,
        check=False,
    )
    combined = "\n".join(part for part in (res.stdout, res.stderr) if part).strip()
    if res.returncode != 0:
        if "code object is not signed at all" in combined.lower():
            return "unsigned", combined
        return "error", combined
    lines = [l.strip() for l in combined.splitlines()]
    authorities = [l for l in lines if l.startswith("Authority=")]
    if any("Signature=adhoc" == l for l in lines) and not authorities:
        return "ad-hoc-signed", combined
    if any("Developer ID Application" in a for a in authorities):
        return "developer-id-signed", combined
    return "signed-other", combined


def inspect_dmg_signature_status(dmg_path: pathlib.Path) -> tuple[str, str]:
    """Inspects actual `.dmg` code signature via `codesign -dvv`.

    Returns `(status, detail)` where status is one of:
    `"unsigned"`, `"ad-hoc-signed"`, `"developer-id-signed"`, `"signed-other"`, or `"error"`.
    """
    res = subprocess.run(
        ["codesign", "-dvv", str(dmg_path)],
        capture_output=True,
        text=True,
        check=False,
    )
    combined = "\n".join(part for part in (res.stdout, res.stderr) if part).strip()
    if res.returncode != 0:
        if "code object is not signed at all" in combined.lower():
            return "unsigned", combined
        return "error", combined
    lines = [l.strip() for l in combined.splitlines()]
    authorities = [l for l in lines if l.startswith("Authority=")]
    if any("Signature=adhoc" == l for l in lines) and not authorities:
        return "ad-hoc-signed", combined
    if any("Developer ID" in a for a in authorities):
        return "developer-id-signed", combined
    return "signed-other", combined


def load_signing_notarization_spec(
    spec_path: pathlib.Path = DEFAULT_SIGNING_SPEC,
) -> dict[str, dict[str, str]]:
    """Loads the shared single-source-of-truth signing/notarization status & description spec."""
    data = json.loads(spec_path.read_text(encoding="utf-8"))
    if not isinstance(data, dict):
        raise ValueError(f"Signing spec must be a JSON object: {spec_path}")
    return data


def validate_signing_and_notarization_claims(
    manifest: dict[str, object],
    app_path: pathlib.Path,
    dmg_path: pathlib.Path,
    build_channel: str,
    spec_path: pathlib.Path = DEFAULT_SIGNING_SPEC,
) -> list[str]:
    """Phase 1 validation ensuring manifest signing/notarization statuses and descriptions
    exactly match the shared canonical spec AND real `.app`/`.dmg` `codesign -dvv` outputs."""
    errors: list[str] = []

    sig_meta = manifest.get("signing_and_notarization")
    if not isinstance(sig_meta, dict) or len(sig_meta) == 0:
        errors.append("manifest missing required object 'signing_and_notarization'")
        sig_meta = {}

    required_sig_fields = (
        "app_signature_status",
        "app_signature_detail",
        "dmg_signature_status",
        "dmg_signature_detail",
        "notarization_status",
        "notarization_detail",
    )
    for key in required_sig_fields:
        val = sig_meta.get(key)
        if key not in sig_meta:
            errors.append(f"manifest field 'signing_and_notarization.{key}' is missing")
        elif not isinstance(val, str) or not val.strip():
            errors.append(
                f"manifest field 'signing_and_notarization.{key}' must be a non-empty string, got {val!r}"
            )

    diff_obj = manifest.get("local_dev_vs_public_release_difference")
    if not isinstance(diff_obj, dict):
        errors.append("manifest missing required object 'local_dev_vs_public_release_difference'")
        proto_text: object = None
    else:
        proto_text = diff_obj.get("local_dev_prototype")
        if "local_dev_prototype" not in diff_obj:
            errors.append(
                "manifest field 'local_dev_vs_public_release_difference.local_dev_prototype' is missing"
            )
        elif not isinstance(proto_text, str) or not proto_text.strip():
            errors.append(
                "manifest field 'local_dev_vs_public_release_difference.local_dev_prototype' must be a non-empty string"
            )

    if build_channel == "local-dev-prototype":
        try:
            spec_all = load_signing_notarization_spec(spec_path)
            expected = spec_all["local-dev-prototype"]
        except Exception as exc:
            errors.append(f"failed to load shared signing/notarization spec ({spec_path}): {exc}")
            return errors

        # Exact equality check for all 3 status fields + all 3 detail fields against shared spec
        for key in required_sig_fields:
            val = sig_meta.get(key)
            exp_val = expected[key]
            if isinstance(val, str) and val.strip() and val != exp_val:
                errors.append(
                    f"manifest field 'signing_and_notarization.{key}' does not match canonical "
                    f"local-dev-prototype spec: expected {exp_val!r}, got {val!r}"
                )

        # Exact equality check for local_dev_vs_public_release_difference.local_dev_prototype
        exp_proto = expected["local_dev_prototype"]
        if isinstance(proto_text, str) and proto_text.strip() and proto_text != exp_proto:
            errors.append(
                "manifest field 'local_dev_vs_public_release_difference.local_dev_prototype' "
                f"does not match canonical local-dev-prototype spec: expected {exp_proto!r}, got {proto_text!r}"
            )

        # Independent real-file codesign checks on mounted .app and actual .dmg (never weakened!)
        if app_path.is_dir():
            actual_app_sig, app_sig_detail = inspect_app_signature_status(app_path)
            if actual_app_sig != expected["app_signature_status"]:
                errors.append(
                    f"actual mounted .app signature mismatch: expected {expected['app_signature_status']!r}, "
                    f"got {actual_app_sig!r} ({app_sig_detail})"
                )
        if dmg_path.is_file():
            actual_dmg_sig, dmg_sig_detail = inspect_dmg_signature_status(dmg_path)
            if actual_dmg_sig != expected["dmg_signature_status"]:
                errors.append(
                    f"actual .dmg signature mismatch: manifest claims {expected['dmg_signature_status']!r} "
                    f"but actual DMG is {actual_dmg_sig!r} ({dmg_sig_detail})"
                )

    return errors


def validate_third_party_notices(
    manifest: dict[str, object],
    app_path: pathlib.Path,
    repo_third_party_dir: pathlib.Path,
    cargo_lock_path: pathlib.Path,
    verify_cargo_tree: bool = False,
) -> list[str]:
    """Phase 1 strict verification of bundled third-party OSS notices.

    Enforces manifest-to-bundle-to-repo byte equality AND delegates authoritative
    reconciliation against `Cargo.lock`, `scripts/third_party_pinned_sources.json`,
    and live `rustc -vV`/sysroot to the shared validator in
    `scripts/generate_third_party_notices.py`.
    """
    errors: list[str] = []

    artifacts = manifest.get("artifacts")
    if not isinstance(artifacts, dict) or artifacts.get("bundled_third_party_notices") is not True:
        errors.append("manifest field 'artifacts.bundled_third_party_notices' must be true")

    tp_meta = manifest.get("third_party")
    if not isinstance(tp_meta, dict) or len(tp_meta) == 0:
        errors.append("manifest missing required object 'third_party'")
        return errors

    required_tp_str = (
        "bundle_dir",
        "inventory_path",
        "inventory_sha256",
        "notices_path",
        "notices_sha256",
        "cargo_lock_normal_deps_sha256",
        "scope_note",
    )
    for k in required_tp_str:
        v = tp_meta.get(k)
        if not isinstance(v, str) or not v.strip():
            errors.append(f"manifest field 'third_party.{k}' must be a non-empty string")

    for k in (
        "normal_dependencies_count",
        "embedded_assets_count",
        "rust_toolchain_rlibs_count",
        "bundled_files_count",
    ):
        v = tp_meta.get(k)
        if isinstance(v, bool) or not isinstance(v, int) or v <= 0:
            errors.append(f"manifest field 'third_party.{k}' must be a positive integer, got {v!r}")

    bundled_files_meta = tp_meta.get("bundled_files")
    if not isinstance(bundled_files_meta, dict) or len(bundled_files_meta) == 0:
        errors.append("manifest field 'third_party.bundled_files' must be a non-empty dict")
        return errors

    bundled_tp_dir = app_path / "Contents" / "Resources" / "third_party"
    if not bundled_tp_dir.is_dir():
        errors.append(f"Bundled third-party directory missing: {bundled_tp_dir}")
        return errors

    actual_bundled_rels = {
        f.relative_to(bundled_tp_dir).as_posix()
        for f in bundled_tp_dir.rglob("*")
        if f.is_file()
    }
    expected_bundled_rels = set(bundled_files_meta.keys())
    if actual_bundled_rels != expected_bundled_rels:
        missing = sorted(expected_bundled_rels - actual_bundled_rels)
        extra = sorted(actual_bundled_rels - expected_bundled_rels)
        errors.append(
            f"bundled third_party file set mismatch vs manifest: missing={missing[:5]}, extra={extra[:5]}"
        )

    if tp_meta.get("bundled_files_count") != len(expected_bundled_rels):
        errors.append(
            f"manifest field 'third_party.bundled_files_count' ({tp_meta.get('bundled_files_count')!r}) "
            f"does not match len(bundled_files) ({len(expected_bundled_rels)})"
        )

    if not repo_third_party_dir.is_dir():
        errors.append(f"Repo third_party directory missing: {repo_third_party_dir}")

    for rel, expected_sha in sorted(bundled_files_meta.items()):
        bp = bundled_tp_dir / rel
        if not bp.is_file():
            continue
        raw = bp.read_bytes()
        actual_sha = hashlib.sha256(raw).hexdigest()
        if actual_sha != expected_sha:
            errors.append(
                f"bundled third_party file SHA-256 mismatch vs manifest for {rel!r}: "
                f"actual={actual_sha}, manifest={expected_sha!r}"
            )
        if repo_third_party_dir.is_dir():
            rp = repo_third_party_dir / rel
            if not rp.is_file():
                errors.append(f"bundled third_party file {rel!r} missing from repo third_party directory")
            elif rp.read_bytes() != raw:
                errors.append(
                    f"bundled third_party file {rel!r} does not match repo third_party/{rel} byte-for-byte"
                )

    if repo_third_party_dir.is_dir():
        repo_rels = {
            f.relative_to(repo_third_party_dir).as_posix()
            for f in repo_third_party_dir.rglob("*")
            if f.is_file()
        }
        missing_from_bundle = sorted(repo_rels - actual_bundled_rels)
        if missing_from_bundle:
            errors.append(
                f"repo third_party files missing from bundled app: {missing_from_bundle[:5]}"
            )

    inv_path = bundled_tp_dir / "inventory.json"
    notices_path = bundled_tp_dir / "THIRD_PARTY_NOTICES.md"
    if not inv_path.is_file():
        errors.append("Bundled Contents/Resources/third_party/inventory.json is missing")
        return errors
    if not notices_path.is_file():
        errors.append("Bundled Contents/Resources/third_party/THIRD_PARTY_NOTICES.md is missing")
    elif sha256_file(notices_path) != tp_meta.get("notices_sha256"):
        errors.append("manifest field 'third_party.notices_sha256' does not match bundled THIRD_PARTY_NOTICES.md")

    if sha256_file(inv_path) != tp_meta.get("inventory_sha256"):
        errors.append("manifest field 'third_party.inventory_sha256' does not match bundled inventory.json")

    try:
        inv = json.loads(inv_path.read_text(encoding="utf-8"))
    except Exception as exc:
        errors.append(f"Failed to parse bundled third_party/inventory.json: {exc}")
        return errors
    if not isinstance(inv, dict):
        errors.append("Bundled third_party/inventory.json must be a JSON object")
        return errors

    # Cross-check manifest summary counters & fingerprint against bundled inventory.json
    if tp_meta.get("cargo_lock_normal_deps_sha256") != inv.get("cargo_lock_normal_deps_sha256"):
        errors.append(
            f"manifest third_party.cargo_lock_normal_deps_sha256 mismatch vs bundled inventory.json"
        )
    inv_summary = inv.get("summary") if isinstance(inv.get("summary"), dict) else {}
    for k in (
        "normal_dependencies_count",
        "embedded_assets_count",
        "rust_toolchain_rlibs_count",
        "license_text_gaps_count",
    ):
        if tp_meta.get(k) != inv_summary.get(k):
            errors.append(
                f"manifest field 'third_party.{k}' ({tp_meta.get(k)!r}) does not match bundled inventory summary ({inv_summary.get(k)!r})"
            )
    man_tc_files = tp_meta.get("toolchain_notice_files")
    if not isinstance(man_tc_files, list) or "toolchain/COPYRIGHT-library.html" not in man_tc_files:
        errors.append("manifest field 'third_party.toolchain_notice_files' missing 'toolchain/COPYRIGHT-library.html'")

    # Shared authoritative validation against Cargo.lock, scripts/third_party_pinned_sources.json,
    # and live rustc -vV/sysroot (blocks synchronized multi-file tampering!)
    errors.extend(
        tp_notices.verify_third_party_directory(
            third_party_dir=bundled_tp_dir,
            repo_root=REPO_ROOT,
            cargo_lock_path=cargo_lock_path,
            pinned_sources_path=DEFAULT_PINNED_SOURCES,
            verify_cargo_tree=verify_cargo_tree,
            verify_rustc_live=True,
        )
    )

    return errors


def verify_dmg_integrity(dmg_path: pathlib.Path) -> list[str]:
    if not dmg_path.is_file():
        return [f"DMG file missing: {dmg_path}"]
    res = subprocess.run(
        ["hdiutil", "verify", str(dmg_path)],
        capture_output=True,
        text=True,
        check=False,
    )
    if res.returncode != 0:
        detail = res.stderr.strip() or res.stdout.strip()
        return [f"hdiutil verify failed for {dmg_path}: {detail}"]
    return []


def verify_mount_provenance(dmg_path: pathlib.Path, mount_point: pathlib.Path) -> list[str]:
    """Verify via `hdiutil info -plist` that `mount_point` is genuinely attached from `dmg_path`."""
    res = subprocess.run(
        ["hdiutil", "info", "-plist"],
        capture_output=True,
        check=False,
    )
    if res.returncode != 0:
        return [f"hdiutil info -plist failed: {res.stderr.decode('utf-8', errors='replace').strip()}"]
    try:
        info = plistlib.loads(res.stdout)
    except Exception as exc:
        return [f"Failed to parse hdiutil info plist: {exc}"]

    want_dmg = dmg_path.resolve()
    want_mp = mount_point.resolve()
    for img in info.get("images", []):
        img_path_str = img.get("image-path")
        if not img_path_str:
            continue
        if pathlib.Path(img_path_str).resolve() != want_dmg:
            continue
        for ent in img.get("system-entities", []):
            mp = ent.get("mount-point")
            if mp and pathlib.Path(mp).resolve() == want_mp:
                return []
    return [
        f"mount_provenance mismatch: mount point {mount_point} is NOT genuinely attached from DMG {dmg_path}"
    ]


def verify_static_phase(
    dmg_path: pathlib.Path,
    mount_point: pathlib.Path,
    manifest_path: pathlib.Path,
    repo_license_path: pathlib.Path,
    expected_commit: str | None,
    require_license: bool,
    verify_provenance: bool,
    verify_dmg_cmd: bool = True,
    verify_cargo_meta: bool = True,
    allow_dirty: bool = False,
    repo_third_party_dir: pathlib.Path = DEFAULT_REPO_THIRD_PARTY,
    cargo_lock_path: pathlib.Path = DEFAULT_CARGO_LOCK,
) -> tuple[dict[str, str], list[str]]:
    """Phase 1: Pure static/integrity verification. NEVER executes the app binary."""
    errors: list[str] = []
    parsed_meta: dict[str, str] = {}

    if verify_dmg_cmd:
        errors.extend(verify_dmg_integrity(dmg_path))
    elif not dmg_path.is_file():
        errors.append(f"DMG file missing: {dmg_path}")

    if not mount_point.is_dir():
        errors.append(f"Mount point directory missing: {mount_point}")
        return parsed_meta, errors

    if verify_provenance:
        errors.extend(verify_mount_provenance(dmg_path, mount_point))

    # Applications symlink
    apps_link = mount_point / "Applications"
    if not apps_link.is_symlink() or os.readlink(apps_link) != "/Applications":
        errors.append(f"DMG missing Applications symlink pointing to /Applications: {apps_link}")

    # App bundle layout
    app_path = mount_point / "MandroiPlayer.app"
    exe_path = app_path / "Contents" / "MacOS" / "MandroiPlayer"
    plist_path = app_path / "Contents" / "Info.plist"
    icon_path = app_path / "Contents" / "Resources" / "AppIcon.icns"
    bundled_license_path = app_path / "Contents" / "Resources" / "LICENSE"

    if not app_path.is_dir():
        errors.append(f"Missing MandroiPlayer.app in mount point: {app_path}")
        return parsed_meta, errors
    if not exe_path.is_file() or not os.access(exe_path, os.X_OK):
        errors.append(f"Executable missing or not executable: {exe_path}")
    if not icon_path.is_file():
        errors.append(f"AppIcon.icns missing: {icon_path}")

    # Codesign check (strict)
    cs = subprocess.run(
        ["codesign", "--verify", "--deep", "--strict", str(app_path)],
        capture_output=True,
        text=True,
        check=False,
    )
    if cs.returncode != 0:
        errors.append(f"codesign verification failed: {cs.stderr.strip() or cs.stdout.strip()}")

    # Full byte-for-byte LICENSE verification
    if require_license:
        if not repo_license_path.is_file():
            errors.append(f"Repo root LICENSE missing: {repo_license_path}")
        elif not bundled_license_path.is_file():
            errors.append(f"Bundled Contents/Resources/LICENSE missing: {bundled_license_path}")
        else:
            expected_bytes = repo_license_path.read_bytes()
            actual_bytes = bundled_license_path.read_bytes()
            if actual_bytes != expected_bytes:
                errors.append(
                    f"LICENSE mismatch: bundled Contents/Resources/LICENSE ({len(actual_bytes)} bytes) "
                    f"does not match repo root LICENSE ({len(expected_bytes)} bytes) byte-for-byte"
                )
            lic_text = actual_bytes.decode("utf-8", errors="replace")
            if "/Users/" in lic_text or "/home/" in lic_text:
                errors.append("LICENSE contains local user home path")

        if verify_cargo_meta:
            meta = subprocess.run(
                ["cargo", "metadata", "--no-deps", "--format-version", "1"],
                cwd=str(REPO_ROOT),
                capture_output=True,
                text=True,
                check=False,
            )
            if meta.returncode != 0:
                errors.append(f"cargo metadata failed: {meta.stderr.strip()}")
            else:
                pkgs = json.loads(meta.stdout).get("packages", [])
                if not pkgs or pkgs[0].get("license") != "MIT":
                    errors.append(
                        f"Cargo.toml package license is not 'MIT': {pkgs[0].get('license') if pkgs else None!r}"
                    )

    # Read Info.plist (strict dict & non-empty validation)
    plist: dict[str, object] | None = None
    if not plist_path.is_file():
        errors.append(f"Info.plist missing: {plist_path}")
    else:
        try:
            with plist_path.open("rb") as f:
                loaded_plist = plistlib.load(f)
            if not isinstance(loaded_plist, dict) or len(loaded_plist) == 0:
                errors.append("Info.plist is empty or not a dictionary")
            else:
                plist = loaded_plist
        except Exception as exc:
            errors.append(f"Failed to parse Info.plist: {exc}")

    # Read build-manifest.json (strict JSON object & non-empty validation — NEVER silently skip on falsy values!)
    manifest: dict[str, object] | None = None
    if not manifest_path.is_file():
        errors.append(f"Missing build manifest: {manifest_path}")
    else:
        raw_manifest = manifest_path.read_text(encoding="utf-8")
        if "/Users/" in raw_manifest or "/home/" in raw_manifest:
            errors.append("build-manifest.json contains local user home path")
        if not raw_manifest.strip():
            errors.append("build-manifest.json is empty")
        else:
            try:
                loaded_manifest = json.loads(raw_manifest)
            except Exception as exc:
                errors.append(f"Invalid JSON in build-manifest.json: {exc}")
            else:
                if not isinstance(loaded_manifest, dict):
                    errors.append(
                        f"build-manifest.json top-level value must be a JSON object, got {type(loaded_manifest).__name__}"
                    )
                elif len(loaded_manifest) == 0:
                    errors.append("build-manifest.json top-level JSON object is empty ({})")
                else:
                    manifest = loaded_manifest

    if plist is None or manifest is None:
        return parsed_meta, errors

    # Validate required top-level field presence & types
    required_str_fields = ["app_version", "source_commit", "git_dirty", "build_channel"]
    if require_license:
        required_str_fields.append("own_source_license")
    for field_name in required_str_fields:
        val = manifest.get(field_name)
        if field_name not in manifest:
            errors.append(f"manifest missing required field '{field_name}'")
        elif not isinstance(val, str) or not val.strip():
            errors.append(
                f"manifest field '{field_name}' must be a non-empty string, got {type(val).__name__} ({val!r})"
            )

    # Cross-check ALL traceability fields across actual files, Info.plist, manifest, and --expected-commit
    if "artifacts" not in manifest:
        errors.append("manifest missing required field 'artifacts'")
        return parsed_meta, errors
    artifacts = manifest.get("artifacts")
    if not isinstance(artifacts, dict) or len(artifacts) == 0:
        errors.append(
            f"manifest field 'artifacts' must be a non-empty JSON object, got {type(artifacts).__name__}"
        )
        return parsed_meta, errors

    dmg_size_val = artifacts.get("dmg_size_bytes")
    if "dmg_size_bytes" not in artifacts:
        errors.append("manifest field 'artifacts.dmg_size_bytes' is missing")
    elif isinstance(dmg_size_val, bool) or not isinstance(dmg_size_val, int):
        errors.append(
            f"manifest field 'artifacts.dmg_size_bytes' must be an integer, got {type(dmg_size_val).__name__}"
        )
    elif dmg_path.is_file():
        actual_dmg_size = dmg_path.stat().st_size
        if dmg_size_val != actual_dmg_size:
            errors.append(
                f"manifest field 'dmg_size_bytes' mismatch: manifest={dmg_size_val!r}, actual={actual_dmg_size}"
            )

    dmg_sha_val = artifacts.get("dmg_sha256")
    if "dmg_sha256" not in artifacts:
        errors.append("manifest field 'artifacts.dmg_sha256' is missing")
    elif not isinstance(dmg_sha_val, str) or not SHA256_64_RE.match(dmg_sha_val):
        errors.append(
            f"manifest field 'artifacts.dmg_sha256' must be a 64-char hex string, got {dmg_sha_val!r}"
        )
    elif dmg_path.is_file():
        actual_dmg_sha = sha256_file(dmg_path)
        if dmg_sha_val != actual_dmg_sha:
            errors.append(
                f"manifest field 'dmg_sha256' mismatch: manifest={dmg_sha_val!r}, actual={actual_dmg_sha}"
            )

    exe_sha_val = artifacts.get("executable_sha256")
    if "executable_sha256" not in artifacts:
        errors.append("manifest field 'artifacts.executable_sha256' is missing")
    elif not isinstance(exe_sha_val, str) or not SHA256_64_RE.match(exe_sha_val):
        errors.append(
            f"manifest field 'executable_sha256' must be a 64-char hex string, got {exe_sha_val!r}"
        )
    elif exe_path.is_file():
        actual_exe_sha = sha256_file(exe_path)
        if exe_sha_val != actual_exe_sha:
            errors.append(
                f"manifest field 'executable_sha256' mismatch: manifest={exe_sha_val!r}, actual_mounted_exe={actual_exe_sha}"
            )

    plist_ver = plist.get("CFBundleShortVersionString") if isinstance(plist.get("CFBundleShortVersionString"), str) else ""
    plist_bundle_ver = plist.get("CFBundleVersion") if isinstance(plist.get("CFBundleVersion"), str) else ""
    plist_commit = plist.get("MandroiPlayerSourceCommit") if isinstance(plist.get("MandroiPlayerSourceCommit"), str) else ""
    plist_dirty = plist.get("MandroiPlayerGitDirty") if isinstance(plist.get("MandroiPlayerGitDirty"), str) else ""
    plist_channel = plist.get("MandroiPlayerBuildChannel") if isinstance(plist.get("MandroiPlayerBuildChannel"), str) else ""

    man_ver = manifest.get("app_version") if isinstance(manifest.get("app_version"), str) else ""
    man_commit = manifest.get("source_commit") if isinstance(manifest.get("source_commit"), str) else ""
    man_dirty = manifest.get("git_dirty") if isinstance(manifest.get("git_dirty"), str) else ""
    man_channel = manifest.get("build_channel") if isinstance(manifest.get("build_channel"), str) else ""

    if plist.get("CFBundleExecutable") != "MandroiPlayer":
        errors.append(f"Info.plist field 'CFBundleExecutable' mismatch: {plist.get('CFBundleExecutable')!r}")

    if not man_ver or man_ver != plist_ver:
        errors.append(
            f"field 'app_version' mismatch: manifest={man_ver!r}, Info.plist={plist_ver!r}"
        )

    if not SHA1_40_RE.match(man_commit) or man_commit != plist_commit:
        errors.append(
            f"field 'source_commit' mismatch: manifest={man_commit!r}, Info.plist={plist_commit!r}"
        )

    if expected_commit is not None:
        if man_commit != expected_commit or plist_commit != expected_commit:
            errors.append(
                f"field 'source_commit' does not match --expected-commit: "
                f"expected={expected_commit!r}, manifest={man_commit!r}, Info.plist={plist_commit!r}"
            )

    expected_bundle_ver = f"{plist_ver}+{plist_commit[:12]}" if plist_ver and plist_commit else ""
    if not expected_bundle_ver or plist_bundle_ver != expected_bundle_ver:
        errors.append(
            f"Info.plist field 'CFBundleVersion' mismatch: got {plist_bundle_ver!r}, expected {expected_bundle_ver!r}"
        )

    if not man_dirty or man_dirty != plist_dirty:
        errors.append(
            f"field 'git_dirty' mismatch: manifest={man_dirty!r}, Info.plist={plist_dirty!r}"
        )
    elif not allow_dirty and man_dirty != "clean":
        errors.append(
            f"field 'git_dirty' must be 'clean' (pass --allow-dirty to override): got {man_dirty!r}"
        )

    if not man_channel or man_channel != plist_channel:
        errors.append(
            f"field 'build_channel' mismatch: manifest={man_channel!r}, Info.plist={plist_channel!r}"
        )
    elif man_channel not in ALLOWED_BUILD_CHANNELS:
        errors.append(
            f"field 'build_channel' unsupported: {man_channel!r} not in {sorted(ALLOWED_BUILD_CHANNELS)}"
        )

    if require_license:
        if artifacts.get("bundled_own_license") is not True:
            errors.append("manifest field 'bundled_own_license' is not true")
        own_lic = manifest.get("own_source_license")
        if not isinstance(own_lic, str) or "MIT" not in own_lic:
            errors.append("manifest field 'own_source_license' missing MIT scope notice")

    # Validate honest signing & notarization records against actual mounted .app and .dmg files
    errors.extend(
        validate_signing_and_notarization_claims(
            manifest=manifest,
            app_path=app_path,
            dmg_path=dmg_path,
            build_channel=man_channel,
        )
    )

    # Validate bundled third-party OSS inventory, verbatim license texts, 7 embedded assets,
    # Rust toolchain notices, pinned upstream sources, and Cargo.lock consistency (ZERO binary execution!)
    errors.extend(
        validate_third_party_notices(
            manifest=manifest,
            app_path=app_path,
            repo_third_party_dir=repo_third_party_dir,
            cargo_lock_path=cargo_lock_path,
            verify_cargo_tree=verify_cargo_meta,
        )
    )

    if man_channel == "local-standalone-offline":
        errors.extend(verify_standalone_runtime_static(app_path=app_path, plist=plist, manifest=manifest))

    sig_meta = manifest.get("signing_and_notarization") if isinstance(manifest.get("signing_and_notarization"), dict) else {}
    tp_meta = manifest.get("third_party") if isinstance(manifest.get("third_party"), dict) else {}
    parsed_meta = {
        "app_version": man_ver,
        "source_commit": man_commit,
        "git_dirty": man_dirty,
        "build_channel": man_channel,
        "app_signature_status": str(sig_meta.get("app_signature_status", "")),
        "dmg_signature_status": str(sig_meta.get("dmg_signature_status", "")),
        "notarization_status": str(sig_meta.get("notarization_status", "")),
        "third_party_files_count": str(tp_meta.get("bundled_files_count", "")),
        "third_party_lock_fingerprint": str(tp_meta.get("cargo_lock_normal_deps_sha256", "")),
    }
    return parsed_meta, errors


def verify_missing_runtime_gui_screenshot(
    exe_path: pathlib.Path,
    timeout_secs: float = 10.0,
    keep_output: pathlib.Path | None = None,
) -> list[str]:
    """Repeatable missing-runtime GUI test: empty HOME + minimal PATH, verifies fast exit & valid PNG."""
    errors: list[str] = []
    with tempfile.TemporaryDirectory(prefix="mandroiplayer-missing-rt-gui-") as tmp_dir:
        tmp_path = pathlib.Path(tmp_dir)
        empty_home = tmp_path / "empty-home"
        empty_home.mkdir()
        out_png = keep_output if keep_output is not None else (tmp_path / "missing-runtime.png")
        minimal_env = {
            "HOME": str(empty_home),
            "PATH": "/usr/bin:/bin:/usr/sbin:/sbin",
        }
        t0 = time.monotonic()
        try:
            res = subprocess.run(
                [str(exe_path), "--screenshot", str(out_png)],
                env=minimal_env,
                capture_output=True,
                text=True,
                timeout=timeout_secs,
                check=False,
            )
        except subprocess.TimeoutExpired:
            return [
                f"missing-runtime GUI --screenshot hung and exceeded {timeout_secs:.1f}s timeout"
            ]
        elapsed = time.monotonic() - t0
        if res.returncode != 0:
            errors.append(
                f"missing-runtime GUI --screenshot exited non-zero (rc={res.returncode}, elapsed={elapsed:.2f}s): "
                f"{res.stderr.strip() or res.stdout.strip()}"
            )
            return errors
        if not out_png.is_file():
            errors.append(f"missing-runtime GUI --screenshot did not create PNG: {out_png}")
            return errors
        header = out_png.read_bytes()[:24]
        if len(header) < 24 or header[:8] != b"\x89PNG\r\n\x1a\n" or header[12:16] != b"IHDR":
            errors.append(f"missing-runtime GUI --screenshot produced invalid PNG header: {out_png}")
            return errors
        width, height = struct.unpack(">II", header[16:24])
        if width < 560 or height < 400:
            errors.append(
                f"missing-runtime GUI --screenshot dimensions unexpectedly small: {width}x{height}"
            )
    return errors


REQUIRED_PROBE_SINGLE_KEYS = (
    "runtime_origin",
    "runtime_label",
    "bootable",
    "has_adb",
    "has_emulator",
    "has_avdmanager",
    "has_sdkmanager",
    "searched_roots_count",
    "play_images_count",
)
OPTIONAL_PROBE_SINGLE_KEYS = ("preferred_play_image",)
PROBE_BOOL_KEYS = ("bootable", "has_adb", "has_emulator", "has_avdmanager", "has_sdkmanager")
PROBE_NONNEG_INT_KEYS = ("searched_roots_count", "play_images_count")
NONNEG_INT_RE = re.compile(r"^(?:0|[1-9][0-9]*)$")


def validate_probe_runtime_output(
    returncode: int,
    stdout: str,
    stderr: str,
    expected_meta: dict[str, str],
    summary_out: dict[str, str] | None = None,
) -> list[str]:
    """Strictly validates `--probe-runtime` against the `src/main.rs` CLI contract.

    Enforces:
    - Traceability header (`version`, `commit`, `dirty`, `channel`) appears exactly once and matches manifest/plist
    - Every required single-value key appears EXACTLY ONCE (no missing, no duplicates)
    - Multiple `diagnostic=` lines are explicitly allowed
    - Strict boolean (`true`/`false`) and non-negative integer parsing
    - Strict consistency between `bootable`, `runtime_origin`, `has_adb`, `has_emulator`,
      `play_images_count`, `preferred_play_image`, `diagnostic=Error:`, and process exit code
    """
    errors: list[str] = []
    lines = [l.strip() for l in stdout.splitlines() if l.strip()]
    if not lines:
        return [f"Minimal-PATH --probe-runtime produced empty output (rc={returncode}, stderr={stderr!r})"]

    # 1. Verify traceability header line (4 fields must match Info.plist / manifest / --version)
    hdr_match = PROBE_HEADER_RE.match(lines[0])
    if not hdr_match:
        errors.append(f"--probe-runtime header malformed: {lines[0]!r}")
    else:
        p_ver, p_commit, p_dirty, p_channel = hdr_match.groups()
        if p_ver != expected_meta["app_version"]:
            errors.append(
                f"--probe-runtime field 'version' mismatch: probe={p_ver!r}, expected={expected_meta['app_version']!r}"
            )
        if p_commit != expected_meta["source_commit"]:
            errors.append(
                f"--probe-runtime field 'commit' mismatch: probe={p_commit!r}, expected={expected_meta['source_commit']!r}"
            )
        if p_dirty != expected_meta["git_dirty"]:
            errors.append(
                f"--probe-runtime field 'dirty' mismatch: probe={p_dirty!r}, expected={expected_meta['git_dirty']!r}"
            )
        if p_channel != expected_meta["build_channel"]:
            errors.append(
                f"--probe-runtime field 'channel' mismatch: probe={p_channel!r}, expected={expected_meta['build_channel']!r}"
            )

    # 2. Parse key-value fields strictly (reject duplicate single-value keys; allow multiple `diagnostic=`)
    kv: dict[str, str] = {}
    key_counts: dict[str, int] = {}
    error_diagnostics: list[str] = []
    all_diagnostics: list[str] = []
    for line in lines[1:]:
        if line.startswith("app="):
            errors.append(f"--probe-runtime duplicate header line: {line!r}")
            continue
        if line.startswith("diagnostic="):
            diag = line[len("diagnostic="):]
            all_diagnostics.append(diag)
            if diag.startswith("Error:"):
                error_diagnostics.append(diag)
            continue
        if "=" not in line:
            errors.append(f"--probe-runtime malformed line (expected key=value): {line!r}")
            continue
        k, v = line.split("=", 1)
        k = k.strip()
        v = v.strip()
        key_counts[k] = key_counts.get(k, 0) + 1
        if key_counts[k] > 1:
            errors.append(f"--probe-runtime duplicate single-value key '{k}' (occurrence #{key_counts[k]})")
        kv[k] = v

    # Check required single-value keys are present exactly once
    for req_key in REQUIRED_PROBE_SINGLE_KEYS:
        if req_key not in kv:
            errors.append(f"--probe-runtime missing required single-value key '{req_key}'")

    if "runtime_label" in kv and not kv["runtime_label"]:
        errors.append("--probe-runtime field 'runtime_label' must be non-empty")

    # Validate runtime_origin enum
    origin = kv.get("runtime_origin")
    if origin is not None and origin not in ALLOWED_RUNTIME_ORIGINS:
        errors.append(
            f"--probe-runtime field 'runtime_origin' invalid: got {origin!r}, allowed={sorted(ALLOWED_RUNTIME_ORIGINS)}"
        )

    # Validate strict booleans (`true` / `false` only)
    parsed_bools: dict[str, bool] = {}
    for bkey in PROBE_BOOL_KEYS:
        if bkey in kv:
            val = kv[bkey]
            if val == "true":
                parsed_bools[bkey] = True
            elif val == "false":
                parsed_bools[bkey] = False
            else:
                errors.append(
                    f"--probe-runtime field '{bkey}' invalid boolean: got {val!r}, must be strictly 'true' or 'false'"
                )

    # Validate strict non-negative decimal integers
    parsed_ints: dict[str, int] = {}
    for ikey in PROBE_NONNEG_INT_KEYS:
        if ikey in kv:
            val = kv[ikey]
            if not NONNEG_INT_RE.match(val):
                errors.append(
                    f"--probe-runtime field '{ikey}' invalid non-negative integer: got {val!r}"
                )
            else:
                parsed_ints[ikey] = int(val)

    # 3. Verify exit code and cross-field component consistency
    bootable = parsed_bools.get("bootable")
    has_adb = parsed_bools.get("has_adb")
    has_emulator = parsed_bools.get("has_emulator")
    play_images_count = parsed_ints.get("play_images_count")
    pref_img = kv.get("preferred_play_image")

    if play_images_count is not None:
        if play_images_count >= 1 and (pref_img is None or not pref_img):
            errors.append(
                f"--probe-runtime inconsistent: play_images_count={play_images_count} requires non-empty 'preferred_play_image'"
            )
        if play_images_count == 0 and pref_img is not None:
            errors.append(
                f"--probe-runtime inconsistent: play_images_count=0 must not report 'preferred_play_image={pref_img}'"
            )

    if origin == "Missing":
        if has_adb is True:
            errors.append("--probe-runtime inconsistent: runtime_origin=Missing contradicts has_adb=true")
        if has_emulator is True:
            errors.append("--probe-runtime inconsistent: runtime_origin=Missing contradicts has_emulator=true")
        if play_images_count is not None and play_images_count > 0:
            errors.append(
                f"--probe-runtime inconsistent: runtime_origin=Missing contradicts play_images_count={play_images_count}"
            )

    if returncode not in (0, 2):
        errors.append(
            f"--probe-runtime exit code invalid: rc={returncode} (contract allows only 0 for bootable=true or 2 for bootable=false)"
        )
    elif bootable is True:
        if returncode != 0:
            errors.append(
                f"--probe-runtime inconsistent: bootable=true requires exit code 0, got rc={returncode}"
            )
        if origin == "Missing":
            errors.append(
                "--probe-runtime inconsistent: bootable=true contradicts runtime_origin=Missing"
            )
        if has_adb is not True:
            errors.append(
                f"--probe-runtime inconsistent: bootable=true requires has_adb=true, got {kv.get('has_adb')!r}"
            )
        if has_emulator is not True:
            errors.append(
                f"--probe-runtime inconsistent: bootable=true requires has_emulator=true, got {kv.get('has_emulator')!r}"
            )
        if play_images_count is None or play_images_count < 1:
            errors.append(
                f"--probe-runtime inconsistent: bootable=true requires play_images_count>=1, got {kv.get('play_images_count')!r}"
            )
        if error_diagnostics:
            errors.append(
                f"--probe-runtime inconsistent: bootable=true contradicts error diagnostics {error_diagnostics!r}"
            )
    elif bootable is False:
        if returncode != 2:
            errors.append(
                f"--probe-runtime inconsistent: bootable=false requires exit code 2, got rc={returncode}"
            )
        if not error_diagnostics:
            errors.append(
                "--probe-runtime inconsistent: bootable=false must report at least one 'diagnostic=Error:...' item"
            )
        if (
            origin in ("Bundled", "LocalDevEnvironment")
            and has_adb is True
            and has_emulator is True
            and play_images_count is not None
            and play_images_count >= 1
        ):
            errors.append(
                "--probe-runtime inconsistent: bootable=false contradicts all required components present "
                f"(runtime_origin={origin}, has_adb=true, has_emulator=true, play_images_count={play_images_count})"
            )

    if summary_out is not None:
        summary_out["runtime_origin"] = str(origin or "unknown")
        summary_out["bootable"] = str(kv.get("bootable", "unknown"))
        summary_out["has_adb"] = str(kv.get("has_adb", "unknown"))
        summary_out["has_emulator"] = str(kv.get("has_emulator", "unknown"))
        summary_out["play_images_count"] = str(kv.get("play_images_count", "unknown"))
        summary_out["error_diagnostics_count"] = str(len(error_diagnostics))
        summary_out["bootable_status"] = (
            "bootable=true (ready to boot)"
            if bootable is True
            else "bootable=false (missing required runtime components, NOT bootable)"
        )

    return errors


def verify_runtime_execution_phase(
    mount_point: pathlib.Path,
    expected_meta: dict[str, str],
    check_missing_runtime_gui: bool = False,
    screenshot_out: pathlib.Path | None = None,
    summary_out: dict[str, str] | None = None,
) -> list[str]:
    """Phase 2: Execute mounted bundle binary ONLY AFTER Phase 1 succeeded with 0 errors."""
    errors: list[str] = []
    exe = mount_point / "MandroiPlayer.app" / "Contents" / "MacOS" / "MandroiPlayer"
    minimal_env = {
        "HOME": os.environ.get("HOME", ""),
        "PATH": "/usr/bin:/bin:/usr/sbin:/sbin",
    }

    ver = subprocess.run(
        [str(exe), "--version"],
        env=minimal_env,
        capture_output=True,
        text=True,
        timeout=15,
        check=False,
    )
    if ver.returncode != 0:
        errors.append(f"Minimal-PATH --version failed: rc={ver.returncode}, stderr={ver.stderr.strip()!r}")
    else:
        line = ver.stdout.strip().splitlines()[0] if ver.stdout.strip() else ""
        m = VERSION_OUT_RE.match(line)
        if not m:
            errors.append(f"Minimal-PATH --version malformed output: {line!r}")
        else:
            cli_ver, cli_commit, cli_dirty, cli_channel = m.groups()
            if cli_ver != expected_meta["app_version"]:
                errors.append(
                    f"CLI --version field 'app_version' mismatch: cli={cli_ver!r}, expected={expected_meta['app_version']!r}"
                )
            if cli_commit != expected_meta["source_commit"]:
                errors.append(
                    f"CLI --version field 'source_commit' mismatch: cli={cli_commit!r}, expected={expected_meta['source_commit']!r}"
                )
            if cli_dirty != expected_meta["git_dirty"]:
                errors.append(
                    f"CLI --version field 'git_dirty' mismatch: cli={cli_dirty!r}, expected={expected_meta['git_dirty']!r}"
                )
            if cli_channel != expected_meta["build_channel"]:
                errors.append(
                    f"CLI --version field 'build_channel' mismatch: cli={cli_channel!r}, expected={expected_meta['build_channel']!r}"
                )

    is_standalone = expected_meta.get("build_channel") == "local-standalone-offline"
    with tempfile.TemporaryDirectory(prefix="mandroiplayer-probe-home-") as empty_home_str:
        probe_env = (
            {
                "HOME": empty_home_str,
                "PATH": "/usr/bin:/bin:/usr/sbin:/sbin",
            }
            if is_standalone
            else minimal_env
        )
        probe = subprocess.run(
            [str(exe), "--probe-runtime"],
            env=probe_env,
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
    errors.extend(
        validate_probe_runtime_output(
            probe.returncode, probe.stdout, probe.stderr, expected_meta, summary_out=summary_out
        )
    )
    if is_standalone and summary_out is not None:
        if summary_out.get("runtime_origin") != "Bundled":
            errors.append(
                f"standalone --probe-runtime under empty HOME must report runtime_origin=Bundled, "
                f"got {summary_out.get('runtime_origin')!r}"
            )
        if summary_out.get("bootable") != "true":
            errors.append(
                f"standalone --probe-runtime under empty HOME must report bootable=true, "
                f"got {summary_out.get('bootable')!r}"
            )

    if check_missing_runtime_gui:
        errors.extend(
            verify_missing_runtime_gui_screenshot(
                exe_path=exe,
                timeout_secs=10.0,
                keep_output=screenshot_out,
            )
        )

    return errors


def verify_bundle_end_to_end(
    dmg_path: pathlib.Path,
    manifest_path: pathlib.Path,
    mount_point: pathlib.Path | None,
    repo_license_path: pathlib.Path,
    expected_commit: str | None,
    require_license: bool,
    verify_dmg_cmd: bool = True,
    verify_cargo_meta: bool = True,
    allow_dirty: bool = False,
    check_missing_runtime_gui: bool = False,
    screenshot_out: pathlib.Path | None = None,
    summary_out: dict[str, str] | None = None,
    repo_third_party_dir: pathlib.Path = DEFAULT_REPO_THIRD_PARTY,
    cargo_lock_path: pathlib.Path = DEFAULT_CARGO_LOCK,
) -> list[str]:
    """Strict 2-phase verification. Never executes bundle binary if Phase 1 fails."""
    mounted_here = False
    resolved_mp = mount_point

    if resolved_mp is None:
        # Verify DMG before attaching
        if verify_dmg_cmd:
            dmg_errs = verify_dmg_integrity(dmg_path)
            if dmg_errs:
                return dmg_errs
        attach = subprocess.run(
            ["hdiutil", "attach", "-nobrowse", "-readonly", "-plist", str(dmg_path)],
            capture_output=True,
            check=False,
        )
        if attach.returncode != 0:
            return [f"hdiutil attach failed: {attach.stderr.decode('utf-8', errors='replace').strip()}"]
        plist = plistlib.loads(attach.stdout)
        for ent in plist.get("system-entities", []):
            if "mount-point" in ent:
                resolved_mp = pathlib.Path(ent["mount-point"])
                mounted_here = True
                break

    if resolved_mp is None:
        return ["Could not resolve mounted DMG volume path"]

    try:
        expected_meta, phase1_errs = verify_static_phase(
            dmg_path=dmg_path,
            mount_point=resolved_mp,
            manifest_path=manifest_path,
            repo_license_path=repo_license_path,
            expected_commit=expected_commit,
            require_license=require_license,
            verify_provenance=(not mounted_here),
            verify_dmg_cmd=(verify_dmg_cmd and not mounted_here),
            verify_cargo_meta=verify_cargo_meta,
            allow_dirty=allow_dirty,
            repo_third_party_dir=repo_third_party_dir,
            cargo_lock_path=cargo_lock_path,
        )
        # HARD GATE: NEVER execute the mounted binary if ANY static/integrity check failed
        # OR if Phase 1 did not produce complete verified traceability metadata!
        required_meta_keys = ("app_version", "source_commit", "git_dirty", "build_channel")
        if phase1_errs or any(not expected_meta.get(k) for k in required_meta_keys):
            if not phase1_errs:
                return ["Phase 1 did not produce complete verified metadata; refusing Phase 2 execution"]
            return phase1_errs

        if summary_out is not None:
            for k in (
                "app_signature_status",
                "dmg_signature_status",
                "notarization_status",
                "third_party_files_count",
                "third_party_lock_fingerprint",
            ):
                if expected_meta.get(k):
                    summary_out[k] = expected_meta[k]

        return verify_runtime_execution_phase(
            resolved_mp,
            expected_meta,
            check_missing_runtime_gui=check_missing_runtime_gui,
            screenshot_out=screenshot_out,
            summary_out=summary_out,
        )
    finally:
        if mounted_here:
            subprocess.run(["hdiutil", "detach", str(resolved_mp), "-quiet"], check=False)


# ============================================================================
# Isolated Negative & Positive Unit Tests (`--test`)
# ============================================================================


class VerifyDmgBundleTests(unittest.TestCase):
    def test_hypervisor_requires_boolean_true(self):
        for value in (False, "true", 1, True):
            self.assertEqual(has_hypervisor(plistlib.dumps({"com.apple.security.hypervisor": value})), value is True)

    def test_empty_runtime_rejected(self):
        root = self.tmp / "Contents/Resources/runtime"
        (root / ".standalone-runtime").parent.mkdir(parents=True)
        (root / ".standalone-runtime").touch()
        for rel in ("platform-tools/adb", "emulator/emulator", *(
                "system-images/android-37/google_apis_playstore/arm64-v8a/" + n
                for n in ("system.img", "kernel-ranchu", "ramdisk.img"))):
            path = root / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.touch(mode=0o755)
        errors = verify_standalone_runtime_static(self.tmp, {"MandroiPlayerRuntimeMode": "bundled-standalone"},
            {"standalone_runtime": {"runtime_mode": "bundled-standalone", "no_external_fallback": True}})
        self.assertTrue(any("qemu-system-aarch64" in e for e in errors))
        self.assertIn("empty image: system.img", errors)

    COMMIT_VALID = "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2"

    def setUp(self) -> None:
        self.tmp = pathlib.Path(tempfile.mkdtemp(prefix="mandroiplayer-dmg-verify-test-"))
        self.canary_file = self.tmp / "BINARY_WAS_EXECUTED.canary"
        self.repo_license = self.tmp / "REPO_LICENSE"
        self.repo_license.write_text(DEFAULT_REPO_LICENSE.read_text(encoding="utf-8"), encoding="utf-8")

        self.dmg_path = self.tmp / "MandroiPlayer.dmg"
        self.dmg_path.write_bytes(b"fake-dmg-image-bytes-for-unit-test")

        self.mount_dir = self.tmp / "mounted-vol"
        self.mount_dir.mkdir()
        os.symlink("/Applications", self.mount_dir / "Applications")

        self.app_dir = self.mount_dir / "MandroiPlayer.app"
        (self.app_dir / "Contents" / "MacOS").mkdir(parents=True)
        (self.app_dir / "Contents" / "Resources").mkdir(parents=True)

        # Fake executable writes canary file whenever executed, and outputs valid --version / --probe-runtime
        self.exe_path = self.app_dir / "Contents" / "MacOS" / "MandroiPlayer"
        self._write_fake_exe(probe_body=self._valid_bootable_probe_body())
        (self.app_dir / "Contents" / "Resources" / "AppIcon.icns").write_bytes(b"icns")
        (self.app_dir / "Contents" / "Resources" / "LICENSE").write_bytes(self.repo_license.read_bytes())
        self.repo_third_party = self.tmp / "repo_third_party"
        shutil.copytree(DEFAULT_REPO_THIRD_PARTY, self.repo_third_party)
        self.bundled_third_party = self.app_dir / "Contents" / "Resources" / "third_party"
        shutil.copytree(DEFAULT_REPO_THIRD_PARTY, self.bundled_third_party)
        self.cargo_lock = self.tmp / "Cargo.lock"
        shutil.copy2(DEFAULT_CARGO_LOCK, self.cargo_lock)

        plist_data = {
            "CFBundleName": "MandroiPlayer",
            "CFBundleDisplayName": "MandroiPlayer",
            "CFBundleIdentifier": "io.github.jeromychu23.mandroiplayer",
            "CFBundleVersion": f"0.1.0+{self.COMMIT_VALID[:12]}",
            "CFBundleShortVersionString": "0.1.0",
            "CFBundleExecutable": "MandroiPlayer",
            "CFBundlePackageType": "APPL",
            "MandroiPlayerSourceCommit": self.COMMIT_VALID,
            "MandroiPlayerGitDirty": "clean",
            "MandroiPlayerBuildChannel": "local-dev-prototype",
        }
        with (self.app_dir / "Contents" / "Info.plist").open("wb") as f:
            plistlib.dump(plist_data, f)

        subprocess.run(["codesign", "--force", "--deep", "--sign", "-", str(self.app_dir)], check=True, capture_output=True)

        self.manifest_path = self.tmp / "build-manifest.json"
        self._write_manifest()

    def _build_probe_body(
        self,
        *,
        version: str = "0.1.0",
        commit: str | None = None,
        dirty: str = "clean",
        channel: str = "local-dev-prototype",
        runtime_origin: str = "LocalDevEnvironment",
        runtime_label: str = "Local Dev SDK",
        bootable: str = "true",
        has_adb: str = "true",
        has_emulator: str = "true",
        has_avdmanager: str = "false",
        has_sdkmanager: str = "false",
        searched_roots_count: str = "3",
        play_images_count: str = "1",
        preferred_play_image: str | None = "android-37.0 rev=7",
        diagnostics: list[str] | None = None,
        extra_lines: list[str] | None = None,
        omit_keys: set[str] | None = None,
        exit_code: int = 0,
    ) -> str:
        c = commit if commit is not None else self.COMMIT_VALID
        omitted = omit_keys or set()
        lines = [
            f"app=MandroiPlayer version={version} commit={c} dirty={dirty} channel={channel}"
        ]
        pairs: list[tuple[str, str]] = [
            ("runtime_origin", runtime_origin),
            ("runtime_label", runtime_label),
            ("bootable", bootable),
            ("has_adb", has_adb),
            ("has_emulator", has_emulator),
            ("has_avdmanager", has_avdmanager),
            ("has_sdkmanager", has_sdkmanager),
            ("searched_roots_count", searched_roots_count),
            ("play_images_count", play_images_count),
        ]
        if preferred_play_image is not None:
            pairs.append(("preferred_play_image", preferred_play_image))
        for k, v in pairs:
            if k not in omitted:
                lines.append(f"{k}={v}")
        for d in diagnostics or []:
            lines.append(f"diagnostic={d}")
        for ex in extra_lines or []:
            lines.append(ex)
        body = "".join(f'  echo "{ln}"\n' for ln in lines)
        body += f"  exit {exit_code}\n"
        return body

    def _valid_bootable_probe_body(self) -> str:
        return self._build_probe_body(
            diagnostics=["Warning:LOCAL_DEV_RUNTIME_ONLY local dev SDK only"],
            exit_code=0,
        )

    def _write_fake_exe(self, version_line: str | None = None, probe_body: str = "") -> None:
        vline = version_line or f"MandroiPlayer v0.1.0 (commit={self.COMMIT_VALID}, state=clean, channel=local-dev-prototype)"
        self.exe_path.write_text(
            f"""#!/bin/sh
echo executed >> "{self.canary_file}"
if [ "$1" = "--version" ]; then
  echo "{vline}"
  exit 0
fi
if [ "$1" = "--probe-runtime" ]; then
{probe_body}
fi
exit 0
""",
            encoding="utf-8",
        )
        os.chmod(self.exe_path, 0o755)

    def _resign_and_sync_manifest(self) -> None:
        subprocess.run(["codesign", "--force", "--deep", "--sign", "-", str(self.app_dir)], check=True, capture_output=True)
        self._write_manifest()

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def _build_third_party_manifest_block(self) -> dict[str, object]:
        tp_dir = self.bundled_third_party
        inv = json.loads((tp_dir / "inventory.json").read_text(encoding="utf-8"))
        bundled_files = {
            f.relative_to(tp_dir).as_posix(): sha256_file(f)
            for f in sorted(tp_dir.rglob("*"))
            if f.is_file()
        }
        tc = inv.get("rust_toolchain", {})
        tc_files = []
        if isinstance(tc, dict):
            clib = tc.get("copyright_library_file", {})
            if isinstance(clib, dict) and clib.get("bundled_path"):
                tc_files.append(clib["bundled_path"])
            for sl in tc.get("sysroot_license_files", []):
                if isinstance(sl, dict) and sl.get("bundled_path"):
                    tc_files.append(sl["bundled_path"])
        return {
            "bundle_dir": "Contents/Resources/third_party",
            "inventory_path": "Contents/Resources/third_party/inventory.json",
            "inventory_sha256": bundled_files.get("inventory.json", ""),
            "notices_path": "Contents/Resources/third_party/THIRD_PARTY_NOTICES.md",
            "notices_sha256": bundled_files.get("THIRD_PARTY_NOTICES.md", ""),
            "cargo_lock_normal_deps_sha256": inv.get("cargo_lock_normal_deps_sha256", ""),
            "normal_dependencies_count": len(inv.get("normal_dependencies", [])),
            "embedded_assets_count": len(inv.get("embedded_assets", [])),
            "rust_toolchain_rlibs_count": len(tc.get("linked_rlibs", [])) if isinstance(tc, dict) else 0,
            "license_text_gaps_count": len(inv.get("license_text_gaps", [])),
            "toolchain_notice_files": tc_files,
            "bundled_files_count": len(bundled_files),
            "bundled_files": bundled_files,
            "scope_note": "Covers MandroiPlayer launcher open-source dependencies, embedded assets, and Rust toolchain notices only; excludes external local Android SDK, Android system images, and Google Play Store / GMS.",
        }

    def _write_manifest(self, **overrides: object) -> None:
        sig_spec = load_signing_notarization_spec()["local-dev-prototype"]
        data = {
            "app_name": "MandroiPlayer",
            "app_version": "0.1.0",
            "own_source_license": "MIT (applies only to MandroiPlayer original source code)",
            "source_commit": self.COMMIT_VALID,
            "git_dirty": "clean",
            "build_channel": "local-dev-prototype",
            "artifacts": {
                "app_bundle": "dist/MandroiPlayer.app",
                "dmg_file": "dist/MandroiPlayer.dmg",
                "dmg_size_bytes": self.dmg_path.stat().st_size,
                "dmg_sha256": sha256_file(self.dmg_path),
                "executable_sha256": sha256_file(self.exe_path),
                "bundled_own_license": True,
                "bundled_third_party_notices": True,
            },
            "third_party": self._build_third_party_manifest_block(),
            "signing_and_notarization": {
                "app_signature_status": sig_spec["app_signature_status"],
                "app_signature_detail": sig_spec["app_signature_detail"],
                "dmg_signature_status": sig_spec["dmg_signature_status"],
                "dmg_signature_detail": sig_spec["dmg_signature_detail"],
                "notarization_status": sig_spec["notarization_status"],
                "notarization_detail": sig_spec["notarization_detail"],
            },
            "local_dev_dependencies": [],
            "local_dev_vs_public_release_difference": {
                "local_dev_prototype": sig_spec["local_dev_prototype"],
                "public_github_release_blockers": [
                    "P0 remains unpassed.",
                ],
            },
        }
        for k, v in overrides.items():
            if k in data["artifacts"]:
                data["artifacts"][k] = v
            elif k in data["signing_and_notarization"]:
                data["signing_and_notarization"][k] = v
            else:
                data[k] = v
        self.manifest_path.write_text(json.dumps(data, indent=2), encoding="utf-8")

    def _mock_provenance_ok(self) -> mock._patch:
        return mock.patch(f"{__name__}.verify_mount_provenance", return_value=[])

    # --- Positive baseline ---

    def test_positive_valid_bundle_and_manifest_pass_and_execute_cli(self) -> None:
        with self._mock_provenance_ok():
            errs = verify_bundle_end_to_end(
                dmg_path=self.dmg_path,
                manifest_path=self.manifest_path,
                mount_point=self.mount_dir,
                repo_license_path=self.repo_license,
                expected_commit=self.COMMIT_VALID,
                require_license=True,
                verify_dmg_cmd=False,
                verify_cargo_meta=False,
            )
        self.assertEqual(errs, [])
        self.assertTrue(self.canary_file.exists(), "Phase 2 must execute binary after Phase 1 passes")

    # --- 5 Manifest tampering negative tests (zero binary execution!) ---

    def test_negative_manifest_source_commit_40_zeros_rejected_without_exec(self) -> None:
        self._write_manifest(source_commit="0" * 40)
        with self._mock_provenance_ok():
            errs = verify_bundle_end_to_end(
                self.dmg_path, self.manifest_path, self.mount_dir, self.repo_license,
                self.COMMIT_VALID, True, verify_dmg_cmd=False, verify_cargo_meta=False,
            )
        self.assertTrue(any("source_commit" in e for e in errs), errs)
        self.assertFalse(self.canary_file.exists(), "binary must NEVER run when source_commit fails")

    def test_negative_manifest_git_dirty_tampered_rejected_without_exec(self) -> None:
        self._write_manifest(git_dirty="dirty")
        with self._mock_provenance_ok():
            errs = verify_bundle_end_to_end(
                self.dmg_path, self.manifest_path, self.mount_dir, self.repo_license,
                self.COMMIT_VALID, True, verify_dmg_cmd=False, verify_cargo_meta=False,
            )
        self.assertTrue(any("git_dirty" in e for e in errs), errs)
        self.assertFalse(self.canary_file.exists(), "binary must NEVER run when git_dirty fails")

    def test_negative_manifest_app_version_tampered_rejected_without_exec(self) -> None:
        self._write_manifest(app_version="9.9.9")
        with self._mock_provenance_ok():
            errs = verify_bundle_end_to_end(
                self.dmg_path, self.manifest_path, self.mount_dir, self.repo_license,
                self.COMMIT_VALID, True, verify_dmg_cmd=False, verify_cargo_meta=False,
            )
        self.assertTrue(any("app_version" in e for e in errs), errs)
        self.assertFalse(self.canary_file.exists(), "binary must NEVER run when app_version fails")

    def test_negative_manifest_build_channel_tampered_rejected_without_exec(self) -> None:
        self._write_manifest(build_channel="wrong")
        with self._mock_provenance_ok():
            errs = verify_bundle_end_to_end(
                self.dmg_path, self.manifest_path, self.mount_dir, self.repo_license,
                self.COMMIT_VALID, True, verify_dmg_cmd=False, verify_cargo_meta=False,
            )
        self.assertTrue(any("build_channel" in e for e in errs), errs)
        self.assertFalse(self.canary_file.exists(), "binary must NEVER run when build_channel fails")

    def test_negative_manifest_executable_sha256_64_zeros_rejected_without_exec(self) -> None:
        self._write_manifest(executable_sha256="0" * 64)
        with self._mock_provenance_ok():
            errs = verify_bundle_end_to_end(
                self.dmg_path, self.manifest_path, self.mount_dir, self.repo_license,
                self.COMMIT_VALID, True, verify_dmg_cmd=False, verify_cargo_meta=False,
            )
        self.assertTrue(any("executable_sha256" in e for e in errs), errs)
        self.assertFalse(self.canary_file.exists(), "binary must NEVER run when executable_sha256 fails")

    # --- Independent mount provenance negative test (NOT mocked!) ---

    def test_negative_unmounted_temp_copy_mount_point_rejected_without_exec(self) -> None:
        # Calls real `verify_mount_provenance` (`hdiutil info -plist`) against temp dir not backed by DMG
        errs = verify_bundle_end_to_end(
            self.dmg_path, self.manifest_path, self.mount_dir, self.repo_license,
            self.COMMIT_VALID, True, verify_dmg_cmd=False, verify_cargo_meta=False,
        )
        self.assertTrue(any("mount_provenance" in e for e in errs), errs)
        self.assertFalse(self.canary_file.exists(), "binary must NEVER run on unverified mount copy")

    # --- Independent truncated LICENSE negative test (isolated from mount failure!) ---

    def test_negative_truncated_license_resigned_rejected_independently_without_exec(self) -> None:
        # Truncate bundled LICENSE to title + first sentence and re-sign ad-hoc so codesign passes!
        truncated = "MIT License\n\nCopyright (c) 2026 MandroiPlayer contributors\n\nPermission is hereby granted, free of charge.\n"
        (self.app_dir / "Contents" / "Resources" / "LICENSE").write_text(truncated, encoding="utf-8")
        subprocess.run(["codesign", "--force", "--deep", "--sign", "-", str(self.app_dir)], check=True, capture_output=True)
        # Keep executable_sha256 & mount provenance valid so ONLY the truncated LICENSE triggers failure
        self._write_manifest()
        with self._mock_provenance_ok():
            errs = verify_bundle_end_to_end(
                self.dmg_path, self.manifest_path, self.mount_dir, self.repo_license,
                self.COMMIT_VALID, True, verify_dmg_cmd=False, verify_cargo_meta=False,
            )
        self.assertEqual(len(errs), 1, f"Expected ONLY LICENSE mismatch error, got: {errs}")
        self.assertIn("LICENSE mismatch", errs[0])
        self.assertFalse(self.canary_file.exists(), "binary must NEVER run when LICENSE is truncated")

    # --- Expected commit mismatch & CLI --version mismatch ---

    def test_negative_expected_commit_mismatch_rejected_without_exec(self) -> None:
        different_commit = "f" * 40
        with self._mock_provenance_ok():
            errs = verify_bundle_end_to_end(
                self.dmg_path, self.manifest_path, self.mount_dir, self.repo_license,
                different_commit, True, verify_dmg_cmd=False, verify_cargo_meta=False,
            )
        self.assertTrue(any("--expected-commit" in e for e in errs), errs)
        self.assertFalse(self.canary_file.exists(), "binary must NEVER run when expected commit mismatches")

    def test_negative_cli_version_mismatch_rejected(self) -> None:
        # Phase 1 passes cleanly, but CLI reports wrong commit
        self._write_fake_exe(
            version_line=f"MandroiPlayer v0.1.0 (commit={'b'*40}, state=clean, channel=local-dev-prototype)",
            probe_body=self._valid_bootable_probe_body(),
        )
        self._resign_and_sync_manifest()
        with self._mock_provenance_ok():
            errs = verify_bundle_end_to_end(
                self.dmg_path, self.manifest_path, self.mount_dir, self.repo_license,
                self.COMMIT_VALID, True, verify_dmg_cmd=False, verify_cargo_meta=False,
            )
        self.assertTrue(any("CLI --version field 'source_commit' mismatch" in e for e in errs), errs)

    # --- Invalid / Empty / Non-Object Manifest Negative Tests (ZERO binary execution!) ---

    def _assert_invalid_manifest_rejected_without_exec(self, raw_content: str | None) -> list[str]:
        if self.canary_file.exists():
            self.canary_file.unlink()
        if raw_content is None:
            if self.manifest_path.exists():
                self.manifest_path.unlink()
        else:
            self.manifest_path.write_text(raw_content, encoding="utf-8")
        with self._mock_provenance_ok():
            errs = verify_bundle_end_to_end(
                self.dmg_path, self.manifest_path, self.mount_dir, self.repo_license,
                self.COMMIT_VALID, True, verify_dmg_cmd=False, verify_cargo_meta=False,
            )
        self.assertTrue(len(errs) >= 1, f"Expected failure for manifest={raw_content!r}, got []")
        self.assertFalse(
            self.canary_file.exists(),
            f"Binary execution count MUST be 0 for invalid manifest={raw_content!r}",
        )
        return errs

    def test_negative_invalid_manifest_top_level_values_zero_exec(self) -> None:
        cases = [
            None,       # missing file
            "",         # empty file
            "{}",       # empty JSON object
            "[]",       # empty list
            "null",     # JSON null
            "false",    # JSON boolean false
            "0",        # JSON number 0
            '""',       # empty JSON string
            "[1]",      # non-empty list
            '"wrong"',  # non-empty string
            "1",        # non-zero number
        ]
        for raw in cases:
            with self.subTest(manifest=raw):
                self._assert_invalid_manifest_rejected_without_exec(raw)

    def test_negative_manifest_artifacts_wrong_type_and_missing_fields_zero_exec(self) -> None:
        # Case 1: artifacts is a list instead of object
        bad1 = json.loads(self.manifest_path.read_text(encoding="utf-8"))
        bad1["artifacts"] = []
        errs1 = self._assert_invalid_manifest_rejected_without_exec(json.dumps(bad1))
        self.assertTrue(any("artifacts" in e for e in errs1), errs1)

        # Case 2: artifacts missing required keys
        bad2 = json.loads(self.manifest_path.read_text(encoding="utf-8"))
        bad2["artifacts"] = {"app_bundle": "dist/MandroiPlayer.app"}
        errs2 = self._assert_invalid_manifest_rejected_without_exec(json.dumps(bad2))
        self.assertTrue(any("dmg_size_bytes" in e for e in errs2), errs2)
        self.assertTrue(any("dmg_sha256" in e for e in errs2), errs2)
        self.assertTrue(any("executable_sha256" in e for e in errs2), errs2)

        # Case 3: dmg_size_bytes is boolean instead of int
        bad3 = json.loads(self.manifest_path.read_text(encoding="utf-8"))
        bad3["artifacts"]["dmg_size_bytes"] = True
        errs3 = self._assert_invalid_manifest_rejected_without_exec(json.dumps(bad3))
        self.assertTrue(any("dmg_size_bytes" in e for e in errs3), errs3)

    # --- Signing & Notarization Honesty Negative Tests (ZERO binary execution!) ---

    def test_negative_missing_signing_and_notarization_fields_zero_exec(self) -> None:
        bad = json.loads(self.manifest_path.read_text(encoding="utf-8"))
        del bad["signing_and_notarization"]
        errs = self._assert_invalid_manifest_rejected_without_exec(json.dumps(bad))
        self.assertTrue(any("signing_and_notarization" in e for e in errs), errs)

    def test_negative_false_dmg_signed_claim_zero_exec(self) -> None:
        self._write_manifest(dmg_signature_status="ad-hoc-signed")
        with self._mock_provenance_ok():
            errs = verify_bundle_end_to_end(
                self.dmg_path, self.manifest_path, self.mount_dir, self.repo_license,
                self.COMMIT_VALID, True, verify_dmg_cmd=False, verify_cargo_meta=False,
            )
        self.assertTrue(any("dmg_signature_status" in e for e in errs), errs)
        self.assertFalse(self.canary_file.exists(), "binary must NEVER run when DMG signing claim is false")

    def test_negative_false_developer_id_app_signature_claim_zero_exec(self) -> None:
        self._write_manifest(app_signature_status="developer-id-signed")
        with self._mock_provenance_ok():
            errs = verify_bundle_end_to_end(
                self.dmg_path, self.manifest_path, self.mount_dir, self.repo_license,
                self.COMMIT_VALID, True, verify_dmg_cmd=False, verify_cargo_meta=False,
            )
        self.assertTrue(any("app_signature_status" in e for e in errs), errs)
        self.assertFalse(self.canary_file.exists(), "binary must NEVER run when app Developer ID claim is false")

    def test_negative_false_notarized_claim_zero_exec(self) -> None:
        self._write_manifest(notarization_status="notarized")
        with self._mock_provenance_ok():
            errs = verify_bundle_end_to_end(
                self.dmg_path, self.manifest_path, self.mount_dir, self.repo_license,
                self.COMMIT_VALID, True, verify_dmg_cmd=False, verify_cargo_meta=False,
            )
        self.assertTrue(any("notarization_status" in e for e in errs), errs)
        self.assertFalse(self.canary_file.exists(), "binary must NEVER run when notarization claim is false")

    def test_negative_tampered_local_dev_prototype_signed_notarized_prose_zero_exec(self) -> None:
        bad = json.loads(self.manifest_path.read_text(encoding="utf-8"))
        bad["local_dev_vs_public_release_difference"]["local_dev_prototype"] = (
            "DMG is Developer ID signed and notarized."
        )
        errs = self._assert_invalid_manifest_rejected_without_exec(json.dumps(bad))
        self.assertTrue(any("local_dev_prototype" in e for e in errs), errs)

    def test_negative_tampered_notarization_detail_single_field_zero_exec(self) -> None:
        # Only tamper notarization_detail while keeping all *_status fields and all other files valid
        for forged in (
            "Apple notarization was successful.",
            "Apple notarization succeeded for both artifacts.",
        ):
            with self.subTest(notarization_detail=forged):
                self._write_manifest()
                bad = json.loads(self.manifest_path.read_text(encoding="utf-8"))
                bad["signing_and_notarization"]["notarization_detail"] = forged
                errs = self._assert_invalid_manifest_rejected_without_exec(json.dumps(bad))
                self.assertTrue(
                    any("signing_and_notarization.notarization_detail" in e for e in errs),
                    errs,
                )

    def test_negative_tampered_app_signature_detail_single_field_zero_exec(self) -> None:
        # Only tamper app_signature_detail while keeping all *_status fields and all other files valid
        bad = json.loads(self.manifest_path.read_text(encoding="utf-8"))
        bad["signing_and_notarization"]["app_signature_detail"] = "The application is unsigned."
        errs = self._assert_invalid_manifest_rejected_without_exec(json.dumps(bad))
        self.assertTrue(
            any("signing_and_notarization.app_signature_detail" in e for e in errs),
            errs,
        )

    def test_negative_tampered_dmg_signature_detail_single_field_zero_exec(self) -> None:
        # Only tamper dmg_signature_detail while keeping all *_status fields and all other files valid
        bad = json.loads(self.manifest_path.read_text(encoding="utf-8"))
        bad["signing_and_notarization"]["dmg_signature_detail"] = (
            "The disk image carries a valid Developer ID signature."
        )
        errs = self._assert_invalid_manifest_rejected_without_exec(json.dumps(bad))
        self.assertTrue(
            any("signing_and_notarization.dmg_signature_detail" in e for e in errs),
            errs,
        )

    def test_negative_actual_dmg_signature_mismatch_zero_exec(self) -> None:
        with (
            self._mock_provenance_ok(),
            mock.patch(f"{__name__}.verify_dmg_integrity", return_value=[]),
            mock.patch(f"{__name__}.inspect_dmg_signature_status", return_value=("developer-id-signed", "mock")),
        ):
            errs = verify_bundle_end_to_end(
                self.dmg_path, self.manifest_path, self.mount_dir, self.repo_license,
                self.COMMIT_VALID, True, verify_dmg_cmd=True, verify_cargo_meta=False,
            )
        self.assertTrue(any("actual .dmg signature mismatch" in e for e in errs), errs)
        self.assertFalse(self.canary_file.exists(), "binary must NEVER run when actual DMG signature mismatches manifest")

    # --- Strict `--probe-runtime` Contract Negative & Dual Positive Tests ---

    def _run_with_probe_body(
        self, probe_body: str, summary_out: dict[str, str] | None = None
    ) -> list[str]:
        self._write_fake_exe(probe_body=probe_body)
        self._resign_and_sync_manifest()
        with self._mock_provenance_ok():
            return verify_bundle_end_to_end(
                self.dmg_path, self.manifest_path, self.mount_dir, self.repo_license,
                self.COMMIT_VALID, True, verify_dmg_cmd=False, verify_cargo_meta=False,
                summary_out=summary_out,
            )

    def test_positive_probe_runtime_valid_missing_runtime_with_multiple_diagnostics_exit_2_passes(self) -> None:
        summary: dict[str, str] = {}
        errs = self._run_with_probe_body(
            self._build_probe_body(
                runtime_origin="LocalDevEnvironment",
                bootable="false",
                has_adb="false",
                has_emulator="false",
                play_images_count="0",
                preferred_play_image=None,
                diagnostics=[
                    "Error:MISSING_EMULATOR emulator not found",
                    "Error:MISSING_ADB adb not found",
                    "Error:MISSING_PLAY_IMAGE play image not found",
                    "Warning:LOCAL_DEV_RUNTIME_ONLY local dev SDK",
                ],
                exit_code=2,
            ),
            summary_out=summary,
        )
        self.assertEqual(errs, [], f"Valid multi-diagnostic missing-runtime (bootable=false, rc=2) must pass: {errs}")
        self.assertEqual(summary["runtime_origin"], "LocalDevEnvironment")
        self.assertEqual(summary["bootable"], "false")
        self.assertIn("NOT bootable", summary["bootable_status"])

    def test_negative_probe_runtime_wrong_exit_code_77_rejected(self) -> None:
        errs = self._run_with_probe_body(self._build_probe_body(exit_code=77))
        self.assertTrue(any("exit code invalid: rc=77" in e for e in errs), errs)

    def test_negative_probe_runtime_wrong_traceability_fields_rejected(self) -> None:
        errs = self._run_with_probe_body(
            self._build_probe_body(version="9.9.9", commit="0" * 40, dirty="dirty", channel="wrong")
        )
        self.assertTrue(any("field 'version' mismatch" in e for e in errs), errs)
        self.assertTrue(any("field 'commit' mismatch" in e for e in errs), errs)
        self.assertTrue(any("field 'dirty' mismatch" in e for e in errs), errs)
        self.assertTrue(any("field 'channel' mismatch" in e for e in errs), errs)

    def test_negative_probe_runtime_bogus_origin_rejected(self) -> None:
        errs = self._run_with_probe_body(self._build_probe_body(runtime_origin="bogus"))
        self.assertTrue(any("runtime_origin" in e and "bogus" in e for e in errs), errs)

    def test_negative_probe_runtime_invalid_bootable_maybe_rejected(self) -> None:
        errs = self._run_with_probe_body(self._build_probe_body(bootable="maybe"))
        self.assertTrue(any("bootable" in e and "maybe" in e for e in errs), errs)

    def test_negative_probe_runtime_invalid_boolean_has_emulator_maybe_rejected(self) -> None:
        errs = self._run_with_probe_body(self._build_probe_body(has_emulator="maybe"))
        self.assertTrue(any("has_emulator" in e and "maybe" in e for e in errs), errs)

    def test_negative_probe_runtime_invalid_play_images_count_rejected(self) -> None:
        errs = self._run_with_probe_body(self._build_probe_body(play_images_count="-1"))
        self.assertTrue(any("play_images_count" in e and "-1" in e for e in errs), errs)

    def test_negative_probe_runtime_bootable_true_contradicts_missing_components_rejected(self) -> None:
        # 1. bootable=true with has_adb=false
        errs_adb = self._run_with_probe_body(self._build_probe_body(has_adb="false"))
        self.assertTrue(any("bootable=true requires has_adb=true" in e for e in errs_adb), errs_adb)

        # 2. bootable=true with has_emulator=false
        errs_emu = self._run_with_probe_body(self._build_probe_body(has_emulator="false"))
        self.assertTrue(any("bootable=true requires has_emulator=true" in e for e in errs_emu), errs_emu)

        # 3. bootable=true with play_images_count=0
        errs_img = self._run_with_probe_body(
            self._build_probe_body(play_images_count="0", preferred_play_image=None)
        )
        self.assertTrue(any("bootable=true requires play_images_count>=1" in e for e in errs_img), errs_img)

        # 4. Bundled + bootable=true + ALL components missing (exact reviewer repro!)
        errs_all = self._run_with_probe_body(
            self._build_probe_body(
                runtime_origin="Bundled",
                bootable="true",
                has_adb="false",
                has_emulator="false",
                play_images_count="0",
                preferred_play_image=None,
                exit_code=0,
            )
        )
        self.assertTrue(any("has_adb=true" in e for e in errs_all), errs_all)
        self.assertTrue(any("has_emulator=true" in e for e in errs_all), errs_all)
        self.assertTrue(any("play_images_count>=1" in e for e in errs_all), errs_all)

    def test_negative_probe_runtime_bootable_false_when_all_components_present_rejected(self) -> None:
        errs = self._run_with_probe_body(
            self._build_probe_body(
                runtime_origin="LocalDevEnvironment",
                bootable="false",
                has_adb="true",
                has_emulator="true",
                play_images_count="1",
                preferred_play_image="android-37.0 rev=7",
                diagnostics=["Error:FAKE_ERR contradicting components"],
                exit_code=2,
            )
        )
        self.assertTrue(any("contradicts all required components present" in e for e in errs), errs)

    def test_negative_probe_runtime_missing_required_single_value_key_rejected(self) -> None:
        errs = self._run_with_probe_body(self._build_probe_body(omit_keys={"has_emulator"}))
        self.assertTrue(any("missing required single-value key 'has_emulator'" in e for e in errs), errs)

    def test_negative_probe_runtime_duplicate_single_value_key_rejected(self) -> None:
        # Duplicate `bootable` (false then true) -> MUST fail!
        errs_dup_boot = self._run_with_probe_body(
            self._build_probe_body(extra_lines=["bootable=false"])
        )
        self.assertTrue(any("duplicate single-value key 'bootable'" in e for e in errs_dup_boot), errs_dup_boot)

        # Duplicate `has_adb` -> MUST fail!
        errs_dup_adb = self._run_with_probe_body(
            self._build_probe_body(extra_lines=["has_adb=true"])
        )
        self.assertTrue(any("duplicate single-value key 'has_adb'" in e for e in errs_dup_adb), errs_dup_adb)

    def test_negative_probe_runtime_contradictory_bootable_and_exit_code_rejected(self) -> None:
        # bootable=true with exit code 2
        errs1 = self._run_with_probe_body(self._build_probe_body(bootable="true", exit_code=2))
        self.assertTrue(any("bootable=true requires exit code 0" in e for e in errs1), errs1)

        # bootable=false with exit code 0
        errs2 = self._run_with_probe_body(
            self._build_probe_body(
                runtime_origin="Missing",
                bootable="false",
                has_adb="false",
                has_emulator="false",
                play_images_count="0",
                preferred_play_image=None,
                diagnostics=["Error:MISSING_RUNTIME_ROOT missing"],
                exit_code=0,
            )
        )
        self.assertTrue(any("bootable=false requires exit code 2" in e for e in errs2), errs2)

        # bootable=false with exit code 2 but NO error diagnostics
        errs3 = self._run_with_probe_body(
            self._build_probe_body(
                runtime_origin="Missing",
                bootable="false",
                has_adb="false",
                has_emulator="false",
                play_images_count="0",
                preferred_play_image=None,
                diagnostics=[],
                exit_code=2,
            )
        )
        self.assertTrue(any("diagnostic=Error:" in e for e in errs3), errs3)

    # --- Repeatable missing-runtime GUI screenshot helper tests ---

    def test_positive_missing_runtime_gui_screenshot_exits_quickly_with_valid_png(self) -> None:
        fake_gui = self.tmp / "fake-gui-ok.sh"
        fake_gui.write_text(
            """#!/bin/sh
if [ "$1" = "--screenshot" ]; then
  python3 -c 'import struct, sys; sys.stdout.buffer.write(b"\\x89PNG\\r\\n\\x1a\\n" + struct.pack(">I", 13) + b"IHDR" + struct.pack(">IIBBBBB", 1120, 1280, 8, 6, 0, 0, 0))' > "$2"
  exit 0
fi
exit 1
""",
            encoding="utf-8",
        )
        os.chmod(fake_gui, 0o755)
        errs = verify_missing_runtime_gui_screenshot(fake_gui, timeout_secs=5.0)
        self.assertEqual(errs, [])

    def test_negative_missing_runtime_gui_screenshot_hang_rejected(self) -> None:
        fake_gui = self.tmp / "fake-gui-hang.sh"
        fake_gui.write_text(
            """#!/bin/sh
sleep 5
exit 0
""",
            encoding="utf-8",
        )
        os.chmod(fake_gui, 0o755)
        errs = verify_missing_runtime_gui_screenshot(fake_gui, timeout_secs=0.4)
        self.assertTrue(any("hung and exceeded" in e for e in errs), errs)

    # --- Third-party OSS notices Phase 1 static checks (4 isolated zero-execution negative classes) ---

    def test_negative_third_party_missing_file_zero_exec(self) -> None:
        # Remove THIRD_PARTY_NOTICES.md and one license file, then re-sign ad-hoc
        (self.bundled_third_party / "THIRD_PARTY_NOTICES.md").unlink()
        first_lic = sorted((self.bundled_third_party / "licenses").iterdir())[0]
        first_lic.unlink()
        subprocess.run(["codesign", "--force", "--deep", "--sign", "-", str(self.app_dir)], check=True, capture_output=True)
        with self._mock_provenance_ok():
            errs = verify_bundle_end_to_end(
                self.dmg_path, self.manifest_path, self.mount_dir, self.repo_license,
                self.COMMIT_VALID, True, verify_dmg_cmd=False, verify_cargo_meta=False,
                repo_third_party_dir=self.repo_third_party, cargo_lock_path=self.cargo_lock,
            )
        self.assertTrue(
            any("THIRD_PARTY_NOTICES.md" in e or "file set mismatch" in e for e in errs),
            errs,
        )
        self.assertFalse(self.canary_file.exists(), "binary must NEVER run when third-party notice files are missing")

    def test_negative_third_party_tampered_license_text_resigned_zero_exec(self) -> None:
        # Replace an embedded font license file with tampered text and re-sign .app ad-hoc
        hack_lic = next((self.bundled_third_party / "licenses").glob("*-Hack-Regular.txt"))
        hack_lic.write_text("TAMPERED FAKE LICENSE TEXT\n", encoding="utf-8")
        subprocess.run(["codesign", "--force", "--deep", "--sign", "-", str(self.app_dir)], check=True, capture_output=True)
        with self._mock_provenance_ok():
            errs = verify_bundle_end_to_end(
                self.dmg_path, self.manifest_path, self.mount_dir, self.repo_license,
                self.COMMIT_VALID, True, verify_dmg_cmd=False, verify_cargo_meta=False,
                repo_third_party_dir=self.repo_third_party, cargo_lock_path=self.cargo_lock,
            )
        self.assertTrue(
            any("Hack-Regular.txt" in e and ("SHA-256 mismatch" in e or "does not match repo" in e) for e in errs),
            errs,
        )
        self.assertFalse(self.canary_file.exists(), "binary must NEVER run when a bundled third-party license text is tampered")

    def test_negative_third_party_omitted_embedded_asset_zero_exec(self) -> None:
        # Omit one of the 7 embedded assets from BOTH repo and bundled inventory.json, re-sync manifest & re-sign
        for tp_dir in (self.repo_third_party, self.bundled_third_party):
            inv_path = tp_dir / "inventory.json"
            inv = json.loads(inv_path.read_text(encoding="utf-8"))
            inv["embedded_assets"] = [
                a for a in inv["embedded_assets"]
                if not (a["crate"] == "eframe" and a["asset_path"] == "data/icon.png")
            ]
            inv["summary"]["embedded_assets_count"] = len(inv["embedded_assets"])
            inv_path.write_text(json.dumps(inv, indent=2) + "\n", encoding="utf-8")
        self._resign_and_sync_manifest()
        with self._mock_provenance_ok():
            errs = verify_bundle_end_to_end(
                self.dmg_path, self.manifest_path, self.mount_dir, self.repo_license,
                self.COMMIT_VALID, True, verify_dmg_cmd=False, verify_cargo_meta=False,
                repo_third_party_dir=self.repo_third_party, cargo_lock_path=self.cargo_lock,
            )
        self.assertTrue(
            any("omits required embedded asset" in e and "data/icon.png" in e for e in errs),
            errs,
        )
        self.assertFalse(self.canary_file.exists(), "binary must NEVER run when an embedded asset is omitted")

    def test_negative_third_party_omitted_toolchain_notice_zero_exec(self) -> None:
        # Omit rust_toolchain notice from BOTH repo and bundled inventory.json, re-sync manifest & re-sign
        for tp_dir in (self.repo_third_party, self.bundled_third_party):
            inv_path = tp_dir / "inventory.json"
            inv = json.loads(inv_path.read_text(encoding="utf-8"))
            inv.pop("rust_toolchain", None)
            inv_path.write_text(json.dumps(inv, indent=2) + "\n", encoding="utf-8")
        self._resign_and_sync_manifest()
        with self._mock_provenance_ok():
            errs = verify_bundle_end_to_end(
                self.dmg_path, self.manifest_path, self.mount_dir, self.repo_license,
                self.COMMIT_VALID, True, verify_dmg_cmd=False, verify_cargo_meta=False,
                repo_third_party_dir=self.repo_third_party, cargo_lock_path=self.cargo_lock,
            )
        self.assertTrue(
            any("rust_toolchain" in e for e in errs),
            errs,
        )
        self.assertFalse(self.canary_file.exists(), "binary must NEVER run when Rust toolchain notice is omitted")

    def test_negative_third_party_cargo_lock_version_and_checksum_drift_zero_exec(self) -> None:
        # Case A: Cargo.lock checksum drift
        raw_lock = self.cargo_lock.read_text(encoding="utf-8")
        inv = json.loads((self.bundled_third_party / "inventory.json").read_text(encoding="utf-8"))
        sample_dep = inv["normal_dependencies"][0]
        old_cs = sample_dep["cargo_lock_checksum"]
        fake_cs = ("f" if old_cs[0] != "f" else "0") + old_cs[1:]
        self.assertIn(old_cs, raw_lock)
        self.cargo_lock.write_text(raw_lock.replace(old_cs, fake_cs, 1), encoding="utf-8")
        with self._mock_provenance_ok():
            errs_cs = verify_bundle_end_to_end(
                self.dmg_path, self.manifest_path, self.mount_dir, self.repo_license,
                self.COMMIT_VALID, True, verify_dmg_cmd=False, verify_cargo_meta=False,
                repo_third_party_dir=self.repo_third_party, cargo_lock_path=self.cargo_lock,
            )
        self.assertTrue(any("Cargo.lock checksum drift" in e for e in errs_cs), errs_cs)
        self.assertFalse(self.canary_file.exists(), "binary must NEVER run on Cargo.lock checksum drift")

        # Case B: Cargo.lock version drift
        ver_needle = f'name = "{sample_dep["name"]}"\nversion = "{sample_dep["version"]}"'
        self.assertIn(ver_needle, raw_lock)
        self.cargo_lock.write_text(
            raw_lock.replace(ver_needle, f'name = "{sample_dep["name"]}"\nversion = "99.99.99"', 1),
            encoding="utf-8",
        )
        with self._mock_provenance_ok():
            errs_ver = verify_bundle_end_to_end(
                self.dmg_path, self.manifest_path, self.mount_dir, self.repo_license,
                self.COMMIT_VALID, True, verify_dmg_cmd=False, verify_cargo_meta=False,
                repo_third_party_dir=self.repo_third_party, cargo_lock_path=self.cargo_lock,
            )
        self.assertTrue(any("Cargo.lock version drift" in e for e in errs_ver), errs_ver)
        self.assertFalse(self.canary_file.exists(), "binary must NEVER run on Cargo.lock version drift")

    def _mutate_both_third_party_and_resync_all(self, mutator) -> list[str]:
        """Synchronized tamper helper: mutates BOTH repo_third_party and bundled_third_party,
        re-renders THIRD_PARTY_NOTICES.md, updates inventory['files'], re-signs .app ad-hoc,
        updates build-manifest.json hashes, and runs end-to-end verification asserting 0 exec."""
        for tp_dir in (self.repo_third_party, self.bundled_third_party):
            inv_path = tp_dir / "inventory.json"
            inv = json.loads(inv_path.read_text(encoding="utf-8"))
            mutator(inv)
            md = tp_notices.render_notices_markdown(inv).encode("utf-8")
            (tp_dir / "THIRD_PARTY_NOTICES.md").write_bytes(md)
            inv["files"]["THIRD_PARTY_NOTICES.md"] = {
                "size_bytes": len(md),
                "sha256": tp_notices.sha256_bytes(md),
            }
            inv_path.write_text(json.dumps(inv, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
        self._resign_and_sync_manifest()
        with self._mock_provenance_ok():
            errs = verify_bundle_end_to_end(
                self.dmg_path, self.manifest_path, self.mount_dir, self.repo_license,
                self.COMMIT_VALID, True, verify_dmg_cmd=False, verify_cargo_meta=False,
                repo_third_party_dir=self.repo_third_party, cargo_lock_path=self.cargo_lock,
            )
        self.assertFalse(self.canary_file.exists(), "binary must NEVER run when authoritative third-party check fails")
        return errs

    def test_negative_third_party_synced_fake_asset_version_99_resigned_zero_exec(self) -> None:
        def mutate(inv: dict) -> None:
            inv["embedded_assets"][0]["version"] = "99.99.99"

        errs = self._mutate_both_third_party_and_resync_all(mutate)
        self.assertTrue(any("99.99.99" in e and "version" in e for e in errs), errs)

    def test_negative_third_party_forged_objc2_vcs_and_url_resigned_zero_exec(self) -> None:
        def mutate(inv: dict) -> None:
            dep = next(d for d in inv["normal_dependencies"] if d["name"] == "objc2" and d["version"] == "0.6.5")
            dep["vcs_sha1"] = "0" * 40
            dep["license_files"][0]["source_url"] = "https://example.org/fake"

        errs = self._mutate_both_third_party_and_resync_all(mutate)
        self.assertTrue(any("vcs_sha1" in e for e in errs), errs)
        self.assertTrue(any("source_url" in e for e in errs), errs)

    def test_negative_third_party_deleted_objc2_upstream_ref_resigned_zero_exec(self) -> None:
        def mutate(inv: dict) -> None:
            dep = next(d for d in inv["normal_dependencies"] if d["name"] == "objc2" and d["version"] == "0.6.5")
            dep["license_files"] = []

        errs = self._mutate_both_third_party_and_resync_all(mutate)
        self.assertTrue(any("upstream license_files set mismatch" in e for e in errs), errs)

    def test_negative_third_party_zeroed_gaps_resigned_zero_exec(self) -> None:
        def mutate(inv: dict) -> None:
            inv["license_text_gaps"] = []
            inv["summary"]["license_text_gaps_count"] = 0

        errs = self._mutate_both_third_party_and_resync_all(mutate)
        self.assertTrue(any("license_text_gaps" in e for e in errs), errs)

    def test_negative_third_party_cleared_font_mapping_relabeled_mit_resigned_zero_exec(self) -> None:
        def mutate(inv: dict) -> None:
            inv["embedded_assets"][0].update(version="9.9.9", license_files=[], license_expression="MIT")

        errs = self._mutate_both_third_party_and_resync_all(mutate)
        self.assertTrue(any("license_expression mismatch" in e for e in errs), errs)
        self.assertTrue(any("missing license_files entries" in e for e in errs), errs)

    def test_negative_third_party_forged_rustc_commit_resigned_zero_exec(self) -> None:
        def mutate(inv: dict) -> None:
            inv["rust_toolchain"]["rustc_commit_hash"] = "0" * 40

        errs = self._mutate_both_third_party_and_resync_all(mutate)
        self.assertTrue(any("rustc_commit_hash" in e for e in errs), errs)

    def test_negative_third_party_unsupported_attribution_dispatch_resigned_zero_exec(self) -> None:
        def mutate(inv: dict) -> None:
            dep = next(d for d in inv["normal_dependencies"] if d["name"] == "dispatch" and d["version"] == "0.2.0")
            dep["source_copyright_notice"] = "TEST-UNSUPPORTED-ATTRIBUTION"

        errs = self._mutate_both_third_party_and_resync_all(mutate)
        self.assertTrue(
            any("dispatch 0.2.0" in e and "source_copyright_notice" in e for e in errs),
            errs,
        )

    def test_negative_third_party_unsupported_attribution_objc2_resigned_zero_exec(self) -> None:
        def mutate(inv: dict) -> None:
            dep = next(d for d in inv["normal_dependencies"] if d["name"] == "objc2" and d["version"] == "0.6.5")
            dep["source_copyright_notice"] = "TEST-UNSUPPORTED-ATTRIBUTION"

        errs = self._mutate_both_third_party_and_resync_all(mutate)
        self.assertTrue(
            any("objc2 0.6.5" in e and "source_copyright_notice" in e for e in errs),
            errs,
        )

    def test_negative_third_party_unsupported_attribution_shader_resigned_zero_exec(self) -> None:
        def mutate(inv: dict) -> None:
            inv["embedded_assets"][-1]["embedded_copyright_notice"] = "TEST-UNSUPPORTED-ATTRIBUTION"

        errs = self._mutate_both_third_party_and_resync_all(mutate)
        self.assertTrue(
            any("vertex.glsl" in e and "embedded_copyright_notice" in e for e in errs),
            errs,
        )

    def test_negative_third_party_wrong_target_triple_resigned_zero_exec(self) -> None:
        def mutate(inv: dict) -> None:
            inv["target_triple"] = "x86_64-apple-darwin"

        errs = self._mutate_both_third_party_and_resync_all(mutate)
        self.assertTrue(any("'target_triple'" in e for e in errs), errs)

    def test_negative_third_party_wrong_rust_toolchain_target_resigned_zero_exec(self) -> None:
        def mutate(inv: dict) -> None:
            inv["rust_toolchain"]["target"] = "x86_64-apple-darwin"

        errs = self._mutate_both_third_party_and_resync_all(mutate)
        self.assertTrue(any("'rust_toolchain.target'" in e for e in errs), errs)

    def test_negative_third_party_both_targets_wrong_resigned_zero_exec(self) -> None:
        def mutate(inv: dict) -> None:
            inv["target_triple"] = "x86_64-apple-darwin"
            inv["rust_toolchain"]["target"] = "x86_64-apple-darwin"

        errs = self._mutate_both_third_party_and_resync_all(mutate)
        self.assertTrue(any("'target_triple'" in e for e in errs), errs)
        self.assertTrue(any("'rust_toolchain.target'" in e for e in errs), errs)


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="Strict two-phase verifier for MandroiPlayer.app & .dmg.")
    parser.add_argument("--test", action="store_true", help="Run isolated negative & positive unit tests.")
    parser.add_argument("--dmg", type=pathlib.Path, help="Path to dist/MandroiPlayer.dmg")
    parser.add_argument("--manifest", type=pathlib.Path, default=pathlib.Path("dist/build-manifest.json"))
    parser.add_argument("--mount-point", type=pathlib.Path, help="Optional mounted DMG volume path (verified via hdiutil info)")
    parser.add_argument(
        "--expected-commit",
        type=str,
        default=None,
        help="Expected 40-char git commit SHA (defaults to current repo HEAD)",
    )
    parser.add_argument("--allow-dirty", action="store_true", help="Allow git_dirty=dirty builds")
    parser.add_argument("--repo-license", type=pathlib.Path, default=DEFAULT_REPO_LICENSE)
    parser.add_argument("--require-license", action="store_true", help="Require full byte-for-byte MIT LICENSE match")
    parser.add_argument(
        "--check-missing-runtime-gui",
        action="store_true",
        help="Also run repeatable missing-runtime GUI --screenshot check (empty HOME, minimal PATH, <=10s)",
    )
    parser.add_argument(
        "--screenshot-out",
        type=pathlib.Path,
        default=None,
        help="Optional path to keep missing-runtime GUI screenshot PNG (gitignored dist/ recommended)",
    )
    args = parser.parse_args(argv)

    if args.test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(VerifyDmgBundleTests)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        if not result.wasSuccessful():
            return 1
        if args.dmg is None:
            return 0

    if args.dmg is None:
        parser.error("--dmg is required unless running --test only")

    expected_commit = args.expected_commit or current_repo_head()
    if expected_commit is None:
        print("FAIL: Could not determine --expected-commit from git HEAD; pass --expected-commit explicitly.")
        return 1

    probe_summary: dict[str, str] = {}
    errors = verify_bundle_end_to_end(
        dmg_path=args.dmg,
        manifest_path=args.manifest,
        mount_point=args.mount_point,
        repo_license_path=args.repo_license,
        expected_commit=expected_commit,
        require_license=args.require_license,
        allow_dirty=args.allow_dirty,
        check_missing_runtime_gui=args.check_missing_runtime_gui,
        screenshot_out=args.screenshot_out,
        summary_out=probe_summary,
    )
    if errors:
        for e in errors:
            print(f"FAIL: {e}")
        return 1

    print(
        f"PASS: Strict 2-phase verification passed for {args.dmg} "
        f"(size={args.dmg.stat().st_size} bytes, sha256={sha256_file(args.dmg)}, "
        f"expected_commit={expected_commit}, require_license={args.require_license}, "
        f"missing_runtime_gui={args.check_missing_runtime_gui}, "
        f"app_signature={probe_summary.get('app_signature_status', 'unknown')}, "
        f"dmg_signature={probe_summary.get('dmg_signature_status', 'unknown')}, "
        f"notarization={probe_summary.get('notarization_status', 'unknown')}, "
        f"third_party_files={probe_summary.get('third_party_files_count', 'unknown')}, "
        f"runtime_origin={probe_summary.get('runtime_origin', 'unknown')}, "
        f"runtime_status={probe_summary.get('bootable_status', 'unknown')}, "
        f"has_adb={probe_summary.get('has_adb', 'unknown')}, "
        f"has_emulator={probe_summary.get('has_emulator', 'unknown')}, "
        f"play_images_count={probe_summary.get('play_images_count', 'unknown')})."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
