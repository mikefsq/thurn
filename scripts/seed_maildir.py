"""Write synthetic messages directly to a Maildir++ tree.
usage: seed_maildir.py MAILDIR_ROOT COUNT [ATTACH_KB]
ATTACH_KB: give every third message a base64 attachment of about that size."""
import os, random, sys, time

root, n = sys.argv[1], int(sys.argv[2])
attach_kb = int(sys.argv[3]) if len(sys.argv) > 3 else 0
rng = random.Random(42)
folders = ["", ".lists.proofs", ".lists.layouts", ".Studio", ".Sent", ".Trash"]
for f in folders:
    for sub in ("cur", "new", "tmp"):
        os.makedirs(os.path.join(root, f, sub), exist_ok=True)

words = ("studio board meeting quarterly report invoice print plan budget wire "
         "transfer proofs artwork database update press layout checklist").split()
t0 = time.time() - 400 * 86400

def write(folder, i, ts, msg, seen):
    name = f"{int(ts)}.M{i}P1.seed" + (":2,S" if seen else "")
    path = os.path.join(root, folder, "cur" if seen else "new", name)
    with open(path, "wb") as fh:
        fh.write(msg.encode())
    os.utime(path, (ts, ts))  # Dovecot derives the IMAP receipt date from mtime.

for i in range(n):
    ts = t0 + i * (400 * 86400 / n)
    date = time.strftime("%a, %d %b %Y %H:%M:%S +0000", time.gmtime(ts))
    subj = " ".join(rng.sample(words, 4)) + f" #{i}"
    body = " ".join(rng.choices(words, k=80)) + f"\r\nunique-token-{i}\r\n"
    msg = (f"From: Sender {i % 37} <s{i % 37}@example.com>\r\nTo: test@example.com\r\n"
           f"Subject: {subj}\r\nDate: {date}\r\nMessage-ID: <m{i}@example.com>\r\n\r\n{body}")
    if attach_kb and i % 3 == 0:
        import base64
        blob = base64.encodebytes(rng.randbytes(attach_kb * 768)).decode().replace("\n", "\r\n")
        head, text = msg.split("\r\n\r\n", 1)
        msg = (f"{head}\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=BB\r\n\r\n"
               f"--BB\r\nContent-Type: text/plain\r\n\r\n{text}\r\n--BB\r\nContent-Type: application/pdf\r\n"
               f"Content-Disposition: attachment; filename=\"r{i}.pdf\"\r\nContent-Transfer-Encoding: base64\r\n\r\n"
               f"{blob}--BB--\r\n")
    folder = "" if i % 5 else rng.choice(folders[1:])
    write(folder, i, ts, msg, seen=i < n - 50)

invite = ("From: Alice <alice@example.com>\r\nTo: test@example.com\r\nSubject: Fieldwork Studio Board Meeting\r\n"
          "Message-ID: <invite1@example.com>\r\nDate: " + time.strftime("%a, %d %b %Y %H:%M:%S +0000", time.gmtime()) +
          "\r\nContent-Type: multipart/mixed; boundary=XX\r\n\r\n--XX\r\nContent-Type: text/plain\r\n\r\n"
          "You are invited.\r\n--XX\r\nContent-Type: text/calendar; method=REQUEST\r\n\r\n"
          "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nSUMMARY:Fieldwork Studio Board Meeting\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n--XX--\r\n")
write("", n, time.time(), invite, seen=False)

# Exercise reply identity selection for a Delivered-To alias and a recipient on a second account.
now = time.strftime("%a, %d %b %Y %H:%M:%S +0000", time.gmtime())
write("", n + 1, time.time() - 60, "From: Shop <shop@x.example>\r\nTo: news@lists.example\r\n"
      "Delivered-To: order-42@alias.example\r\nSubject: Your order\r\nMessage-ID: <alias-msg@x.example>\r\n"
      f"Date: {now}\r\n\r\nThanks for your order.\r\n", seen=True)
write("", n + 2, time.time() - 120, "From: Partner <partner@x.example>\r\nTo: boss@second.example\r\n"
      "Subject: Partnership\r\nMessage-ID: <second-msg@x.example>\r\n"
      f"Date: {now}\r\n\r\nForwarded to your main mailbox.\r\n", seen=True)
print(f"seeded {n + 3} messages into {root}")
