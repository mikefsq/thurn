"""Paths shared by the standalone end-to-end scenarios."""
import os
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CLI = Path(os.environ.get("THURN_TEST_CLI") or ROOT / "target/debug/thurn-cli").resolve()
CACHE = Path(os.environ.get("THURN_TESTSERVER_DIR") or Path.home() / ".cache/thurn-testserver").resolve()

# Isolated account tests use a password command without a desktop keyring.
PASSWORD_COMMAND = "cmd.exe /d /c echo %THURN_TEST_PASSWORD%" if os.name == "nt" else "printenv THURN_TEST_PASSWORD"
