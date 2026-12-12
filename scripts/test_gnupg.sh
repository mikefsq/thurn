#!/bin/sh
# Create a test GnuPG home and print its path. The test identity and two
# correspondents have unprotected PGP keys. Dave's key uses dave-pass to test
# passphrase handling. The test identity's S/MIME certificate is trusted locally.
set -eu
G=${THURN_TEST_GNUPG:-${THURN_TESTSERVER_DIR:-$HOME/.cache/thurn-testserver}/gnupg}
if [ -f "$G/.ready-v2" ]; then echo "$G"; exit 0; fi
rm -rf "$G"; mkdir -p "$G"; chmod 700 "$G"
export GNUPGHOME="$G"
cat > "$G/gpgsm.conf" <<CONF
disable-crl-checks
disable-trusted-cert-crl-check
CONF
echo allow-mark-trusted > "$G/gpg-agent.conf"
for uid in "Test User <test@example.com>" "Alice <alice@example.com>" "Carol <carol@example.org>"; do
    gpg --batch --quiet --pinentry-mode loopback --passphrase '' --quick-gen-key "$uid" ed25519 default never 2>/dev/null
    fpr=$(gpg --batch --with-colons --list-keys "$uid" | awk -F: '/^fpr/{print $10; exit}')
    gpg --batch --quiet --pinentry-mode loopback --passphrase '' --quick-add-key "$fpr" cv25519 encr never 2>/dev/null
done
gpg --batch --quiet --pinentry-mode loopback --passphrase dave-pass --quick-gen-key "Dave <dave@example.com>" ed25519 default never 2>/dev/null
fpr=$(gpg --batch --with-colons --list-keys dave@example.com | awk -F: '/^fpr/{print $10; exit}')
gpg --batch --quiet --pinentry-mode loopback --passphrase dave-pass --quick-add-key "$fpr" cv25519 encr never 2>/dev/null
echo allow-loopback-pinentry >> "$G/gpg-agent.conf"
cat > "$G/smime.params" <<P
Key-Type: RSA
Key-Length: 2048
Key-Usage: sign, encrypt
Serial: random
Name-DN: CN=Test User,O=thurn test
Name-Email: test@example.com
%no-protection
P
gpgsm --batch --quiet --armor --gen-key "$G/smime.params" > "$G/test-cert.pem" 2>/dev/null
gpgsm --batch --quiet --import "$G/test-cert.pem" 2>/dev/null
fpr=$(gpgsm --with-colons --list-keys test@example.com | awk -F: '/^fpr/{print $10; exit}')
echo "$fpr S relax" > "$G/trustlist.txt"
gpgconf --kill gpg-agent 2>/dev/null || true
touch "$G/.ready-v2"
echo "$G"
