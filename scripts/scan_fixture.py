"""Run attachment checks with a local scanner fixture, independent of host filters."""
import os
import shutil
from pathlib import Path
import subprocess
import tempfile


def install_scanner(directory):
    tools = Path(directory)
    scanner = tools / "clamscan"
    # PATH hold only this fixture, so grep need full path. macOS has no /bin/grep.
    grep = shutil.which("grep")
    scanner.write_text(f"""#!/bin/sh
while IFS= read -r file; do
    if {grep} -q 'EICAR-TEST' "$file"; then
        printf '%s: Test-Signature FOUND\\n' "$file"
    else
        printf '%s: OK\\n' "$file"
    fi
done
""")
    scanner.chmod(0o755)


def scan_message(cli, home, msgid):
    with tempfile.TemporaryDirectory() as tools:
        install_scanner(tools)
        subprocess.run([cli, "check", "--message", msgid], check=True, capture_output=True,
                       env=dict(os.environ, THURN_HOME=home, PATH=tools,
                                THURN_CLAMD_CONFIG=str(Path(tools) / "missing-clamd.conf")), timeout=120)
