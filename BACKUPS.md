# Backups

What to back up, how, and how to restore it. The procedure below is tested end to end before each
release (`scripts/backup-restore-test.sh`). For upgrades, see [COMPATIBILITY.md](COMPATIBILITY.md).

## What to keep

| What | Where | Why |
|---|---|---|
| **The database** | PostgreSQL | Everything LLMVega stores: organizations, teams, users, keys, budgets, stored models and credentials, usage and logs, the audit log. |
| **The keys outside it** | `secrets.keys` and `auth.key_pepper` in the configuration, or wherever it reads them from | Stored secrets (provider keys, sign-in secrets) are sealed with `secrets.keys`; virtual keys are stored only as hashes made with the pepper. Without them a restored database is of little use: none of its stored secrets can be opened and none of its virtual keys is recognised. Keep them apart from the database backups, in a secret manager, so that one stolen backup is not enough. |
| **The configuration** | `llmvega.yaml` | Model groups, routing and settings defined in the file rather than the database. |

Valkey (or Redis) needs no backup. It holds counters that start again from the database, caches,
and events on their way to the database and to log destinations. Losing it loses only what had not
yet been written, a few seconds' worth; turn on its append-only file to keep even that across a
restart. Each gateway's usage write-ahead log (`usage.wal_dir`) is likewise only events waiting to
be written: give it a volume that outlives the container, and it is sent once the gateway starts
again.

## Backing up

Back up while the gateway keeps serving, with `scripts/backup.sh`, which makes one consistent
`pg_dump` archive:

```sh
scripts/backup.sh "postgres://llmvega_backup@db.internal/llmvega" llmvega-2026-11-20.dump
```

Row-level security is forced on LLMVega's tables, so the gateway's own role cannot read all of
them, and the script refuses it. Make a read-only backup role once, as an administrator:

```sql
CREATE ROLE llmvega_backup LOGIN BYPASSRLS PASSWORD '...';
GRANT pg_read_all_data TO llmvega_backup;
```

Keep backups encrypted at rest, and as long as the audit log must be kept. A managed database's own
snapshots and point-in-time recovery (Amazon RDS, Cloud SQL) work as well and are restored the
cloud's way; the keys outside the database still have to be kept separately.

## Restoring

1. Make an empty database owned by the gateway's role, which must have the same name as before.
   When the old instance had vector stores, create pgvector in it as an administrator:
   `CREATE EXTENSION vector;`.
2. Restore as an administrator (a superuser, or a managed service's main user), so rows are restored
   past row-level security and every table is given back to the gateway's role:

   ```sh
   scripts/restore.sh llmvega-2026-11-20.dump "postgres://admin@db.internal/llmvega"
   ```

   It refuses a database that already has tables.
3. Start a gateway of the same release, or a newer one, on the restored database with the same
   `secrets.keys` and `auth.key_pepper`. A newer release applies its migrations as usual.

Test a restore now and then into a throwaway database: a backup that has never been restored is
not known to work.
