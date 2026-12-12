# Security policy

## Scope

A report is in scope when it affects OwnPG itself (the binary, the published crates, or a release artifact):

- A statement running despite an access mode that does not allow it.
- A statement or a `DROP ... CASCADE` reaching an object outside the served schema.
- A destructive statement executing without the confirmation gate.
- An authorization bypass in HTTP: a bearer token or JWT accepted despite failing an audience, issuer, expiry, or signature check, `--auth none` outside loopback, or a request served despite a `Host` or `Origin` outside the allowed list.
- A credential in a log, an audit-log entry, or a debug output.
- A TLS or SSH host-key verification bypass that the configured setting does not call for.
- A compromised release artifact, or a checksum or signature that does not match.

## Supported versions

Only the most recent release receives security fixes. A fix ships as the next release, and earlier releases get no backports.

## How to report

Report a vulnerability through [GitHub's private reporting](https://github.com/devops-infinity/ownpg-releases/security/advisories/new) on the release repository. If that channel is unavailable, email <sazzad@devops.bd>. Do not report a vulnerability through a public GitHub issue, pull request, or discussion, in this repository or in `ownpg-releases`.

## What a report includes

- The affected version or commit.
- Steps to reproduce the issue.
- The impact: what an attacker gains, and under what conditions.

## What happens next

OwnPG acknowledges a report within 3 business days. A confirmed vulnerability is scored with CVSS 4.0 and disclosed within 90 days. The advisory is a GitHub security advisory with a CVE requested from GitHub's CNA, and it names the release that carries the fix. When a fix needs more time, the report gets an update before the 90 days end.

## Out of scope

A report about your PostgreSQL server, role, or network, or a role granted more privilege than the task needs, is out of scope. OwnPG warns when it connects as a superuser, an `rds_superuser` member, or a role with `BYPASSRLS`, and refuses to start under `--strict-role`, but the grant is the operator's decision. A misconfiguration of your own client, network, or database is out of scope too.

## What OwnPG handles

OwnPG reads database content to answer a tool call and writes only when a tool changes data. Credentials come from `OWNPG_PASSWORD`, `OWNPG_DSN`, a profile in the OS keychain, the libpq files, TLS client certificate and key files, and SSH keys or the agent. The host tools pass the database password through a temporary owner-only pgpass file, never on the command line. The audit log records each call's tool, statement class, structural fingerprint, relations, principal, and outcome. It keeps a normalized statement and a host command line of 200 bytes or less, and never a password or unparsable statement text. Closed audit files are removed after 366 days unless `audit_keep_days` or `audit_keep_file_count` says otherwise. `docs/configuration.md` covers the sources of a secret, and `docs/operations.md` covers the audit log and the metrics.

OwnPG sends SQL to the PostgreSQL server and to PgBouncer's admin console, returns tool results to the MCP client, fetches a JSON Web Key Set in OAuth mode, and sends OpenTelemetry metrics when an OTLP endpoint is set. No statement text or principal goes into the metrics.

## Verifying releases

Each release signs its `sha256.sum` with minisign. The public key is in `minisign.pub` at the repository root, and `README.md` gives the check commands.

## Links

- `README.md`: install and configuration.
- `CHANGELOG.md`: the change history.
- `docs/configuration.md`: every setting.
- `docs/operations.md`: the audit log and the metrics.
