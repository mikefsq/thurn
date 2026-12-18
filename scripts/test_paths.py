"""Binary and profile paths. Shared scenario helpers live in e2e_lib.py."""
import os
from pathlib import Path
from fixture import ROOT, require

CLI = require(Path(os.environ.get("THURN_TEST_CLI", ROOT / "target/debug/thurn-cli")).resolve(), "production", version=True)
CACHE = Path(os.environ.get("THURN_TESTSERVER_DIR") or Path.home() / ".cache/thurn-testserver").resolve()

# Isolated account tests use a password command without a desktop keyring.
PASSWORD_COMMAND = "cmd.exe /d /c echo %THURN_TEST_PASSWORD%" if os.name == "nt" else "printenv THURN_TEST_PASSWORD"
