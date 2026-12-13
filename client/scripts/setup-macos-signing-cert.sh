#!/usr/bin/env bash
set -euo pipefail

# Provision a persistent local self-signed Code Signing certificate in
# /Library/Keychains/System.keychain so macOS TCC grants (Microphone,
# Accessibility, Input Monitoring) survive every Untyped binary upgrade.
#
# Usage:
#   ./client/scripts/setup-macos-signing-cert.sh [certificate-common-name]
#
# Then configure nix-darwin:
#   services.untyped.codeSignIdentity = "Untyped Local Code Signing";
# Or pass --sign-identity="Untyped Local Code Signing" to build-macos-app.sh.

CERT_NAME="${1:-Untyped Local Code Signing}"
KEYCHAIN="/Library/Keychains/System.keychain"

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "error: setup-macos-signing-cert.sh must run on macOS" >&2
  exit 1
fi

if [[ -z "${CERT_NAME}" || "${CERT_NAME}" == *"/"* || "${CERT_NAME}" == *$'\n'* ]]; then
  echo "error: invalid certificate name '${CERT_NAME}'" >&2
  exit 2
fi

if security find-identity -v -p codesigning "${KEYCHAIN}" 2>/dev/null | grep -Fq "\"${CERT_NAME}\""; then
  echo "Code-signing identity '${CERT_NAME}' already exists in ${KEYCHAIN}:"
  security find-identity -v -p codesigning "${KEYCHAIN}" | grep -F "\"${CERT_NAME}\""
  exit 0
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_DIR}"' EXIT
chmod 700 "${TMP_DIR}"

cat > "${TMP_DIR}/cert.cnf" <<EOF
[ req ]
default_bits       = 2048
distinguished_name = req_dn
x509_extensions    = codesign_ext
prompt             = no

[ req_dn ]
CN = ${CERT_NAME}

[ codesign_ext ]
basicConstraints       = critical,CA:false
keyUsage               = critical,digitalSignature
extendedKeyUsage       = critical,codeSigning
subjectKeyIdentifier   = hash
EOF

P12_PASS="$(/usr/bin/openssl rand -hex 16)"

/usr/bin/openssl req -x509 -newkey rsa:2048 -nodes \
  -keyout "${TMP_DIR}/key.pem" \
  -out "${TMP_DIR}/cert.pem" \
  -days 3650 \
  -config "${TMP_DIR}/cert.cnf" 2>/dev/null

if /usr/bin/openssl pkcs12 -export -legacy \
  -out "${TMP_DIR}/cert.p12" \
  -inkey "${TMP_DIR}/key.pem" \
  -in "${TMP_DIR}/cert.pem" \
  -passout "pass:${P12_PASS}" 2>/dev/null; then
  :
else
  /usr/bin/openssl pkcs12 -export \
    -out "${TMP_DIR}/cert.p12" \
    -inkey "${TMP_DIR}/key.pem" \
    -in "${TMP_DIR}/cert.pem" \
    -passout "pass:${P12_PASS}" 2>/dev/null
fi

echo "Importing '${CERT_NAME}' into ${KEYCHAIN} (requires sudo)..."
sudo security import "${TMP_DIR}/cert.p12" \
  -f pkcs12 \
  -k "${KEYCHAIN}" \
  -P "${P12_PASS}" \
  -T /usr/bin/codesign \
  -T /usr/bin/security

echo "Trusting '${CERT_NAME}' for Code Signing in ${KEYCHAIN}..."
sudo security add-trusted-cert -d -r trustRoot -p codeSign -k "${KEYCHAIN}" "${TMP_DIR}/cert.pem"

echo "Verified code-signing identity:"
security find-identity -v -p codesigning "${KEYCHAIN}" | grep -F "\"${CERT_NAME}\""
echo ""
echo "Next steps:"
echo "  - nix-darwin: set services.untyped.codeSignIdentity = \"${CERT_NAME}\";"
echo "  - manual:     ./client/scripts/build-macos-app.sh --sign-identity=\"${CERT_NAME}\" --install-launch-agent"
echo "  - Grant Microphone, Accessibility, and Input Monitoring once for Untyped.app; future upgrades will keep them."
