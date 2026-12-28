#!/usr/bin/env bash
# Restores a backup made by scripts/backup.sh into an empty database. Usage:
#   scripts/restore.sh FILE DATABASE_URL
# Connect as an administrator (a superuser, or a managed service's main user): rows are restored
# past row-level security, and every table is given back to the role that owned it, which must
# exist with the same name. Extensions are not restored: when the backup came from an instance with
# vector stores, create `vector` in the new database first. Then start a gateway of the same release
# or newer on it, with the same `secrets.keys` and `auth.key_pepper` (BACKUPS.md).
set -euo pipefail

if [ $# -ne 2 ]; then
  echo "usage: $0 FILE DATABASE_URL" >&2
  exit 2
fi
file=$1
url=$2
[ -r "$file" ] || { echo "cannot read $file" >&2; exit 1; }

existing=$(psql "$url" -Atqc "SELECT count(*) FROM pg_tables WHERE schemaname = 'public'")
if [ "$existing" != "0" ]; then
  echo "the database already has $existing tables; restore into an empty one" >&2
  exit 1
fi

contents=$(mktemp)
list=$(mktemp)
trap 'rm -f "$contents" "$list"' EXIT
pg_restore --list "$file" >"$contents"
if grep -q " EXTENSION .* vector " "$contents" \
  && [ "$(psql "$url" -Atqc "SELECT count(*) FROM pg_extension WHERE extname = 'vector'")" = "0" ]; then
  echo "the backup uses pgvector: run CREATE EXTENSION vector in the new database first" >&2
  exit 1
fi
# Everything but extensions and their comments, which belong to whoever created the extension.
grep -vE " (EXTENSION|COMMENT - EXTENSION) " "$contents" >"$list"

pg_restore --dbname="$url" --exit-on-error --single-transaction --use-list="$list" "$file"

migrations=$(psql "$url" -Atqc "SELECT count(*) FROM _sqlx_migrations WHERE success")
echo "restored $file: $migrations migrations applied; start a gateway of this release or newer on it"
