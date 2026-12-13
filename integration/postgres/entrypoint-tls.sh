#!/bin/sh
set -eu

CERT_DIR="/certs"
TLS_DIR="/var/lib/postgresql/tls"

if [ ! -f "$CERT_DIR/server.crt" ] || [ ! -f "$CERT_DIR/server.key" ] || [ ! -f "$CERT_DIR/ca.crt" ]; then
  if ! command -v openssl >/dev/null 2>&1; then
    apk add --no-cache openssl >/dev/null
  fi
  mkdir -p "$CERT_DIR"
  openssl genrsa -out "$CERT_DIR/ca.key" 2048 2>/dev/null
  openssl req -x509 -new -nodes -key "$CERT_DIR/ca.key" -sha256 -days 3650 \
    -subj "/CN=karst-integration-ca" -out "$CERT_DIR/ca.crt" 2>/dev/null

  cat > "$CERT_DIR/server.ext" <<'EOF'
subjectAltName=DNS:localhost,DNS:postgres,IP:127.0.0.1
extendedKeyUsage=serverAuth
EOF

  openssl genrsa -out "$CERT_DIR/server.key" 2048 2>/dev/null
  openssl req -new -key "$CERT_DIR/server.key" -subj "/CN=postgres" -out "$CERT_DIR/server.csr" 2>/dev/null
  openssl x509 -req -in "$CERT_DIR/server.csr" -CA "$CERT_DIR/ca.crt" -CAkey "$CERT_DIR/ca.key" \
    -CAcreateserial -out "$CERT_DIR/server.crt" -days 3650 -sha256 -extfile "$CERT_DIR/server.ext" 2>/dev/null
  rm -f "$CERT_DIR/server.csr" "$CERT_DIR/server.ext"
  chmod 644 "$CERT_DIR/ca.crt" "$CERT_DIR/server.crt"
fi

mkdir -p "$TLS_DIR"
cp "$CERT_DIR/ca.crt" "$TLS_DIR/ca.crt"
cp "$CERT_DIR/server.crt" "$TLS_DIR/server.crt"
cp "$CERT_DIR/server.key" "$TLS_DIR/server.key"
chown -R postgres:postgres "$TLS_DIR"
chmod 700 "$TLS_DIR"
chmod 600 "$TLS_DIR/server.key"
chmod 644 "$TLS_DIR/ca.crt" "$TLS_DIR/server.crt"

exec docker-entrypoint.sh postgres \
  -c ssl=on \
  -c ssl_cert_file="$TLS_DIR/server.crt" \
  -c ssl_key_file="$TLS_DIR/server.key" \
  -c ssl_ca_file="$TLS_DIR/ca.crt" \
  -c password_encryption=scram-sha-256
