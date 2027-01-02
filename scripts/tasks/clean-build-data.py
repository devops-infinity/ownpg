#!/usr/bin/env python3
"""Clean what a Rust project no longer needs out of its target/ folder.

It removes raw coverage files, the files of versions older than the newest release tag,
builds that a newer build replaced, builds nothing has used for days, and then the oldest
builds until the folder is under its limit. It leaves every other folder alone, and it
does nothing to the builds while cargo works in the project.

Shared task of the standardizing-dev-scripts kit. Change it there, then run kit.py sync.
"""

import argparse
import fcntl
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SECONDS_PER_DAY = 86400
GIGABYTE = 1 << 30
REPLACED_BUILD_DAYS = 2
MAX_DEPTH = 4
LOCK_FILES = (".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock")
FOLDER_VARIABLES = ("CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR")
BUILD_PROGRAMS = ("cargo", "rustc", "rustdoc", "clippy-driver")
RELEASE_FOLDER = re.compile(r"distrib|dist-manifests|release-signature|registry(-.+)?")
VERSIONED_FOLDERS = ("package", "semver-checks")
UNIT_HASH = re.compile(r"[0-9a-f]{16}")
VERSION = re.compile(r"(?<![0-9.])(\d+)\.(\d+)\.(\d+)(?![0-9])")
PACKED_VERSION = re.compile(r"-(\d+)_(\d+)_(\d+)-")
RELEASE_TAG = re.compile(r"v(\d+)\.(\d+)\.(\d+)")
SAME_BUILD_KEYS = (
    "rustc",
    "features",
    "declared_features",
    "target",
    "profile",
    "path",
    "rustflags",
    "config",
    "compile_kind",
)
COVERAGE_REASON = "raw coverage files"
RELEASES_REASON = "files of earlier versions"
BUILDS_REASON = "old builds"
TEST_FILES_REASON = "old temporary files of tests"
EVERYTHING_REASON = "all build data"


class Stop(Exception):
    pass


class Unit:
    def __init__(
        self, paths, used_at, fingerprint=None, name="", own_hash=None, package=""
    ):
        self.paths = paths
        self.used_at = used_at
        self.is_finished = fingerprint is not None
        fingerprint = fingerprint or {}
        self.needs = [need[3] for need in fingerprint.get("deps", [])]
        self.own_hash = own_hash
        self.package = package
        self.key = (
            package,
            name,
            *(json.dumps(fingerprint.get(key)) for key in SAME_BUILD_KEYS),
        )
        self.is_replaced = True
        self.order = 0


class Removals:
    def __init__(self, target):
        self.device = target.stat().st_dev
        self.reasons_by_path = {}

    def add(self, reason, *paths):
        for path in paths:
            if path.lstat().st_dev == self.device:
                self.reasons_by_path.setdefault(path, reason)

    def sizes(self):
        """Space per reason. A file inside a folder that goes too counts for the first reason only."""
        bytes_by_reason, counted_inodes = {}, set()
        for path, reason in self.reasons_by_path.items():
            bytes_by_reason[reason] = bytes_by_reason.get(reason, 0) + size_of(path, counted_inodes)
        return bytes_by_reason

    def carry_out(self):
        problems = []
        for path in self.reasons_by_path:
            try:
                remove(path)
            except FileNotFoundError:
                continue
            except OSError as error:
                problems.append(f"{path}: {error.strerror}")
        return problems


def say(tag, text):
    sys.stderr.write(f"[{tag}] {text}\n")
    sys.stderr.flush()


def format_size(byte_count):
    if byte_count >= GIGABYTE:
        return f"{byte_count / GIGABYTE:.1f} GB"
    return f"{byte_count / (1 << 20):.1f} MB"


def children(folder):
    try:
        with os.scandir(folder) as directory_entries:
            return sorted(directory_entries, key=lambda directory_entry: directory_entry.name)
    except (FileNotFoundError, NotADirectoryError, PermissionError):
        return []


def subfolders(folder):
    return [
        Path(directory_entry.path)
        for directory_entry in children(folder)
        if directory_entry.is_dir(follow_symlinks=False)
    ]


def files_below(folder):
    pending_folders = [folder]
    while pending_folders:
        for directory_entry in children(pending_folders.pop()):
            if directory_entry.is_dir(follow_symlinks=False):
                pending_folders.append(directory_entry.path)
            elif directory_entry.is_file(follow_symlinks=False):
                yield directory_entry


def statuses(path):
    status = path.lstat()
    if not stat.S_ISDIR(status.st_mode):
        return [status]
    file_statuses = []
    for directory_entry in files_below(path):
        try:
            file_statuses.append(directory_entry.stat(follow_symlinks=False))
        except FileNotFoundError:
            continue
    return file_statuses


def size_of(path, counted_inodes=None):
    """Space that comes back when the path goes: a file with a second link stays."""
    counted_inodes = set() if counted_inodes is None else counted_inodes
    try:
        bytes_by_inode = {
            status.st_ino: status.st_blocks * 512
            for status in statuses(path)
            if status.st_nlink == 1 and status.st_ino not in counted_inodes
        }
    except FileNotFoundError:
        return 0
    counted_inodes.update(bytes_by_inode)
    return sum(bytes_by_inode.values())


def folder_size(folder):
    blocks_by_inode = {status.st_ino: status.st_blocks for status in statuses(folder)}
    return sum(blocks_by_inode.values()) * 512


def last_changed_at(path):
    modified_times = [status.st_mtime for status in statuses(path)]
    return max(modified_times, default=path.lstat().st_mtime)


def remove(path):
    if path.is_symlink() or not path.is_dir():
        path.unlink()
        return
    # Cargo trusts a unit as long as its fingerprint is there, also when a stopped removal left half of it.
    fingerprint = path / "fingerprint"
    if fingerprint.is_dir() and not fingerprint.is_symlink():
        shutil.rmtree(fingerprint)
    shutil.rmtree(path)


def target_folder():
    if not (ROOT / "Cargo.toml").is_file():
        raise Stop(f"{ROOT} holds no Cargo.toml, so nothing was cleaned")
    target = ROOT / "target"
    for name in FOLDER_VARIABLES:
        if os.environ.get(name) and Path(ROOT, os.environ[name]) != target:
            raise Stop(f"{name} names another folder, so no build data was cleaned")
    if target.is_symlink():
        raise Stop("target is a link, so it is left alone")
    if not target.is_dir():
        return None
    return target


def is_inside(path, folder):
    return path == str(folder) or path.startswith(f"{folder}{os.sep}")


def linux_programs():
    for process_folder in Path("/proc").iterdir():
        if not process_folder.name.isdigit():
            continue
        try:
            name = (process_folder / "comm").read_text().strip()
            if name.startswith(BUILD_PROGRAMS):
                command_line = (process_folder / "cmdline").read_bytes().decode(errors="replace")
                yield name, [os.readlink(process_folder / "cwd"), *command_line.split("\0")]
        except OSError:
            continue


def other_programs():
    listing = subprocess.run(
        ["lsof", "-a", "-d", "cwd", "-c", f"/^({'|'.join(BUILD_PROGRAMS)})/", "-Fcn"],
        capture_output=True,
        text=True,
        check=False,
    )
    name = ""
    for line in listing.stdout.splitlines():
        if line.startswith("c"):
            name = line[1:]
        elif line.startswith("n"):
            yield name, [line[1:]]


def programs_at_work():
    """Names of the build programs that run in this project, tests included."""
    programs = linux_programs() if Path("/proc/self/cwd").exists() else other_programs()
    try:
        return sorted(
            {name for name, places in programs if any(is_inside(place, ROOT) for place in places)}
        )
    except FileNotFoundError:
        return ["a program that cannot be named without lsof"]


def hold_locks(profiles):
    """Take the locks of cargo, so a build that starts now waits. None when one is taken."""
    held_locks = []
    for profile in profiles:
        for name in LOCK_FILES:
            try:
                lock = os.open(profile / name, os.O_RDWR | os.O_NOFOLLOW)
            except OSError:
                continue
            held_locks.append(lock)
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                for held_lock in held_locks:
                    os.close(held_lock)
                return None
    return held_locks


def is_profile(folder):
    return any((folder / name).exists() for name in (".fingerprint", *LOCK_FILES))


def find_folders(folder, depth=0):
    """Split a target folder into cargo's profile folders and everything else."""
    profiles, other_folders = [], []
    for child in subfolders(folder):
        if is_profile(child):
            profiles.append(child)
            continue
        nested_folders = ([], [])
        if child.name not in VERSIONED_FOLDERS and depth < MAX_DEPTH:
            nested_folders = find_folders(child, depth + 1)
        if nested_folders[0]:
            profiles += nested_folders[0]
            other_folders += nested_folders[1]
        else:
            other_folders.append(child)
    return profiles, other_folders


def read_without_touching(path):
    """Cargo's own reading dates a unit through the access time, so this one leaves it as it was."""
    previous_status = path.stat()
    descriptor = os.open(path, os.O_RDONLY | getattr(os, "O_NOATIME", 0))
    with os.fdopen(descriptor, encoding="utf-8") as stream:
        text = stream.read()
    if path.stat().st_atime_ns != previous_status.st_atime_ns:
        os.utime(path, ns=(previous_status.st_atime_ns, previous_status.st_mtime_ns))
    return text


def read_unit(package, folder, paths):
    used_at, names = 0, []
    for directory_entry in children(folder):
        status = directory_entry.stat(follow_symlinks=False)
        used_at = max(used_at, status.st_atime, status.st_mtime)
        names.append(directory_entry.name)
    for name in names:
        if not name.endswith(".json"):
            continue
        try:
            fingerprint = json.loads(read_without_touching(folder / name))
            hash_text = read_without_touching(folder / name[:-5]).strip()
            own_hash = int.from_bytes(bytes.fromhex(hash_text), "little")
            return Unit(paths, used_at, fingerprint, name, own_hash, package)
        except (OSError, ValueError, AttributeError, TypeError, IndexError):
            return Unit(paths, used_at, {}, name, package=package)
    return Unit(paths, used_at)


def units_by_package(profile):
    """The layout of cargo since build/PACKAGE/HASH holds a whole unit."""
    for package in subfolders(profile / "build"):
        for folder in subfolders(package):
            if UNIT_HASH.fullmatch(folder.name):
                yield read_unit(package.name, folder / "fingerprint", [folder])


def hash_in(name):
    stem = name.split(".")[0]
    found = stem[-16:]
    return found if stem[-17:-16] == "-" and UNIT_HASH.fullmatch(found) else None


def units_by_kind(profile):
    """The earlier layout, which the oldest supported Rust still writes: .fingerprint, deps, build."""
    paths_by_hash = {}
    for part in ("deps", "build"):
        for entry in children(profile / part):
            if hash_in(entry.name) and not entry.is_symlink():
                paths_by_hash.setdefault(hash_in(entry.name), []).append(Path(entry.path))
    for folder in subfolders(profile / ".fingerprint"):
        paths = paths_by_hash.pop(hash_in(folder.name), [])
        yield read_unit(folder.name[:-17], folder, [folder, *paths])
    for paths in paths_by_hash.values():
        yield Unit(paths, 0)


def units_by_hash(units):
    hash_groups = {}
    for unit in units:
        if unit.is_finished:
            hash_groups.setdefault(unit.own_hash, []).append(unit)
    return hash_groups


def needed_by(unit, by_hash):
    return [needed for need in unit.needs for needed in by_hash.get(need, ())]


def project_packages():
    """Packages that Cargo.lock lists without a source are code of this project."""
    try:
        lock_text = (ROOT / "Cargo.lock").read_text(encoding="utf-8")
    except OSError:
        return None
    package_blocks = lock_text.split("[[package]]")[1:]
    names = (re.search(r'^name = "(.+)"$', package_block, re.MULTILINE) for package_block in package_blocks)
    return {
        name[1]
        for name, package_block in zip(names, package_blocks)
        if name and not re.search(r"^source = ", package_block, re.MULTILINE)
    }


def mark_replaced(units, by_hash, packages):
    """A unit is still needed when the newest build of some project code uses it."""
    newest_units = {}
    for unit in units:
        is_project_code = packages is None or unit.package in packages
        if is_project_code and unit.used_at >= newest_units.get(unit.key, unit).used_at:
            newest_units[unit.key] = unit
    pending_units = list(newest_units.values())
    while pending_units:
        unit = pending_units.pop()
        if unit.is_replaced:
            unit.is_replaced = False
            pending_units += needed_by(unit, by_hash)


def date_by_users(units, by_hash):
    """A unit counts as used when a unit that needs it was, and it goes after that one."""
    user_counts = dict.fromkeys(units, 0)
    for unit in units:
        for needed in needed_by(unit, by_hash):
            user_counts[needed] += 1
    pending_units = [unit for unit in units if not user_counts[unit]]
    order = 0
    while pending_units:
        unit = pending_units.pop()
        unit.order = order = order + 1
        for needed in needed_by(unit, by_hash):
            needed.used_at = max(needed.used_at, unit.used_at)
            user_counts[needed] -= 1
            if not user_counts[needed]:
                pending_units.append(needed)


def date_by_change(units):
    """Without one fingerprint in a profile, cargo writes a form that only its dates tell about."""
    for unit in units:
        unit.used_at = max(last_changed_at(path) for path in unit.paths)
        unit.is_finished = True


def incremental_caches(profile):
    for folder in subfolders(profile / "incremental"):
        yield Unit([folder], last_changed_at(folder), {})


def read_units(profiles):
    """The units of all profiles together, because a cross build needs units of the host."""
    by_profile, packages = {}, project_packages()
    for profile in profiles:
        units = [*units_by_package(profile), *units_by_kind(profile)]
        if not any(unit.is_finished for unit in units):
            date_by_change(units)
        for unit in units:
            unit.key = (profile, *unit.key)
        by_profile[profile] = units
    units = [unit for profile_units in by_profile.values() for unit in profile_units]
    by_hash = units_by_hash(units)
    mark_replaced(units, by_hash, packages)
    date_by_users(units, by_hash)
    for profile, profile_units in by_profile.items():
        profile_units += incremental_caches(profile)
    return by_profile


def choose_builds(profiles, stale_days, removals):
    """Pick the builds that go in any case, and give back the rest with the oldest first."""
    now, kept_units = time.time(), []
    for profile, units in read_units(profiles).items():
        remaining_units = []
        for unit in units:
            idle_days = (now - unit.used_at) / SECONDS_PER_DAY
            is_old = idle_days > stale_days or (
                unit.is_replaced and idle_days > REPLACED_BUILD_DAYS
            )
            if is_old or not unit.is_finished:
                removals.add(BUILDS_REASON, *unit.paths)
            else:
                remaining_units.append(unit)
        if not remaining_units:
            removals.add(BUILDS_REASON, *leftovers(profile, now - stale_days * SECONDS_PER_DAY))
        kept_units += remaining_units
    return sorted(kept_units, key=lambda unit: (not unit.is_replaced, unit.used_at, unit.order))


def leftovers(profile, cutoff_at):
    return [
        Path(directory_entry.path)
        for directory_entry in children(profile)
        if directory_entry.is_file(follow_symlinks=False)
        and directory_entry.name not in LOCK_FILES
        and directory_entry.stat(follow_symlinks=False).st_mtime < cutoff_at
    ]


def newest_release():
    try:
        listing = subprocess.run(
            ["git", "-C", str(ROOT), "tag", "--list", "v[0-9]*"],
            capture_output=True,
            text=True,
            check=False,
        )
    except FileNotFoundError:
        return None
    tag_matches = (RELEASE_TAG.fullmatch(line) for line in listing.stdout.split())
    return max((as_version(tag) for tag in tag_matches if tag), default=None)


def as_version(match):
    return tuple(int(part) for part in match.groups())


def version_in(name):
    match = PACKED_VERSION.search(name) or VERSION.search(name)
    return as_version(match) if match else None


def folder_version(folder):
    if version_in(folder.name):
        return version_in(folder.name)
    child_paths = [Path(directory_entry.path) for directory_entry in children(folder)]
    for path in child_paths:
        if path.name.endswith("dist-manifest.json"):
            try:
                manifest = json.loads(path.read_text(encoding="utf-8"))
                tag = RELEASE_TAG.fullmatch(str(manifest.get("announcement_tag")))
            except (OSError, ValueError, AttributeError):
                continue
            if tag:
                return as_version(tag)
    return max(filter(None, (version_in(path.name) for path in child_paths)), default=None)


def choose_other_folders(folders, stale_days, removals):
    newest_version, cutoff_at = newest_release(), time.time() - stale_days * SECONDS_PER_DAY
    pending_paths = list(folders)
    while pending_paths:
        path = pending_paths.pop()
        if path.is_dir() and path.name in (*VERSIONED_FOLDERS, "cache"):
            pending_paths += [
                Path(directory_entry.path)
                for directory_entry in children(path)
                if not directory_entry.is_symlink() and directory_entry.name not in LOCK_FILES
            ]
            continue
        is_release = bool(RELEASE_FOLDER.fullmatch(path.name))
        version = folder_version(path) if is_release else version_in(path.name)
        if newest_version and version and version < newest_version:
            removals.add(RELEASES_REASON, path)
        elif not is_release and not version and last_changed_at(path) < cutoff_at:
            removals.add(TEST_FILES_REASON if path.name == "tmp" else BUILDS_REASON, path)


def choose_over_limit(target, kept_units, limit_gb, removals):
    if limit_gb is None:
        return
    total_bytes = folder_size(target) - sum(removals.sizes().values())
    for unit in kept_units:
        if total_bytes <= limit_gb * GIGABYTE:
            return
        total_bytes -= sum(size_of(path) for path in unit.paths)
        removals.add(BUILDS_REASON, *unit.paths)


def clean_coverage(target, removals):
    if any(name.startswith("cargo-llvm-cov") for name in programs_at_work()):
        say("INFO", "a coverage run is going on, so its raw files stay")
        return
    removals.add(
        COVERAGE_REASON,
        *(
            Path(directory_entry.path)
            for directory_entry in files_below(target)
            if directory_entry.name.endswith(".profraw")
        ),
    )


def choose_all(target, options, removals):
    """Returns the locks of cargo, which stay taken until the removal is over."""
    running_programs = programs_at_work()
    profiles, others = find_folders(target)
    locks = None if running_programs else hold_locks(profiles)
    if locks is None:
        program_list = f" ({', '.join(running_programs)})" if running_programs else ""
        say(
            "WARNING",
            f"a build of this project is running{program_list}, so the old builds stay until the next run",
        )
        return []
    if options.everything:
        removals.add(
            EVERYTHING_REASON,
            *(Path(directory_entry.path) for directory_entry in children(target) if not directory_entry.is_symlink()),
        )
        return locks
    kept_units = choose_builds(profiles, options.stale_days, removals)
    choose_other_folders(others, options.stale_days, removals)
    choose_over_limit(target, kept_units, options.limit_gb, removals)
    return locks


def report(sizes, size_before, size_after, options):
    summary = ", ".join(
        f"{reason} {format_size(size)}" for reason, size in sizes.items()
    )
    if options.dry_run and summary:
        say("INFO", f"would clean {summary} from target/, which holds {size_before}")
    elif summary:
        report_tag = "PLAN" if os.environ.get("DEVKIT_VERB") else "SUCCESS"
        say(report_tag, f"cleaned target/: {summary}; {size_before} before, {size_after} now")
    elif not options.coverage_only:
        say("INFO", f"nothing old to clean; target/ holds {size_before}")


def clean(options):
    target = target_folder()
    if target is None:
        if not options.coverage_only:
            say("INFO", "there is no target/ folder, so there is nothing to clean")
        return 0
    removals = Removals(target)
    clean_coverage(target, removals)
    locks = [] if options.coverage_only else choose_all(target, options, removals)
    sizes, size_before = removals.sizes(), format_size(folder_size(target))
    problems = [] if options.dry_run else removals.carry_out()
    report(sizes, size_before, format_size(folder_size(target)), options)
    for lock in locks:
        os.close(lock)
    if problems:
        say("WARNING", f"{len(problems)} entries could not be removed: {problems[0]}")
    return 1 if problems else 0


def size_limit(text):
    if text == "off":
        return None
    if not re.fullmatch(r"\d{1,6}", text):
        raise argparse.ArgumentTypeError(
            f"it takes a whole number of gigabytes or off, not {text}"
        )
    return int(text)


def day_count(text):
    if not re.fullmatch(r"\d{1,5}", text):
        raise argparse.ArgumentTypeError(f"it takes a whole number of days, not {text}")
    return int(text)


def main():
    parser = argparse.ArgumentParser(
        description="Clean old build data out of target/.", allow_abbrev=False
    )
    parser.add_argument(
        "--limit-gb",
        type=size_limit,
        metavar="N|off",
        help="then remove the oldest builds until target/ is this small",
    )
    parser.add_argument(
        "--stale-days",
        type=day_count,
        default=7,
        metavar="N",
        help="remove what nothing has used for this many days (default 7)",
    )
    parser.add_argument(
        "--coverage-only",
        action="store_true",
        help="remove the raw coverage files and nothing else",
    )
    parser.add_argument(
        "--everything", action="store_true", help="empty target/ for a cold build"
    )
    parser.add_argument(
        "--dry-run", action="store_true", help="say what would go and change nothing"
    )
    try:
        return clean(parser.parse_args())
    except Stop as stop:
        say("INFO", str(stop))
        return 0
    except KeyboardInterrupt:
        return 130


if __name__ == "__main__":
    sys.exit(main())
