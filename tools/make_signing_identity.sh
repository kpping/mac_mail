#!/bin/zsh
# One-time: create a local self-signed code-signing identity "mMail Local Signing" in your login keychain.
# Why: Keychain "Always Allow" is tied to the program's code signature. An unsigned or ad-hoc binary changes at every build,
# so macOS asks again. A signature by this fixed certificate gives a stable identity, so one approval per item persists.
# The certificate never leaves your Mac; the private key is created in a temporary folder, imported, and the folder is deleted.
set -euo pipefail
NAME="mMail Local Signing"
if security find-certificate -c "$NAME" >/dev/null 2>&1; then echo "identity '$NAME' already exists"; exit 0; fi
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT; chmod 700 "$T"
cat > "$T/c.cnf" <<CNF
[req]
distinguished_name=dn
x509_extensions=ext
prompt=no
[dn]
CN=$NAME
[ext]
basicConstraints=critical,CA:false
keyUsage=critical,digitalSignature
extendedKeyUsage=critical,codeSigning
CNF
openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -config "$T/c.cnf" -keyout "$T/k.pem" -out "$T/c.pem" 2>/dev/null
PW=$(openssl rand -hex 12)   # throw-away transport password for the temporary .p12
openssl pkcs12 -export -inkey "$T/k.pem" -in "$T/c.pem" -out "$T/id.p12" -passout "pass:$PW" \
  -certpbe PBE-SHA1-3DES -keypbe PBE-SHA1-3DES -macalg sha1 2>/dev/null
# -T limits which tools may use the key without asking: codesign only.
security import "$T/id.p12" -k "$HOME/Library/Keychains/login.keychain-db" -P "$PW" -T /usr/bin/codesign >/dev/null
echo "created '$NAME' (valid 10 years). Sign with tools/sign_app.sh"
