#!/usr/bin/env bash
# Backs up LLMVega's PostgreSQL database to one file, consistent as of the moment it starts, while
# the gateway keeps serving. Usage:
#   scripts/backup.sh DATABASE_URL FILE
# Connect as a role that reads every row: row-level security is forced on the gateway's tables, so
# the gateway's own role cannot back them up. A read-only role for it, made once by an
# administrator:
#   CREATE ROLE llmvega_backup LOGIN BYPASSRLS PASSWORD '…';
#   GRANT pg_read_all_data TO llmvega_backup;
# The file is a pg_dump archive that keeps who owns what; scripts/restore.sh restores it. Stored
# secrets are in it only sealed: keep `secrets.keys` and `auth.key_pepper` backed up separately,
# since without them neither stored secrets nor virtual keys can be used again (BACKUPS.md). Needs
# pg_dump at least as new as the server.
set -euo pipefail

if [ $# -ne 2 ]; then
  echo "usage: $0 DATABASE_URL FILE" >&2
  exit 2
fi
url=$1
out=$2
if [ -e "$out" ]; then
  echo "$out exists; choose another name" >&2
  exit 1
fi

bypass=$(psql "$url" -Atqc "SELECT rolsuper OR rolbypassrls FROM pg_roles WHERE rolname = current_user")
if [ "$bypass" != "t" ]; then
  echo "this role is bound by row-level security and would miss rows: connect as a backup role" >&2
  echo "with BYPASSRLS (see the top of $0)" >&2
  exit 1
fi

# Written beside the destination and renamed once complete, so a failed backup never looks like a
# good one.
partial="$out.partial"
trap 'rm -f "$partial"' EXIT
pg_dump --dbname="$url" --format=custom --compress=6 --file="$partial"
mv "$partial" "$out"
trap - EXIT

tables=$(pg_restore --list "$out" | grep -c " TABLE DATA " || true)
echo "backed up $tables tables to $out ($(wc -c <"$out" | tr -d ' ') bytes)"
