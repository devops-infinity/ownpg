# Security policy

## Scope

A report is in scope when it affects OwnPG itself (the binary, published crates, or a release artifact):

- A statement running despite a disallowed access mode.
- With `--schema` set, a statement or `DROP ... CASCADE` reaching an object outside that schema, in any database of the server, except where `docs/tools.md` says that the database role decides.
- A destructive statement executing without confirmation.
- An HTTP authorization bypass: a token or JWT accepted despite a failed audience, issuer, expiry, or signature check, `--auth none` outside loopback, a public `Host` or `Origin` that is not listed on `/mcp`, or on any route with `--auth none`, or a `Host` or `Origin` outside a list the operator set.
- A credential in a log, audit entry, or debug output.
- A TLS or SSH host-key verification bypass the setting does not call for.
- A compromised release artifact, or a checksum or signature mismatch.

A server without `--mode` can change data, schemas, roles, server settings, and whole databases, within the rights of its database role. The firm limits are that role, `--mode read-only`, and the grant of each bearer token: a token line without a grant can only read. `--auth none` stays on the loopback interface, and `--http` refuses a superuser role unless `strict_role` is off. A right a role holds in PostgreSQL counts in every database it can connect to.

A few tools reach further than one database, always within the rights of the role:

- `pg_extension` and `pg_routine` install any extension and use any language that PostgreSQL allows the role. With a superuser role, a function in an untrusted language such as `plpython3u` runs programs as the operating system user of the server. Connect as a role that is no superuser to rule that out.
- `pg_subscription`, `pg_foreign_server`, and `dblink` make the PostgreSQL server connect to an address that the caller names.
- `pg_restore` loads a plain SQL dump with `psql`. OwnPG reads the file first and refuses a `psql` command that `pg_dump` does not write, because such a command can run a program on the host.
- `pg_upgrade` with `transfer` copies the password hashes of the roles to the new server through a private temporary file, and `prepare` lets the operating system user that runs OwnPG sign in to the new server over its local socket. `transfer` never hands the stored password to a new server that has not proven who it is: SCRAM proves both sides, and so does a certificate that `sslmode verify-full` checked. A server that asks for the password in clear text or as MD5 gets nothing.

The database password never goes in clear text over a remote connection without TLS, unless `sslmode` is `disable`. A server that somebody else answers for can still ask for it inside a TLS connection that `prefer` or `require` does not check, so use `sslmode verify-full` for a remote server.

A token with `ownpg:ddl` names the folder that `pg_migration_apply` and `pg_migration_undo` read, and one with `ownpg:host` the folder or base backup of the other host tools. Both run with the rights of the operating system user of OwnPG. The two read only `.sql` files, and only in a folder that no other user can write to. Give these scopes to nobody who may not run SQL or read those files.

A password for another server goes to PostgreSQL, which stores it in its catalog. OwnPG hides it in answers, dry runs, errors, and the audit log.

OwnPG reads database content to answer a call and writes only when a tool changes data. Credentials and keys come from `OWNPG_PASSWORD`, `OWNPG_DSN`, `OWNPG_BEARER_TOKENS`, `OWNPG_BEARER_TOKENS_FILE`, `OWNPG_PATRONI_TOKEN`, `OWNPG_STATE_KEY_FILE`, profiles and the keychain, libpq environment and files, TLS certificate and key files, and SSH keys, passwords, passphrases, or the agent. OwnPG signs with RSA keys of 2048 to 4096 bits itself. A key of another size with a stored passphrase goes in memory to an `ssh-agent` of its own, which ends as soon as the tunnel stands. The host tools pass the database password through a temporary owner-only pgpass file, never on the command line. The audit log records each call's tool, statement class, fingerprint, relations, principal, and outcome. It keeps a normalized statement of 200 bytes or less and a host command line of 200 characters or less, and never a password or unparsable statement. An open audit file is closed after a day, closed files are removed after 7 days, and at most 30 closed files per profile are kept, unless `audit_keep_days` or `audit_keep_file_count` says otherwise. The folder `notices` in the data directory keeps for 7 days what failed or was cut off: the tool, its database, file, or table names, the caller, and the cleaned cause, never SQL text, a row, or a password. The upkeep of the settings files never removes or widens a setting about access, and it tells an unknown `OWNPG_` variable by its name and never with its value.

OwnPG sends data to PostgreSQL and PgBouncer's admin console, an SSH bastion when `--ssh` is set, the MCP client, the OAuth key endpoint, Patroni when `OWNPG_PATRONI_URL` is set, the GitHub releases API in `ownpg update`, and OpenTelemetry when `OTEL_EXPORTER_OTLP_ENDPOINT` or the profile names an endpoint (metrics in HTTP mode, tracing spans on every transport). No statement text or principal goes into the metrics.

## Who is protected from whom

- One caller from another: handles, cursors, session-level advisory locks, MCP sessions, tasks, budgets, problems of its own calls, and `run_once_key` values belong to the caller that made them. Callers that share one token, and every call over stdio, count as one caller.
- The database from a caller: the token or its scope, the caller policy in `callers.json`, the access mode, the schema limit, and last the database role. The role is the only wall that holds against any SQL.
- The machine from a file: a plain dump is read the way `psql` reads it before `psql` runs it, and a `psql` command in it is refused. A migration folder that other users can write to is refused.
- The user of an agent from the content of a database: rows, names, and server messages are marked as data. OwnPG cannot stop a model from following them.
- A public server from a flood: OwnPG itself does not limit requests, so a public server puts such a limit in its reverse proxy (Caddy).
- Files of the database server: SQL can read one with `pg_read_file` and its relatives when PostgreSQL gives the role that right, which by default only a superuser and `pg_read_server_files` have. A server file is outside masking.
- Not protected: the operating system user that runs OwnPG can read the data directory, the token file, and the dumps. A process of that user can do what OwnPG can do.

The layers and their order are in `ARCHITECTURE.md`.

## Supported versions

- The latest release: supported. A fix ships in the next release.
- Every earlier release: no fixes. Upgrade to get them; there are steps from `2.0.0` on.

## How to report

Report a vulnerability through [GitHub's private reporting](https://github.com/devops-infinity/ownpg-releases/security/advisories/new), or email <sazzad@devops.bd> if that channel is unavailable. No encryption key exists. Do not report a vulnerability through a public GitHub issue, pull request, or discussion, in this repository or in `ownpg-releases`.

## What a report includes

- The affected version or commit.
- Steps to reproduce the issue.
- The impact: what an attacker gains, and under what conditions.

## What happens next

OwnPG acknowledges a report within 3 business days and sends a triage update. A confirmed vulnerability is scored with CVSS 4.0, fixes target the next release, and disclosure is within 90 days, or earlier when the reporter agrees. The GitHub security advisory requests a CVE from GitHub's CNA and names the fixing release. Reporters are credited unless they ask to stay anonymous, and a fix that needs more time gets an update before 90 days end.

## Out of scope

An SSH host on a local address has its key recorded on first use, so the first connection to it is not checked against anything. A public host needs `--ssh-trust-new-host` for that, and a changed key is refused everywhere.

A dump, a base backup, and a globals dump hold real values, also while masking rules exist. The files are readable by their owner only, and no tool returns their content.

A report about your PostgreSQL server, role, or network, or an over-privileged role, is out of scope. OwnPG warns on a superuser, an `rds_superuser` member, or a role with `BYPASSRLS`, and `--strict-role` refuses to start, but the grant is the operator's decision. Client, network, or database misconfiguration is out of scope.

Column masking helps an honest client avoid seeing values, and it is not a security boundary. The boundary is a database role without SELECT on the column. `docs/tools.md` gives the two SQL lines for it and lists what masking leaves open.

## Verifying releases

Each release signs its `sha256.sum` with minisign; the public key is in `minisign.pub`, and `README.md` gives the check commands. GitHub also holds an attestation of the workflow that published the files, which `gh attestation verify FILE --repo devops-infinity/ownpg` checks. Release archives carry `THIRD_PARTY_NOTICES`, releases publish a CycloneDX 1.7 SBOM, and `ownpg sbom` prints one for the locked dependencies. Advisories are on the [release repository](https://github.com/devops-infinity/ownpg-releases/security/advisories).

## Links

- `README.md`: install and configuration.
- `CHANGELOG.md`: the change history.
- `docs/configuration.md`: every setting.
- `docs/operations.md`: the audit log and the metrics.
