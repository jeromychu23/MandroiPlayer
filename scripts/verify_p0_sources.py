#!/usr/bin/env python3
"""Read-only verification harness for P0 component & license audit.

Scope & disclaimer:
  This script verifies only:
    1. Structured §3 package registry & §4 candidate detail rows in docs/p0-component-license-audit.md
       using exact per-column parsing and equality checks (rejecting missing/duplicate rows and
       any single-field tampering of version, byte size, hash, license ID, or download/manifest URLs).
    2. Closed-loop verification of every required official source (requiring document citation,
       valid HTTP response from an approved official host, and exact manifest/hash/policy text match).
    3. Public-repo privacy hygiene (blocking local user paths, private filenames, and emulator
       serials including those adjacent to CJK characters).

  It does NOT download large binary archives, does NOT fetch unapproved arbitrary hosts, and does
  NOT constitute legal counsel or automated license proof; legal interpretation and license
  exceptions require manual review.
"""

from __future__ import annotations

import argparse
import pathlib
import re
import socket
import sys
import unittest
import urllib.error
import urllib.parse
import urllib.request
import xml.etree.ElementTree as ET
from dataclasses import dataclass
from unittest import mock

REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent
AUDIT_DOC = REPO_ROOT / "docs" / "p0-component-license-audit.md"
USER_AGENT = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)"

LARGE_ARCHIVE_EXTENSIONS: tuple[str, ...] = (
    ".zip",
    ".dmg",
    ".tar.xz",
    ".tar.xz.sig",
    ".exe",
    ".run",
    ".pkg",
    ".img",
)

RESTRICTED_AUTOMATION_URLS: frozenset[str] = frozenset(
    {
        "https://www.ldplayer.net/",
    }
)

ALLOWED_FETCH_HOSTS: frozenset[str] = frozenset(
    {
        "dl.google.com",
        "developer.android.com",
        "www.android.com",
        "source.android.com",
        "android.googlesource.com",
        "github.com",
        "www.qemu.org",
        "developer.apple.com",
        "www.bluestacks.com",
        "support.bluestacks.com",
        "www.genymotion.com",
        "docs.genymotion.com",
        "www.mumuplayer.com",
        "play.google.com",
        "support.google.com",
        "www.bignox.com",
    }
)


class FetchError(RuntimeError):
    """Structured error for HTTP, URL, host-policy, or timeout failures."""

    def __init__(self, url: str, reason: str) -> None:
        self.url = url
        self.reason = reason
        super().__init__(f"{url}: {reason}")


@dataclass(frozen=True)
class ExpectedPackage:
    package_id: str
    filename: str
    version: str
    size_bytes: int | None
    hash_algo: str
    hash_value: str
    license_id: str
    source_url: str
    direct_download_url: str
    manifest_revision: str | None = None


@dataclass(frozen=True)
class DocumentedPackage:
    package_id: str
    filename: str
    version: str
    size_raw: str
    size_bytes: int | None
    hash_algo: str
    hash_value: str
    license_id: str
    source_url: str


@dataclass(frozen=True)
class RequiredSource:
    source_id: str
    label: str
    url: str
    kind: str  # "xml" or "html"


EXPECTED_PACKAGES: tuple[ExpectedPackage, ...] = (
    ExpectedPackage(
        package_id="emulator",
        filename="emulator-darwin_aarch64-16970787.zip",
        version="37.3.10",
        size_bytes=420629851,
        hash_algo="SHA-1",
        hash_value="3ec739595d44092e835f006d806dd380bc8d6dd7",
        license_id="android-sdk-license",
        source_url="https://dl.google.com/android/repository/repository2-3.xml",
        direct_download_url="https://dl.google.com/android/repository/emulator-darwin_aarch64-16970787.zip",
        manifest_revision="37.3.10",
    ),
    ExpectedPackage(
        package_id="platform-tools",
        filename="platform-tools_r37.0.3-darwin.zip",
        version="37.0.3",
        size_bytes=16597626,
        hash_algo="SHA-1",
        hash_value="d48920e2650321710b4d15d3acd9e277d59cd55b",
        license_id="android-sdk-license",
        source_url="https://dl.google.com/android/repository/repository2-3.xml",
        direct_download_url="https://dl.google.com/android/repository/platform-tools_r37.0.3-darwin.zip",
        manifest_revision="37.0.3",
    ),
    ExpectedPackage(
        package_id="cmdline-tools;latest",
        filename="commandlinetools-mac_arm64-17093898_latest.zip",
        version="24.0",
        size_bytes=148818148,
        hash_algo="SHA-1",
        hash_value="5b48dd166df0f8c1fd468a2420f1b763df069a9c",
        license_id="android-sdk-license",
        source_url="https://dl.google.com/android/repository/repository2-3.xml",
        direct_download_url="https://dl.google.com/android/repository/commandlinetools-mac_arm64-17093898_latest.zip",
        manifest_revision="24.0",
    ),
    ExpectedPackage(
        package_id="system-images;android-35;google_apis_playstore;arm64-v8a",
        filename="arm64-v8a-35_r09.zip",
        version="35-r09",
        size_bytes=1789211399,
        hash_algo="SHA-1",
        hash_value="b01416bc0bca12a85295dad179f9b8a1cae3d1e6",
        license_id="android-sdk-arm-dbt-license",
        source_url="https://dl.google.com/android/repository/sys-img/google_apis_playstore/sys-img2-3.xml",
        direct_download_url="https://dl.google.com/android/repository/sys-img/google_apis_playstore/arm64-v8a-35_r09.zip",
        manifest_revision="9",
    ),
    ExpectedPackage(
        package_id="system-images;android-37.0;google_apis_playstore;arm64-v8a",
        filename="arm64-v8a-37.0_r08.zip",
        version="37.0-r08",
        size_bytes=2166618231,
        hash_algo="SHA-1",
        hash_value="ac251e27178d78cffb0b7ee577d79643491a89a6",
        license_id="android-sdk-arm-dbt-license",
        source_url="https://dl.google.com/android/repository/sys-img/google_apis_playstore/sys-img2-3.xml",
        direct_download_url="https://dl.google.com/android/repository/sys-img/google_apis_playstore/arm64-v8a-37.0_r08.zip",
        manifest_revision="8",
    ),
    ExpectedPackage(
        package_id="system-images;android-37.2;google_apis_playstore;arm64-v8a",
        filename="arm64-v8a-37.2_r08.zip",
        version="37.2-r08",
        size_bytes=2326003186,
        hash_algo="SHA-1",
        hash_value="b8a193f175c25f0bd2041380a23999ca66c182b5",
        license_id="android-sdk-arm-dbt-license",
        source_url="https://dl.google.com/android/repository/sys-img/google_apis_playstore/sys-img2-3.xml",
        direct_download_url="https://dl.google.com/android/repository/sys-img/google_apis_playstore/arm64-v8a-37.2_r08.zip",
        manifest_revision="8",
    ),
    ExpectedPackage(
        package_id="system-images;android-35;default;arm64-v8a",
        filename="arm64-v8a-35_r02.zip",
        version="35-r02",
        size_bytes=769099654,
        hash_algo="SHA-1",
        hash_value="2026a06409db630b56711afdbffb457c1dbaed49",
        license_id="android-sdk-license",
        source_url="https://dl.google.com/android/repository/sys-img/android/sys-img2-3.xml",
        direct_download_url="https://dl.google.com/android/repository/sys-img/android/arm64-v8a-35_r02.zip",
        manifest_revision="2",
    ),
    ExpectedPackage(
        package_id="genymotion-desktop-macos",
        filename="genymotion-3.12.0.dmg",
        version="3.12.0",
        size_bytes=None,
        hash_algo="SHA-256",
        hash_value="994c24a56cd66dfd78e142a16f26cabf600c30efe831fd7f1415d78c9977cd42",
        license_id="genymotion-terms",
        source_url="https://www.genymotion.com/product-desktop/download/",
        direct_download_url="https://dl.genymotion.com/releases/genymotion-3.12.0/genymotion-3.12.0.dmg",
        manifest_revision=None,
    ),
)

REQUIRED_LIVE_SOURCES: tuple[RequiredSource, ...] = (
    RequiredSource(
        source_id="google-sdk-repo-xml",
        label="Google Android SDK repository2-3.xml",
        url="https://dl.google.com/android/repository/repository2-3.xml",
        kind="xml",
    ),
    RequiredSource(
        source_id="google-play-sysimg-xml",
        label="Google Play ARM64 sys-img2-3.xml",
        url="https://dl.google.com/android/repository/sys-img/google_apis_playstore/sys-img2-3.xml",
        kind="xml",
    ),
    RequiredSource(
        source_id="google-aosp-sysimg-xml",
        label="Google AOSP default sys-img2-3.xml",
        url="https://dl.google.com/android/repository/sys-img/android/sys-img2-3.xml",
        kind="xml",
    ),
    RequiredSource(
        source_id="android-gms-ie",
        label="Android GMS (en_ie)",
        url="https://www.android.com/intl/en_ie/gms/",
        kind="html",
    ),
    RequiredSource(
        source_id="android-gms-global",
        label="Android GMS",
        url="https://www.android.com/gms/",
        kind="html",
    ),
    RequiredSource(
        source_id="bluestacks-air-faq",
        label="BlueStacks Air Official FAQ (/mac)",
        url="https://www.bluestacks.com/mac",
        kind="html",
    ),
    RequiredSource(
        source_id="bluestacks-terms",
        label="BlueStacks Terms of Use",
        url="https://www.bluestacks.com/terms-and-privacy.html",
        kind="html",
    ),
    RequiredSource(
        source_id="bluestacks-desktop-mac",
        label="BlueStacks Desktop on Mac Support",
        url="https://support.bluestacks.com/hc/en-us/articles/50334359047949-BlueStacks-Desktop-on-Mac",
        kind="html",
    ),
    RequiredSource(
        source_id="genymotion-download",
        label="Genymotion Desktop Download & Personal Use Page",
        url="https://www.genymotion.com/product-desktop/download/",
        kind="html",
    ),
    RequiredSource(
        source_id="genymotion-quickstart",
        label="Genymotion Quickstart (Sign-in)",
        url="https://docs.genymotion.com/quickstart/desktop_install/",
        kind="html",
    ),
    RequiredSource(
        source_id="genymotion-license-guide",
        label="Genymotion License Guide (15-day license-key re-check)",
        url="https://docs.genymotion.com/usage/desktop/license_registration/",
        kind="html",
    ),
    RequiredSource(
        source_id="genymotion-opengapps",
        label="Genymotion OpenGApps IP Exclusion Doc",
        url="https://docs.genymotion.com/features/opengapps/",
        kind="html",
    ),
    RequiredSource(
        source_id="mumu-terms",
        label="MuMuPlayer Terms of Use (§3.2 & Addendum B §2.2)",
        url="https://www.mumuplayer.com/terms-of-use.html",
        kind="html",
    ),
    RequiredSource(
        source_id="mumu-mac-trial",
        label="MuMuPlayer Mac Free Trial & Membership Guide",
        url="https://www.mumuplayer.com/help/mac/free-trial-and-membership.html",
        kind="html",
    ),
)

FORBIDDEN_PRIVACY_PATTERNS: tuple[tuple[str, re.Pattern[str]], ...] = (
    ("macOS local user path", re.compile(r"/Users/[A-Za-z0-9._-]+")),
    ("Linux local user path", re.compile(r"/home/[A-Za-z0-9._-]+")),
    ("Private plan filename", re.compile(r"ORBIT-(?:PLAN|PROBE)\.md", re.I)),
    (
        "Private workspace artifact",
        re.compile(r"(?<![A-Za-z0-9_])(?:craft|feed|usage|mechanics)\.json(?![A-Za-z0-9_])|MECHANICS\.md", re.I),
    ),
    ("Local emulator serial", re.compile(r"(?<![A-Za-z0-9_-])emulator-\d{4,5}(?![A-Za-z0-9_-])")),
)

REQUIRED_AUDIT_MARKERS: tuple[str, ...] = (
    "無完整合格組合",
    "不進入 P1",
    "已證實",
    "明確不符",
    "缺證",
    "不適用",
    "開源元件層",
    "專有 SDK 與 GMS 層",
    "須人工／法務核對清單",
    "乾淨實體機斷網安裝",
    "候選 A",
    "候選 B",
    "Backend B1：QEMU",
    "Backend B2：Android Cuttlefish",
    "Backend B3：Apple Virtualization.framework",
    "候選 C1：BlueStacks Air",
    "候選 C2：BlueStacks Desktop",
    "候選 D",
    "E1：MuMuPlayer Pro",
    "E2：Google Play Games on PC",
    "E3：NoxPlayer",
    "E4：LDPlayer",
    "平台不符（僅支援 Windows）",
    "限授權金鑰情境",
    "gmtool full commands",
    "附錄 B（Addendum B）§2.2",
    "原型階段實測參考",
    "現行官方 XML 清單",
    "DEFAULT_IMAGE",
    "android-sdk-license",
    "android-sdk-arm-dbt-license",
)

URL_RE = re.compile(r"https?://[^\s<>\"'`\])）】]+")
HASH_FIELD_RE = re.compile(r"^(SHA-1|SHA-256):\s*([0-9a-fA-F]{40}|[0-9a-fA-F]{64})$")
BACKTICK_RE = re.compile(r"`([^`]+)`")


def strip_ns(tag: str) -> str:
    return tag.split("}", 1)[-1]


def strip_ticks(value: str) -> str:
    return value.strip().strip("`").strip()


def normalize_text(text: str) -> str:
    cleaned = re.sub(r"<script.*?</script>|<style.*?</style>|<[^>]+>", " ", text, flags=re.S)
    cleaned = cleaned.replace("\u2019", "'").replace("\u2018", "'").replace("\u201c", '"').replace("\u201d", '"')
    cleaned = cleaned.replace("&rsquo;", "'").replace("&#8217;", "'").replace("&nbsp;", " ")
    return re.sub(r"\s+", " ", cleaned).strip()


def assert_approved_fetch_url(url: str) -> None:
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme != "https":
        raise FetchError(url, f"Unapproved URL scheme {parsed.scheme!r}; only https is permitted")
    if parsed.hostname not in ALLOWED_FETCH_HOSTS:
        raise FetchError(url, f"Unapproved host {parsed.hostname!r}; refusing to fetch unreviewed URL")


def fetch_text(url: str, timeout: int = 20) -> tuple[int, str, str]:
    assert_approved_fetch_url(url)
    req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return resp.status, resp.geturl(), resp.read().decode("utf-8", errors="replace")
    except urllib.error.HTTPError as exc:
        return exc.code, exc.geturl(), ""
    except (TimeoutError, socket.timeout) as exc:
        raise FetchError(url, f"TimeoutError ({exc})") from exc
    except urllib.error.URLError as exc:
        if isinstance(exc.reason, (TimeoutError, socket.timeout)):
            raise FetchError(url, f"TimeoutError ({exc.reason})") from exc
        raise FetchError(url, f"URLError ({exc.reason})") from exc


def extract_all_urls(content: str) -> list[str]:
    urls: list[str] = []
    seen: set[str] = set()
    for match in URL_RE.finditer(content):
        url = match.group(0).rstrip(".,;:")
        if url not in seen:
            seen.add(url)
            urls.append(url)
    return urls


def classify_document_urls(urls: list[str]) -> dict[str, list[str]]:
    classified: dict[str, list[str]] = {
        "xml_manifests": [],
        "html_references": [],
        "skipped_large_archives": [],
        "skipped_restricted_hosts": [],
    }
    for url in urls:
        base_url = url.split("#", 1)[0]
        if base_url.endswith(".xml") and "dl.google.com/android/repository/" in base_url:
            classified["xml_manifests"].append(url)
        elif any(base_url.endswith(ext) for ext in LARGE_ARCHIVE_EXTENSIONS):
            classified["skipped_large_archives"].append(url)
        elif base_url in RESTRICTED_AUTOMATION_URLS:
            classified["skipped_restricted_hosts"].append(url)
        else:
            classified["html_references"].append(url)
    return classified


def split_md_row(line: str) -> list[str]:
    trimmed = line.strip()
    if trimmed.startswith("|"):
        trimmed = trimmed[1:]
    if trimmed.endswith("|"):
        trimmed = trimmed[:-1]
    return [cell.strip() for cell in trimmed.split("|")]


def is_md_separator_row(cells: list[str]) -> bool:
    return bool(cells) and all(set(c.replace(":", "").replace("-", "").strip()) == set() for c in cells)


def parse_markdown_tables(section_text: str) -> list[tuple[list[str], list[dict[str, str]]]]:
    """Parse every markdown pipe table in a section into (headers, list_of_col_dicts)."""
    tables: list[tuple[list[str], list[dict[str, str]]]] = []
    lines = section_text.splitlines()
    idx = 0
    while idx < len(lines):
        line = lines[idx].strip()
        if line.startswith("|") and idx + 1 < len(lines) and lines[idx + 1].strip().startswith("|"):
            header_cells = split_md_row(line)
            sep_cells = split_md_row(lines[idx + 1].strip())
            if len(header_cells) == len(sep_cells) and is_md_separator_row(sep_cells):
                rows: list[dict[str, str]] = []
                idx += 2
                while idx < len(lines) and lines[idx].strip().startswith("|"):
                    row_cells = split_md_row(lines[idx].strip())
                    if len(row_cells) == len(header_cells):
                        rows.append(dict(zip(header_cells, row_cells)))
                    idx += 1
                tables.append((header_cells, rows))
                continue
        idx += 1
    return tables


def parse_package_registry_table(content: str) -> tuple[list[DocumentedPackage], list[str]]:
    errors: list[str] = []
    packages: list[DocumentedPackage] = []

    sec_match = re.search(r"^##\s+3\.\s+官方封包結構化核對清單.*$", content, flags=re.M)
    if not sec_match:
        return packages, ["Missing structured package registry section (## 3. 官方封包結構化核對清單)"]

    rest = content[sec_match.end() :]
    next_sec = re.search(r"^##\s+\d+\.", rest, flags=re.M)
    section_body = rest[: next_sec.start()] if next_sec else rest

    tables = parse_markdown_tables(section_body)
    registry_rows: list[dict[str, str]] = []
    for headers, rows in tables:
        if headers == ["封包代號", "檔名", "版本", "大小（bytes）", "雜湊", "授權 ID", "官方來源連結"]:
            registry_rows = rows
            break

    if not registry_rows:
        return packages, ["No package rows parsed from structured package registry table"]

    for row in registry_rows:
        pkg_id = strip_ticks(row["封包代號"])
        filename = strip_ticks(row["檔名"])
        version = strip_ticks(row["版本"])
        size_raw = strip_ticks(row["大小（bytes）"])
        hash_raw = strip_ticks(row["雜湊"])
        license_id = strip_ticks(row["授權 ID"])
        source_cell = row["官方來源連結"]

        size_bytes: int | None
        if size_raw == "缺證":
            size_bytes = None
        else:
            digits = size_raw.replace(",", "")
            if not digits.isdigit():
                errors.append(f"Package '{pkg_id}' ({filename}) field 'size_bytes' is invalid: {size_raw!r}")
                size_bytes = -1
            else:
                size_bytes = int(digits)

        hash_match = HASH_FIELD_RE.match(hash_raw)
        if not hash_match:
            errors.append(f"Package '{pkg_id}' ({filename}) field 'hash' has invalid format: {hash_raw!r}")
            hash_algo, hash_value = "", hash_raw
        else:
            hash_algo, hash_value = hash_match.group(1), hash_match.group(2).lower()

        urls = extract_all_urls(source_cell)
        if len(urls) != 1 or not urls[0].startswith("https://"):
            errors.append(
                f"Package '{pkg_id}' ({filename}) field 'source_url' must contain exactly one https:// URL: {source_cell!r}"
            )
            source_url = ""
        else:
            source_url = urls[0]

        packages.append(
            DocumentedPackage(
                package_id=pkg_id,
                filename=filename,
                version=version,
                size_raw=size_raw,
                size_bytes=size_bytes,
                hash_algo=hash_algo,
                hash_value=hash_value,
                license_id=license_id,
                source_url=source_url,
            )
        )

    return packages, errors


def validate_documented_packages_against_expected(
    documented: list[DocumentedPackage],
    expected: tuple[ExpectedPackage, ...] = EXPECTED_PACKAGES,
) -> list[str]:
    errors: list[str] = []
    by_id: dict[str, DocumentedPackage] = {}
    for pkg in documented:
        if pkg.package_id in by_id:
            errors.append(f"Duplicate package_id in §3 registry table: {pkg.package_id}")
        by_id[pkg.package_id] = pkg

    expected_ids = {e.package_id for e in expected}
    for extra_id in sorted(set(by_id) - expected_ids):
        errors.append(f"Unexpected package_id in §3 registry table: {extra_id}")

    for exp in expected:
        doc = by_id.get(exp.package_id)
        if doc is None:
            errors.append(f"Missing package '{exp.package_id}' ({exp.filename}) in §3 registry table")
            continue
        if doc.filename != exp.filename:
            errors.append(
                f"Package '{exp.package_id}' field 'filename' mismatch: documented {doc.filename!r}, expected {exp.filename!r}"
            )
        if doc.version != exp.version:
            errors.append(
                f"Package '{exp.package_id}' ({exp.filename}) field 'version' mismatch: "
                f"documented {doc.version!r}, expected {exp.version!r}"
            )
        if doc.size_bytes != exp.size_bytes:
            errors.append(
                f"Package '{exp.package_id}' ({exp.filename}) field 'size_bytes' mismatch: "
                f"documented {doc.size_bytes!r} ({doc.size_raw!r}), expected {exp.size_bytes!r}"
            )
        if doc.hash_algo != exp.hash_algo or doc.hash_value != exp.hash_value:
            errors.append(
                f"Package '{exp.package_id}' ({exp.filename}) field 'hash' mismatch: "
                f"documented '{doc.hash_algo}: {doc.hash_value}', expected '{exp.hash_algo}: {exp.hash_value}'"
            )
        if doc.license_id != exp.license_id:
            errors.append(
                f"Package '{exp.package_id}' ({exp.filename}) field 'license_id' mismatch: "
                f"documented {doc.license_id!r}, expected {exp.license_id!r}"
            )
        if doc.source_url != exp.source_url:
            errors.append(
                f"Package '{exp.package_id}' ({exp.filename}) field 'source_url' mismatch: "
                f"documented {doc.source_url!r}, expected {exp.source_url!r}"
            )

    return errors


def _extract_detail_version(version_cell: str) -> str | None:
    """Extract the exact declared current version token from a §4 version cell."""
    manifest_match = re.search(r"現行清單(?:[^`]{0,12})：`([^`]+)`", version_cell)
    if manifest_match:
        return manifest_match.group(1).strip()
    leading_match = re.match(r"^\s*`([^`]+)`", version_cell)
    if leading_match:
        return leading_match.group(1).strip()
    return None


def _extract_detail_hash_and_size(hash_cell: str) -> tuple[str | None, str | None, str | None, int | None]:
    """Extract exact (algo, hex_digest, object_filename, size_bytes) from a §4 hash cell."""
    hash_match = re.search(r"`(SHA-1|SHA-256):\s*([0-9a-fA-F]{40}|[0-9a-fA-F]{64})`", hash_cell)
    algo = hash_match.group(1) if hash_match else None
    digest = hash_match.group(2).lower() if hash_match else None

    obj_match = re.search(r"對象：`([^`]+)`", hash_cell)
    obj_name = obj_match.group(1).strip() if obj_match else None

    size_match = re.search(r"`([0-9,]+)`\s*bytes\b", hash_cell)
    size_bytes = int(size_match.group(1).replace(",", "")) if size_match else None

    return algo, digest, obj_name, size_bytes


def _extract_license_tokens(license_cell: str) -> list[str]:
    """Extract all backtick-quoted license identifier tokens from a §4 license cell."""
    tokens: list[str] = []
    for tok in BACKTICK_RE.findall(license_cell):
        cleaned = tok.strip()
        if "license" in cleaned.lower():
            tokens.append(cleaned)
    return tokens


def validate_candidate_detail_tables(
    content: str,
    documented: list[DocumentedPackage],
    expected: tuple[ExpectedPackage, ...] = EXPECTED_PACKAGES,
) -> list[str]:
    """Strictly parse §4 detail tables column-by-column and enforce exact equality against §3."""
    errors: list[str] = []
    sec4_match = re.search(r"^##\s+4\.\s+候選方案逐元件授權查核表.*$", content, flags=re.M)
    if not sec4_match:
        return ["Missing detailed candidate section (## 4. 候選方案逐元件授權查核表)"]

    rest = content[sec4_match.end() :]
    next_sec = re.search(r"^##\s+5\.", rest, flags=re.M)
    sec4_body = rest[: next_sec.start()] if next_sec else rest

    tables = parse_markdown_tables(sec4_body)
    expected_by_id = {e.package_id: e for e in expected}

    # Collect all detail rows across Section 4 that have a hash column
    detail_rows: list[dict[str, str]] = []
    for headers, rows in tables:
        if "官方雜湊（Hash）與對應對象" in headers and "供應者與官方來源 URL" in headers:
            detail_rows.extend(rows)

    for pkg in documented:
        exp = expected_by_id.get(pkg.package_id)
        # Match rows by exact object filename token in the hash cell (`對象：\`<filename>\``)
        matched_rows: list[dict[str, str]] = []
        for row in detail_rows:
            _, _, obj_name, _ = _extract_detail_hash_and_size(row["官方雜湊（Hash）與對應對象"])
            if obj_name == pkg.filename:
                matched_rows.append(row)

        if len(matched_rows) == 0:
            errors.append(
                f"Detail table (§4) missing row for package '{pkg.package_id}' ({pkg.filename})"
            )
            continue
        if len(matched_rows) > 1:
            errors.append(
                f"Detail table (§4) has duplicate rows ({len(matched_rows)}) for package '{pkg.package_id}' ({pkg.filename})"
            )
            continue

        row = matched_rows[0]

        # 1. Version column exact match
        version_cell = row.get("版本／來源對照") or row.get("版本") or ""
        parsed_version = _extract_detail_version(version_cell)
        if parsed_version != pkg.version:
            errors.append(
                f"Detail row (§4) for package '{pkg.package_id}' ({pkg.filename}) field 'version' mismatch: "
                f"parsed {parsed_version!r}, expected {pkg.version!r}"
            )

        # 2. Hash & Size exact match (no substring matching!)
        algo, digest, obj_name, parsed_size = _extract_detail_hash_and_size(row["官方雜湊（Hash）與對應對象"])
        if obj_name != pkg.filename:
            errors.append(
                f"Detail row (§4) for package '{pkg.package_id}' field 'filename' mismatch: "
                f"parsed {obj_name!r}, expected {pkg.filename!r}"
            )
        if algo != pkg.hash_algo or digest != pkg.hash_value:
            errors.append(
                f"Detail row (§4) for package '{pkg.package_id}' ({pkg.filename}) field 'hash' mismatch: "
                f"parsed '{algo}: {digest}', expected '{pkg.hash_algo}: {pkg.hash_value}'"
            )
        if pkg.size_bytes is not None:
            if parsed_size != pkg.size_bytes:
                errors.append(
                    f"Detail row (§4) for package '{pkg.package_id}' ({pkg.filename}) field 'size_bytes' mismatch: "
                    f"parsed {parsed_size!r}, expected {pkg.size_bytes!r}"
                )
        else:
            if parsed_size is not None:
                errors.append(
                    f"Detail row (§4) for package '{pkg.package_id}' ({pkg.filename}) field 'size_bytes' mismatch: "
                    f"unexpected size {parsed_size!r}, expected None"
                )

        # 3. License ID column exact token match
        license_cell = row.get("適用條款、例外與官方連結", "")
        if pkg.license_id == "genymotion-terms":
            lic_urls = extract_all_urls(license_cell)
            if "https://www.genymotion.com/legal-terms-and-conditions/" not in lic_urls:
                errors.append(
                    f"Detail row (§4) for package '{pkg.package_id}' ({pkg.filename}) field 'license_id' mismatch: "
                    f"missing exact Genymotion Terms URL"
                )
        else:
            lic_tokens = _extract_license_tokens(license_cell)
            if not lic_tokens:
                errors.append(
                    f"Detail row (§4) for package '{pkg.package_id}' ({pkg.filename}) field 'license_id' missing backtick token"
                )
            elif lic_tokens[0] != pkg.license_id or any(t != pkg.license_id for t in lic_tokens):
                errors.append(
                    f"Detail row (§4) for package '{pkg.package_id}' ({pkg.filename}) field 'license_id' mismatch: "
                    f"parsed tokens {lic_tokens!r}, expected exact [{pkg.license_id!r}]"
                )

        # 4. Source URL & Direct Download URL exact match
        source_cell = row["供應者與官方來源 URL"]
        source_urls = extract_all_urls(source_cell)
        if pkg.source_url not in source_urls:
            errors.append(
                f"Detail row (§4) for package '{pkg.package_id}' ({pkg.filename}) field 'source_url' mismatch: "
                f"exact URL {pkg.source_url!r} not in {source_urls!r}"
            )
        if exp is not None:
            if exp.direct_download_url not in source_urls:
                errors.append(
                    f"Detail row (§4) for package '{pkg.package_id}' ({pkg.filename}) field 'direct_download_url' mismatch: "
                    f"exact URL {exp.direct_download_url!r} not in {source_urls!r}"
                )

    return errors


def validate_required_source_citations(
    content: str,
    required_sources: tuple[RequiredSource, ...] = REQUIRED_LIVE_SOURCES,
) -> tuple[set[str], list[str]]:
    """Verify every required live source is actually cited in the audit document."""
    all_urls = extract_all_urls(content)
    cited_base_urls = {u.split("#", 1)[0] for u in all_urls}
    errors: list[str] = []
    for src in required_sources:
        if src.url not in cited_base_urls:
            errors.append(
                f"Required source '{src.source_id}' ({src.label}) URL is NOT cited in audit document: {src.url}"
            )
    return cited_base_urls, errors


def validate_privacy_hygiene(content: str) -> list[str]:
    errors: list[str] = []
    for label, pattern in FORBIDDEN_PRIVACY_PATTERNS:
        match = pattern.search(content)
        if match:
            errors.append(f"Privacy hygiene failure ({label}): matched {match.group(0)!r}")
    return errors


def validate_audit_markdown(content: str) -> tuple[list[DocumentedPackage], list[str]]:
    errors: list[str] = []

    for marker in REQUIRED_AUDIT_MARKERS:
        if marker not in content:
            errors.append(f"Missing required audit marker: {marker}")

    all_urls = extract_all_urls(content)
    https_urls = [u for u in all_urls if u.startswith("https://")]
    if not https_urls:
        errors.append("Document contains no https:// reference links")

    documented, parse_errs = parse_package_registry_table(content)
    errors.extend(parse_errs)
    errors.extend(validate_documented_packages_against_expected(documented))
    errors.extend(validate_candidate_detail_tables(content, documented))
    _, cite_errs = validate_required_source_citations(content)
    errors.extend(cite_errs)
    errors.extend(validate_privacy_hygiene(content))

    return documented, errors


def parse_sdk_manifest(xml_text: str) -> tuple[dict[str, str], dict[tuple[str, str], tuple[str, int, str, str]]]:
    root = ET.fromstring(xml_text.encode("utf-8"))
    licenses: dict[str, str] = {}
    archives: dict[tuple[str, str], tuple[str, int, str, str]] = {}

    for elem in root:
        tag = strip_ns(elem.tag)
        if tag == "license":
            lic_id = elem.attrib.get("id", "")
            licenses[lic_id] = (elem.text or "").strip()
        elif tag == "remotePackage":
            pkg_path = elem.attrib.get("path", "")
            lic_ref = ""
            rev_parts: list[str] = []
            for child in elem:
                ctag = strip_ns(child.tag)
                if ctag == "uses-license":
                    lic_ref = child.attrib.get("ref", "")
                elif ctag == "revision":
                    part_map = {strip_ns(rc.tag): (rc.text or "").strip() for rc in child}
                    for key in ("major", "minor", "micro"):
                        if key in part_map and part_map[key]:
                            rev_parts.append(part_map[key])
            rev_str = ".".join(rev_parts)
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
                                checksum_val = (cc.text or "").strip().lower()
                            elif ct == "size":
                                size_val = int((cc.text or "-1").strip())
                        if url_val:
                            archives[(pkg_path, url_val)] = (checksum_val, size_val, lic_ref, rev_str)
    return licenses, archives


def verify_sdk_manifest_entries(
    xml_by_url: dict[str, str],
    documented_packages: list[DocumentedPackage],
    expected_revisions: dict[str, str] | None = None,
) -> list[str]:
    errors: list[str] = []
    parsed: dict[str, tuple[dict[str, str], dict[tuple[str, str], tuple[str, int, str, str]]]] = {}

    for url, xml_text in xml_by_url.items():
        parsed[url] = parse_sdk_manifest(xml_text)

    if expected_revisions is None:
        expected_revisions = {
            e.package_id: e.manifest_revision for e in EXPECTED_PACKAGES if e.manifest_revision is not None
        }

    for doc in documented_packages:
        if not doc.source_url.endswith(".xml"):
            continue
        if doc.source_url not in parsed:
            errors.append(f"Package '{doc.package_id}' manifest not fetched: {doc.source_url}")
            continue
        _, archives = parsed[doc.source_url]
        key = (doc.package_id, doc.filename)
        if key not in archives:
            errors.append(
                f"Package '{doc.package_id}' ({doc.filename}) not found in live manifest {doc.source_url}"
            )
            continue
        sha1, size, lic_ref, rev_str = archives[key]
        if sha1 != doc.hash_value:
            errors.append(
                f"Package '{doc.package_id}' ({doc.filename}) field 'hash' live mismatch: "
                f"manifest {sha1}, documented {doc.hash_value}"
            )
        if doc.size_bytes != size:
            errors.append(
                f"Package '{doc.package_id}' ({doc.filename}) field 'size_bytes' live mismatch: "
                f"manifest {size}, documented {doc.size_bytes}"
            )
        if lic_ref != doc.license_id:
            errors.append(
                f"Package '{doc.package_id}' ({doc.filename}) field 'license_id' live mismatch: "
                f"manifest {lic_ref!r}, documented {doc.license_id!r}"
            )
        exp_rev = expected_revisions.get(doc.package_id)
        if exp_rev is not None and rev_str != exp_rev:
            errors.append(
                f"Package '{doc.package_id}' ({doc.filename}) field 'version/revision' live mismatch: "
                f"manifest {rev_str!r}, expected {exp_rev!r}"
            )

    repo_url = "https://dl.google.com/android/repository/repository2-3.xml"
    play_url = "https://dl.google.com/android/repository/sys-img/google_apis_playstore/sys-img2-3.xml"

    if repo_url in parsed:
        sdk_lic = parsed[repo_url][0].get("android-sdk-license", "")
        for clause in (
            "3.1 Subject to the terms of the License Agreement",
            "solely to develop applications for compatible implementations of Android",
            "3.4 You may not use the SDK for any purpose not expressly permitted",
            "Except to the extent required by applicable third party licenses, you may not copy (except for backup purposes), modify, adapt, redistribute",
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
            "for application development and debug only on x86 desktop, laptop",
        ):
            if clause not in arm_lic:
                errors.append(f"Missing expected clause in android-sdk-arm-dbt-license: {clause}")

    return errors


def extract_genymotion_download_map(html: str) -> dict[str, tuple[str, str]]:
    """Bind each Genymotion download artifact filename only to the SHA-256 within its own card."""
    dl_matches = list(re.finditer(r"https://dl\.genymotion\.com/releases/[^\"'<>\s]+/([^\"'<>\s/]+)", html))
    mapping: dict[str, tuple[str, str]] = {}
    for idx, match in enumerate(dl_matches):
        filename = match.group(1)
        start = match.start()
        end = dl_matches[idx + 1].start() if idx + 1 < len(dl_matches) else min(len(html), start + 2500)
        card_html = html[start:end]
        sha_match = re.search(r"\b([0-9a-fA-F]{64})\b", card_html)
        sha_val = sha_match.group(1).lower() if sha_match else ""
        mapping[filename] = (sha_val, normalize_text(card_html))
    return mapping


def verify_genymotion_download_html(html: str, expected_filename: str, expected_sha256: str) -> list[str]:
    errors: list[str] = []
    cards = extract_genymotion_download_map(html)
    if expected_filename not in cards:
        return [f"Genymotion download page missing expected macOS artifact card: {expected_filename}"]
    found_sha, card_text = cards[expected_filename]
    if not found_sha:
        errors.append(f"Genymotion download card for {expected_filename} has no bound SHA-256")
    elif found_sha != expected_sha256.lower():
        errors.append(
            f"Genymotion macOS artifact '{expected_filename}' field 'hash' mismatch: "
            f"page card has {found_sha}, documented {expected_sha256}"
        )
    if not any(tok in card_text.lower() for tok in ("tahoe", "sequoia", "macos", ".dmg")):
        errors.append(f"Genymotion download card for {expected_filename} lacks expected macOS context")
    return errors


def verify_single_html_source(
    source: RequiredSource,
    html: str,
    documented_packages: list[DocumentedPackage],
) -> list[str]:
    """Verify the exact cited policy/pricing/feature statements for one required HTML source."""
    text = normalize_text(html).lower()
    sid = source.source_id

    if sid in ("android-gms-ie", "android-gms-global"):
        if "gms is not part of aosp" not in text or "gms is only available through a licen" not in text:
            return [f"Required source '{sid}' ({source.url}) missing exact AOSP/license requirement sentence"]
        return []

    if sid == "bluestacks-air-faq":
        if "is bluestacks air free for mac users?" not in text or "yes, it's completely free" not in text:
            return [f"Required source '{sid}' ({source.url}) missing exact BlueStacks Air free FAQ sentence"]
        return []

    if sid == "bluestacks-terms":
        errs: list[str] = []
        if "you won't use, copy, reproduce, modify, translate, publish, broadcast, transmit, distribute" not in text:
            errs.append(f"Required source '{sid}' ({source.url}) missing exact copy/distribution prohibition context")
        if "without the prior consent of the owner of that content" not in text:
            errs.append(f"Required source '{sid}' ({source.url}) missing exact prior-consent exception context")
        return errs

    if sid == "bluestacks-desktop-mac":
        if "adb (android debug bridge) is disabled by default" not in text:
            return [f"Required source '{sid}' ({source.url}) missing exact ADB configuration statement"]
        return []

    if sid == "genymotion-download":
        errs = []
        geny_doc = next((p for p in documented_packages if p.package_id == "genymotion-desktop-macos"), None)
        if geny_doc is None:
            errs.append("Missing documented package 'genymotion-desktop-macos'")
        else:
            errs.extend(verify_genymotion_download_html(html, geny_doc.filename, geny_doc.hash_value))
        if (
            "the following features are not available in personal use mode" not in text
            or "gmtool full commands" not in text
        ):
            errs.append(
                f"Required source '{sid}' ({source.url}) missing exact Personal Use 'gmtool full commands' exclusion"
            )
        return errs

    if sid == "genymotion-quickstart":
        if "at first start, genymotion desktop will require you to log in" not in text:
            return [f"Required source '{sid}' ({source.url}) missing exact first-start login requirement sentence"]
        return []

    if sid == "genymotion-license-guide":
        if (
            "check the validity of the license key" not in text
            or "if you are off-line, you need to connect it to the internet after 15 days" not in text
        ):
            return [
                f"Required source '{sid}' ({source.url}) missing exact license-key 15-day offline re-verification sentence"
            ]
        return []

    if sid == "genymotion-opengapps":
        if (
            "for intellectual property reasons, google apps" not in text
            or "google play services are not included in genymotion virtual devices by default" not in text
        ):
            return [f"Required source '{sid}' ({source.url}) missing exact IP exclusion sentence"]
        return []

    if sid == "mumu-terms":
        errs = []
        if "adapt, modify, translate, arrange, distribute, create derivative works, reverse engineer" not in text:
            errs.append(f"Required source '{sid}' ({source.url}) missing exact §3.2 copy/distribution restriction")
        if "a membership is required in order to use the mumuplayer mobile and mumuplayer for macos" not in text:
            errs.append(f"Required source '{sid}' ({source.url}) missing exact Addendum B §2.2 macOS membership sentence")
        return errs

    if sid == "mumu-mac-trial":
        if (
            "7-day free trial" not in text
            or "after the trial period ends, you will need to pay for membership to continue using the service" not in text
        ):
            return [f"Required source '{sid}' ({source.url}) missing exact 7-day trial then paid membership sentence"]
        return []

    return [f"Unhandled required HTML source validator: {sid}"]


def verify_required_sources_closed_loop(
    documented_base_urls: set[str],
    xml_responses: dict[str, str],
    html_responses: dict[str, str],
    documented_packages: list[DocumentedPackage],
    required_sources: tuple[RequiredSource, ...] = REQUIRED_LIVE_SOURCES,
) -> tuple[list[str], list[str]]:
    """Enforce closed-loop verification: citation + valid response + actual content check."""
    verified_ids: list[str] = []
    errors: list[str] = []

    present_xml_for_validation: dict[str, str] = {}

    for src in required_sources:
        # 1. Must be cited in audit markdown (even if response cache already contains it)
        if src.url not in documented_base_urls:
            errors.append(
                f"Required source '{src.source_id}' ({src.label}) is NOT cited in audit document: {src.url}"
            )
            continue

        # 2. Must have a valid non-empty HTTP response
        if src.kind == "xml":
            body = xml_responses.get(src.url, "")
            if not body.strip():
                errors.append(
                    f"Required source '{src.source_id}' ({src.label}) is missing valid XML response: {src.url}"
                )
                continue
            present_xml_for_validation[src.url] = body
        elif src.kind == "html":
            body = html_responses.get(src.url, "")
            if not body.strip():
                errors.append(
                    f"Required source '{src.source_id}' ({src.label}) is missing valid HTML response: {src.url}"
                )
                continue
            # 3. Actual content validation
            src_errs = verify_single_html_source(src, body, documented_packages)
            if src_errs:
                errors.extend(src_errs)
            else:
                verified_ids.append(src.source_id)
        else:
            errors.append(f"Unknown required source kind for '{src.source_id}': {src.kind}")

    # Validate XML manifests per-source so each XML source earns verified_id only if its entries & clauses pass
    for src in required_sources:
        if src.kind != "xml" or src.url not in present_xml_for_validation:
            continue
        pkgs_for_manifest = [p for p in documented_packages if p.source_url == src.url]
        xml_errs = verify_sdk_manifest_entries({src.url: present_xml_for_validation[src.url]}, pkgs_for_manifest)
        if xml_errs:
            errors.extend(xml_errs)
        else:
            verified_ids.append(src.source_id)

    if len(verified_ids) != len(required_sources) and not errors:
        errors.append(
            f"Incomplete required source verification: verified {len(verified_ids)}/{len(required_sources)}"
        )

    return verified_ids, errors


def run_offline_checks(audit_path: pathlib.Path) -> tuple[list[DocumentedPackage], dict[str, list[str]], list[str]]:
    if not audit_path.is_file():
        return [], {}, [f"Audit document missing: {audit_path}"]
    content = audit_path.read_text(encoding="utf-8")
    documented, errors = validate_audit_markdown(content)
    url_scope = classify_document_urls(extract_all_urls(content))
    return documented, url_scope, errors


def run_live_checks(audit_path: pathlib.Path) -> tuple[dict[str, list[str]], list[str], list[str]]:
    if not audit_path.is_file():
        return {}, [], [f"Audit document missing: {audit_path}"]
    content = audit_path.read_text(encoding="utf-8")
    documented, offline_errs = validate_audit_markdown(content)
    all_urls = extract_all_urls(content)
    url_scope = classify_document_urls(all_urls)
    if offline_errs:
        return url_scope, [], [f"Pre-live offline check failed: {e}" for e in offline_errs]

    errors: list[str] = []
    xml_by_url: dict[str, str] = {}
    html_cache: dict[str, str] = {}

    for url in url_scope["xml_manifests"]:
        try:
            status, final_url, body = fetch_text(url)
        except FetchError as exc:
            errors.append(f"XML manifest fetch error: {exc}")
            continue
        if status != 200:
            errors.append(f"XML manifest HTTP {status}: {final_url}")
        else:
            xml_by_url[url] = body

    base_html_urls: list[str] = []
    seen_base: set[str] = set()
    for url in url_scope["html_references"]:
        base = url.split("#", 1)[0]
        if base not in seen_base:
            seen_base.add(base)
            base_html_urls.append(base)

    for url in base_html_urls:
        try:
            status, final_url, body = fetch_text(url)
        except FetchError as exc:
            errors.append(f"Reference URL fetch error: {exc}")
            continue
        if status != 200:
            errors.append(f"Reference URL HTTP {status}: {url} -> {final_url}")
        else:
            html_cache[url] = body

    documented_base_urls = {u.split("#", 1)[0] for u in all_urls}
    verified_ids, closed_loop_errs = verify_required_sources_closed_loop(
        documented_base_urls,
        xml_by_url,
        html_cache,
        documented,
    )
    errors.extend(closed_loop_errs)

    return url_scope, verified_ids, errors


class VerifyP0UnitTests(unittest.TestCase):
    SAMPLE_REPO_XML = """<?xml version="1.0" encoding="UTF-8"?>
<sdk:repository xmlns:sdk="http://schemas.android.com/repository/android/common/02">
  <license id="android-sdk-license">
    3.1 Subject to the terms of the License Agreement, Google grants you a limited license solely to develop applications for compatible implementations of Android.
    3.4 You may not use the SDK for any purpose not expressly permitted by the License Agreement. Except to the extent required by applicable third party licenses, you may not copy (except for backup purposes), modify, adapt, redistribute.
    3.5 Use, reproduction and distribution of components of the SDK licensed under an open source software license are governed solely by that license.
  </license>
  <remotePackage path="emulator">
    <revision><major>37</major><minor>3</minor><micro>10</micro></revision>
    <uses-license ref="android-sdk-license"/>
    <archives><archive><complete>
      <size>420629851</size>
      <checksum type="sha1">3ec739595d44092e835f006d806dd380bc8d6dd7</checksum>
      <url>emulator-darwin_aarch64-16970787.zip</url>
    </complete></archive></archives>
  </remotePackage>
  <remotePackage path="platform-tools">
    <revision><major>37</major><minor>0</minor><micro>3</micro></revision>
    <uses-license ref="android-sdk-license"/>
    <archives><archive><complete>
      <size>16597626</size>
      <checksum type="sha1">d48920e2650321710b4d15d3acd9e277d59cd55b</checksum>
      <url>platform-tools_r37.0.3-darwin.zip</url>
    </complete></archive></archives>
  </remotePackage>
  <remotePackage path="cmdline-tools;latest">
    <revision><major>24</major><minor>0</minor></revision>
    <uses-license ref="android-sdk-license"/>
    <archives><archive><complete>
      <size>148818148</size>
      <checksum type="sha1">5b48dd166df0f8c1fd468a2420f1b763df069a9c</checksum>
      <url>commandlinetools-mac_arm64-17093898_latest.zip</url>
    </complete></archive></archives>
  </remotePackage>
</sdk:repository>
"""

    SAMPLE_PLAY_XML = """<?xml version="1.0" encoding="UTF-8"?>
<sdk:repository xmlns:sdk="http://schemas.android.com/repository/android/common/02">
  <license id="android-sdk-arm-dbt-license">
    3.1 Subject to the terms of the License Agreement.
    3.4 You may not use the SDK for any purpose not expressly permitted.
    4.7 This software enables the execution of intellectual property owned by Arm Limited for application development and debug only on x86 desktop, laptop.
  </license>
  <remotePackage path="system-images;android-35;google_apis_playstore;arm64-v8a">
    <revision><major>9</major></revision>
    <uses-license ref="android-sdk-arm-dbt-license"/>
    <archives><archive><complete>
      <size>1789211399</size>
      <checksum type="sha1">b01416bc0bca12a85295dad179f9b8a1cae3d1e6</checksum>
      <url>arm64-v8a-35_r09.zip</url>
    </complete></archive></archives>
  </remotePackage>
  <remotePackage path="system-images;android-37.0;google_apis_playstore;arm64-v8a">
    <revision><major>8</major></revision>
    <uses-license ref="android-sdk-arm-dbt-license"/>
    <archives><archive><complete>
      <size>2166618231</size>
      <checksum type="sha1">ac251e27178d78cffb0b7ee577d79643491a89a6</checksum>
      <url>arm64-v8a-37.0_r08.zip</url>
    </complete></archive></archives>
  </remotePackage>
  <remotePackage path="system-images;android-37.2;google_apis_playstore;arm64-v8a">
    <revision><major>8</major></revision>
    <uses-license ref="android-sdk-arm-dbt-license"/>
    <archives><archive><complete>
      <size>2326003186</size>
      <checksum type="sha1">b8a193f175c25f0bd2041380a23999ca66c182b5</checksum>
      <url>arm64-v8a-37.2_r08.zip</url>
    </complete></archive></archives>
  </remotePackage>
</sdk:repository>
"""

    SAMPLE_AOSP_XML = """<?xml version="1.0" encoding="UTF-8"?>
<sdk:repository xmlns:sdk="http://schemas.android.com/repository/android/common/02">
  <license id="android-sdk-license">3.1 Subject to the terms of the License Agreement.</license>
  <remotePackage path="system-images;android-35;default;arm64-v8a">
    <revision><major>2</major></revision>
    <uses-license ref="android-sdk-license"/>
    <archives><archive><complete>
      <size>769099654</size>
      <checksum type="sha1">2026a06409db630b56711afdbffb457c1dbaed49</checksum>
      <url>arm64-v8a-35_r02.zip</url>
    </complete></archive></archives>
  </remotePackage>
</sdk:repository>
"""

    SAMPLE_GENY_HTML = """
<div class="card">
  <a href="https://dl.genymotion.com/releases/genymotion-3.12.0/genymotion-3.12.0.exe">Download</a>
  <p>Windows Home, Pro</p>
  <code>e77d52d854aff776e1fcddb5bd8556f0d9aed6e289e52ae16fbc4262cd0837cc</code>
</div>
<div class="card">
  <a href="https://dl.genymotion.com/releases/genymotion-3.12.0/genymotion-3.12.0-linux_x64.run">Download</a>
  <p>Ubuntu, Debian, Fedora</p>
  <code>c9472f25db3fc39944ce821dcc41826a695ed1c3e4e1d03ebff7faf924638747</code>
</div>
<div class="card">
  <a href="https://dl.genymotion.com/releases/genymotion-3.12.0/genymotion-3.12.0.dmg">Download</a>
  <p>macOS Tahoe (26), Sequoia (15)</p>
  <code>994c24a56cd66dfd78e142a16f26cabf600c30efe831fd7f1415d78c9977cd42</code>
</div>
<section>The following features are not available in personal use mode: gmtool full commands</section>
"""

    def _read_real_audit(self) -> str:
        return AUDIT_DOC.read_text(encoding="utf-8")

    def _build_full_valid_replayed_responses(self) -> tuple[dict[str, str], dict[str, str]]:
        xmls = {
            "https://dl.google.com/android/repository/repository2-3.xml": self.SAMPLE_REPO_XML,
            "https://dl.google.com/android/repository/sys-img/google_apis_playstore/sys-img2-3.xml": self.SAMPLE_PLAY_XML,
            "https://dl.google.com/android/repository/sys-img/android/sys-img2-3.xml": self.SAMPLE_AOSP_XML,
        }
        htmls = {
            "https://www.android.com/intl/en_ie/gms/": "GMS is not part of AOSP. GMS is only available through a license with Google.",
            "https://www.android.com/gms/": "GMS is not part of AOSP. GMS is only available through a licence with Google.",
            "https://www.bluestacks.com/mac": "Is BlueStacks Air Free for Mac users? Yes, it’s completely free.",
            "https://www.bluestacks.com/terms-and-privacy.html": (
                "you won’t use, copy, reproduce, modify, translate, publish, broadcast, transmit, distribute "
                "any Content not owned by you, (i) without the prior consent of the owner of that Content"
            ),
            "https://support.bluestacks.com/hc/en-us/articles/50334359047949-BlueStacks-Desktop-on-Mac": (
                "Note: ADB (Android Debug Bridge) is disabled by default."
            ),
            "https://www.genymotion.com/product-desktop/download/": self.SAMPLE_GENY_HTML,
            "https://docs.genymotion.com/quickstart/desktop_install/": (
                "At first start, Genymotion Desktop will require you to log in:"
            ),
            "https://docs.genymotion.com/usage/desktop/license_registration/": (
                "Genymotion Desktop automatically connects to your user account to check the validity of the license key. "
                "If you are off-line, you need to connect it to the Internet after 15 days."
            ),
            "https://docs.genymotion.com/features/opengapps/": (
                "for Intellectual Property reasons, Google Apps and Google Play services are not included in Genymotion virtual devices by default."
            ),
            "https://www.mumuplayer.com/terms-of-use.html": (
                "adapt, modify, translate, arrange, distribute, create derivative works, reverse engineer; "
                "2.2 A membership is required in order to use the MuMuPlayer Mobile and MuMuPlayer for macOS."
            ),
            "https://www.mumuplayer.com/help/mac/free-trial-and-membership.html": (
                "MuMuPlayer for Mac offers a 7-day free trial. After the trial period ends, you will need to pay for membership to continue using the service."
            ),
        }
        return xmls, htmls

    def _mutate_only_section4(self, content: str, old: str, new: str) -> str:
        marker = "## 4. 候選方案逐元件授權查核表"
        idx = content.index(marker)
        head, tail = content[:idx], content[idx:]
        self.assertIn(old, tail, f"Expected target {old!r} in Section 4")
        return head + tail.replace(old, new, 1)

    # --- Positive baseline tests ---

    def test_positive_real_audit_markdown_passes(self) -> None:
        _, errs = validate_audit_markdown(self._read_real_audit())
        self.assertEqual(errs, [])

    def test_positive_url_classification_accounts_for_100_percent_of_urls(self) -> None:
        all_urls = extract_all_urls(self._read_real_audit())
        scope = classify_document_urls(all_urls)
        classified_count = sum(len(v) for v in scope.values())
        self.assertEqual(classified_count, len(all_urls))
        self.assertGreaterEqual(len(scope["skipped_large_archives"]), 10)
        self.assertIn("https://www.ldplayer.net/", scope["skipped_restricted_hosts"])

    def test_positive_closed_loop_with_full_valid_replayed_responses_passes(self) -> None:
        content = self._read_real_audit()
        documented, errs = validate_audit_markdown(content)
        self.assertEqual(errs, [])
        xmls, htmls = self._build_full_valid_replayed_responses()
        cited = {u.split("#", 1)[0] for u in extract_all_urls(content)}
        verified_ids, loop_errs = verify_required_sources_closed_loop(cited, xmls, htmls, documented)
        self.assertEqual(loop_errs, [])
        self.assertEqual(len(verified_ids), len(REQUIRED_LIVE_SOURCES))

    # --- Round-1 isolated negative regression tests (preserved) ---

    def test_negative_swapped_sha1_between_two_packages(self) -> None:
        content = self._read_real_audit()
        h_emu = "3ec739595d44092e835f006d806dd380bc8d6dd7"
        h_adb = "d48920e2650321710b4d15d3acd9e277d59cd55b"
        mutated = content.replace(h_emu, "__TMP_HASH__").replace(h_adb, h_emu).replace("__TMP_HASH__", h_adb)
        _, errs = validate_audit_markdown(mutated)
        self.assertTrue(any("emulator" in e and "hash" in e for e in errs), errs)
        self.assertTrue(any("platform-tools" in e and "hash" in e for e in errs), errs)

    def test_negative_tampered_package_size_bytes(self) -> None:
        mutated = self._read_real_audit().replace("420,629,851", "1")
        _, errs = validate_audit_markdown(mutated)
        self.assertTrue(any("emulator" in e and "size_bytes" in e for e in errs), errs)

    def test_negative_tampered_first_license_id(self) -> None:
        mutated = self._read_real_audit().replace(
            "| `android-sdk-license` | https://dl.google.com/android/repository/repository2-3.xml |",
            "| `fake-permissive-license` | https://dl.google.com/android/repository/repository2-3.xml |",
            1,
        )
        _, errs = validate_audit_markdown(mutated)
        self.assertTrue(any("emulator" in e and "license_id" in e for e in errs), errs)

    def test_negative_removed_all_https_links(self) -> None:
        mutated = re.sub(r"https://[^\s)>`]+", "LINK_REMOVED", self._read_real_audit())
        _, errs = validate_audit_markdown(mutated)
        self.assertTrue(any("no https:// reference links" in e for e in errs), errs)
        self.assertTrue(any("source_url" in e for e in errs), errs)

    def test_negative_genymotion_sha256_placed_on_linux_wrong_dmg(self) -> None:
        mutated_html = (
            self.SAMPLE_GENY_HTML
            .replace(
                "c9472f25db3fc39944ce821dcc41826a695ed1c3e4e1d03ebff7faf924638747",
                "994c24a56cd66dfd78e142a16f26cabf600c30efe831fd7f1415d78c9977cd42",
            )
            .replace(
                "<p>macOS Tahoe (26), Sequoia (15)</p>\n  <code>994c24a56cd66dfd78e142a16f26cabf600c30efe831fd7f1415d78c9977cd42</code>",
                "<p>macOS Tahoe (26), Sequoia (15)</p>\n  <code>0000000000000000000000000000000000000000000000000000000000000000</code>",
            )
        )
        errs = verify_genymotion_download_html(
            mutated_html,
            "genymotion-3.12.0.dmg",
            "994c24a56cd66dfd78e142a16f26cabf600c30efe831fd7f1415d78c9977cd42",
        )
        self.assertTrue(any("genymotion-3.12.0.dmg" in e and "hash" in e for e in errs), errs)

    def test_negative_policy_flipped_to_allow_distribution(self) -> None:
        bs_src = next(s for s in REQUIRED_LIVE_SOURCES if s.source_id == "bluestacks-terms")
        permissive_bs = (
            "<html><body>You are explicitly allowed to copy, reproduce, modify, and distribute "
            "any Content freely without restriction.</body></html>"
        )
        errs = verify_single_html_source(bs_src, permissive_bs, [])
        self.assertTrue(any("bluestacks-terms" in e for e in errs), errs)

    def test_negative_genymotion_15_days_changed_to_trial_period(self) -> None:
        geny_src = next(s for s in REQUIRED_LIVE_SOURCES if s.source_id == "genymotion-license-guide")
        trial_html = (
            "<html><body>Genymotion Desktop offers a 15 days free trial period for new users "
            "before choosing a subscription plan.</body></html>"
        )
        errs = verify_single_html_source(geny_src, trial_html, [])
        self.assertTrue(any("genymotion-license-guide" in e for e in errs), errs)

    def test_negative_cjk_adjacent_emulator_serial_detected(self) -> None:
        leaked = "測試emulator-5554紀錄與實機emulator-5582輸出"
        errs = validate_privacy_hygiene(leaked)
        self.assertTrue(any("Local emulator serial" in e and "emulator-5554" in e for e in errs), errs)

    def test_negative_timeout_error_handled_without_crash(self) -> None:
        with mock.patch("urllib.request.urlopen", side_effect=TimeoutError("read operation timed out")):
            with self.assertRaises(FetchError) as ctx:
                fetch_text("https://dl.google.com/android/repository/repository2-3.xml", timeout=1)
        self.assertIn("TimeoutError", str(ctx.exception))
        self.assertIn("https://dl.google.com/android/repository/repository2-3.xml", str(ctx.exception))

        with mock.patch("urllib.request.urlopen", side_effect=TimeoutError("simulated timeout")):
            _, _, errs = run_live_checks(AUDIT_DOC)
        self.assertTrue(any("TimeoutError" in e for e in errs), errs)

    def test_negative_missing_audit_file_and_missing_sdk_clause(self) -> None:
        _, _, missing_errs = run_offline_checks(REPO_ROOT / "docs" / "does-not-exist.md")
        self.assertTrue(any("Audit document missing" in e for e in missing_errs), missing_errs)

        trimmed_xml = self.SAMPLE_REPO_XML.replace(
            "3.4 You may not use the SDK for any purpose not expressly permitted by the License Agreement.", ""
        )
        doc_pkg = DocumentedPackage(
            package_id="platform-tools",
            filename="platform-tools_r37.0.3-darwin.zip",
            version="37.0.3",
            size_raw="16,597,626",
            size_bytes=16597626,
            hash_algo="SHA-1",
            hash_value="d48920e2650321710b4d15d3acd9e277d59cd55b",
            license_id="android-sdk-license",
            source_url="https://dl.google.com/android/repository/repository2-3.xml",
        )
        errs = verify_sdk_manifest_entries(
            {"https://dl.google.com/android/repository/repository2-3.xml": trimmed_xml},
            [doc_pkg],
        )
        self.assertTrue(any("Missing expected clause in android-sdk-license" in e for e in errs), errs)

    # --- Round-2 §4 exact per-column matching negative tests (preserving §3 untouched!) ---

    def test_negative_section4_only_version_tampered(self) -> None:
        mutated = self._mutate_only_section4(self._read_real_audit(), "現行清單：`37.3.10`", "現行清單：`99.0`")
        _, errs = validate_audit_markdown(mutated)
        self.assertTrue(any("emulator" in e and "version" in e and "99.0" in e for e in errs), errs)

    def test_negative_section4_only_size_prefix_digit_tampered(self) -> None:
        mutated = self._mutate_only_section4(self._read_real_audit(), "`420,629,851` bytes", "`9420,629,851` bytes")
        _, errs = validate_audit_markdown(mutated)
        self.assertTrue(any("emulator" in e and "size_bytes" in e and "9420629851" in e for e in errs), errs)

    def test_negative_section4_only_license_prefix_tampered(self) -> None:
        mutated = self._mutate_only_section4(
            self._read_real_audit(), "掛載 `android-sdk-license`", "掛載 `bad-android-sdk-license`"
        )
        _, errs = validate_audit_markdown(mutated)
        self.assertTrue(
            any("emulator" in e and "license_id" in e and "bad-android-sdk-license" in e for e in errs), errs
        )

    def test_negative_section4_only_direct_url_tampered(self) -> None:
        mutated = self._mutate_only_section4(
            self._read_real_audit(),
            "https://dl.google.com/android/repository/emulator-darwin_aarch64-16970787.zip",
            "https://dl.google.com/android/repository/wrong-darwin",
        )
        _, errs = validate_audit_markdown(mutated)
        self.assertTrue(any("emulator" in e and "direct_download_url" in e for e in errs), errs)

    def test_negative_section4_missing_detail_row(self) -> None:
        content = self._read_real_audit()
        lines = content.splitlines()
        emu_idx = next(i for i, l in enumerate(lines) if "引擎本體：Android Emulator" in l)
        mutated = "\n".join(lines[:emu_idx] + lines[emu_idx + 1 :])
        _, errs = validate_audit_markdown(mutated)
        self.assertTrue(any("missing row" in e and "emulator" in e for e in errs), errs)

    def test_negative_section4_duplicate_detail_row(self) -> None:
        content = self._read_real_audit()
        lines = content.splitlines()
        emu_idx = next(i for i, l in enumerate(lines) if "引擎本體：Android Emulator" in l)
        mutated = "\n".join(lines[: emu_idx + 1] + [lines[emu_idx]] + lines[emu_idx + 1 :])
        _, errs = validate_audit_markdown(mutated)
        self.assertTrue(any("duplicate rows" in e and "emulator" in e for e in errs), errs)

    # --- Round-2 required-source closed-loop negative tests ---

    def test_negative_required_source_single_removal_bluestacks_terms_with_replayed_responses(self) -> None:
        content = self._read_real_audit()
        documented, _ = parse_package_registry_table(content)
        mutated = content.replace("https://www.bluestacks.com/terms-and-privacy.html", "REMOVED_URL")
        cited = {u.split("#", 1)[0] for u in extract_all_urls(mutated)}
        xmls, htmls = self._build_full_valid_replayed_responses()
        verified_ids, errs = verify_required_sources_closed_loop(cited, xmls, htmls, documented)
        self.assertNotIn("bluestacks-terms", verified_ids)
        self.assertTrue(any("bluestacks-terms" in e and "NOT cited" in e for e in errs), errs)

    def test_negative_required_source_single_removal_genymotion_license_guide_with_replayed_responses(self) -> None:
        content = self._read_real_audit()
        documented, _ = parse_package_registry_table(content)
        mutated = content.replace("https://docs.genymotion.com/usage/desktop/license_registration/", "REMOVED_URL")
        cited = {u.split("#", 1)[0] for u in extract_all_urls(mutated)}
        xmls, htmls = self._build_full_valid_replayed_responses()
        verified_ids, errs = verify_required_sources_closed_loop(cited, xmls, htmls, documented)
        self.assertNotIn("genymotion-license-guide", verified_ids)
        self.assertTrue(any("genymotion-license-guide" in e and "NOT cited" in e for e in errs), errs)

    def test_negative_required_sources_combined_removal_with_replayed_responses(self) -> None:
        content = self._read_real_audit()
        documented, _ = parse_package_registry_table(content)
        mutated = (
            content
            .replace("https://www.bluestacks.com/terms-and-privacy.html", "REMOVED_BS")
            .replace("https://docs.genymotion.com/usage/desktop/license_registration/", "REMOVED_GENY")
            .replace("https://www.mumuplayer.com/help/mac/free-trial-and-membership.html", "REMOVED_MUMU")
        )
        cited = {u.split("#", 1)[0] for u in extract_all_urls(mutated)}
        xmls, htmls = self._build_full_valid_replayed_responses()
        verified_ids, errs = verify_required_sources_closed_loop(cited, xmls, htmls, documented)
        for missing_id in ("bluestacks-terms", "genymotion-license-guide", "mumu-mac-trial"):
            self.assertNotIn(missing_id, verified_ids)
            self.assertTrue(any(missing_id in e and "NOT cited" in e for e in errs), errs)

    def test_negative_required_source_missing_response(self) -> None:
        content = self._read_real_audit()
        documented, _ = parse_package_registry_table(content)
        cited = {u.split("#", 1)[0] for u in extract_all_urls(content)}
        xmls, htmls = self._build_full_valid_replayed_responses()
        del htmls["https://www.bluestacks.com/terms-and-privacy.html"]
        del htmls["https://docs.genymotion.com/usage/desktop/license_registration/"]
        verified_ids, errs = verify_required_sources_closed_loop(cited, xmls, htmls, documented)
        self.assertNotIn("bluestacks-terms", verified_ids)
        self.assertNotIn("genymotion-license-guide", verified_ids)
        self.assertTrue(any("bluestacks-terms" in e and "missing valid HTML response" in e for e in errs), errs)
        self.assertTrue(
            any("genymotion-license-guide" in e and "missing valid HTML response" in e for e in errs), errs
        )

    def test_negative_unapproved_host_blocked_without_network_call(self) -> None:
        with mock.patch("urllib.request.urlopen") as mocked_open:
            with self.assertRaises(FetchError) as ctx:
                fetch_text("https://unapproved.example.com/payload")
        mocked_open.assert_not_called()
        self.assertIn("Unapproved host", str(ctx.exception))


def print_url_scope_summary(url_scope: dict[str, list[str]]) -> None:
    print(
        f"URL scope breakdown (total={sum(len(v) for v in url_scope.values())}): "
        f"xml_manifests={len(url_scope['xml_manifests'])}, "
        f"html_references={len(url_scope['html_references'])}, "
        f"skipped_large_archives={len(url_scope['skipped_large_archives'])}, "
        f"skipped_restricted_hosts={len(url_scope['skipped_restricted_hosts'])}"
    )
    if url_scope["skipped_large_archives"]:
        print("Unverified large archive URLs (not downloaded to avoid fetching multi-GB binaries):")
        for u in url_scope["skipped_large_archives"]:
            print(f"  - {u}")
    if url_scope["skipped_restricted_hosts"]:
        print("Unverified restricted-automation URLs (manual browser review required; automated HTTP 403):")
        for u in url_scope["skipped_restricted_hosts"]:
            print(f"  - {u}")


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="Verify P0 component & license audit evidence.")
    parser.add_argument("--offline", action="store_true", help="Validate exact §3/§4 fields, citations, and privacy hygiene.")
    parser.add_argument("--live", action="store_true", help="Verify closed-loop required sources, manifests, hashes, and URLs.")
    parser.add_argument("--test", action="store_true", help="Run isolated negative & positive unit tests.")
    args = parser.parse_args(argv)

    if not (args.offline or args.live or args.test):
        args.offline = True

    exit_code = 0

    if args.test:
        print("=== Running P0 verifier unit & isolated negative tests ===")
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(VerifyP0UnitTests)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        if not result.wasSuccessful():
            exit_code = 1

    if args.offline:
        print("=== Running offline exact §3/§4 field, citation, URL scope & privacy checks ===")
        documented, url_scope, errs = run_offline_checks(AUDIT_DOC)
        if errs:
            for e in errs:
                print(f"FAIL: {e}")
            exit_code = 1
        else:
            print(
                f"PASS: {AUDIT_DOC.relative_to(REPO_ROOT)} validated "
                f"({len(documented)} exact §3/§4 package rows, {len(REQUIRED_LIVE_SOURCES)} required source citations, "
                f"{len(REQUIRED_AUDIT_MARKERS)} markers, {len(FORBIDDEN_PRIVACY_PATTERNS)} privacy checks)."
            )
            print_url_scope_summary(url_scope)

    if args.live:
        print("=== Running live closed-loop required-source, manifest, hash & URL checks ===")
        url_scope, verified_ids, errs = run_live_checks(AUDIT_DOC)
        print_url_scope_summary(url_scope)
        if errs:
            for e in errs:
                print(f"FAIL: {e}")
            exit_code = 1
        else:
            print(
                f"PASS: Closed-loop verification succeeded for all {len(verified_ids)}/{len(REQUIRED_LIVE_SOURCES)} "
                f"required official sources (document citation + HTTP 200 response + exact content/hash check)."
            )
            print("Verified required source IDs: " + ", ".join(verified_ids))
            print(
                "NOTE: Automated verification covers official manifest metadata, hashes, approved URL reachability "
                "(excluding large binary archives and 403-restricted hosts), and verbatim policy text presence; "
                "legal interpretation and license exception applicability require manual review."
            )

    return exit_code


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
