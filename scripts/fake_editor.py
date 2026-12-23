"""Edit test drafts using environment variables.
FAKE_TO / FAKE_BCC / FAKE_SUBJECT / FAKE_SECURITY / FAKE_SEND_AT replace the corresponding headers. FAKE_BODY prepends body text."""
import os, sys
path = sys.argv[1]
head, _, body = open(path).read().partition("\n\n")
lines = []
for line in head.split("\n"):
    key = line.split(":", 1)[0].lower()
    for h in ("to", "bcc", "subject", "security", "send-at"):
        name = "FAKE_" + h.upper().replace("-", "_")
        if key == h and os.environ.get(name):
            line = f"{line.split(':', 1)[0]}: {os.environ[name]}"
    lines.append(line)
open(path, "w").write("\n".join(lines) + "\n\n" + os.environ.get("FAKE_BODY", "") + body)
