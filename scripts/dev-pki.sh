#!/usr/bin/env bash
set -euo pipefail
umask 077
dir=${1:-.bunker-dev}
port=${2:-7443}
[[ $port =~ ^[0-9]{1,5}$ ]] || { echo "Expected a numeric port" >&2; exit 2; }
mkdir -p "$dir"
dir=$(cd "$dir" && pwd)
if [[ -e "$dir/ca.pem" || -e "$dir/server.pem" || -e "$dir/key.pem" ]]; then
  echo "Use an empty certificate directory" >&2
  exit 2
fi
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -noenc \
  -keyout "$dir/ca-key.pem" -out "$dir/ca.pem" -days 7 -subj '/CN=Bunker Development CA' \
  -addext 'basicConstraints=critical,CA:TRUE' -addext 'keyUsage=critical,keyCertSign,cRLSign'
openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -noenc \
  -keyout "$dir/key.pem" -out "$dir/server.csr" -subj '/CN=localhost'
cat > "$dir/extensions.conf" <<'EXT'
basicConstraints=critical,CA:FALSE
keyUsage=critical,digitalSignature
extendedKeyUsage=serverAuth
subjectAltName=DNS:localhost,IP:127.0.0.1,IP:::1
EXT
openssl x509 -req -in "$dir/server.csr" -CA "$dir/ca.pem" -CAkey "$dir/ca-key.pem" -CAcreateserial \
  -out "$dir/server.pem" -days 7 -extfile "$dir/extensions.conf"
python3 - "$dir" "$port" <<'PY'
import json
import pathlib
import sys
directory, port = pathlib.Path(sys.argv[1]), int(sys.argv[2])
(directory / "server.toml").write_text(
    f'bind = "127.0.0.1:{port}"\n'
    f'certificate = {json.dumps(str(directory / "server.pem"))}\n'
    f'private_key = {json.dumps(str(directory / "key.pem"))}\n'
    'reconnect_grace_seconds = 30\n'
)
PY
