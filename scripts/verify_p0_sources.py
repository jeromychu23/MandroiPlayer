#!/usr/bin/env python3
"""Read-only verification harness for P0 component & license audit.

Scope & disclaimer:
  This script verifies only:
    1. Structured package registry & candidate detail rows in docs/p0-component-license-audit.md
       (binding package_id, filename, version, byte size, hash, license_id, and source URL).
    2. Public-repo privacy hygiene (blocking local user paths, private filenames, and emulator
       serials including those adjacent to CJK characters).
    3. Live official Google SDK XML manifests, Genymotion macOS download card binding, reachable
       reference URLs (excluding large binary archives and explicitly noted 403 hosts), and
       presence of cited verbatim policy sentences.

  It does NOT download large binary archives and does NOT constitute legal counsel or automated
  license proof; legal interpretation and license exceptions require manual review.
"""

from __future__ import annotations

import argparse
import pathlib
import re
import socket
import sys
import unittest
import urllib.error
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


class FetchError(RuntimeError):
    """Structured error for HTTP, URL, or timeout failures."""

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
    manifest_revision: str | None = None  # Expected revision string parsed from XML (None for non-XML)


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
        manifest_revision=None,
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
    # Match emulator-<port> even when directly adjacent to CJK characters or punctuation.
    ("Local emulator serial", re.compile(r"(?<![A-Za-z0-9_-])emulator-\d{4,5}(?![A-Za-z0-9_-])")),
)

REQUIRED_AUDIT_MARKERS: tuple[str, ...] = (
    "無完整合格組合",
    "不進入 P1",
    "已證實",
    "明確不符",
    "缺證",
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
    "原型階段實測參考",
    "現行官方 XML 清單",
    "DEFAULT_IMAGE",
    "android-sdk-license",
    "android-sdk-arm-dbt-license",
)

URL_RE = re.compile(r"https?://[^\s<>\"'`\])）】]+")
HASH_FIELD_RE = re.compile(r"^(SHA-1|SHA-256):\s*([0-9a-fA-F]{40}|[0-9a-fA-F]{64})$")


def strip_ns(tag: str) -> str:
    return tag.split("}", 1)[-1]


def strip_ticks(value: str) -> str:
    return value.strip().strip("`").strip()


def normalize_text(text: str) -> str:
    cleaned = re.sub(r"<script.*?</script>|<style.*?</style>|<[^>]+>", " ", text, flags=re.S)
    cleaned = cleaned.replace("\u2019", "'").replace("\u2018", "'").replace("\u201c", '"').replace("\u201d", '"')
    cleaned = cleaned.replace("&rsquo;", "'").replace("&#8217;", "'").replace("&nbsp;", " ")
    return re.sub(r"\s+", " ", cleaned).strip()


def fetch_text(url: str, timeout: int = 20) -> tuple[int, str, str]:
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


def parse_package_registry_table(content: str) -> tuple[list[DocumentedPackage], list[str]]:
    errors: list[str] = []
    packages: list[DocumentedPackage] = []

    sec_match = re.search(r"^##\s+3\.\s+官方封包結構化核對清單.*$", content, flags=re.M)
    if not sec_match:
        return packages, ["Missing structured package registry section (## 3. 官方封包結構化核對清單)"]

    rest = content[sec_match.end() :]
    next_sec = re.search(r"^##\s+\d+\.", rest, flags=re.M)
    section_body = rest[: next_sec.start()] if next_sec else rest

    in_table = False
    for raw_line in section_body.splitlines():
        line = raw_line.strip()
        if not line.startswith("|"):
            if in_table:
                break
            continue
        cells = split_md_row(line)
        if not in_table:
            if len(cells) >= 7 and cells[0] == "封包代號" and cells[1] == "檔名":
                in_table = True
            continue
        if all(set(c.replace(":", "").replace("-", "").strip()) == set() for c in cells):
            continue
        if len(cells) != 7:
            errors.append(f"Structured registry row has {len(cells)} columns, expected 7: {line}")
            continue

        pkg_id = strip_ticks(cells[0])
        filename = strip_ticks(cells[1])
        version = strip_ticks(cells[2])
        size_raw = strip_ticks(cells[3])
        hash_raw = strip_ticks(cells[4])
        license_id = strip_ticks(cells[5])
        source_cell = cells[6]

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

        url_match = URL_RE.search(source_cell)
        if not url_match or not url_match.group(0).startswith("https://"):
            errors.append(f"Package '{pkg_id}' ({filename}) field 'source_url' missing valid https:// link: {source_cell!r}")
            source_url = ""
        else:
            source_url = url_match.group(0)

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

    if not packages:
        errors.append("No package rows parsed from structured package registry table")

    return packages, errors


def validate_documented_packages_against_expected(
    documented: list[DocumentedPackage],
    expected: tuple[ExpectedPackage, ...] = EXPECTED_PACKAGES,
) -> list[str]:
    errors: list[str] = []
    by_id: dict[str, DocumentedPackage] = {}
    for pkg in documented:
        if pkg.package_id in by_id:
            errors.append(f"Duplicate package_id in registry table: {pkg.package_id}")
        by_id[pkg.package_id] = pkg

    expected_ids = {e.package_id for e in expected}
    for extra_id in sorted(set(by_id) - expected_ids):
        errors.append(f"Unexpected package_id in registry table: {extra_id}")

    for exp in expected:
        doc = by_id.get(exp.package_id)
        if doc is None:
            errors.append(f"Missing package '{exp.package_id}' ({exp.filename}) in structured registry table")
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


def validate_candidate_detail_tables(
    content: str,
    documented: list[DocumentedPackage],
) -> list[str]:
    """Ensure detailed Section 4 candidate rows agree row-by-row with Section 3 registry."""
    errors: list[str] = []
    sec4_match = re.search(r"^##\s+4\.\s+候選方案逐元件授權查核表.*$", content, flags=re.M)
    if not sec4_match:
        return ["Missing detailed candidate section (## 4. 候選方案逐元件授權查核表)"]

    rest = content[sec4_match.end() :]
    next_sec = re.search(r"^##\s+5\.", rest, flags=re.M)
    sec4_body = rest[: next_sec.start()] if next_sec else rest
    table_rows = [line.strip() for line in sec4_body.splitlines() if line.strip().startswith("|")]

    for pkg in documented:
        matching_rows = [row for row in table_rows if pkg.filename in row]
        if not matching_rows:
            errors.append(
                f"Detail table row missing for package '{pkg.package_id}' ({pkg.filename}) in Section 4"
            )
            continue
        row = matching_rows[0]
        if pkg.hash_value not in row.lower():
            errors.append(
                f"Detail row for package '{pkg.package_id}' ({pkg.filename}) field 'hash' mismatch: "
                f"expected {pkg.hash_value} in same row"
            )
        if pkg.size_bytes is not None:
            formatted_size = f"{pkg.size_bytes:,}"
            if formatted_size not in row and str(pkg.size_bytes) not in row:
                errors.append(
                    f"Detail row for package '{pkg.package_id}' ({pkg.filename}) field 'size_bytes' mismatch: "
                    f"expected {formatted_size} in same row"
                )
        if pkg.license_id != "genymotion-terms" and pkg.license_id not in row:
            errors.append(
                f"Detail row for package '{pkg.package_id}' ({pkg.filename}) field 'license_id' mismatch: "
                f"expected {pkg.license_id} in same row"
            )
        if pkg.source_url not in row:
            errors.append(
                f"Detail row for package '{pkg.package_id}' ({pkg.filename}) field 'source_url' mismatch: "
                f"expected {pkg.source_url} in same row"
            )

    return errors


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


def verify_policy_page_clauses(html_cache: dict[str, str]) -> list[str]:
    """Verify exact contextual policy sentences (not loose keyword hits)."""
    errors: list[str] = []

    for gms_url in ("https://www.android.com/intl/en_ie/gms/", "https://www.android.com/gms/"):
        if gms_url in html_cache:
            gms_text = normalize_text(html_cache[gms_url]).lower()
            if "gms is not part of aosp" not in gms_text or "gms is only available through a licen" not in gms_text:
                errors.append(f"Android GMS page ({gms_url}) missing exact AOSP/license requirement sentence")

    bs_url = "https://www.bluestacks.com/terms-and-privacy.html"
    if bs_url in html_cache:
        bs_text = normalize_text(html_cache[bs_url]).lower()
        required_prohibition = (
            "you won't use, copy, reproduce, modify, translate, publish, broadcast, transmit, distribute"
        )
        required_exception = "without the prior consent of the owner of that content"
        if required_prohibition not in bs_text:
            errors.append("BlueStacks Terms missing exact copy/distribution prohibition context")
        if required_exception not in bs_text:
            errors.append("BlueStacks Terms missing expected prior-consent exception context")

    bs_desktop_url = "https://support.bluestacks.com/hc/en-us/articles/50334359047949-BlueStacks-Desktop-on-Mac"
    if bs_desktop_url in html_cache:
        bs_desk_text = normalize_text(html_cache[bs_desktop_url]).lower()
        if "adb (android debug bridge) is disabled by default" not in bs_desk_text:
            errors.append("BlueStacks Desktop support page missing expected ADB configuration statement")

    geny_install_url = "https://docs.genymotion.com/quickstart/desktop_install/"
    if geny_install_url in html_cache:
        geny_install_text = normalize_text(html_cache[geny_install_url]).lower()
        if "at first start, genymotion desktop will require you to log in" not in geny_install_text:
            errors.append("Genymotion Quickstart missing exact first-start login requirement sentence")

    geny_lic_url = "https://docs.genymotion.com/usage/desktop/license_registration/"
    if geny_lic_url in html_cache:
        geny_lic_text = normalize_text(html_cache[geny_lic_url]).lower()
        if "if you are off-line, you need to connect it to the internet after 15 days" not in geny_lic_text:
            errors.append("Genymotion License Guide missing exact 15-day offline re-verification sentence")

    geny_gapps_url = "https://docs.genymotion.com/features/opengapps/"
    if geny_gapps_url in html_cache:
        geny_gapps_text = normalize_text(html_cache[geny_gapps_url]).lower()
        if (
            "for intellectual property reasons, google apps" not in geny_gapps_text
            or "google play services are not included in genymotion virtual devices by default" not in geny_gapps_text
        ):
            errors.append("Genymotion OpenGApps doc missing exact IP exclusion sentence")

    mumu_terms_url = "https://www.mumuplayer.com/terms-of-use.html"
    if mumu_terms_url in html_cache:
        mumu_text = normalize_text(html_cache[mumu_terms_url]).lower()
        if "adapt, modify, translate, arrange, distribute, create derivative works, reverse engineer" not in mumu_text:
            errors.append("MuMuPlayer Terms missing exact distribution/modification restriction sentence")

    return errors


def run_offline_checks(audit_path: pathlib.Path) -> tuple[list[DocumentedPackage], dict[str, list[str]], list[str]]:
    if not audit_path.is_file():
        return [], {}, [f"Audit document missing: {audit_path}"]
    content = audit_path.read_text(encoding="utf-8")
    documented, errors = validate_audit_markdown(content)
    url_scope = classify_document_urls(extract_all_urls(content))
    return documented, url_scope, errors


def run_live_checks(audit_path: pathlib.Path) -> tuple[dict[str, list[str]], list[str]]:
    documented, url_scope, offline_errs = run_offline_checks(audit_path)
    if offline_errs:
        return url_scope, [f"Pre-live offline check failed: {e}" for e in offline_errs]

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

    errors.extend(verify_sdk_manifest_entries(xml_by_url, documented))

    # Deduplicate fragment URLs when fetching HTML while preserving base URL keys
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

    geny_doc = next((p for p in documented if p.package_id == "genymotion-desktop-macos"), None)
    if geny_doc is not None and geny_doc.source_url in html_cache:
        errors.extend(
            verify_genymotion_download_html(
                html_cache[geny_doc.source_url],
                geny_doc.filename,
                geny_doc.hash_value,
            )
        )

    errors.extend(verify_policy_page_clauses(html_cache))
    return url_scope, errors


class VerifyP0UnitTests(unittest.TestCase):
    SAMPLE_XML = """<?xml version="1.0" encoding="UTF-8"?>
<sdk:repository xmlns:sdk="http://schemas.android.com/repository/android/common/02">
  <license id="android-sdk-license">
    3.1 Subject to the terms of the License Agreement, Google grants you a limited license solely to develop applications for compatible implementations of Android.
    3.4 You may not use the SDK for any purpose not expressly permitted by the License Agreement. Except to the extent required by applicable third party licenses, you may not copy (except for backup purposes), modify, adapt, redistribute.
    3.5 Use, reproduction and distribution of components of the SDK licensed under an open source software license are governed solely by that license.
  </license>
  <remotePackage path="platform-tools">
    <revision><major>37</major><minor>0</minor><micro>3</micro></revision>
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
"""

    def _read_real_audit(self) -> str:
        return AUDIT_DOC.read_text(encoding="utf-8")

    # --- Positive baseline tests ---

    def test_positive_real_audit_markdown_passes(self) -> None:
        _, errs = validate_audit_markdown(self._read_real_audit())
        self.assertEqual(errs, [])

    def test_positive_url_classification_accounts_for_100_percent_of_urls(self) -> None:
        all_urls = extract_all_urls(self._read_real_audit())
        scope = classify_document_urls(all_urls)
        classified_count = sum(len(v) for v in scope.values())
        self.assertEqual(classified_count, len(all_urls))
        self.assertGreaterEqual(len(scope["skipped_large_archives"]), 7)
        self.assertIn("https://www.ldplayer.net/", scope["skipped_restricted_hosts"])

    def test_positive_valid_manifest_and_genymotion_card_pass(self) -> None:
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
            {"https://dl.google.com/android/repository/repository2-3.xml": self.SAMPLE_XML},
            [doc_pkg],
        )
        self.assertEqual(errs, [])
        geny_errs = verify_genymotion_download_html(
            self.SAMPLE_GENY_HTML,
            "genymotion-3.12.0.dmg",
            "994c24a56cd66dfd78e142a16f26cabf600c30efe831fd7f1415d78c9977cd42",
        )
        self.assertEqual(geny_errs, [])

    # --- Isolated negative regression tests ---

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
        permissive_bs = (
            "<html><body>You are explicitly allowed to copy, reproduce, modify, and distribute "
            "any Content freely without restriction.</body></html>"
        )
        errs = verify_policy_page_clauses({"https://www.bluestacks.com/terms-and-privacy.html": permissive_bs})
        self.assertTrue(any("BlueStacks Terms" in e for e in errs), errs)

    def test_negative_genymotion_15_days_changed_to_trial_period(self) -> None:
        trial_html = (
            "<html><body>Genymotion Desktop offers a 15 days free trial period for new users "
            "before choosing a subscription plan.</body></html>"
        )
        errs = verify_policy_page_clauses(
            {"https://docs.genymotion.com/usage/desktop/license_registration/": trial_html}
        )
        self.assertTrue(any("15-day offline re-verification" in e for e in errs), errs)

    def test_negative_cjk_adjacent_emulator_serial_detected(self) -> None:
        leaked = "測試emulator-5554紀錄與實機emulator-5582輸出"
        errs = validate_privacy_hygiene(leaked)
        self.assertTrue(any("Local emulator serial" in e and "emulator-5554" in e for e in errs), errs)

    def test_negative_timeout_error_handled_without_crash(self) -> None:
        with mock.patch("urllib.request.urlopen", side_effect=TimeoutError("read operation timed out")):
            with self.assertRaises(FetchError) as ctx:
                fetch_text("https://example.invalid/manifest.xml", timeout=1)
        self.assertIn("TimeoutError", str(ctx.exception))
        self.assertIn("https://example.invalid/manifest.xml", str(ctx.exception))

        # Verify run_live_checks catches FetchError and returns non-empty error list (non-zero CLI exit)
        with mock.patch("urllib.request.urlopen", side_effect=TimeoutError("simulated timeout")):
            _, errs = run_live_checks(AUDIT_DOC)
        self.assertTrue(any("TimeoutError" in e for e in errs), errs)

    def test_negative_missing_audit_file_and_missing_sdk_clause(self) -> None:
        _, _, missing_errs = run_offline_checks(REPO_ROOT / "docs" / "does-not-exist.md")
        self.assertTrue(any("Audit document missing" in e for e in missing_errs), missing_errs)

        trimmed_xml = self.SAMPLE_XML.replace(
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
    parser.add_argument("--offline", action="store_true", help="Validate structured rows, markers, and privacy hygiene.")
    parser.add_argument("--live", action="store_true", help="Verify live manifests, bound hashes, clauses, and URLs.")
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
        print("=== Running offline structured package, URL scope & privacy checks ===")
        documented, url_scope, errs = run_offline_checks(AUDIT_DOC)
        if errs:
            for e in errs:
                print(f"FAIL: {e}")
            exit_code = 1
        else:
            print(
                f"PASS: {AUDIT_DOC.relative_to(REPO_ROOT)} validated "
                f"({len(documented)} bound package rows, {len(REQUIRED_AUDIT_MARKERS)} markers, "
                f"{len(FORBIDDEN_PRIVACY_PATTERNS)} privacy checks)."
            )
            print_url_scope_summary(url_scope)

    if args.live:
        print("=== Running live official manifest, bound hash, clause & URL checks ===")
        url_scope, errs = run_live_checks(AUDIT_DOC)
        print_url_scope_summary(url_scope)
        if errs:
            for e in errs:
                print(f"FAIL: {e}")
            exit_code = 1
        else:
            print(
                "PASS: Live manifest metadata, Genymotion macOS card SHA-256, cited verbatim policy "
                "sentences, and reachable public reference URLs verified."
            )
            print(
                "NOTE: Automated verification covers official manifest metadata, hashes, URL reachability "
                "(excluding large binary archives and 403-restricted hosts), and verbatim policy text presence; "
                "legal interpretation and license exception applicability require manual review."
            )

    return exit_code


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
