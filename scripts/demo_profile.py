"""Create an offline screenshot profile. Run with the path to a built thurn-cli.

The printed directory can be used as THURN_HOME. Each run creates a fresh one.
"""
import argparse
import hashlib
import os
import sqlite3
import subprocess
import tempfile
from datetime import datetime, timedelta
from email.message import EmailMessage
from email.policy import SMTP
from email.utils import format_datetime
from pathlib import Path

PEOPLE = [
    ("Ada Lin", "Fieldwork Studio", "Producer"),
    ("Eli Park", "Fieldwork Studio", "Designer"),
    ("June Reed", "North Pier Press", "Editor"),
    ("Nico Bell", "North Pier Press", "Photographer"),
    ("Robin Hayes", "Harbor Library", "Librarian"),
    ("Sam Diaz", "Harbor Library", "Volunteer coordinator"),
]
MAIL = {
    "Studio": [
        ("Re: Saturday at the print studio", "The proofs are ready. I booked the long table by the windows for Saturday at ten.\n\nPlease bring the blue cover sample and the folded map. We can check the two together before the printer collects them on Monday.\n\nSee you there,\nAda"),
        ("Re: Saturday at the print studio", "Ten works for me. I’ll bring the blue cover sample so we can check it against the map.\n\nEli"),
        ("Saturday at the print studio", "Can we meet on Saturday morning to review the folded harbor map before it goes to print?\n\nJune"),
        ("Delivery window confirmed", "The printer can deliver the first copies between nine and eleven on Monday."),
        ("December studio hours", "I added the open studio dates to our shared calendar."),
        ("Notes from the binding workshop", "The stitched samples are on the shelf beside the paper cutter."),
        ("Map legend changes", "I moved the ferry symbol so it reads clearly at pocket size."),
        ("A second look at the endpapers", "Could we compare the two green samples in daylight?"),
    ],
    "Personal": [
        ("Sunday walk along the pier", "Meet at the clock tower at half past nine. I will bring a flask of coffee."),
        ("Your library holds are ready", "The two books on coastal gardens are at the front desk."),
        ("Potluck on Friday", "I can bring soup. Let me know how many people to expect."),
        ("Seeds for the winter beds", "I saved a packet for the garden swap on Saturday."),
        ("Book club selection", "Shall we meet in the reading room again next month?"),
        ("Tickets for the matinee", "Our seats are in the balcony. See you by the box office."),
    ],
}
FOLDER_MAIL = {
    "Print issue": ("Folding diagram", "Fold along the dotted line before trimming the outer edge."),
    "References": ("Paper stock reference", "The small sheet is cotton rag. The larger one is recycled offset."),
    "Library": ("Reading room reservation", "The side room is reserved for our next meeting."),
    "Weekend": ("Trail map", "Follow the south path for the best view of the harbor."),
}
EVENTS = {
    "Studio": [(1,"Editorial meeting"),(3,"Harbor photo walk"),(7,"Cover review"),(9,"Paper samples"),
               (12,"Print studio"),(14,"Printer pickup"),(16,"Proof approval"),(21,"Winter issue ships")],
    "Personal": [(2,"Choir practice"),(5,"Garden swap"),(8,"Book club"),(11,"Friday potluck"),
                 (13,"Pier walk"),(17,"Library shift"),(19,"Theater matinee"),(23,"Dinner with Sam")],
}


def email_for(name):
    return name.lower().replace(" ", ".") + "@example.org"


def seed(cli):
    home = Path(tempfile.mkdtemp(prefix="thurn-demo-"))
    configs = []
    for account, color in [("Studio", "#477fac"), ("Personal", "#b56a48")]:
        configs.append(f'''[[account]]
name = "{account}"
color = "{color}"
[[account.identity]]
name = "Casey Rowan"
address = "casey@{account.lower()}.example"
[account.imap]
host = "127.0.0.1"
port = 1
user = "casey"
[account.auth]
method = "password"
password_cmd = "echo demo"
[account.cal]
url = "http://127.0.0.1:1/"
[account.dav]
url = "http://127.0.0.1:1/"
''')
    (home / "config.toml").write_text('\n'.join(configs))
    subprocess.run([cli, "search", "is:unread"], env=dict(os.environ, THURN_HOME=str(home)),
                   check=True, stdout=subprocess.DEVNULL)
    data = home / "data"
    (data / "gui-state").write_text("size = 1220x820\npane.folders = 206\npane.preview = 307\nthreads = on\n")
    with sqlite3.connect(data / "thurn.db") as db:
        for idx, (account, letters) in enumerate(MAIL.items()):
            recipient = f"casey@{account.lower()}.example"
            extra = ("Print issue", "References") if idx == 0 else ("Library", "Weekend")
            for folder in ("INBOX", *extra, "Archive", "Sent"):
                rel = Path(account) / folder
                path = data / "mail" / rel
                for sub in ("tmp", "cur", "new"):
                    (path / sub).mkdir(parents=True)
                role = folder.lower() if folder in ("INBOX", "Sent", "Archive") else None
                fid = db.execute("INSERT INTO folders(account,name,delim,special,dir,uidvalidity) VALUES(?,?,'/',?,?,1)",
                                 (account,folder,role,str(rel))).lastrowid
                if folder == "INBOX":
                    messages = letters
                elif folder == "Sent":
                    messages = [("Next week", "Thanks for the update. I added it to my notes.\n\nCasey")]
                elif folder == "Archive":
                    messages = [("October wrap-up", "The October notes are ready for the archive.")]
                else:
                    messages = [FOLDER_MAIL[folder]]
                for i, (subject, body) in enumerate(messages):
                    sender = PEOPLE[(i + idx * 3) % len(PEOPLE)][0]
                    when = datetime(2026, 12, 11, 10, 40).astimezone() - timedelta(minutes=51*i+17*idx)
                    msg = EmailMessage(policy=SMTP)
                    uid = i+1
                    msgid = f"{account}.{fid}.{uid}@example.org"
                    refs = []
                    if account == "Studio" and folder == "INBOX" and uid in (1, 2):
                        ancestors = [3, 2] if uid == 1 else [3]
                        refs = [f"{account}.{fid}.{ancestor}@example.org" for ancestor in ancestors]
                        msg["References"] = " ".join(f"<{ref}>" for ref in refs)
                        msg["In-Reply-To"] = f"<{refs[-1]}>"
                    msg["Message-ID"] = f"<{msgid}>"
                    msg["From"] = f"{sender} <{email_for(sender)}>"
                    msg["To"] = recipient
                    if folder == "Sent":
                        msg.replace_header("From", f"Casey Rowan <{recipient}>")
                        msg.replace_header("To", email_for(sender))
                        sender = "Casey Rowan"
                        subject = "Re: " + subject
                    msg["Date"] = format_datetime(when)
                    msg["Subject"] = subject
                    msg.set_content(body)
                    raw = msg.as_bytes()
                    seen = int(folder != "INBOX" or i % 3 != 1)
                    file = f"cur/{uid}.demo:2," + ("S" if seen else "")
                    (path / file).write_bytes(raw)
                    stamp = int(when.timestamp())
                    mid = db.execute("""INSERT INTO messages(folder_id,uid,date,received,sender,sender_addr,recipients,
                        subject,message_id,refs,size,flags,synced_flags,file,sha256,body_state)
                        VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,1)""", (fid,uid,stamp,stamp,sender,msg["From"].addresses[0].addr_spec,
                        str(msg["To"]),subject,msgid," ".join(refs),len(raw),seen,seen,file,hashlib.sha256(raw).hexdigest())).lastrowid
                    fields = (mid,subject,sender,str(msg["To"]),"")
                    db.execute("INSERT INTO fts(rowid,subject,sender,recipients,attachments) VALUES(?,?,?,?,?)", fields)
                    db.execute("INSERT INTO fts_body(rowid,body) VALUES(?,?)", (mid,body))
                    db.execute("INSERT INTO fts_sub(rowid,subject,sender,recipients,attachments) VALUES(?,?,?,?,?)", fields)
            base = f"http://127.0.0.1:1/{account}/"
            book = db.execute("INSERT INTO books(account,url,name) VALUES(?,?,?)",
                              (account,base+"people/", ["Studio directory","Neighbors"][idx])).lastrowid
            for number, (name, org, title) in enumerate(PEOPLE[idx*3:idx*3+3], start=idx*3):
                first, last = name.split()
                card = f"BEGIN:VCARD\nVERSION:3.0\nUID:{first}\nFN:{name}\nN:{last};{first};;;\nORG:{org}\nTITLE:{title}\nTEL;TYPE=WORK:+1 202 555 01{number:02}\nEMAIL;TYPE=WORK:{email_for(name)}\nEND:VCARD\n"
                db.execute("INSERT INTO cards(book,url,etag,data) VALUES(?,?,'demo',?)",(book,base+first+".vcf",card))
            cal = db.execute("INSERT INTO calendars(account,url,name,color,components) VALUES(?,?,?,?,?)",
                             (account,base+"dates/",["Print schedule","Personal"][idx],["#477fac","#b56a48"][idx],"VEVENT")).lastrowid
            for day,title in EVENTS[account]:
                date = f"202612{day:02}"
                event = f"BEGIN:VCALENDAR\nVERSION:2.0\nPRODID:-//Thurn//Demo//EN\nBEGIN:VEVENT\nUID:{account}-{date}\nDTSTAMP:20261101T120000Z\nDTSTART:{date}T100000\nDTEND:{date}T110000\nSUMMARY:{title}\nEND:VEVENT\nEND:VCALENDAR\n"
                db.execute("INSERT INTO events(calendar,url,etag,data) VALUES(?,?,'demo',?)",(cal,base+date+".ics",event))
    return home


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cli", type=Path, help="path to the built thurn-cli executable")
    print(seed(parser.parse_args().cli.resolve(strict=True)))
