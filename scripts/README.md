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
- `scripts/release.sh`
  - `cut`: `bash scripts/tasks/release.sh`

Every script takes `--dry-run`, `--json`, `--list`, `--keep-going`, `--strict`, `--skip STEP`, `--yes`, `-v`, and step names.

The last result of each script is in `.git/devkit/VERB.json`.

Exit codes: 0 ok, 1 step failed, 2 usage, 3 missing tool, 4 service down, 5 config, 6 port busy, 7 refused, 8 timeout, 130 interrupted, 143 terminated.
