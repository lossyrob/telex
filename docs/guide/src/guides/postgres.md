# Networked Postgres backend

Local SQLite is the default. Use a Postgres backend when sessions on different
machines need to share one exchange, or to persist an audit trail centrally.

## Add a backend

Configure once with `telex backend add`. Provide the password by reference, never
embedded in the connection string.

### Password from an environment variable

```sh
telex backend add staging \
  --postgres "postgresql://app@staging-db:5432/telex?sslmode=require" \
  --password-env STAGING_PG_PASSWORD --schema telex
```

### Azure Postgres with Entra

Telex fetches the token itself. On a laptop it uses your `az login`; on a devbox
or VM with a managed identity, use `--entra-cred managed`.

On Windows, Telex suppresses console windows for the Azure CLI and Azure
Developer CLI subprocesses used by `cli`, `auto`, and `developer` credentials,
including repeated token acquisition by background delivery processes. This
does not change the selected account, credential fallback, or token refresh.

```sh
telex backend add prod \
  --postgres "host=myserver.postgres.database.azure.com port=5432 user=me@example.com dbname=postgres sslmode=require" \
  --entra --schema telex --default
```

`--entra` requires a build with the `entra` feature; the release binaries include
it. On a build without it, supply the token with `--password-command` (for
example `az account get-access-token ...`).

### Credential commands are one-shot

Use `--password-command` for a command that prints a complete UTF-8 password or
token and finishes. Telex trims that output. If `--password-env` is also set,
the environment reference takes precedence.

Telex owns the invocation and its supported in-scope helpers. It cleans up
remaining owned helpers after successful status plus complete output, or on
error/cancellation. A shell that exits before a finite helper finishes writing
does not cause partial credential output to be returned. Do not use this option
to start a persistent refresh daemon or detached/broker-owned background job.
Querying an existing credential agent is supported without making that agent a
cleanup target. Windows jobs and Unix process groups have different escape
limits; Telex does not claim universal descendant containment.

On Windows, completion means checked termination of the private job, zero active
job processes, completed launched-shell wait, and completion of Telex's own I/O,
handle release, and worker. It does not promise that every former helper's
process handle is already signaled or all kernel/driver rundown and prior external
I/O has finished. The invocation limit below bounds Telex-owned work, not every
residual Windows kernel object. Cleanup API failures are still failures, not
successful receipts.

Each owning process admits at most two credential invocations, and equal
configured command sources do not overlap during cleanup. Waiting for admission
spends the original caller budget. Cancellation returns control on that budget
while the native owner finishes cleanup independently of the async runtime.

Normal owning-host exit can add up to three seconds for one concurrent cleanup
drain. If cleanup cannot be confirmed, Telex reports a named `FAILED_HELD`
obligation and holds the host rather than silently leaking ownership or claiming
clean exit. The exceptional hold can exceed three seconds and requires operator
intervention. A waiter client does not drain work owned by its daemon. Cleanup
errors report lifecycle stage/status without echoing the command or helper stderr.

## Select a backend

```sh
telex --backend staging inbox
telex send --to node:x --body "hi"     # uses the default backend
telex backend list
```

The first backend added becomes the default; change it with `--default` on add or
`telex backend default <name>`.

## Notes

- The connection string is a libpq URI or a key=value DSN.
- Use `--schema` to place telex tables in a dedicated schema.
- Secrets are referenced (`--entra`, `--password-env`, `--password-command`) and
  are never written to the config file. `telex backend show <name>` redacts them.

## Schema and privileges

Set the schema for telex tables with `--schema` when adding the backend. Create
the schema and tables as the role that will own them:

```sh
telex init --backend <name>
```

This connects with the configured credentials, creates the schema and tables or
repairs any that are missing, and surfaces connection or permission errors early.
It needs `CREATE` on the database when the schema does not exist yet, `CREATE` on
the schema, and ownership of its tables. Run it as the same owner every time.

On a store whose owner has run `telex init` with the current telex version,
ordinary commands only read the recorded setup and run no DDL. Clients can then
connect with a runtime role that has only these grants (replace `telex`,
`telex_owner`, and `telex_app` with your schema and roles):

```sql
GRANT USAGE ON SCHEMA telex TO telex_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA telex TO telex_app;
REVOKE INSERT, UPDATE, DELETE
    ON telex.telex_schema_version, telex.telex_schema_meta,
       telex.application_store_identity
    FROM telex_app;
GRANT USAGE ON ALL SEQUENCES IN SCHEMA telex TO telex_app;
-- Cover tables and sequences that a later `telex init` adds:
ALTER DEFAULT PRIVILEGES FOR ROLE telex_owner IN SCHEMA telex
    GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO telex_app;
ALTER DEFAULT PRIVILEGES FOR ROLE telex_owner IN SCHEMA telex
    GRANT USAGE ON SEQUENCES TO telex_app;
```

The schema version and setup records stay read-only for the runtime role because
they decide whether setup runs.

A telex upgrade can add schema objects that a runtime role cannot create; its
commands then fail with an error that names `telex init`. Before upgrading
runtime-role hosts, run the new version's `telex init --backend <name>` as the
owner. Hosts still on an older version that supports runtime roles keep working
on the store, as long as the schema version is unchanged. Releases from before
runtime-role support run setup on every command, so don't roll a runtime-role
host back to one.

To pick up the PostgreSQL lock-order fix, upgrade every CLI, daemon and
application client that writes to the store. Restart running daemons after
upgrading. Even on one host, an old daemon and a new CLI can still deadlock
when acknowledging messages or recording dispositions. PostgreSQL rolls
back one transaction, so the command can fail without committing a partial write.

`station takeover` additionally requires owning the `leases` table or inheriting
its owner's privileges (see [Coordinate multiple sessions](multi-session.md)).

## TLS

Request TLS in the connection string with `sslmode=require`, or a stricter mode
such as `verify-full` with the appropriate root certificate configured for your
environment. Azure Postgres requires TLS.

## Backup

A telex Postgres backend is an ordinary schema in your database. Back it up with
standard Postgres tooling:

```sh
pg_dump --schema telex "postgresql://.../telex" > telex-backup.sql
```

## Multiple machines

Point each machine's telex at the same Postgres backend (same connection string
and schema) to share one durable store and audit trail. Each machine still runs
its own local exchange daemon; the daemon is per user and local, while the store
is the shared Postgres schema.
