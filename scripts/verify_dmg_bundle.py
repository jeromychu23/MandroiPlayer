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
import unittest
from unittest import mock

REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent
DEFAULT_REPO_LICENSE = REPO_ROOT / "LICENSE"
VERSION_OUT_RE = re.compile(
    r"^MandroiPlayer v([^\s]+)\s+\(commit=([0-9a-f]{40}|unknown),\s*state=([^,]+),\s*channel=([^)]+)\)$"
)
SHA1_40_RE = re.compile(r"^[0-9a-f]{40}$")
SHA256_64_RE = re.compile(r"^[0-9a-f]{64}$")
ALLOWED_BUILD_CHANNELS = {"local-dev-prototype", "public-release"}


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

    # Read Info.plist
    plist: dict[str, object] = {}
    if not plist_path.is_file():
        errors.append(f"Info.plist missing: {plist_path}")
    else:
        try:
            with plist_path.open("rb") as f:
                plist = plistlib.load(f)
        except Exception as exc:
            errors.append(f"Failed to parse Info.plist: {exc}")

    # Read build-manifest.json
    manifest: dict[str, object] = {}
    if not manifest_path.is_file():
        errors.append(f"Missing build manifest: {manifest_path}")
    else:
        raw_manifest = manifest_path.read_text(encoding="utf-8")
        if "/Users/" in raw_manifest or "/home/" in raw_manifest:
            errors.append("build-manifest.json contains local user home path")
        try:
            manifest = json.loads(raw_manifest)
        except Exception as exc:
            errors.append(f"Invalid JSON in build-manifest.json: {exc}")

    if not plist or not manifest:
        return parsed_meta, errors

    # Cross-check ALL traceability fields across actual files, Info.plist, manifest, and --expected-commit
    artifacts = manifest.get("artifacts", {})
    if not isinstance(artifacts, dict):
        errors.append("manifest field 'artifacts' is missing or not an object")
        return parsed_meta, errors

    if dmg_path.is_file():
        actual_dmg_size = dmg_path.stat().st_size
        actual_dmg_sha = sha256_file(dmg_path)
        if artifacts.get("dmg_size_bytes") != actual_dmg_size:
            errors.append(
                f"manifest field 'dmg_size_bytes' mismatch: manifest={artifacts.get('dmg_size_bytes')!r}, actual={actual_dmg_size}"
            )
        if artifacts.get("dmg_sha256") != actual_dmg_sha:
            errors.append(
                f"manifest field 'dmg_sha256' mismatch: manifest={artifacts.get('dmg_sha256')!r}, actual={actual_dmg_sha}"
            )

    if exe_path.is_file():
        actual_exe_sha = sha256_file(exe_path)
        manifest_exe_sha = str(artifacts.get("executable_sha256", ""))
        if not SHA256_64_RE.match(manifest_exe_sha) or manifest_exe_sha != actual_exe_sha:
            errors.append(
                f"manifest field 'executable_sha256' mismatch: manifest={manifest_exe_sha!r}, actual_mounted_exe={actual_exe_sha}"
            )

    plist_ver = str(plist.get("CFBundleShortVersionString", ""))
    plist_bundle_ver = str(plist.get("CFBundleVersion", ""))
    plist_commit = str(plist.get("MandroiPlayerSourceCommit", ""))
    plist_dirty = str(plist.get("MandroiPlayerGitDirty", ""))
    plist_channel = str(plist.get("MandroiPlayerBuildChannel", ""))

    man_ver = str(manifest.get("app_version", ""))
    man_commit = str(manifest.get("source_commit", ""))
    man_dirty = str(manifest.get("git_dirty", ""))
    man_channel = str(manifest.get("build_channel", ""))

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
        if "MIT" not in str(manifest.get("own_source_license", "")):
            errors.append("manifest field 'own_source_license' missing MIT scope notice")

    parsed_meta = {
        "app_version": man_ver,
        "source_commit": man_commit,
        "git_dirty": man_dirty,
        "build_channel": man_channel,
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


def verify_runtime_execution_phase(
    mount_point: pathlib.Path,
    expected_meta: dict[str, str],
    check_missing_runtime_gui: bool = False,
    screenshot_out: pathlib.Path | None = None,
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

    probe = subprocess.run(
        [str(exe), "--probe-runtime"],
        env=minimal_env,
        capture_output=True,
        text=True,
        timeout=15,
        check=False,
    )
    if "runtime_origin=" not in probe.stdout or "bootable=" not in probe.stdout:
        errors.append(
            f"Minimal-PATH --probe-runtime output malformed: rc={probe.returncode}, out={probe.stdout!r}, err={probe.stderr!r}"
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
        )
        # HARD GATE: NEVER execute the mounted binary if ANY static/integrity check failed!
        if phase1_errs:
            return phase1_errs

        return verify_runtime_execution_phase(
            resolved_mp,
            expected_meta,
            check_missing_runtime_gui=check_missing_runtime_gui,
            screenshot_out=screenshot_out,
        )
    finally:
        if mounted_here:
            subprocess.run(["hdiutil", "detach", str(resolved_mp), "-quiet"], check=False)


# ============================================================================
# Isolated Negative & Positive Unit Tests (`--test`)
# ============================================================================


class VerifyDmgBundleTests(unittest.TestCase):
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
        self.exe_path.write_text(
            f"""#!/bin/sh
echo executed > "{self.canary_file}"
if [ "$1" = "--version" ]; then
  echo "MandroiPlayer v0.1.0 (commit={self.COMMIT_VALID}, state=clean, channel=local-dev-prototype)"
  exit 0
fi
if [ "$1" = "--probe-runtime" ]; then
  echo "runtime_origin=LocalDevEnvironment"
  echo "bootable=true"
  exit 0
fi
exit 0
""",
            encoding="utf-8",
        )
        os.chmod(self.exe_path, 0o755)
        (self.app_dir / "Contents" / "Resources" / "AppIcon.icns").write_bytes(b"icns")
        (self.app_dir / "Contents" / "Resources" / "LICENSE").write_bytes(self.repo_license.read_bytes())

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

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def _write_manifest(self, **overrides: object) -> None:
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
            },
            "local_dev_dependencies": [],
        }
        for k, v in overrides.items():
            if k in data["artifacts"]:
                data["artifacts"][k] = v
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
        self.exe_path.write_text(
            f"""#!/bin/sh
echo executed > "{self.canary_file}"
if [ "$1" = "--version" ]; then
  echo "MandroiPlayer v0.1.0 (commit={'b'*40}, state=clean, channel=local-dev-prototype)"
  exit 0
fi
echo "runtime_origin=LocalDevEnvironment"
echo "bootable=true"
""",
            encoding="utf-8",
        )
        os.chmod(self.exe_path, 0o755)
        subprocess.run(["codesign", "--force", "--deep", "--sign", "-", str(self.app_dir)], check=True, capture_output=True)
        self._write_manifest()
        with self._mock_provenance_ok():
            errs = verify_bundle_end_to_end(
                self.dmg_path, self.manifest_path, self.mount_dir, self.repo_license,
                self.COMMIT_VALID, True, verify_dmg_cmd=False, verify_cargo_meta=False,
            )
        self.assertTrue(any("CLI --version field 'source_commit' mismatch" in e for e in errs), errs)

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
    )
    if errors:
        for e in errors:
            print(f"FAIL: {e}")
        return 1

    print(
        f"PASS: Strict 2-phase verification passed for {args.dmg} "
        f"(size={args.dmg.stat().st_size} bytes, sha256={sha256_file(args.dmg)}, "
        f"expected_commit={expected_commit}, require_license={args.require_license}, "
        f"missing_runtime_gui={args.check_missing_runtime_gui})."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
