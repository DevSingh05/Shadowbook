#!/usr/bin/env python3
"""Builds the PyPI wheels from the release binaries. Run through tools/pypi.sh.

One wheel per target, each holding that target's `shadowbook` binary (installed into the
environment's bin directory, like ruff and uv), the Python package in src/shadowbook, and
the BTC and ETH recordings with the captured /info responses a replay needs.

The platform tag comes from the binary itself: the minimum macOS version in its Mach-O
header, or the newest glibc symbol version an ELF binary asks for (manylinux_2_X). Output
is reproducible: the same inputs give byte-identical wheels.

Standard library only; needs Python 3.9+.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import re
import struct
import sys
import zipfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
NAME = "shadowbook"
TARGETS = [
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
]
RECORDINGS = ["BTC.all.jsonl", "ETH.all.jsonl"]
SUMMARY = "A paper exchange that answers like Hyperliquid: the binary, a one-line test server and a pytest fixture"
REPO_URL = "https://github.com/DevSingh05/Shadowbook"
ZIP_TIME = (2026, 1, 1, 0, 0, 0)  # fixed, so wheels are reproducible


def macos_min_version(data: bytes) -> tuple[int, int]:
    """Minimum macOS version of a thin 64-bit Mach-O file."""
    magic, _cpu, _sub, _type, ncmds = struct.unpack_from("<IiiII", data, 0)
    if magic != 0xFEEDFACF:
        raise ValueError("not a thin 64-bit little-endian Mach-O file")
    offset = 32
    for _ in range(ncmds):
        cmd, size = struct.unpack_from("<II", data, offset)
        if cmd == 0x32:  # LC_BUILD_VERSION: platform, minos
            platform, minos = struct.unpack_from("<II", data, offset + 8)
            if platform == 1:
                return minos >> 16, (minos >> 8) & 0xFF
        elif cmd == 0x24:  # LC_VERSION_MIN_MACOSX: version
            (version,) = struct.unpack_from("<I", data, offset + 8)
            return version >> 16, (version >> 8) & 0xFF
        offset += size
    raise ValueError("no minimum macOS version in the Mach-O header")


def glibc_needed(data: bytes) -> tuple[int, int]:
    """Newest GLIBC_x.y symbol version named in an ELF file."""
    if data[:4] != b"\x7fELF":
        raise ValueError("not an ELF file")
    versions = {(int(a), int(b)) for a, b in re.findall(rb"GLIBC_(\d+)\.(\d+)(?:\.\d+)?\x00", data)}
    if not versions:
        raise ValueError("no GLIBC symbol versions found (a static or musl binary?)")
    return max(versions)


def platform_tag(target: str, data: bytes) -> str:
    arch, _, rest = target.partition("-")
    if rest == "apple-darwin":
        major, minor = macos_min_version(data)
        if arch == "aarch64":
            major, minor = max((major, minor), (11, 0))
        if major >= 11:
            minor = 0  # pip matches macOS 11+ tags by major version
        return f"macosx_{major}_{minor}_{'arm64' if arch == 'aarch64' else 'x86_64'}"
    if rest == "unknown-linux-gnu":
        major, minor = glibc_needed(data)
        return f"manylinux_{major}_{minor}_{arch}"
    raise ValueError(f"no wheel platform for target {target}")


def metadata(version: str, readme: str) -> str:
    fields = [
        ("Metadata-Version", "2.4"),
        ("Name", NAME),
        ("Version", version),
        ("Summary", SUMMARY),
        ("Author", "Dev Pratap Singh"),
        ("License-Expression", "MIT"),
        ("License-File", "LICENSE"),
        ("Keywords", "hyperliquid,paper-trading,trading-bot,pytest,exchange-simulator,backtesting"),
        ("Project-URL", f"Homepage, {REPO_URL}"),
        ("Project-URL", f"Repository, {REPO_URL}"),
        ("Project-URL", f"Documentation, {REPO_URL}/blob/main/docs/quickstart/pytest.md"),
        ("Project-URL", f"Changelog, {REPO_URL}/blob/main/CHANGELOG.md"),
        ("Project-URL", f"Issues, {REPO_URL}/issues"),
        ("Classifier", "Development Status :: 4 - Beta"),
        ("Classifier", "Framework :: Pytest"),
        ("Classifier", "Intended Audience :: Developers"),
        ("Classifier", "Intended Audience :: Financial and Insurance Industry"),
        ("Classifier", "Operating System :: MacOS"),
        ("Classifier", "Operating System :: POSIX :: Linux"),
        ("Classifier", "Programming Language :: Python :: 3"),
        ("Classifier", "Programming Language :: Rust"),
        ("Classifier", "Topic :: Office/Business :: Financial :: Investment"),
        ("Classifier", "Topic :: Software Development :: Testing"),
        ("Requires-Python", ">=3.9"),
        ("Provides-Extra", "hyperliquid"),
        ("Requires-Dist", 'hyperliquid-python-sdk; extra == "hyperliquid"'),
        ("Provides-Extra", "pytest"),
        ("Requires-Dist", 'pytest>=7; extra == "pytest"'),
        ("Description-Content-Type", "text/markdown"),
    ]
    return "".join(f"{k}: {v}\n" for k, v in fields) + "\n" + readme


def build_wheel(version: str, target: str, binary: Path, out: Path) -> Path:
    data = binary.read_bytes()
    tag = f"py3-none-{platform_tag(target, data)}"
    dist_info = f"{NAME}-{version}.dist-info"
    # (path in the wheel, bytes, executable)
    files: list[tuple[str, bytes, bool]] = []

    package = HERE / "src" / "shadowbook"
    for path in sorted(package.rglob("*")):
        if path.is_file() and "__pycache__" not in path.parts and path.suffix != ".pyc":
            files.append((f"shadowbook/{path.relative_to(package).as_posix()}", path.read_bytes(), False))
    files.append(("shadowbook/_version.py", f'__version__ = "{version}"\n'.encode(), False))
    for name in RECORDINGS:
        files.append((f"shadowbook/recordings/ws/{name}", (REPO / "fixtures/ws" / name).read_bytes(), False))
    for path in sorted((REPO / "fixtures/info").iterdir()):
        if path.is_file():
            files.append((f"shadowbook/recordings/info/{path.name}", path.read_bytes(), False))

    files.append((f"{NAME}-{version}.data/scripts/shadowbook", data, True))

    files.append((f"{dist_info}/METADATA", metadata(version, (HERE / "README.md").read_text()).encode(), False))
    wheel = f"Wheel-Version: 1.0\nGenerator: shadowbook make_wheels.py\nRoot-Is-Purelib: false\nTag: {tag}\n"
    files.append((f"{dist_info}/WHEEL", wheel.encode(), False))
    files.append((f"{dist_info}/entry_points.txt", b"[pytest11]\nshadowbook = shadowbook.pytest_plugin\n", False))
    files.append((f"{dist_info}/licenses/LICENSE", (REPO / "LICENSE").read_bytes(), False))

    record = []
    for name, content, _ in files:
        digest = base64.urlsafe_b64encode(hashlib.sha256(content).digest()).rstrip(b"=").decode()
        record.append(f"{name},sha256={digest},{len(content)}\n")
    record.append(f"{dist_info}/RECORD,,\n")
    files.append((f"{dist_info}/RECORD", "".join(record).encode(), False))

    path = out / f"{NAME}-{version}-{tag}.whl"
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as z:
        for name, content, executable in files:
            entry = zipfile.ZipInfo(name, ZIP_TIME)
            entry.compress_type = zipfile.ZIP_DEFLATED
            entry.create_system = 3  # Unix, so the mode below is honoured
            entry.external_attr = (0o100755 if executable else 0o100644) << 16
            z.writestr(entry, content)
    return path


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("version", help="package version, e.g. 0.1.0 (0.1.0.post1 for a Python-only fix)")
    parser.add_argument("dist", type=Path, help="directory holding shadowbook-<target> release binaries")
    parser.add_argument("out", type=Path, nargs="?", default=Path("dist"))
    parser.add_argument("--allow-missing", action="store_true", help="build only the targets present")
    args = parser.parse_args()
    if not re.fullmatch(r"\d+\.\d+\.\d+((a|b|rc)\d+)?(\.post\d+)?(\.dev\d+)?", args.version):
        parser.error(f"{args.version!r} is not a PEP 440 version this script accepts")
    built = 0
    for target in TARGETS:
        binary = args.dist / f"shadowbook-{target}"
        if not binary.is_file():
            if args.allow_missing:
                continue
            print(f"missing {binary}", file=sys.stderr)
            return 1
        args.out.mkdir(parents=True, exist_ok=True)
        wheel = build_wheel(args.version, target, binary, args.out)
        sha = hashlib.sha256(wheel.read_bytes()).hexdigest()
        print(f"{wheel.resolve()}\n  sha256 {sha}  {wheel.stat().st_size} bytes")
        built += 1
    if built == 0:
        print(f"no binaries in {args.dist}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
