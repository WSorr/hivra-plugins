#!/usr/bin/env bash
set -euo pipefail
test "$(hostname)" = first-sweep-isolated
cd /opt/first-sweep-fixture/mock
openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj '/CN=Jack Entry Fixture CA' \
  -keyout entry-v2-ca.key -out entry-v2-ca.crt >/dev/null 2>&1
openssl req -newkey rsa:2048 -nodes -subj '/CN=bingx-mock.invalid' \
  -keyout venue.key -out entry-v2-venue.csr >/dev/null 2>&1
printf '%s\n' 'subjectAltName=DNS:bingx-mock.invalid' 'extendedKeyUsage=serverAuth' \
  > entry-v2-venue.ext
openssl x509 -req -in entry-v2-venue.csr -CA entry-v2-ca.crt -CAkey entry-v2-ca.key \
  -CAcreateserial -days 30 -extfile entry-v2-venue.ext -out venue.crt >/dev/null 2>&1
install -m 0644 entry-v2-ca.crt /usr/local/share/ca-certificates/jack-entry-v2-ca.crt
update-ca-certificates >/dev/null
systemctl restart jack-entry-v2-tls
curl -fsS --max-time 5 https://bingx-mock.invalid/openApi/swap/v2/server/time
