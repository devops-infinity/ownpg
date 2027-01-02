# Scripts

Stack: rust, docker. This file is generated from `devkit.toml`, so change that file and run the kit sync.

Lifecycle order: setup, doctor, dev, verify, install, smoke, rehearse, release, publish.

- `scripts/setup.sh`
  - `machine`: `bash scripts/tasks/setup.sh`
- `scripts/doctor.sh`
  - checks the tools, services, and files
- `scripts/verify.sh`
  - `gate`: `bash scripts/tasks/verify.sh`
- `scripts/install.sh`
  - `build`: `bash scripts/tasks/install.sh`
- `scripts/smoke.sh`
  - `server`: `bash scripts/tasks/smoke.sh`
- `scripts/rehearse.sh`
  - `end-to-end`: `bash scripts/tasks/rehearse.sh`
  - `artifacts`: `bash scripts/tasks/rehearse-artifacts.sh`
- `scripts/release.sh`
  - `prepare` (manual): `bash scripts/tasks/release-prepare.sh`
  - `rehearsal` (manual): `bash scripts/tasks/release-rehearsal.sh`
  - `cut` (manual, remote): `bash scripts/tasks/release.sh`
  - `resume` (manual, remote): `bash scripts/tasks/release.sh --resume`
  - `yank` (manual, remote): `bash scripts/tasks/release-yank.sh --yank`
  - `unyank` (manual, remote): `bash scripts/tasks/release-yank.sh --unyank`

Every script takes `--dry-run`, `--json`, `--list`, `--last`, `--schema`, `--keep-going`, `--strict`, `--skip STEP`, `--yes`, `--approve ID`, `-v`, and step names. `verify` also takes `--changed` and `--parallel`, and `dev` takes `--fresh`.

A destructive step runs with `--yes`. A remote step runs with `--approve ID`, and `--dry-run` prints that id.

`--last` prints the last result of a script, and says so when that run was cut off.

Exit codes: 0 ok, 1 step failed, 2 usage, 3 missing tool, 4 service down, 5 config, 6 port busy, 7 refused, 8 timeout, 130 interrupted, 143 terminated.
