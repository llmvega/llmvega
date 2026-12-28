# Compatibility and upgrades

What each kind of LLMVega release may change, how long something lasts once it is deprecated, and
how to upgrade without stopping. For backups, see [BACKUPS.md](BACKUPS.md).

## Versions

Releases are numbered `MAJOR.MINOR.PATCH`. Until 1.0, the minor number does the work of the major
one:

| Release | Before 1.0 | From 1.0 |
|---|---|---|
| Patch (`0.4.1` → `0.4.2`) | Fixes only. Nothing below changes. | The same. |
| Minor (`0.4` → `0.5`) | May remove what an earlier minor release deprecated, and change behaviour, each named in the release notes. | Adds only: nothing that works stops working. |
| Major (`1` → `2`) | — | May remove what was deprecated. |

The Python SDK has version numbers of its own; each SDK release states which gateway releases it
supports.

## What is covered

- **The model API** (`/v1/...`, and the provider-shaped routes such as `/v1/messages`): follows the
  providers' own APIs. A field the provider adds is passed through; one it removes is removed when
  the provider does, whatever the release.
- **The management API** (`/admin/v1`): its OpenAPI document is the contract. Within a version
  (`v1`), fields and operations are added and never removed or retyped; a new required field is
  never added to an existing request. Removals wait for `/admin/v2`, which then runs beside `v1` for
  at least two minor releases.
- **The configuration file**: every setting a release accepts is accepted by the next minor release.
  When a setting is renamed, its old name stays accepted, with a warning at start-up and from
  `llmvega check`, until it is removed as below.
- **The command line**: commands and flags as for the configuration file. The management commands
  print what the management API answers, so their output follows it; other output, meant for
  people, may change.
- **The database**: migrations only expand the schema, so a release's instances keep working on the
  next release's schema (enforced by `crates/lv-store/tests/migrations.rs`). Something an older
  release still uses is removed only in a later release, once nothing supported uses it.
- **Metrics and logs**: metric names and labels, and the fields of exported logs, are kept as for
  the configuration file.

Not covered: the dashboard's pages, the format of human-readable logs, internal crates
(`lv-*`), and anything named experimental in its documentation.

## Deprecation

Something deprecated keeps working for **at least two minor releases** (before 1.0) or until the
next major release (from 1.0), and for at least six months either way. Each deprecation is named in
the release notes with what to use instead, and, where it can be, at run time: a warning at start-up
for configuration, on standard error for the command line.

## Upgrading

Upgrade one minor release at a time (`0.4` → `0.5` → `0.6`), going through each release's notes.
Patch releases can be skipped.

A rolling upgrade, with no time out of service:

1. **Back up** the database ([BACKUPS.md](BACKUPS.md)).
2. **Apply the new release's migrations** while the current instances keep serving:
   `llmvega migrate` with the new release (the Helm chart runs it as a hook, before any pod is
   replaced). Migrations wait for each other, so running more than one at once is safe.
3. **Replace the instances** one at a time. Old and new run side by side on the same database
   meanwhile, and both answer the same keys.

Every release is tested this way against an earlier one before it is published
(`scripts/upgrade-test.sh`): the earlier release keeps serving while the new migrations are applied,
both releases then serve the same keys side by side, and nothing stored before is lost.

**Going back.** Migrations are not undone. To return to the previous release after step 2, run it
on the upgraded database: the schema only expanded, so it keeps working, and the new release can be
tried again later. To return to before the upgrade entirely, restore the backup from step 1.
