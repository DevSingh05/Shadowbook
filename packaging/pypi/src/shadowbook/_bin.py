"""Finds the ``shadowbook`` binary that the wheel installed."""

from __future__ import annotations

import os
import shutil
import sys
import sysconfig
from pathlib import Path


def _candidates(exe: str) -> list[Path]:
    paths = [Path(sysconfig.get_path("scripts")) / exe]
    # pip install --user
    if sys.version_info >= (3, 10):
        user_scheme = sysconfig.get_preferred_scheme("user")
    elif os.name == "nt":
        user_scheme = "nt_user"
    elif sys.platform == "darwin" and getattr(sys, "_framework", None):
        user_scheme = "osx_framework_user"
    else:
        user_scheme = "posix_user"
    paths.append(Path(sysconfig.get_path("scripts", scheme=user_scheme)) / exe)
    # pip install --target DIR puts scripts in DIR/bin, next to the package's directory
    paths.append(Path(__file__).resolve().parent.parent / "bin" / exe)
    return paths


def find_shadowbook_bin() -> str:
    """Path of the ``shadowbook`` binary.

    Order: the ``SHADOWBOOK_BIN`` environment variable, the binary installed with this
    package, then ``shadowbook`` on ``PATH`` (for example from ``cargo install shadowbook``).
    """
    override = os.environ.get("SHADOWBOOK_BIN")
    if override:
        if not os.path.isfile(override):
            raise FileNotFoundError(f"SHADOWBOOK_BIN points at {override!r}, which is not a file")
        return override
    exe = "shadowbook" + (sysconfig.get_config_var("EXE") or "")
    for path in _candidates(exe):
        if path.is_file():
            return str(path)
    on_path = shutil.which("shadowbook")
    if on_path:
        return on_path
    raise FileNotFoundError(
        "the shadowbook binary was not found. Wheels carry it for macOS and Linux (glibc) on "
        "x86-64 and ARM64; elsewhere install it with `cargo install shadowbook` and put it on "
        "PATH, or set SHADOWBOOK_BIN to its path."
    )
