#!/usr/bin/env python3
"""Automated verification for MandroiPlayer.app bundle, DMG structure, traceability metadata,
minimal Finder PATH cold-launch probe, and optional MIT license bundling check.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import pathlib
import plistlib
import subprocess
import sys


def sha256_file(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def verify_app_bundle(app_path: pathlib.Path, require_license: bool) -> list[str]:
    errors: list[str] = []
    if not app_path.is_dir():
        return [f"Missing app bundle directory: {app_path}"]

    exe = app_path / "Contents" / "MacOS" / "MandroiPlayer"
    plist_path = app_path / "Contents" / "Info.plist"
    icon_path = app_path / "Contents" / "Resources" / "AppIcon.icns"
    license_path = app_path / "Contents" / "Resources" / "LICENSE"

    if not exe.is_file() or not os.access(exe, os.X_OK):
        errors.append(f"Executable missing or not executable: {exe}")
    if not plist_path.is_file():
        errors.append(f"Info.plist missing: {plist_path}")
    else:
        with plist_path.open("rb") as f:
            plist = plistlib.load(f)
        for key in (
            "CFBundleName",
            "CFBundleIdentifier",
            "CFBundleExecutable",
            "CFBundleShortVersionString",
            "MandroiPlayerSourceCommit",
            "MandroiPlayerGitDirty",
            "MandroiPlayerBuildChannel",
        ):
            if not plist.get(key):
                errors.append(f"Info.plist missing or empty key: {key}")
        if plist.get("CFBundleExecutable") != "MandroiPlayer":
            errors.append(f"Unexpected CFBundleExecutable: {plist.get('CFBundleExecutable')!r}")

    if not icon_path.is_file():
        errors.append(f"AppIcon.icns missing: {icon_path}")

    if require_license:
        if not license_path.is_file():
            errors.append(f"Bundled own LICENSE missing: {license_path}")
        else:
            lic_text = license_path.read_text(encoding="utf-8", errors="replace")
            if "MIT License" not in lic_text or "Permission is hereby granted, free of charge" not in lic_text:
                errors.append("Bundled Contents/Resources/LICENSE does not contain standard MIT License text")
            if "/Users/" in lic_text or "/home/" in lic_text:
                errors.append("Bundled Contents/Resources/LICENSE contains local user path")

    # Verify codesign integrity
    cs = subprocess.run(
        ["codesign", "--verify", "--deep", "--strict", str(app_path)],
        capture_output=True,
        text=True,
    )
    if cs.returncode != 0:
        errors.append(f"codesign verification failed: {cs.stderr.strip()}")

    # Minimal Finder-like PATH cold launch checks (--version and --probe-runtime)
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
    )
    if ver.returncode != 0 or "MandroiPlayer v" not in ver.stdout or "commit=" not in ver.stdout:
        errors.append(f"Minimal-PATH --version check failed: rc={ver.returncode}, out={ver.stdout!r}, err={ver.stderr!r}")

    probe = subprocess.run(
        [str(exe), "--probe-runtime"],
        env=minimal_env,
        capture_output=True,
        text=True,
        timeout=15,
    )
    if "runtime_origin=" not in probe.stdout or "bootable=" not in probe.stdout:
        errors.append(
            f"Minimal-PATH --probe-runtime output malformed: rc={probe.returncode}, out={probe.stdout!r}, err={probe.stderr!r}"
        )

    return errors


def verify_manifest(manifest_path: pathlib.Path, dmg_path: pathlib.Path, require_license: bool) -> list[str]:
    errors: list[str] = []
    if not manifest_path.is_file():
        return [f"Missing build manifest: {manifest_path}"]
    data = json.loads(manifest_path.read_text(encoding="utf-8"))
    for key in ("app_version", "source_commit", "git_dirty", "build_channel", "artifacts", "local_dev_dependencies"):
        if key not in data:
            errors.append(f"build-manifest.json missing key: {key}")

    artifacts = data.get("artifacts", {})
    actual_size = dmg_path.stat().st_size
    actual_sha = sha256_file(dmg_path)
    if artifacts.get("dmg_size_bytes") != actual_size:
        errors.append(f"Manifest dmg_size_bytes mismatch: {artifacts.get('dmg_size_bytes')} != {actual_size}")
    if artifacts.get("dmg_sha256") != actual_sha:
        errors.append(f"Manifest dmg_sha256 mismatch: {artifacts.get('dmg_sha256')} != {actual_sha}")
    if require_license:
        meta = subprocess.run(
            ["cargo", "metadata", "--no-deps", "--format-version", "1"],
            capture_output=True,
            text=True,
            check=False,
        )
        if meta.returncode != 0:
            errors.append(f"cargo metadata failed: {meta.stderr.strip()}")
        else:
            pkgs = json.loads(meta.stdout).get("packages", [])
            if not pkgs or pkgs[0].get("license") != "MIT":
                errors.append(f"Cargo.toml package license is not 'MIT': {pkgs[0].get('license') if pkgs else None!r}")

    if require_license and artifacts.get("bundled_own_license") is not True:
        errors.append("Manifest bundled_own_license is not true")
    if require_license and "MIT" not in str(data.get("own_source_license", "")):
        errors.append("Manifest missing own_source_license MIT scope notice")

    # Hygiene: ensure no /Users/ private path leaked into build manifest
    raw = manifest_path.read_text(encoding="utf-8")
    if "/Users/" in raw or "/home/" in raw:
        errors.append("build-manifest.json contains local user home path")

    return errors


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="Verify built MandroiPlayer.app and mounted DMG.")
    parser.add_argument("--dmg", type=pathlib.Path, required=True, help="Path to dist/MandroiPlayer.dmg")
    parser.add_argument("--manifest", type=pathlib.Path, default=pathlib.Path("dist/build-manifest.json"))
    parser.add_argument("--mount-point", type=pathlib.Path, help="Mounted DMG volume path (if already mounted)")
    parser.add_argument("--require-license", action="store_true", help="Require bundled MIT LICENSE in .app")
    args = parser.parse_args(argv)

    errors: list[str] = []
    if not args.dmg.is_file():
        print(f"FAIL: DMG not found: {args.dmg}")
        return 1

    errors.extend(verify_manifest(args.manifest, args.dmg, args.require_license))

    mounted_here = False
    mount_point = args.mount_point
    if mount_point is None:
        attach = subprocess.run(
            ["hdiutil", "attach", "-nobrowse", "-readonly", "-plist", str(args.dmg)],
            capture_output=True,
            check=False,
        )
        if attach.returncode != 0:
            print(f"FAIL: hdiutil attach failed: {attach.stderr.decode('utf-8', errors='replace')}")
            return 1
        plist = plistlib.loads(attach.stdout)
        for ent in plist.get("system-entities", []):
            if "mount-point" in ent:
                mount_point = pathlib.Path(ent["mount-point"])
                mounted_here = True
                break

    if mount_point is None or not mount_point.is_dir():
        print("FAIL: Could not resolve mounted DMG volume path")
        return 1

    try:
        app_in_dmg = mount_point / "MandroiPlayer.app"
        apps_link = mount_point / "Applications"
        if not apps_link.is_symlink() or os.readlink(apps_link) != "/Applications":
            errors.append(f"DMG missing Applications symlink pointing to /Applications: {apps_link}")
        errors.extend(verify_app_bundle(app_in_dmg, args.require_license))
    finally:
        if mounted_here:
            subprocess.run(["hdiutil", "detach", str(mount_point), "-quiet"], check=False)

    if errors:
        for e in errors:
            print(f"FAIL: {e}")
        return 1

    print(
        f"PASS: Verified {args.dmg} (size={args.dmg.stat().st_size} bytes, "
        f"sha256={sha256_file(args.dmg)}), Applications symlink, Info.plist traceability, "
        f"codesign, minimal-PATH cold probe, require_license={args.require_license}."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
