#!/usr/bin/env bash
# A local Azure Blob Storage emulator (Azurite) for the cache's azure backend tests, on 127.0.0.1
# only, keeping nothing on disk. Azurite is installed with npm (see below).
#
#   scripts/object-stores.sh up     start it (and print the variables the tests read)
#   scripts/object-stores.sh down   stop it
#
# AZURITE=path/to/azurite-blob overrides where it is looked for. Install it with
#   npm install --prefix "$LV_DEV/toolchains/azurite" azurite@3
set -euo pipefail

DIR="${LV_OBJECT_STORES_DIR:-${TMPDIR:-/tmp}/llmvega-object-stores}"
AZURITE="${AZURITE:-${LV_DEV:-$(cd "$(dirname "$0")/.." && pwd)/.dev}/toolchains/azurite/node_modules/.bin/azurite-blob}"
AZURE_PORT=10000
# Azurite's documented development account, the same in every installation and not a secret.
AZURE_ACCOUNT=devstoreaccount1
AZURE_KEY='Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw=='

up() {
  if [ -e "$DIR" ]; then
    echo "already up ($DIR exists): run '$0 down' first" >&2
    exit 1
  fi
  mkdir -p "$DIR"
  "$AZURITE" --blobHost 127.0.0.1 --blobPort $AZURE_PORT --inMemoryPersistence --silent --skipApiVersionCheck \
    >"$DIR/azurite.log" 2>&1 &
  echo $! >"$DIR/azurite.pid"
  for _ in $(seq 1 100); do
    curl -s -o /dev/null "http://127.0.0.1:$AZURE_PORT/" && break
    sleep 0.1
  done
  echo "export LV_TEST_AZURE_ENDPOINT=http://127.0.0.1:$AZURE_PORT/$AZURE_ACCOUNT LV_TEST_AZURE_ACCOUNT=$AZURE_ACCOUNT LV_TEST_AZURE_KEY='$AZURE_KEY'"
}

down() {
  [ -f "$DIR/azurite.pid" ] && kill "$(cat "$DIR/azurite.pid")" 2>/dev/null || true
  rm -rf "$DIR"
}

case "${1:-}" in
  up) up ;;
  down) down ;;
  *) echo "usage: $0 up|down" >&2; exit 2 ;;
esac
