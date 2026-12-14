# Upgrading OwnPG

OwnPG 2.0.0 is the supported baseline. Releases before 2.0.0 are retired: they receive no security fixes and have no supported upgrade path.

## Installing 2.0.0 from an earlier release

Remove the earlier binary and install 2.0.0 with one of the methods in [README.md](README.md#install). To reuse connections and audit logs, keep the profile file and data directory; `ownpg config path` prints both.

Check the result with:

```bash
ownpg --version
ownpg doctor --database <database> --user <role>
```

`ownpg --version` prints `ownpg 2.0.0` and the build date. `ownpg doctor` reports whether the connection and resolved settings work.
