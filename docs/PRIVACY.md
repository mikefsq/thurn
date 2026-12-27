# Thurn Privacy Statement

Thurn sends no telemetry or automatic crash reports to its developers.
The developers do not receive your account credentials, mail, calendars,
or contacts when you use the app.

Thurn connects directly to the providers you configure. It uses the
permissions you grant to send and receive mail, sync calendars and
contacts, and save your changes. Optional spam and virus filters process
messages and attachments using the tools you configure.

Thurn follows the [Google API Services User Data Policy](https://developers.google.com/terms/api-services-user-data-policy),
including the Limited Use requirements, when using or transferring information
received from Google APIs.

Thurn stores downloaded mail, attachments, search indexes, calendars,
contacts, sign-in credentials, and diagnostic logs on your device.
Review logs before sharing them in a public bug report.

If you enable Sync, Thurn encrypts selected records before
sending them to your S3-compatible storage. These
include task details, mail annotations and sender addresses, signatures, saved
searches, calendar preferences, private feed URLs, links to mail and meetings,
full local tasks and local address books.
Thurn also encrypts an account list for matching devices. It contains the selected
areas, account display labels and matching identifiers derived from logins and
server endpoints. Labels can include email addresses.
When account setup syncs, a separate encrypted history also
contains provider logins, server addresses, sender identities, service settings,
folder roles, display names and colors. The receiving device supplies its own
credentials, OAuth registration and file storage connections.
The storage provider can see sync profile names, area names, random device and change identifiers,
object sizes and transfer times. Each encrypted recovery snapshot contains
account settings and all supported sync data. This includes the source computer name,
operating system, account configuration, local paths, rules, signatures and
private calendar subscription URLs. A manually chosen backup filename is
visible to the storage provider. Account passwords, API tokens,
OAuth tokens, client secrets and credential commands are excluded. File storage
secret keys can be included only in an explicit local export. Older backups
may still contain sign-ins. Thurn ignores those credentials during restore.
Choosing or creating a remote profile saves its password in the device’s
credential store. Turning off Sync retains this password for the next enrollment.
Back Up Now uses the Sync passphrase when sync is enabled on that
storage account. Otherwise you choose a backup passphrase. Anyone with the
passphrase and access to a backup can read it. Turning off sync or removing an account leaves
stored history and backups in place.

Removing a synced account also removes its configuration from other devices
using the same profile. Receiving devices keep their local credentials and files.
Disable the account to pause it on one device only.

On the device where you remove the account, Thurn stops sync and removes saved credentials
and indexed data for that account. **Remove** keeps downloaded mail.
**Remove and Delete Maildir** deletes it. Neither option deletes data
from your provider or removes separate local archives.

**Sign Out** keeps your account settings and local data and removes saved
OAuth tokens. Both sign-out and account removal ask Google or Fastmail to
revoke access. Google revokes the grant for the entire project, so other
devices using the same Google account and Thurn registration also lose
access. Microsoft sign-out removes tokens from this device only.

If your provider cannot be reached, Thurn still removes the local tokens
and tells you how to revoke access. For Google, remove Thurn
from [Google Account connections](https://myaccount.google.com/connections).
For Fastmail, review connected apps in Fastmail settings. For Microsoft, use
[personal account permissions](https://account.live.com/consent/Manage)
or [My Apps](https://myapps.microsoft.com/) for work or school accounts.
Your administrator may need to revoke permissions granted by your organization.
