#!/usr/bin/env bash
# Fails if another gateway project's name appears in the repository outside NOTICE and the pricing
# catalog's source record, the two places that must credit it. The name is assembled so that this
# script does not contain it.
set -euo pipefail
cd "$(dirname "$0")/.."
name="$(printf 'l%sm' itell)"
hits=$(git ls-files -co --exclude-standard -- . ':!docs' ':!landing' ':!NOTICE' ':!config/pricing/catalog.source.json' \
  | while IFS= read -r f; do [[ -f "$f" ]] && grep -Iil -- "$name" "$f" || true; done)
if [[ -n "$hits" ]]; then
  echo "the upstream project's name appears in:"; echo "$hits"; exit 1
fi
echo "upstream-check: OK"
