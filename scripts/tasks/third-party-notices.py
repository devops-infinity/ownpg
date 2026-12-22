import argparse
import datetime
import json
import os
import re
import subprocess
import sys
from pathlib import Path

COPYRIGHT_LINE = re.compile(r"^[^A-Za-z0-9]*copyright\b", re.IGNORECASE)


def parse_args():
    parser = argparse.ArgumentParser()
    parser.add_argument("output", nargs="?", default="THIRD_PARTY_NOTICES")
    parser.add_argument("--licenses")
    return parser.parse_args()


def generated_date():
    epoch = os.environ.get("SOURCE_DATE_EPOCH", "").strip()
    if epoch:
        try:
            return datetime.datetime.fromtimestamp(
                int(epoch), datetime.timezone.utc
            ).date().isoformat()
        except (ValueError, OverflowError, OSError):
            pass
    return datetime.datetime.now(datetime.timezone.utc).date().isoformat()


def run_cargo(root, command):
    try:
        completed = subprocess.run(
            command,
            cwd=str(root),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            universal_newlines=True,
            encoding="utf-8",
            errors="replace",
            check=False,
        )
    except OSError as error:
        sys.stderr.write(f"error: could not run {command[0]}: {error}\n")
        raise SystemExit(1)
    if completed.returncode != 0:
        if completed.stderr:
            sys.stderr.write(completed.stderr)
        else:
            sys.stderr.write(f"error: {command[0]} failed with exit {completed.returncode}\n")
        raise SystemExit(completed.returncode)
    try:
        return json.loads(completed.stdout)
    except json.JSONDecodeError as error:
        sys.stderr.write(f"error: {command[0]} returned invalid JSON: {error}\n")
        raise SystemExit(1)


def run_cargo_about(root):
    return run_cargo(root, ["cargo", "about", "generate", "--format", "json", "--locked"])


def run_cargo_metadata(root):
    return run_cargo(root, ["cargo", "metadata", "--format-version", "1", "--locked"])


def parse_quoted(line):
    parts = line.split('"', 2)
    return parts[1] if len(parts) == 3 else ""


def parse_lock(path):
    packages = []
    current = None
    in_dependencies = False
    for raw in path.read_text(encoding="utf-8").splitlines():
        line = raw.strip()
        if line == "[[package]]":
            if current is not None:
                packages.append(current)
            current = {"name": "", "version": "", "source": None, "dependencies": []}
            in_dependencies = False
        elif current is None:
            continue
        elif in_dependencies:
            if line == "]":
                in_dependencies = False
            elif line.startswith('"') and line.endswith('",'):
                current["dependencies"].append(line[1:-2])
            elif line.startswith('"') and line.endswith('"'):
                current["dependencies"].append(line[1:-1])
        elif line.startswith("name = "):
            current["name"] = parse_quoted(line)
        elif line.startswith("version = "):
            current["version"] = parse_quoted(line)
        elif line.startswith("source = "):
            current["source"] = parse_quoted(line)
        elif line.startswith("dependencies = ["):
            rest = line[len("dependencies = [") :].strip()
            if rest == "]":
                continue
            in_dependencies = True
            if rest.endswith("]"):
                in_dependencies = False
                rest = rest[:-1].strip()
            for token in rest.split(","):
                token = token.strip()
                if token.startswith('"') and token.endswith('"'):
                    current["dependencies"].append(token[1:-1])
    if current is not None:
        packages.append(current)
    return packages


def split_lock_dependency(spec):
    if " " in spec:
        name, version = spec.split(" ", 1)
        return name, version.strip()
    return spec, None


def direct_pairs(about, lock_packages):
    workspace_names = {
        entry["package"]["name"]
        for entry in about.get("crates", [])
        if entry["package"].get("source") is None
    }
    direct_names = set()
    for entry in about.get("crates", []):
        package = entry["package"]
        if package.get("source") is not None:
            continue
        for dependency in package.get("dependencies", []):
            if dependency.get("kind", "normal") != "dev":
                direct_names.add(dependency["name"])
    by_name = {}
    for package in lock_packages:
        by_name.setdefault(package["name"], []).append(package)
    direct = set()
    for workspace_name in workspace_names:
        for package in by_name.get(workspace_name, []):
            for spec in package["dependencies"]:
                name, version = split_lock_dependency(spec)
                if name not in direct_names or name in workspace_names:
                    continue
                candidates = [
                    candidate
                    for candidate in by_name.get(name, [])
                    if candidate["source"] is not None
                ]
                if version is not None:
                    for candidate in candidates:
                        if candidate["version"] == version:
                            direct.add((name, candidate["version"]))
                elif len(candidates) == 1:
                    direct.add((name, candidates[0]["version"]))
    return direct


def normalized_license(entry):
    package = entry["package"]
    license_expression = package.get("license") or entry.get("license") or "Unknown"
    return " ".join(str(license_expression).split())


def is_notice_file(path):
    if not path:
        return False
    return Path(str(path)).name.upper().startswith("NOTICE")


def copyright_line(package, license_indexes, license_entries):
    lines = []
    for index in license_indexes:
        text = license_entries[index][0].get("text", "")
        for raw in text.splitlines():
            line = raw.strip()
            if COPYRIGHT_LINE.match(line):
                cleaned = re.sub(
                    r"^[^A-Za-z0-9]*copyright\b[\s:.-]*", "", line, flags=re.IGNORECASE
                ).strip()
                copyright_holder = cleaned or line
                if copyright_holder not in lines:
                    lines.append(copyright_holder)
                if len(lines) == 3:
                    break
        if len(lines) == 3:
            break
    if lines:
        return "; ".join(lines)
    authors = package.get("authors") or []
    if authors:
        return "; ".join(authors)
    return "see license text"


def render(about, lock_packages, output_name):
    third_party_crates = []
    for entry in about.get("crates", []):
        package = entry["package"]
        if package.get("source") is None:
            continue
        third_party_crates.append(entry)
    direct = direct_pairs(about, lock_packages)
    license_entries = []
    crate_licenses = {}
    for license_entry in about.get("licenses", []):
        used_by = []
        seen = set()
        for used in license_entry.get("used_by", []):
            package = used["crate"]
            if package.get("source") is None:
                continue
            key = (package["name"], package["version"])
            if key in seen:
                continue
            seen.add(key)
            used_by.append(package)
        if not used_by:
            continue
        index = len(license_entries)
        license_entries.append((license_entry, used_by))
        for package in used_by:
            crate_licenses.setdefault(
                (package["name"], package["version"]), []
            ).append(index)

    lines = [
        "OwnPG third-party notices",
        "",
        f"Generator: python3 scripts/tasks/third-party-notices.py {output_name}",
        "Data source: cargo about generate --format json --locked",
        f"Generated on: {generated_date()}",
        "",
        "Overview",
    ]
    counts = {}
    names = {}
    for license_entry, used_by in license_entries:
        license_id = license_entry.get("id") or license_entry.get("name")
        names.setdefault(license_id, license_entry.get("name"))
        counts.setdefault(license_id, set()).update(
            (package["name"], package["version"]) for package in used_by
        )
    for license_id in sorted(counts, key=lambda key: (-len(counts[key]), str(names[key]))):
        lines.append(f"- {names[license_id]} ({license_id}): {len(counts[license_id])} crates")
    lines.extend(["", f"Third-party components ({len(third_party_crates)})", ""])
    for entry in sorted(
        third_party_crates, key=lambda item: (item["package"]["name"], item["package"]["version"])
    ):
        package = entry["package"]
        name = package["name"]
        version = package["version"]
        key = (name, version)
        kind = "direct dependency" if key in direct else "transitive dependency"
        indexes = crate_licenses.get(key, [])
        lines.append(f"- {name} {version} ({kind})")
        lines.append(f"  - SPDX: {normalized_license(entry)}")
        lines.append(f"  - Copyright: {copyright_line(package, indexes, license_entries)}")
        source = (
            package.get("repository")
            or package.get("homepage")
            or f"https://crates.io/crates/{name}/{version}"
        )
        lines.append(f"  - Source: {source}")
        license_ids = []
        for index in indexes:
            license_entry = license_entries[index][0]
            license_id = license_entry.get("id") or license_entry.get("name")
            if license_id not in license_ids:
                license_ids.append(license_id)
        if license_ids:
            lines.append(f"  - License texts: {', '.join(license_ids)}")
        if any(
            is_notice_file(license_entries[index][0].get("source_path"))
            for index in indexes
        ):
            lines.append("  - Upstream notice: included below")
    lines.extend(["", "License texts", ""])
    for license_entry, used_by in license_entries:
        heading = (
            "Upstream notice"
            if is_notice_file(license_entry.get("source_path"))
            else "License text"
        )
        lines.append("-" * 80)
        lines.append(
            f"{heading}: {license_entry.get('name')} ({license_entry.get('id')})"
        )
        lines.append("Used by:")
        for package in sorted(used_by, key=lambda item: (item["name"], item["version"])):
            key = (package["name"], package["version"])
            kind = "direct dependency" if key in direct else "transitive dependency"
            lines.append(f"- {package['name']} {package['version']} ({kind})")
        lines.append("")
        lines.append(license_entry.get("text", "").rstrip())
        lines.append("")
    return "\n".join(lines).rstrip() + "\n"


def license_map(metadata):
    mapping = {}
    for package in metadata.get("packages", []):
        if package.get("source") is None:
            continue
        license_text = " ".join(str(package.get("license") or "").split())
        if not license_text:
            continue
        mapping[f"{package['name']}@{package['version']}"] = license_text
    return mapping


def main():
    args = parse_args()
    root = Path(__file__).resolve().parents[2]
    about = run_cargo_about(root)
    lock_packages = parse_lock(root / "Cargo.lock")
    output_path = Path(args.output)
    if not output_path.is_absolute():
        output_path = root / output_path
    try:
        output_path.write_text(
            render(about, lock_packages, output_path.name),
            encoding="utf-8",
        )
    except OSError as error:
        sys.stderr.write(f"error: could not write {output_path}: {error}\n")
        raise SystemExit(1)
    if args.licenses:
        licenses = Path(args.licenses)
        if not licenses.is_absolute():
            licenses = root / licenses
        mapping = license_map(run_cargo_metadata(root))
        try:
            licenses.write_text(
                json.dumps(dict(sorted(mapping.items())), indent=2) + "\n",
                encoding="utf-8",
            )
        except OSError as error:
            sys.stderr.write(f"error: could not write {licenses}: {error}\n")
            raise SystemExit(1)


if __name__ == "__main__":
    main()
