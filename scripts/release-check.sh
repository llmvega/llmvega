#!/usr/bin/env bash
# Checks a version is ready to release: every place that states the version agrees with it, and the
# changelog has a dated section for it. The release workflow runs it first on the pushed tag; run it
# yourself before tagging:
#
#   scripts/release-check.sh 0.1.0
#
# With --notes it prints that changelog section, which becomes the release notes.
set -euo pipefail

notes=false
if [ "${1:-}" = "--notes" ]; then notes=true; shift; fi
if [ $# -ne 1 ]; then sed -n '2,8p' "$0" >&2; exit 2; fi
version=${1#v}
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

section() { # the changelog section for $version, without its heading
  awk -v v="$version" '
    /^## / { if (found) exit; if ($2 == v) { found = 1; next } }
    found { print }
  ' CHANGELOG.md
}

if $notes; then section; exit 0; fi

case $version in
  [0-9]*.[0-9]*.[0-9]*) ;;
  *) echo "release-check: $version is not a version such as 0.1.0" >&2; exit 1 ;;
esac

failed=0
expect() { # WHERE FOUND
  if [ "$2" != "$version" ]; then
    echo "release-check: $1 says ${2:-nothing}, not $version" >&2
    failed=1
  fi
}

expect "Cargo.toml (workspace.package.version)" \
  "$(awk '/^\[workspace.package\]/{p=1; next} /^\[/{p=0} p && /^version *=/{gsub(/[" ]/,""); sub(/version=/,""); print; exit}' Cargo.toml)"
expect "deploy/helm/llmvega/Chart.yaml (version)" \
  "$(awk '/^version:/{gsub(/"/,""); print $2; exit}' deploy/helm/llmvega/Chart.yaml)"
expect "deploy/helm/llmvega/Chart.yaml (appVersion)" \
  "$(awk '/^appVersion:/{gsub(/"/,""); print $2; exit}' deploy/helm/llmvega/Chart.yaml)"
expect "sdk/python/llmvega/__init__.py (__version__)" \
  "$(sed -n 's/^__version__ = "\(.*\)"/\1/p' sdk/python/llmvega/__init__.py)"

heading=$(grep -m1 -E "^## $version( |$)" CHANGELOG.md || true)
if [ -z "$heading" ]; then
  echo "release-check: CHANGELOG.md has no section for $version" >&2
  failed=1
elif ! printf '%s' "$heading" | grep -qE "^## $version — [0-9]{4}-[0-9]{2}-[0-9]{2}$"; then
  echo "release-check: the changelog heading should read \"## $version — YYYY-MM-DD\", not \"$heading\"" >&2
  failed=1
elif [ -z "$(section | tr -d '[:space:]')" ]; then
  echo "release-check: the changelog section for $version is empty" >&2
  failed=1
fi

if [ "$failed" -ne 0 ]; then exit 1; fi
echo "release-check: $version is ready"
