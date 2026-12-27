# Support

## Where to ask

Open an issue at [devops-infinity/ownpg-releases](https://github.com/devops-infinity/ownpg-releases/issues/new) for a bug or a question. Search open issues first. Read [README.md](README.md) and [docs/troubleshooting.md](docs/troubleshooting.md) before filing; they cover every error code and its remedy.

## Bug or question

- Bug: include the output of `ownpg version` and `ownpg doctor --format json`, the operating system, the PostgreSQL version, steps to reproduce, the expected result, what happened, and the error code.
- Question about your setup: include the output of `ownpg doctor --format json` and the relevant part of `ownpg config show`.
- Both reports mask secrets, and they show host, role, database, and folder names. Replace the ones that should not be public.
- Never post passwords, tokens, or row data in an issue.

## Supported versions

Only the latest release gets fixes. An older one gets them by upgrading, and [UPGRADING.md](UPGRADING.md) has the steps from `2.0.0` on. See [SECURITY.md](SECURITY.md) for the policy.

## Security reports

Do not report a vulnerability in a public issue. Follow [SECURITY.md](SECURITY.md).

## Scope

Support covers OwnPG itself. Your PostgreSQL server, roles, network, and client configuration are outside this project's support.

## Response expectation

OwnPG has one maintainer. Issues are read and answered when time allows; no response time is promised.
