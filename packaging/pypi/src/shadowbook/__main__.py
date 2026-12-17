"""``python -m shadowbook ...`` runs the bundled binary with the same arguments."""

from __future__ import annotations

import os
import subprocess
import sys

from ._bin import find_shadowbook_bin


def main() -> None:
    binary = find_shadowbook_bin()
    argv = [binary, *sys.argv[1:]]
    if os.name == "posix":
        os.execv(binary, argv)
    sys.exit(subprocess.call(argv))


if __name__ == "__main__":
    main()
