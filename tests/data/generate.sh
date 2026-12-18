#!/bin/sh
# Generates the certificates of the HTTPS tests, valid for a century:
# - ca.pem: a certificate authority, whose key is thrown away once it has signed;
# - server.pem and server.key: the certificate of the test server, for 127.0.0.1, and its key.
# They serve the tests only: the key is public, and nothing else trusts this authority.
#
# Needs OpenSSL 3. Run from this directory: sh generate.sh
set -eu

days=36500

cat > ca.cnf <<'EOF'
[req]
distinguished_name = subject
prompt = no
[subject]
CN = dlr test authority
[authority]
basicConstraints = critical, CA:TRUE
keyUsage = critical, keyCertSign, cRLSign
subjectKeyIdentifier = hash
EOF

cat > server.cnf <<'EOF'
[req]
distinguished_name = subject
prompt = no
[subject]
CN = 127.0.0.1
[server]
basicConstraints = critical, CA:FALSE
keyUsage = critical, digitalSignature
extendedKeyUsage = serverAuth
subjectAltName = IP:127.0.0.1
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid
EOF

openssl req -x509 -config ca.cnf -extensions authority -days "$days" \
    -newkey ec -pkeyopt ec_paramgen_curve:P-256 -noenc -keyout ca.key -out ca.pem
openssl req -new -config server.cnf \
    -newkey ec -pkeyopt ec_paramgen_curve:P-256 -noenc -keyout server.key -out server.csr
openssl x509 -req -in server.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days "$days" \
    -sha256 -extfile server.cnf -extensions server -out server.pem

rm ca.key ca.srl ca.cnf server.cnf server.csr
