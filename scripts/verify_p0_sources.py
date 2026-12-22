#!/usr/bin/env python3
"""Read-only verification harness for P0 component & license audit.

Validates:
  --offline : Audit document structure, required fields/tags, and public-repo privacy hygiene.
  --live    : Official Google SDK XML manifests (versions, archive sizes, SHA-1, license clauses),
              Genymotion official macOS DMG SHA-256, official GMS/ToS quotes, and URL reachability.
  --test    : Built-in unit tests covering failure modes and error handling.
"""

from __future__ import annotations

import argparse
import pathlib
import re
import sys
import unittest
import urllib.error
import urllib.request
import xml.etree.ElementTree as ET
from dataclasses import dataclass

REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent
AUDIT_DOC = REPO_ROOT / "docs" / "p0-component-license-audit.md"
USER_AGENT = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)"


@dataclass(frozen=True)
class ExpectedSdkArchive:
    manifest_url: str
    package_path: str
    archive_name: str
    expected_sha1: str
    expected_size: int
    expected_license: str


EXPECTED_SDK_ARCHIVES: tuple[ExpectedSdkArchive, ...] = (
    ExpectedSdkArchive(
        manifest_url="https://dl.google.com/android/repository/repository2-3.xml",
        package_path="emulator",
        archive_name="emulator-darwin_aarch64-16970787.zip",
        expected_sha1="3ec739595d44092e835f006d806dd380bc8d6dd7",
        expected_size=420629851,
        expected_license="android-sdk-license",
    ),
    ExpectedSdkArchive(
        manifest_url="https://dl.google.com/android/repository/repository2-3.xml",
        package_path="platform-tools",
        archive_name="platform-tools_r37.0.3-darwin.zip",
        expected_sha1="d48920e2650321710b4d15d3acd9e277d59cd55b",
        expected_size=16597626,
        expected_license="android-sdk-license",
    ),
    ExpectedSdkArchive(
        manifest_url="https://dl.google.com/android/repository/repository2-3.xml",
        package_path="cmdline-tools;latest",
        archive_name="commandlinetools-mac_arm64-17093898_latest.zip",
        expected_sha1="5b48dd166df0f8c1fd468a2420f1b763df069a9c",
        expected_size=148818148,
        expected_license="android-sdk-license",
    ),
    ExpectedSdkArchive(
        manifest_url="https://dl.google.com/android/repository/sys-img/google_apis_playstore/sys-img2-3.xml",
        package_path="system-images;android-35;google_apis_playstore;arm64-v8a",
        archive_name="arm64-v8a-35_r09.zip",
        expected_sha1="b01416bc0bca12a85295dad179f9b8a1cae3d1e6",
        expected_size=1789211399,
        expected_license="android-sdk-arm-dbt-license",
    ),
    ExpectedSdkArchive(
        manifest_url="https://dl.google.com/android/repository/sys-img/google_apis_playstore/sys-img2-3.xml",
        package_path="system-images;android-37.0;google_apis_playstore;arm64-v8a",
        archive_name="arm64-v8a-37.0_r08.zip",
        expected_sha1="ac251e27178d78cffb0b7ee577d79643491a89a6",
        expected_size=2166618231,
        expected_license="android-sdk-arm-dbt-license",
    ),
    ExpectedSdkArchive(
        manifest_url="https://dl.google.com/android/repository/sys-img/google_apis_playstore/sys-img2-3.xml",
        package_path="system-images;android-37.2;google_apis_playstore;arm64-v8a",
        archive_name="arm64-v8a-37.2_r08.zip",
        expected_sha1="b8a193f175c25f0bd2041380a23999ca66c182b5",
        expected_size=2326003186,
        expected_license="android-sdk-arm-dbt-license",
    ),
    ExpectedSdkArchive(
        manifest_url="https://dl.google.com/android/repository/sys-img/android/sys-img2-3.xml",
        package_path="system-images;android-35;default;arm64-v8a",
        archive_name="arm64-v8a-35_r02.zip",
        expected_sha1="2026a06409db630b56711afdbffb457c1dbaed49",
        expected_size=769099654,
        expected_license="android-sdk-license",
    ),
)

OFFICIAL_REFERENCE_URLS: tuple[tuple[str, str], ...] = (
    ("Android SDK Terms", "https://developer.android.com/studio/terms"),
    ("Android Emulator CLI", "https://developer.android.com/studio/run/emulator-commandline"),
    ("Android ADB Docs", "https://developer.android.com/tools/adb"),
    ("Android AVD Docs", "https://developer.android.com/studio/run/managing-avds"),
    ("Android GMS", "https://www.android.com/gms/"),
    ("AOSP Licenses", "https://source.android.com/docs/setup/contribute/licenses"),
    ("AOSP ADB Repo", "https://android.googlesource.com/platform/packages/modules/adb/"),
    ("AOSP Emulator Repo", "https://android.googlesource.com/platform/external/qemu/"),
    ("Cuttlefish Docs", "https://source.android.com/docs/devices/cuttlefish"),
    ("Cuttlefish GitHub", "https://github.com/google/android-cuttlefish"),
    ("QEMU Download", "https://www.qemu.org/download/"),
    ("QEMU License", "https://www.qemu.org/license/"),
    ("Apple Virtualization", "https://developer.apple.com/documentation/virtualization"),
    ("BlueStacks Terms", "https://www.bluestacks.com/terms-and-privacy.html"),
    (
        "BlueStacks Air Support",
        "https://support.bluestacks.com/hc/en-us/articles/32272892398093-How-to-install-and-play-games-with-BlueStacks-Air-on-Mac",
    ),
    (
        "BlueStacks Desktop Mac",
        "https://support.bluestacks.com/hc/en-us/articles/50334359047949-BlueStacks-Desktop-on-Mac",
    ),
    ("Genymotion Download", "https://www.genymotion.com/product-desktop/download/"),
    ("Genymotion Terms", "https://www.genymotion.com/legal-terms-and-conditions/"),
    ("Genymotion License Guide", "https://docs.genymotion.com/usage/desktop/license_registration/"),
    ("Genymotion OpenGApps", "https://docs.genymotion.com/features/opengapps/"),
    ("Genymotion GMTool", "https://docs.genymotion.com/tools/desktop/gmtool/"),
    ("MuMuPlayer Home", "https://www.mumuplayer.com/"),
    ("MuMuPlayer Mac Support", "https://www.mumuplayer.com/help/mac/"),
    ("Google Play Games PC", "https://play.google.com/googleplaygames"),
    ("Google Play Games Requirements", "https://support.google.com/googleplay/answer/11358888"),
)

GENYMOTION_EXPECTED_DMG = "genymotion-3.12.0.dmg"
GENYMOTION_EXPECTED_SHA256 = "994c24a56cd66dfd78e142a16f26cabf600c30efe831fd7f1415d78c9977cd42"

FORBIDDEN_PRIVACY_PATTERNS: tuple[tuple[str, re.Pattern[str]], ...] = (
    ("macOS local user path", re.compile(r"/Users/[A-Za-z0-9._-]+")),
    ("Linux local user path", re.compile(r"/home/[A-Za-z0-9._-]+")),
    ("Private plan filename", re.compile(r"ORBIT-(?:PLAN|PROBE)\.md", re.I)),
    ("Private workspace artifact", re.compile(r"\b(?:craft|feed|usage|mechanics)\.json\b|MECHANICS\.md", re.I)),
    ("Local emulator serial", re.compile(r"\bemulator-\d{4}\b")),
)

REQUIRED_AUDIT_MARKERS: tuple[str, ...] = (
    "無完整合格組合",
    "不進入 P1",
    "已證實",
    "明確不符",
    "缺證",
    "開源元件層",
    "專有 GMS 層",
    "候選 A",
    "候選 B",
    "候選 C",
    "候選 D",
    "候選 E",
    "免費日常遊玩",
    "單包離線內含",
    "強制首次連網啟用",
    "公開啟停",
    "android-sdk-license",
    "android-sdk-arm-dbt-license",
    GENYMOTION_EXPECTED_SHA256,
)


def strip_ns(tag: str) -> str:
    return tag.split("}", 1)[-1]


def fetch_text(url: str, timeout: int = 20) -> tuple[int, str, str]:
    req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return resp.status, resp.geturl(), resp.read().decode("utf-8", errors="replace")
    except urllib.error.HTTPError as exc:
        return exc.code, exc.geturl(), ""
    except urllib.error.URLError as exc:
        raise RuntimeError(f"Network error fetching {url}: {exc.reason}") from exc


def validate_audit_markdown(content: str) -> list[str]:
    errors: list[str] = []
    for marker in REQUIRED_AUDIT_MARKERS:
        if marker not in content:
            errors.append(f"Missing required audit marker: {marker}")

    for archive in EXPECTED_SDK_ARCHIVES:
        if archive.expected_sha1 not in content:
            errors.append(f"Missing documented SHA-1 for {archive.archive_name}: {archive.expected_sha1}")
        if archive.archive_name not in content:
            errors.append(f"Missing documented archive filename: {archive.archive_name}")

    for label, pattern in FORBIDDEN_PRIVACY_PATTERNS:
        match = pattern.search(content)
        if match:
            errors.append(f"Privacy hygiene failure ({label}): matched {match.group(0)!r}")

    return errors


def parse_sdk_manifest(xml_text: str) -> tuple[dict[str, str], dict[tuple[str, str], tuple[str, int, str]]]:
    root = ET.fromstring(xml_text.encode("utf-8"))
    licenses: dict[str, str] = {}
    archives: dict[tuple[str, str], tuple[str, int, str]] = {}

    for elem in root:
        tag = strip_ns(elem.tag)
        if tag == "license":
            lic_id = elem.attrib.get("id", "")
            licenses[lic_id] = (elem.text or "").strip()
        elif tag == "remotePackage":
            pkg_path = elem.attrib.get("path", "")
            lic_ref = ""
            for child in elem:
                if strip_ns(child.tag) == "uses-license":
                    lic_ref = child.attrib.get("ref", "")
            for child in elem:
                if strip_ns(child.tag) != "archives":
                    continue
                for arch in child:
                    for ac in arch:
                        if strip_ns(ac.tag) != "complete":
                            continue
                        url_val = ""
                        checksum_val = ""
                        size_val = -1
                        for cc in ac:
                            ct = strip_ns(cc.tag)
                            if ct == "url":
                                url_val = (cc.text or "").strip()
                            elif ct == "checksum":
                                checksum_val = (cc.text or "").strip()
                            elif ct == "size":
                                size_val = int((cc.text or "-1").strip())
                        if url_val:
                            archives[(pkg_path, url_val)] = (checksum_val, size_val, lic_ref)
    return licenses, archives


def verify_sdk_manifest_entries(
    xml_by_url: dict[str, str],
    expected_entries: tuple[ExpectedSdkArchive, ...],
) -> list[str]:
    errors: list[str] = []
    parsed: dict[str, tuple[dict[str, str], dict[tuple[str, str], tuple[str, int, str]]]] = {}

    for url, xml_text in xml_by_url.items():
        parsed[url] = parse_sdk_manifest(xml_text)

    for entry in expected_entries:
        if entry.manifest_url not in parsed:
            errors.append(f"Manifest not fetched: {entry.manifest_url}")
            continue
        _, archives = parsed[entry.manifest_url]
        key = (entry.package_path, entry.archive_name)
        if key not in archives:
            errors.append(f"Archive not found in manifest: {entry.package_path} -> {entry.archive_name}")
            continue
        sha1, size, lic_ref = archives[key]
        if sha1 != entry.expected_sha1:
            errors.append(f"SHA-1 mismatch for {entry.archive_name}: got {sha1}, expected {entry.expected_sha1}")
        if size != entry.expected_size:
            errors.append(f"Size mismatch for {entry.archive_name}: got {size}, expected {entry.expected_size}")
        if lic_ref != entry.expected_license:
            errors.append(
                f"License ref mismatch for {entry.archive_name}: got {lic_ref!r}, expected {entry.expected_license!r}"
            )

    repo_url = "https://dl.google.com/android/repository/repository2-3.xml"
    play_url = "https://dl.google.com/android/repository/sys-img/google_apis_playstore/sys-img2-3.xml"

    if repo_url in parsed:
        sdk_lic = parsed[repo_url][0].get("android-sdk-license", "")
        for clause in (
            "3.1 Subject to the terms of the License Agreement",
            "solely to develop applications for compatible implementations of Android",
            "3.4 You may not use the SDK for any purpose not expressly permitted",
            "you may not copy (except for backup purposes), modify, adapt, redistribute",
            "3.5 Use, reproduction and distribution of components of the SDK licensed under an open source software license",
        ):
            if clause not in sdk_lic:
                errors.append(f"Missing expected clause in android-sdk-license: {clause}")

    if play_url in parsed:
        arm_lic = parsed[play_url][0].get("android-sdk-arm-dbt-license", "")
        for clause in (
            "3.1 Subject to the terms of the License Agreement",
            "3.4 You may not use the SDK for any purpose not expressly permitted",
            "4.7 This software enables the execution of intellectual property owned by Arm Limited",
            "for application development and debug only",
        ):
            if clause not in arm_lic:
                errors.append(f"Missing expected clause in android-sdk-arm-dbt-license: {clause}")

    return errors


def strip_html(html: str) -> str:
    cleaned = re.sub(r"<script.*?</script>|<style.*?</style>|<[^>]+>", " ", html, flags=re.S)
    return re.sub(r"\s+", " ", cleaned).strip()


def run_offline_checks(audit_path: pathlib.Path) -> list[str]:
    if not audit_path.is_file():
        return [f"Audit document missing: {audit_path}"]
    content = audit_path.read_text(encoding="utf-8")
    return validate_audit_markdown(content)


def run_live_checks() -> list[str]:
    errors: list[str] = []

    manifest_urls = sorted({item.manifest_url for item in EXPECTED_SDK_ARCHIVES})
    xml_by_url: dict[str, str] = {}
    for url in manifest_urls:
        status, _, body = fetch_text(url)
        if status != 200:
            errors.append(f"Manifest HTTP {status}: {url}")
        else:
            xml_by_url[url] = body

    errors.extend(verify_sdk_manifest_entries(xml_by_url, EXPECTED_SDK_ARCHIVES))

    html_cache: dict[str, str] = {}
    for label, url in OFFICIAL_REFERENCE_URLS:
        status, final_url, body = fetch_text(url)
        if status != 200:
            errors.append(f"Reference URL failed ({label}): HTTP {status} -> {final_url}")
        else:
            html_cache[url] = body

    # Verify Genymotion macOS DMG and official SHA-256
    geny_html = html_cache.get("https://www.genymotion.com/product-desktop/download/", "")
    if GENYMOTION_EXPECTED_DMG not in geny_html:
        errors.append(f"Genymotion download page missing expected package: {GENYMOTION_EXPECTED_DMG}")
    if GENYMOTION_EXPECTED_SHA256 not in geny_html:
        errors.append(f"Genymotion download page missing expected SHA-256: {GENYMOTION_EXPECTED_SHA256}")

    # Verify primary legal/policy statements on official vendor pages
    gms_text = strip_html(html_cache.get("https://www.android.com/gms/", ""))
    if "GMS is not part of AOSP" not in gms_text or "through a licen" not in gms_text:
        errors.append("Android GMS page did not contain expected AOSP/license statement")

    bs_text = strip_html(html_cache.get("https://www.bluestacks.com/terms-and-privacy.html", ""))
    if "copy, reproduce, modify" not in bs_text or "distribute" not in bs_text:
        errors.append("BlueStacks Terms page did not contain expected copy/distribute restriction")

    geny_lic_text = strip_html(
        html_cache.get("https://docs.genymotion.com/usage/desktop/license_registration/", "")
    )
    if "15 days" not in geny_lic_text:
        errors.append("Genymotion License Guide did not contain expected 15-day offline check statement")

    geny_gapps_text = strip_html(html_cache.get("https://docs.genymotion.com/features/opengapps/", ""))
    if "Intellectual Property reasons" not in geny_gapps_text or "Open GApps" not in geny_gapps_text:
        errors.append("Genymotion OpenGApps doc did not contain expected IP exclusion statement")

    return errors


class VerifyP0UnitTests(unittest.TestCase):
    SAMPLE_XML = """<?xml version="1.0" encoding="UTF-8"?>
<sdk:repository xmlns:sdk="http://schemas.android.com/repository/android/common/02">
  <license id="android-sdk-license">
    3.1 Subject to the terms of the License Agreement, solely to develop applications for compatible implementations of Android.
    3.4 You may not use the SDK for any purpose not expressly permitted. you may not copy (except for backup purposes), modify, adapt, redistribute.
    3.5 Use, reproduction and distribution of components of the SDK licensed under an open source software license.
  </license>
  <remotePackage path="platform-tools">
    <uses-license ref="android-sdk-license"/>
    <archives>
      <archive>
        <complete>
          <size>16597626</size>
          <checksum type="sha1">d48920e2650321710b4d15d3acd9e277d59cd55b</checksum>
          <url>platform-tools_r37.0.3-darwin.zip</url>
        </complete>
      </archive>
    </archives>
  </remotePackage>
</sdk:repository>
"""

    def test_detects_sha1_mismatch(self) -> None:
        bad_entry = ExpectedSdkArchive(
            manifest_url="https://dl.google.com/android/repository/repository2-3.xml",
            package_path="platform-tools",
            archive_name="platform-tools_r37.0.3-darwin.zip",
            expected_sha1="0000000000000000000000000000000000000000",
            expected_size=16597626,
            expected_license="android-sdk-license",
        )
        errs = verify_sdk_manifest_entries(
            {"https://dl.google.com/android/repository/repository2-3.xml": self.SAMPLE_XML},
            (bad_entry,),
        )
        self.assertTrue(any("SHA-1 mismatch" in e for e in errs), errs)

    def test_detects_missing_license_clause(self) -> None:
        trimmed_xml = self.SAMPLE_XML.replace("3.4 You may not use the SDK for any purpose not expressly permitted.", "")
        entry = ExpectedSdkArchive(
            manifest_url="https://dl.google.com/android/repository/repository2-3.xml",
            package_path="platform-tools",
            archive_name="platform-tools_r37.0.3-darwin.zip",
            expected_sha1="d48920e2650321710b4d15d3acd9e277d59cd55b",
            expected_size=16597626,
            expected_license="android-sdk-license",
        )
        errs = verify_sdk_manifest_entries(
            {"https://dl.google.com/android/repository/repository2-3.xml": trimmed_xml},
            (entry,),
        )
        self.assertTrue(any("Missing expected clause in android-sdk-license" in e for e in errs), errs)

    def test_detects_private_path_and_serial_leaks(self) -> None:
        leaked_doc = "Sample doc with /Users/alice/secret and emulator-5582 and ORBIT-PLAN.md"
        errs = validate_audit_markdown(leaked_doc)
        self.assertTrue(any("macOS local user path" in e for e in errs), errs)
        self.assertTrue(any("Local emulator serial" in e for e in errs), errs)
        self.assertTrue(any("Private plan filename" in e for e in errs), errs)

    def test_detects_missing_audit_file(self) -> None:
        errs = run_offline_checks(REPO_ROOT / "docs" / "does-not-exist.md")
        self.assertEqual(len(errs), 1)
        self.assertIn("Audit document missing", errs[0])

    def test_valid_manifest_entry_passes(self) -> None:
        entry = ExpectedSdkArchive(
            manifest_url="https://dl.google.com/android/repository/repository2-3.xml",
            package_path="platform-tools",
            archive_name="platform-tools_r37.0.3-darwin.zip",
            expected_sha1="d48920e2650321710b4d15d3acd9e277d59cd55b",
            expected_size=16597626,
            expected_license="android-sdk-license",
        )
        errs = verify_sdk_manifest_entries(
            {"https://dl.google.com/android/repository/repository2-3.xml": self.SAMPLE_XML},
            (entry,),
        )
        self.assertEqual(errs, [])


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="Verify P0 component & license audit evidence.")
    parser.add_argument("--offline", action="store_true", help="Validate audit markdown structure and privacy hygiene.")
    parser.add_argument("--live", action="store_true", help="Verify live official manifests, hashes, clauses, and URLs.")
    parser.add_argument("--test", action="store_true", help="Run built-in unit tests (including failure scenarios).")
    args = parser.parse_args(argv)

    if not (args.offline or args.live or args.test):
        args.offline = True

    exit_code = 0

    if args.test:
        print("=== Running P0 verifier unit tests ===")
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(VerifyP0UnitTests)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        if not result.wasSuccessful():
            exit_code = 1

    if args.offline:
        print("=== Running offline audit & privacy hygiene checks ===")
        errs = run_offline_checks(AUDIT_DOC)
        if errs:
            for e in errs:
                print(f"FAIL: {e}")
            exit_code = 1
        else:
            print(
                f"PASS: {AUDIT_DOC.relative_to(REPO_ROOT)} validated "
                f"({len(REQUIRED_AUDIT_MARKERS)} required markers, {len(EXPECTED_SDK_ARCHIVES)} SDK hashes, "
                f"{len(FORBIDDEN_PRIVACY_PATTERNS)} privacy leak checks)."
            )

    if args.live:
        print("=== Running live official manifest, hash, license & URL checks ===")
        try:
            errs = run_live_checks()
        except RuntimeError as exc:
            print(f"FAIL: {exc}")
            return 1
        if errs:
            for e in errs:
                print(f"FAIL: {e}")
            exit_code = 1
        else:
            print(
                f"PASS: Verified {len(EXPECTED_SDK_ARCHIVES)} official Google SDK archives/SHA-1s, "
                f"license clauses (§3.1/§3.4/§3.5/§4.7), Genymotion SHA-256, vendor policy clauses, "
                f"and {len(OFFICIAL_REFERENCE_URLS)} official URLs (all HTTP 200)."
            )

    return exit_code


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
