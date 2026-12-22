# Security policy

## Scope

A report is in scope when it affects OwnPG itself (the binary, published crates, or a release artifact):

- A statement running despite a disallowed access mode.
- A statement or `DROP ... CASCADE` reaching an object outside the served schema.
- A destructive statement executing without confirmation.
- An HTTP authorization bypass: a token or JWT accepted despite a failed audience, issuer, expiry, or signature check, `--auth none` outside loopback, or a disallowed `Host` or `Origin`.
- A credential in a log, audit entry, or debug output.
- A TLS or SSH host-key verification bypass the setting does not call for.
- A compromised release artifact, or a checksum or signature mismatch.

OwnPG reads database content to answer a call and writes only when a tool changes data. Credentials and keys come from `OWNPG_PASSWORD`, `OWNPG_DSN`, `OWNPG_BEARER_TOKENS`, `OWNPG_BEARER_TOKENS_FILE`, `OWNPG_PATRONI_TOKEN`, `OWNPG_STATE_KEY_FILE`, profiles and the keychain, libpq environment and files, TLS certificate and key files, and SSH keys, passwords, passphrases, or the agent. The host tools pass the database password through a temporary owner-only pgpass file, never on the command line. The audit log records each call's tool, statement class, fingerprint, relations, principal, and outcome. It keeps a normalized statement of 200 bytes or less and a host command line of 200 characters or less, and never a password or unparsable statement. Closed audit files are removed after 366 days, and at most 30 closed files per profile are kept, unless `audit_keep_days` or `audit_keep_file_count` says otherwise.

OwnPG sends data to PostgreSQL and PgBouncer's admin console, an SSH bastion when `--ssh` is set, the MCP client, the OAuth key endpoint, Patroni when `OWNPG_PATRONI_URL` is set, the GitHub releases API in `ownpg update`, and OpenTelemetry when `OTEL_EXPORTER_OTLP_ENDPOINT` is set (metrics in HTTP mode, tracing spans on every transport). No statement text or principal goes into the metrics.

## Supported versions

- `2.0.0` and later 2.x releases: supported. Fixes ship in the next release; earlier releases get none.
- Releases before `2.0.0`: unsupported.

## How to report

Report a vulnerability through [GitHub's private reporting](https://github.com/devops-infinity/ownpg-releases/security/advisories/new), or email <sazzad@devops.bd> if that channel is unavailable. No encryption key exists. Do not report a vulnerability through a public GitHub issue, pull request, or discussion, in this repository or in `ownpg-releases`.

## What a report includes

- The affected version or commit.
- Steps to reproduce the issue.
- The impact: what an attacker gains, and under what conditions.

## What happens next

OwnPG acknowledges a report within 3 business days and sends a triage update. A confirmed vulnerability is scored with CVSS 4.0, fixes target the next release, and disclosure is within 90 days, or earlier when the reporter agrees. The GitHub security advisory requests a CVE from GitHub's CNA and names the fixing release. Reporters are credited unless they ask to stay anonymous, and a fix that needs more time gets an update before 90 days end.

## Out of scope

A report about your PostgreSQL server, role, or network, or an over-privileged role, is out of scope. OwnPG warns on a superuser, an `rds_superuser` member, or a role with `BYPASSRLS`, and `--strict-role` refuses to start, but the grant is the operator's decision. Client, network, or database misconfiguration is out of scope.

Column masking helps an honest client avoid seeing values, and it is not a security boundary. The boundary is a database role without SELECT on the column. `docs/tools.md` gives the two SQL lines for it and lists what masking leaves open.

## Verifying releases

Each release signs its `sha256.sum` with minisign; the public key is in `minisign.pub`, and `README.md` gives the check commands. Release archives carry `THIRD_PARTY_NOTICES`, releases publish a CycloneDX 1.7 SBOM, and `ownpg sbom` prints one for the locked dependencies. Advisories are on the [release repository](https://github.com/devops-infinity/ownpg-releases/security/advisories).

## Links

- `README.md`: install and configuration.
- `CHANGELOG.md`: the change history.
- `docs/configuration.md`: every setting.
- `docs/operations.md`: the audit log and the metrics.
