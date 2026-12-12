#!/usr/bin/env python3
"""Compose release notes from channel-specific evergreen text and one changelog entry."""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path
from urllib.parse import quote


CHANGELOG_MARKER = "<!-- RELEASE_CHANGELOG -->"
DOWNLOADS_MARKER = "<!-- RELEASE_DOWNLOADS -->"
# The mainline release base; forks override this with --repository so the
# generated download and support links point at their own Releases page.
DEFAULT_REPOSITORY = "AnalyseDeCircuit/oxideterm"


def normalize_leading_summary(section: str) -> str:
    """Join soft-wrapped lines in the opening prose paragraph."""
    lines = section.splitlines()
    if not lines:
        return section

    paragraph_end = next(
        (index for index, line in enumerate(lines) if not line.strip()),
        len(lines),
    )
    paragraph = lines[:paragraph_end]
    if not paragraph:
        return section

    # Preserve Markdown blocks when a channel intentionally starts with one.
    if any(
        re.match(r"^(?:#{1,6}\s|[-*+]\s|>\s?|```|~~~|\d+[.)]\s|\||<)", line.lstrip())
        for line in paragraph
    ):
        return section

    summary = " ".join(line.strip() for line in paragraph)
    remainder = lines[paragraph_end:]
    return "\n".join([summary, *remainder])


def release_asset_url(
    tag: str, filename: str, repository: str = DEFAULT_REPOSITORY
) -> str:
    """Build a URL for an asset attached to the release being composed."""
    return (
        f"https://github.com/{repository}/releases/download"
        f"/{quote(tag, safe='')}/{quote(filename, safe='')}"
    )


def portable_download_table(version: str, tag: str, repository: str) -> str:
    """Render the Windows x64 portable archive and checksum for this fork."""
    filename = f"OxideTerm_{version}_windows_x64_portable.zip"
    checksums = "sha256sums.txt"
    return "\n".join(
        [
            "## 📥 Download for your system",
            "",
            "| Operating system | Download |",
            "|---|---|",
            f"| **Windows x64** | "
            f"[Portable (.zip)]({release_asset_url(tag, filename, repository)}) · "
            f"[`sha256sums.txt`]({release_asset_url(tag, checksums, repository)}) |",
            "",
            "This release provides only the Windows x64 portable archive. Extract the "
            "archive and run the bundled `oxideterm-native.exe`. Automatic updates are "
            "not included.",
        ]
    )


def stable_download_table(
    version: str, tag: str, repository: str = DEFAULT_REPOSITORY
) -> str:
    """Render the recommended installer matrix, including Windows portable archives."""
    filenames = {
        "windows_x64": f"OxideTerm_{version}_windows_x64-setup.exe",
        "windows_x64_portable": f"OxideTerm_{version}_windows_x64_portable.zip",
        "windows_arm64": f"OxideTerm_{version}_windows_arm64-setup.exe",
        "windows_arm64_portable": f"OxideTerm_{version}_windows_arm64_portable.zip",
        "macos_x64": f"OxideTerm_{version}_macos_x64.dmg",
        "macos_arm64": f"OxideTerm_{version}_macos_arm64.dmg",
        "linux_x64_appimage": f"OxideTerm_{version}_linux_x64.AppImage",
        "linux_x64_deb": f"OxideTerm_{version}_linux_x64.deb",
        "linux_x64_rpm": f"OxideTerm_{version}_linux_x64.rpm",
        "linux_arm64_appimage": f"OxideTerm_{version}_linux_arm64.AppImage",
        "linux_arm64_deb": f"OxideTerm_{version}_linux_arm64.deb",
        "linux_arm64_rpm": f"OxideTerm_{version}_linux_arm64.rpm",
        "linux_loong64_deb": f"OxideTerm_{version}_linux_loong64.deb",
        "linux_loong64_rpm": f"OxideTerm_{version}_linux_loong64.rpm",
        "linux_loong64_portable": f"OxideTerm_{version}_linux_loong64_portable.tar.gz",
        "linux_riscv64_deb": f"OxideTerm_{version}_linux_riscv64.deb",
        "linux_riscv64_rpm": f"OxideTerm_{version}_linux_riscv64.rpm",
        "linux_riscv64_portable": f"OxideTerm_{version}_linux_riscv64_portable.tar.gz",
    }

    def link(label: str, key: str) -> str:
        return f"[{label}]({release_asset_url(tag, filenames[key], repository)})"

    return "\n".join(
        [
            "## 📥 Download for your system",
            "",
            "| Operating system | x64 | ARM64 |",
            "|---|---|---|",
            f"| **Windows** | {link('Setup (.exe)', 'windows_x64')} · {link('Portable (.zip)', 'windows_x64_portable')} | {link('Setup (.exe)', 'windows_arm64')} · {link('Portable (.zip)', 'windows_arm64_portable')} |",
            f"| **macOS** | {link('DMG (Intel)', 'macos_x64')} | {link('DMG (Apple Silicon)', 'macos_arm64')} |",
            f"| **Linux** | {link('AppImage', 'linux_x64_appimage')} · {link('DEB', 'linux_x64_deb')} · {link('RPM', 'linux_x64_rpm')} | {link('AppImage', 'linux_arm64_appimage')} · {link('DEB', 'linux_arm64_deb')} · {link('RPM', 'linux_arm64_rpm')} |",
            "",
            "| Linux (Additional Architectures) | Packages |",
            "|---|---|",
            f"| **LoongArch64 (New World)** | {link('DEB', 'linux_loong64_deb')} · {link('RPM', 'linux_loong64_rpm')} · {link('Portable (.tar.gz)', 'linux_loong64_portable')} |",
            f"| **RISC-V 64** | {link('DEB', 'linux_riscv64_deb')} · {link('RPM', 'linux_riscv64_rpm')} · {link('Portable (.tar.gz)', 'linux_riscv64_portable')} |",
            "",
            "Additional portable archives, signatures, and `sha256sums.txt` remain available in the release assets below.",
        ]
    )


def extract_version_section(
    changelog: str, version: str, *, include_heading: bool = True
) -> str:
    """Return one version entry, optionally retaining its extraction heading."""
    pattern = re.compile(
        rf"^## {re.escape(version)}\n(?P<section>.*?)(?=^## |\Z)",
        re.MULTILINE | re.DOTALL,
    )
    match = pattern.search(changelog)
    if match is None:
        raise ValueError(f"no changelog section found for {version}")
    section = normalize_leading_summary(match.group("section").strip())
    if include_heading:
        return f"## {version}\n\n{section}"
    return section


def compose_notes(
    version: str,
    tag: str,
    base_path: Path,
    changelog_path: Path,
    repository: str = DEFAULT_REPOSITORY,
    portable_only: bool = False,
) -> str:
    base = base_path.read_text(encoding="utf-8")
    if CHANGELOG_MARKER not in base:
        raise ValueError(f"{base_path} is missing {CHANGELOG_MARKER}")

    changelog = changelog_path.read_text(encoding="utf-8")
    # Stable releases already show the version in GitHub's release title, so their
    # body omits the version heading while other channels keep it.
    is_stable_release = DOWNLOADS_MARKER in base
    section = extract_version_section(
        changelog, version, include_heading=not is_stable_release
    )
    language_blocks = re.split(r"^### (中文|English)\n", section, flags=re.MULTILINE)
    bilingual = len(language_blocks) == 5 and set(language_blocks[1::2]) == {
        "中文", "English"
    }
    if bilingual:
        blocks = dict(zip(language_blocks[1::2], language_blocks[2::2]))
        section = language_blocks[0] + "\n\n".join(
            f"### {language}\n\n{blocks[language].strip()}"
            for language in ("中文", "English")
        )
    notes = base.replace(CHANGELOG_MARKER, section)
    if DOWNLOADS_MARKER in notes:
        if portable_only:
            notes = notes.replace(
                DOWNLOADS_MARKER, portable_download_table(version, tag, repository)
            )
        else:
            notes = notes.replace(
                DOWNLOADS_MARKER, stable_download_table(version, tag, repository)
            )
    if bilingual:
        notes = "[中文](#中文) | [English](#english)\n\n" + notes
    return notes.rstrip() + "\n"


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--version", required=True)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--base", required=True, type=Path)
    parser.add_argument("--changelog", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument(
        "--repository",
        default=DEFAULT_REPOSITORY,
        help="owner/name whose Releases page the download links target",
    )
    parser.add_argument(
        "--portable-only",
        action="store_true",
        help="render only the Windows x64 portable archive instead of the full matrix",
    )
    args = parser.parse_args()

    try:
        notes = compose_notes(
            args.version,
            args.tag,
            args.base,
            args.changelog,
            repository=args.repository,
            portable_only=args.portable_only,
        )
    except Exception as error:
        print(f"failed to compose release notes: {error}", file=sys.stderr)
        return 1

    args.output.write_text(notes, encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
