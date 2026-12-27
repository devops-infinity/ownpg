import json
import re
import subprocess

metadata = json.loads(
    subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--locked", "--all-features"],
        check=True,
        capture_output=True,
        text=True,
    ).stdout
)
packages = {package["id"]: package for package in metadata["packages"]}
members = set(metadata["workspace_members"])
untested = set()
for node in metadata["resolve"]["nodes"]:
    if node["id"] not in members:
        continue
    locked = {}
    for dependency in node["deps"]:
        package = packages[dependency["pkg"]]
        locked.setdefault(package["name"], set()).add(package["version"])
    for wanted in packages[node["id"]]["dependencies"]:
        lowest = re.fullmatch(r"\^?(\d+\.\d+\.\d+\S*)", wanted["req"])
        versions = {version.split("+")[0] for version in locked.get(wanted["name"], set())}
        if versions and (lowest is None or lowest.group(1).split("+")[0] not in versions):
            untested.add(f"{wanted['name']} {wanted['req']} is locked at {', '.join(sorted(versions))}")
if untested:
    raise SystemExit(
        "Cargo.toml allows a version that no check ever builds with; raise it to the locked one:\n"
        + "\n".join(sorted(untested))
    )
