"""Edit test drafts using environment variables.
FAKE_TO / FAKE_BCC / FAKE_SUBJECT / FAKE_SECURITY replace the corresponding headers. FAKE_BODY prepends body text."""
import os, sys
path = sys.argv[1]
head, _, body = open(path).read().partition("\n\n")
lines = []
for line in head.split("\n"):
    key = line.split(":", 1)[0].lower()
    for h in ("to", "bcc", "subject", "security", "send-at"):
        if key == h and os.environ.get("FAKE_" + h.upper()):
            line = f"{line.split(':', 1)[0]}: {os.environ['FAKE_' + h.upper()]}"
    lines.append(line)
open(path, "w").write("\n".join(lines) + "\n\n" + os.environ.get("FAKE_BODY", "") + body)
