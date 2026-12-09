#!/usr/bin/env bash
# Makes a throwaway CA and a 127.0.0.1 server certificate under $1 (ca.pem, leaf.pem, leaf.key).
set -euo pipefail
dir=$1
mkdir -p "$dir"
cd "$dir"
cat > ca.cnf <<'CNF'
[req]
distinguished_name = dn
prompt = no
[dn]
CN = Anarlog quiet-update diag CA
[v3_ca]
basicConstraints = critical,CA:TRUE
keyUsage = critical,keyCertSign,cRLSign
subjectKeyIdentifier = hash
[leaf]
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature,keyEncipherment
extendedKeyUsage = serverAuth
subjectAltName = IP:127.0.0.1,DNS:localhost
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid
CNF
cat > leaf.cnf <<'CNF'
[req]
distinguished_name = dn
prompt = no
[dn]
CN = 127.0.0.1
CNF
openssl req -x509 -new -nodes -newkey rsa:2048 -sha256 -days 20 -keyout ca.key -out ca.pem -config ca.cnf -extensions v3_ca
openssl req -new -nodes -newkey rsa:2048 -sha256 -keyout leaf.key -out leaf.csr -config leaf.cnf
openssl x509 -req -sha256 -days 20 -in leaf.csr -CA ca.pem -CAkey ca.key -CAcreateserial -out leaf.pem -extfile ca.cnf -extensions leaf
openssl x509 -in leaf.pem -noout -subject -issuer -ext subjectAltName
cat leaf.pem ca.pem > chain.pem
