#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
work=$(mktemp -d)
pid=
cleanup() {
  if [[ -n $pid ]]; then
    kill -INT "$pid" 2>/dev/null || true
    wait "$pid" || true
  fi
  rm -r -- "$work"
}
trap cleanup EXIT
scripts/dev-pki.sh "$work" 0
bin=${BUNKER_BIN_DIR:-target/debug}
"$bin/bunker-server" "$work/server.toml" >"$work/server.log" 2>&1 &
pid=$!
endpoint=
for ((attempt=0; attempt<100; attempt++)); do
  endpoint=$(sed -n 's/^Bunker signaling listening on \(127\.0\.0\.1:[0-9]*\)$/\1/p' "$work/server.log")
  [[ -n $endpoint ]] && break
  kill -0 "$pid" || break
  sleep 0.05
done
if [[ -z $endpoint ]]; then
  cat "$work/server.log" >&2
  exit 1
fi
"$bin/bunker" --direct-probe "wss://$endpoint/v2/rooms" "$work/ca.pem" "$@"
