# ruff: noqa
# fmt: off
import sys

try:
    import tomllib
except ModuleNotFoundError:
    sys.stderr.write("[FAILED] devkit needs Python 3.11 or newer\n[HINT] put a newer python3 first on PATH\n")
    raise SystemExit(3) from None

import argparse
import contextlib
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import tempfile
import threading
import time
from collections import deque
from datetime import datetime
from hashlib import sha256
from pathlib import Path

VERBS = ("setup", "doctor", "dev", "verify", "install", "smoke", "rehearse", "release", "publish", "db")
EFFECTS = ("local", "destructive", "remote")
EXIT_OK = 0
EXIT_FAILURE = 1
EXIT_USAGE = 2
EXIT_MISSING_TOOL = 3
EXIT_SERVICE_DOWN = 4
EXIT_CONFIG = 5
EXIT_PORT_BUSY = 6
EXIT_REFUSED = 7
EXIT_TIMEOUT = 8
EXIT_INTERRUPTED = 130
EXIT_TERMINATED = 143
EXIT_NAMES = {
    EXIT_OK: "ok",
    EXIT_FAILURE: "step_failed",
    EXIT_USAGE: "usage",
    EXIT_MISSING_TOOL: "missing_tool",
    EXIT_SERVICE_DOWN: "service_down",
    EXIT_CONFIG: "config",
    EXIT_PORT_BUSY: "port_busy",
    EXIT_REFUSED: "refused",
    EXIT_TIMEOUT: "timeout",
    EXIT_INTERRUPTED: "interrupted",
    EXIT_TERMINATED: "terminated",
}
TOP_KEYS = {"project", "tool", "service", "file", *VERBS}
TABLE_KEYS = {"tool": {"name": str}, "service": {"name": str, "port": int}, "file": {"path": str}}
STEP_KEYS = {
    "name": str,
    "run": list,
    "hint": str,
    "fix": str,
    "effect": str,
    "manual": bool,
    "optional": bool,
    "timeout_secs": int,
    "env": dict,
    "cwd": str,
    "clean_dir": bool,
    "pass_args": bool,
    "dry_run_flag": str,
    "needs_verify": bool,
    "clean_tree": bool,
    "background": bool,
    "ready_port": int,
    "services": list,
    "stop_secs": int,
}
TAIL_LINES = 40
LINE_LIMIT = 400
OUTPUT_LIMIT = 8000
FOLLOWING = ("setup", "doctor", "verify", "install", "smoke", "rehearse")
TERMINAL_CODES = re.compile(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\r")
DEFAULT_TIMEOUT = 3600
READY_TIMEOUT = 60
STOP_GRACE = 10
REDACTIONS = (
    (re.compile(r"(?i)([a-z0-9_-]*(?:password|passwd|secret|token|api[_-]?key|authorization)[a-z0-9_-]*[\"']?\s*[=:]\s*)(?!\[REDACTED\])(?:bearer\s+)?[^\s,;]+"), r"\1[REDACTED]"),
    (re.compile(r"(?i)\bbearer\s+[a-z0-9._~+/=-]{8,}"), "Bearer [REDACTED]"),
    (re.compile(r"([a-z][a-z0-9+.-]*://[^/\s:@]*:)[^@\s/]+@"), r"\1[REDACTED]@"),
)
COLORS = {"INFO": "36", "SUCCESS": "32", "WARNING": "33", "FAILED": "31", "HINT": "35"}


class Stop(Exception):
    def __init__(self, code, message, hint=""):
        super().__init__(message)
        self.code = code
        self.message = message
        self.hint = hint


class Interrupted(BaseException):
    def __init__(self, signum):
        super().__init__(signum)
        self.signum = signum


def plain(line):
    return redact(TERMINAL_CODES.sub("", line).rstrip("\n"))


def clean(line):
    line = plain(line)
    return line if len(line) <= LINE_LIMIT else line[:LINE_LIMIT] + " [cut]"


def redact(text):
    for pattern, replacement in REDACTIONS:
        text = pattern.sub(replacement, text)
    return text


def say(level, message):
    label = f"[{level}]"
    if sys.stderr.isatty() and not os.environ.get("NO_COLOR"):
        label = f"\033[{COLORS[level]}m{label}\033[0m"
    sys.stderr.write(f"{label} {redact(message)}\n")
    sys.stderr.flush()


def git(root, *args):
    result = subprocess.run(["git", "-C", str(root), *args], capture_output=True, text=True, stdin=subprocess.DEVNULL, check=False) if shutil.which("git") else None
    if result is None or result.returncode != 0:
        return None
    return result.stdout.strip()


def state_directory(root):
    path = git(root, "rev-parse", "--git-path", "devkit")
    if path is None:
        directory = Path(tempfile.gettempdir()) / f"devkit-{os.getuid()}" / sha256(str(root).encode()).hexdigest()[:16]
    else:
        directory = (root / path).resolve()
    directory.mkdir(parents=True, exist_ok=True, mode=0o700)
    return directory


def clean_tree_id(root):
    if git(root, "status", "--porcelain") != "":
        return None
    return git(root, "rev-parse", "HEAD^{tree}")


def validate_step(verb, step):
    label = f"[[{verb}]] {step.get('name', '(unnamed)')}"
    for key, value in step.items():
        if key not in STEP_KEYS:
            raise Stop(EXIT_CONFIG, f"{label} has an unknown key: {key}", f"allowed keys: {', '.join(sorted(STEP_KEYS))}")
        if type(value) is not STEP_KEYS[key]:
            raise Stop(EXIT_CONFIG, f"{label} key {key} must be a {STEP_KEYS[key].__name__}")
    if not step.get("name") or not step.get("run"):
        raise Stop(EXIT_CONFIG, f"{label} needs a name and a run list")
    if not all(isinstance(part, str) for part in step["run"]):
        raise Stop(EXIT_CONFIG, f"{label} run must be a list of strings", "put pipes and redirects in a file under scripts/tasks/")
    if step.get("effect", "local") not in EFFECTS:
        raise Stop(EXIT_CONFIG, f"{label} effect must be one of {', '.join(EFFECTS)}")
    if step.get("background") and "ready_port" not in step:
        raise Stop(EXIT_CONFIG, f"{label} is a background step and needs ready_port")


def load_config(root):
    path = root / "scripts" / "devkit.toml"
    try:
        config = tomllib.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        raise Stop(EXIT_CONFIG, f"missing {path.relative_to(root)}", "run the kit init command of the standardizing-dev-scripts skill") from None
    except tomllib.TOMLDecodeError as error:
        raise Stop(EXIT_CONFIG, f"devkit.toml does not parse: {error}") from None
    unknown = sorted(set(config) - TOP_KEYS)
    if unknown:
        raise Stop(EXIT_CONFIG, f"devkit.toml has unknown tables: {', '.join(unknown)}", f"verbs are: {', '.join(VERBS)}")
    if not isinstance(config.get("project", {}), dict):
        raise Stop(EXIT_CONFIG, "project must be written as a [project] table")
    for key in (*TABLE_KEYS, *VERBS):
        entries = config.get(key, [])
        if not isinstance(entries, list) or not all(isinstance(entry, dict) for entry in entries):
            raise Stop(EXIT_CONFIG, f"{key} must be written as [[{key}]] tables")
    for key, required in TABLE_KEYS.items():
        for entry in config.get(key, []):
            if any(type(entry.get(name)) is not kind for name, kind in required.items()):
                needs = ", ".join(f"{name} ({kind.__name__})" for name, kind in required.items())
                raise Stop(EXIT_CONFIG, f"every [[{key}]] table needs {needs}")
    services = {entry["name"] for entry in config.get("service", [])}
    for verb in VERBS:
        names = []
        for step in config.get(verb, []):
            validate_step(verb, step)
            names.append(step["name"])
            missing = [name for name in step.get("services", []) if name not in services]
            if missing:
                raise Stop(EXIT_CONFIG, f"[[{verb}]] {step['name']} names an undeclared service: {', '.join(missing)}")
        if len(names) != len(set(names)):
            raise Stop(EXIT_CONFIG, f"[[{verb}]] step names must be unique")
    return config


def port_answers(host, port):
    try:
        with socket.create_connection((host, port), timeout=1):
            return True
    except OSError:
        return False


def command_exists(root, step):
    program = step["run"][0]
    if os.sep in program:
        path = root / step.get("cwd", ".") / program
        return path.is_file() and os.access(path, os.X_OK)
    return shutil.which(program) is not None


def tool_hint(config, name):
    for tool in config.get("tool", []):
        if tool.get("name") == name:
            return tool.get("hint", "")
    return ""


def stop_group(process):
    if process.poll() is not None:
        with contextlib.suppress(ProcessLookupError, PermissionError):
            os.killpg(process.pid, signal.SIGTERM)
        return
    with contextlib.suppress(ProcessLookupError):
        os.killpg(process.pid, signal.SIGTERM)
    try:
        process.wait(timeout=STOP_GRACE)
    except subprocess.TimeoutExpired:
        with contextlib.suppress(ProcessLookupError):
            os.killpg(process.pid, signal.SIGKILL)
        process.wait()


def signal_group(process, number):
    with contextlib.suppress(ProcessLookupError, PermissionError):
        os.killpg(process.pid, number)


def group_alive(process):
    process.poll()
    try:
        os.killpg(process.pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        pass
    return True


def read_tail(path):
    lines = deque(maxlen=TAIL_LINES)
    with contextlib.suppress(FileNotFoundError), open(path, encoding="utf-8", errors="replace") as handle:
        for line in handle:
            lines.append(clean(line))
    return list(lines)


def read_marked(path, marker):
    found = []
    with contextlib.suppress(FileNotFoundError), open(path, encoding="utf-8", errors="replace") as handle:
        for line in handle:
            line = clean(line)
            if line.startswith(marker):
                found.append(line[len(marker):].strip())
    return found


@contextlib.contextmanager
def lock(state, verb):
    directory = state / f"{verb}.lock"
    owner = directory / "pid"
    try:
        directory.mkdir()
    except FileExistsError:
        holder = 0
        with contextlib.suppress(OSError, ValueError):
            holder = int(owner.read_text())
        alive = False
        if holder > 0:
            try:
                os.kill(holder, 0)
                alive = True
            except PermissionError:
                alive = True
            except ProcessLookupError:
                alive = False
        if alive or holder == 0:
            raise Stop(EXIT_REFUSED, f"another {verb} run holds the lock", f"wait for it, or remove {directory} when no run is active")
        say("WARNING", f"clearing a stale lock left by process {holder}")
    owner.write_text(str(os.getpid()))
    try:
        yield
    finally:
        with contextlib.suppress(FileNotFoundError):
            owner.unlink()
        with contextlib.suppress(OSError):
            directory.rmdir()


class Run:
    def __init__(self, root, config, verb, options):
        self.root = root
        self.config = config
        self.verb = verb
        self.options = options
        self.state = state_directory(root)
        self.logs = self.state / verb
        self.logs.mkdir(exist_ok=True, mode=0o700)
        self.steps = []
        self.failures = []
        self.warnings = []
        self.hints = []
        self.background = []
        self.code = EXIT_OK
        self.scratch = None

    def fail(self, code, step, message, hint="", fix="", log=None):
        entry = {"step": step, "code": EXIT_NAMES.get(code, "step_failed"), "message": redact(message)}
        if hint:
            entry["hint"] = hint
        if fix:
            entry["fix"] = fix
        if log is not None:
            entry["log"] = str(log)
            entry["tail"] = read_tail(log)
        self.failures.append(entry)
        if self.code == EXIT_OK:
            self.code = code
        say("FAILED", f"{step}: {message}")
        if not wants_json(self.options):
            for line in entry.get("tail", []):
                sys.stderr.write(f"    {line}\n")
        if hint:
            say("HINT", hint)
        if fix:
            say("HINT", f"fix command: {fix}")

    def warn(self, message):
        self.warnings.append(redact(message))
        say("WARNING", message)

    def selected(self):
        steps = self.config.get(self.verb, [])
        names = [step["name"] for step in steps]
        unknown = [name for name in [*self.options.steps, *self.options.skip] if name not in names]
        if unknown:
            raise Stop(EXIT_USAGE, f"no {self.verb} step named {', '.join(unknown)}", f"steps: {', '.join(names) or 'none'}")
        if self.options.steps:
            chosen = [step for step in steps if step["name"] in self.options.steps or step.get("background")]
        else:
            chosen = [step for step in steps if not step.get("manual")]
        return [step for step in chosen if step["name"] not in self.options.skip]

    def command(self, step):
        command = list(step["run"])
        if step.get("pass_args"):
            command += self.options.args
        return command

    def environment(self, step):
        environment = dict(os.environ)
        environment.update({"DEVKIT_ROOT": str(self.root), "DEVKIT_VERB": self.verb, "DEVKIT_TMP": self.scratch or "", "DEVKIT_YES": "1" if self.options.yes else "0", "DEVKIT_STRICT": "1" if self.options.strict else "0"})
        environment.update({key: str(value) for key, value in step.get("env", {}).items()})
        return environment

    def guard(self, step):
        name = step["name"]
        effect = step.get("effect", "local")
        if effect != "local" and not self.options.yes:
            self.fail(EXIT_REFUSED, name, f"this step is {effect} and runs only with --yes", "add --yes only when the owner ordered this exact action")
            return False
        if step.get("clean_tree") and clean_tree_id(self.root) is None:
            self.fail(EXIT_REFUSED, name, "the working tree is not a clean git tree", "commit or set aside the changes first")
            return False
        if step.get("needs_verify"):
            tree = clean_tree_id(self.root)
            record = {}
            with contextlib.suppress(OSError, ValueError):
                record = json.loads((self.state / "verify-passed.json").read_text())
            if tree is None or record.get("tree") != tree:
                self.fail(EXIT_REFUSED, name, "no full verify pass is recorded for this exact tree", "run scripts/verify.sh on the clean tree, then run this again")
                return False
        for service in self.config.get("service", []):
            if service["name"] in step.get("services", []) and not port_answers(service.get("host", "127.0.0.1"), service["port"]):
                self.fail(EXIT_SERVICE_DOWN, name, f"service {service['name']} does not answer on port {service['port']}", service.get("hint", "start the service, then run this again"))
                return False
        return True

    def missing_command(self, step):
        program = step["run"][0]
        hint = tool_hint(self.config, program) or "install it, then run scripts/doctor.sh"
        if step.get("optional"):
            self.warn(f"{step['name']} skipped: {program} is not available")
            self.steps.append({"name": step["name"], "status": "skipped"})
            if self.options.strict:
                self.fail(EXIT_MISSING_TOOL, step["name"], f"{program} is required under --strict", hint)
            return
        self.steps.append({"name": step["name"], "status": "failed"})
        self.fail(EXIT_MISSING_TOOL, step["name"], f"{program} is not available", hint)

    def directory(self, step):
        if step.get("clean_dir"):
            return self.scratch or str(self.root)
        return self.root / step.get("cwd", ".")

    def start(self, step, log):
        with open(log, "wb") as handle:
            return subprocess.Popen(self.command(step), cwd=self.directory(step), env=self.environment(step), stdin=subprocess.DEVNULL, stdout=handle, stderr=subprocess.STDOUT, start_new_session=True)

    def run_background(self, step, log):
        port = step["ready_port"]
        if port_answers("localhost", port):
            self.steps.append({"name": step["name"], "status": "failed"})
            self.fail(EXIT_PORT_BUSY, step["name"], f"port {port} is already in use", "leave that process alone and stop your own copy, or free the port yourself")
            return
        process = self.start(step, log)
        self.background.append(process)
        deadline = time.monotonic() + step.get("timeout_secs", READY_TIMEOUT)
        while time.monotonic() < deadline and process.poll() is None:
            if port_answers("localhost", port):
                self.steps.append({"name": step["name"], "status": "passed", "log": str(log)})
                say("SUCCESS", f"{step['name']} is listening on port {port}")
                return
            time.sleep(0.2)
        self.steps.append({"name": step["name"], "status": "failed", "log": str(log)})
        self.fail(EXIT_TIMEOUT, step["name"], f"nothing answered on port {port}", step.get("hint", "read the log"), step.get("fix", ""), log)

    def run_step(self, step):
        name = step["name"]
        if not command_exists(self.root, step):
            self.missing_command(step)
            return
        if not self.guard(step):
            self.steps.append({"name": name, "status": "failed"})
            return
        log = self.logs / f"{re.sub(r'[^A-Za-z0-9_.-]', '-', name)}.log"
        say("INFO", f"running {name}")
        if step.get("background"):
            self.run_background(step, log)
            return
        started = time.monotonic()
        process = self.start(step, log)
        timeout = step.get("timeout_secs", DEFAULT_TIMEOUT)
        try:
            status = process.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            status = None
        finally:
            stop_group(process)
        record = {"name": name, "status": "passed" if status == 0 else "failed", "seconds": round(time.monotonic() - started, 1)}
        if status != 0:
            record.update({"exit_code": status, "command": redact(" ".join(self.command(step))), "log": str(log)})
        self.steps.append(record)
        for message in read_marked(log, "[WARNING]"):
            self.warn(f"{name}: {message}")
        self.hints += read_marked(log, "[HINT]")
        if self.options.verbose:
            for line in read_tail(log):
                sys.stderr.write(f"    {line}\n")
        if status == 0:
            say("SUCCESS", f"{name} ({record['seconds']}s)")
        elif status is None:
            self.fail(EXIT_TIMEOUT, name, f"no result after {timeout} seconds", step.get("hint", ""), step.get("fix", ""), log)
        else:
            self.fail(EXIT_FAILURE, name, f"exited with status {status}", step.get("hint", ""), step.get("fix", ""), log)

    def plan(self):
        for step in self.selected():
            command = redact(" ".join(self.command(step)))
            effect = step.get("effect", "local")
            self.steps.append({"name": step["name"], "status": "planned", "command": command, "effect": effect})
            say("INFO", f"would run {step['name']} ({effect}): {command}")
            if not command_exists(self.root, step):
                self.warn(f"{step['name']}: {step['run'][0]} is not available")
            if step.get("dry_run_flag"):
                preview = [*self.command(step), step["dry_run_flag"]]
                log = self.logs / f"{re.sub(r'[^A-Za-z0-9_.-]', '-', step['name'])}.dry-run.log"
                if command_exists(self.root, step):
                    process = self.start({**step, "run": preview, "pass_args": False}, log)
                    try:
                        status = process.wait(timeout=step.get("timeout_secs", DEFAULT_TIMEOUT))
                    except subprocess.TimeoutExpired:
                        status = None
                    finally:
                        stop_group(process)
                    for line in read_tail(log):
                        sys.stderr.write(f"    {line}\n")
                    if status != 0:
                        self.fail(EXIT_FAILURE, step["name"], "its own dry run failed", step.get("hint", ""), "", log)

    def doctor_checks(self):
        for tool in self.config.get("tool", []):
            if shutil.which(tool["name"]):
                say("SUCCESS", f"tool {tool['name']}")
                self.steps.append({"name": f"tool:{tool['name']}", "status": "passed"})
            elif tool.get("optional"):
                self.warn(f"optional tool {tool['name']} is missing")
            else:
                self.steps.append({"name": f"tool:{tool['name']}", "status": "failed"})
                self.fail(EXIT_MISSING_TOOL, f"tool:{tool['name']}", "not found on PATH", tool.get("hint", ""))
        for service in self.config.get("service", []):
            label = f"service:{service['name']}"
            if port_answers(service.get("host", "127.0.0.1"), service["port"]):
                say("SUCCESS", f"service {service['name']} on port {service['port']}")
                self.steps.append({"name": label, "status": "passed"})
            else:
                self.steps.append({"name": label, "status": "failed"})
                self.fail(EXIT_SERVICE_DOWN, label, f"no answer on port {service['port']}", service.get("hint", ""))
        for entry in self.config.get("file", []):
            label = f"file:{entry['path']}"
            if (self.root / entry["path"]).exists():
                say("SUCCESS", f"file {entry['path']}")
                self.steps.append({"name": label, "status": "passed"})
            else:
                self.steps.append({"name": label, "status": "failed"})
                self.fail(EXIT_CONFIG, label, "is missing", entry.get("hint", ""))

    def run_dev(self):
        steps = self.selected()
        if not steps:
            raise Stop(EXIT_CONFIG, "no dev process is configured", "add a [[dev]] step to scripts/devkit.toml")
        for step in steps:
            if not command_exists(self.root, step):
                self.missing_command(step)
            elif self.guard(step) and "ready_port" in step and port_answers("localhost", step["ready_port"]):
                self.fail(EXIT_PORT_BUSY, step["name"], f"port {step['ready_port']} is already in use", step.get("hint", "leave that process alone and stop your own copy first"))
        if self.failures:
            return
        finished = threading.Event()
        processes = []

        def pump(name, stream):
            for raw in iter(stream.readline, b""):
                sys.stderr.write(f"[{name}] {plain(raw.decode('utf-8', 'replace').rstrip())}\n")
                sys.stderr.flush()
            finished.set()

        try:
            for step in steps:
                process = subprocess.Popen(self.command(step), cwd=self.root / step.get("cwd", "."), env=self.environment(step), stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, start_new_session=True)
                processes.append((step, process))
                threading.Thread(target=pump, args=(step["name"], process.stdout), daemon=True).start()
                say("INFO", f"started {step['name']}")
            while not finished.wait(0.5):
                if any(process.poll() is not None for _, process in processes):
                    break
            time.sleep(0.2)
            for step, process in processes:
                status = process.poll()
                if status == 0:
                    self.warn(f"{step['name']} stopped, stopping the others")
                elif status is not None:
                    self.fail(EXIT_FAILURE, step["name"], f"exited with status {status}", step.get("hint", ""), step.get("fix", ""))
        finally:
            self.stop_dev(processes)
            self.steps += [{"name": step["name"], "status": "failed" if any(f["step"] == step["name"] for f in self.failures) else "passed"} for step, _ in processes]

    def stop_dev(self, processes):
        for _, process in processes:
            signal_group(process, signal.SIGTERM)
        started = time.monotonic()
        waiting = list(processes)
        while waiting:
            time.sleep(0.1)
            for step, process in list(waiting):
                grace = step.get("stop_secs", STOP_GRACE)
                if not group_alive(process):
                    waiting.remove((step, process))
                elif time.monotonic() - started >= grace:
                    self.warn(f"{step['name']} ignored SIGTERM for {grace}s, sending SIGKILL")
                    signal_group(process, signal.SIGKILL)
                    process.wait()
                    waiting.remove((step, process))

    def execute(self):
        if self.options.dry_run:
            if self.verb == "doctor":
                say("INFO", "doctor only reads, so it runs as usual")
                self.doctor_checks()
            self.plan()
            return
        if self.verb == "dev":
            self.run_dev()
            return
        before = clean_tree_id(self.root) if self.verb == "verify" else None
        if self.verb == "verify":
            with contextlib.suppress(FileNotFoundError):
                (self.state / "verify-passed.json").unlink()
        if self.verb == "doctor":
            self.doctor_checks()
        steps = self.selected()
        configured = self.config.get(self.verb, [])
        if not steps and configured and all(step.get("manual") for step in configured):
            raise Stop(EXIT_USAGE, f"every {self.verb} step is manual, so name the one to run", f"steps: {', '.join(step['name'] for step in configured)}")
        if not steps and self.verb != "doctor":
            raise Stop(EXIT_CONFIG, f"no {self.verb} step is configured", f"add a [[{self.verb}]] step to scripts/devkit.toml")
        keep_going = self.options.keep_going or self.verb == "doctor"
        with tempfile.TemporaryDirectory(prefix=f"devkit-{self.verb}-") as scratch:
            self.scratch = scratch
            try:
                for step in steps:
                    if self.code != EXIT_OK and not keep_going:
                        self.steps.append({"name": step["name"], "status": "skipped"})
                        continue
                    self.run_step(step)
            finally:
                for process in self.background:
                    stop_group(process)
        if self.verb == "verify" and self.code == EXIT_OK:
            full = not self.options.steps and not self.options.skip and all(item["status"] == "passed" for item in self.steps)
            if full and before is not None and clean_tree_id(self.root) == before:
                (self.state / "verify-passed.json").write_text(json.dumps({"tree": before}))
                say("INFO", "recorded a verify pass for this tree")

    def next_actions(self):
        actions = list(self.hints)
        for failure in self.failures:
            if "fix" in failure:
                actions.append(failure["fix"])
            elif failure["code"] == "refused":
                actions.append(failure.get("hint", ""))
        failed = [item["name"] for item in self.steps if item["status"] == "failed" and ":" not in item["name"]]
        if failed:
            actions.append(f"scripts/{self.verb}.sh {' '.join(failed)}")
        if self.code == EXIT_OK and not self.options.dry_run and self.verb in FOLLOWING:
            later = [verb for verb in FOLLOWING[FOLLOWING.index(self.verb) + 1:] if verb != "doctor" and self.config.get(verb)]
            actions += [f"scripts/{verb}.sh" for verb in later[:1]]
        return [action for action in dict.fromkeys(actions) if action]

    def result(self, started):
        project = self.config.get("project", {})
        return {
            "verb": self.verb,
            "status": "planned" if self.options.dry_run and self.code == EXIT_OK else ("passed" if self.code == EXIT_OK else "failed"),
            "exit_code": self.code,
            "reason": EXIT_NAMES.get(self.code, "step_failed"),
            "project": project.get("name", self.root.name),
            "stack": project.get("stack", []),
            "started_at": started.isoformat(timespec="seconds"),
            "seconds": round((datetime.now().astimezone() - started).total_seconds(), 1),
            "steps": self.steps,
            "failures": self.failures,
            "warnings": self.warnings,
            "next": self.next_actions(),
        }


def parse(argv):
    passed = []
    if "--" in argv:
        index = argv.index("--")
        argv, passed = argv[:index], argv[index + 1:]
    named = argv[0] if argv and argv[0] in VERBS else "VERB"
    parser = argparse.ArgumentParser(prog=f"scripts/{named}.sh", description="Run one lifecycle verb from scripts/devkit.toml.", epilog="Words after -- go to steps that set pass_args. Exit codes: 0 ok, 1 step failed, 2 usage, 3 missing tool, 4 service down, 5 config, 6 port busy, 7 refused, 8 timeout, 130 interrupted, 143 terminated. Example: scripts/verify.sh --keep-going")
    parser.add_argument("verb", choices=[*VERBS, "help"], help=argparse.SUPPRESS)
    parser.add_argument("steps", nargs="*", help="step names to run (default: every step that is not manual)")
    parser.add_argument("-n", "--dry-run", action="store_true", help="print the plan and change nothing")
    parser.add_argument("--yes", action="store_true", help="allow destructive and remote steps")
    parser.add_argument("--json", action="store_true", help="print the result as JSON on stdout")
    parser.add_argument("--keep-going", action="store_true", help="run every step and collect every failure")
    parser.add_argument("--strict", action="store_true", help="fail when an optional step cannot run")
    parser.add_argument("--skip", action="append", default=[], metavar="STEP", help="leave one step out")
    parser.add_argument("--list", action="store_true", help="list the steps of the verb")
    parser.add_argument("-v", "--verbose", action="store_true", help="print the output of passing steps")
    options = parser.parse_intermixed_args(argv)
    options.args = passed
    return options


def wants_json(options):
    return options.json or not sys.stdout.isatty()


def bounded(result, saved):
    text = json.dumps(result)
    if len(text) <= OUTPUT_LIMIT:
        return text
    shown = json.loads(text)
    shown["truncated"] = True
    if saved is not None:
        shown["full_result"] = str(saved)
    for keep in (15, 8, 3, 0):
        for failure in shown.get("failures", []):
            if "tail" in failure:
                failure["tail"] = failure["tail"][len(failure["tail"]) - min(keep, len(failure["tail"])):]
        text = json.dumps(shown)
        if len(text) <= OUTPUT_LIMIT:
            return text
    for key, keep in (("steps", 10), ("warnings", 5), ("failures", 5), ("next", 5)):
        shown[key] = shown.get(key, [])[:keep]
        text = json.dumps(shown)
        if len(text) <= OUTPUT_LIMIT:
            break
    return text


def emit(result, state, options):
    target = None
    if state is not None:
        target = state / f"{result['verb']}.json"
        target.write_text(json.dumps(result, indent=2) + "\n")
    if wants_json(options):
        sys.stdout.write(bounded(result, target) + "\n")
        sys.stdout.flush()


def on_signal(signum, _frame):
    signal.signal(signum, signal.SIG_IGN)
    raise Interrupted(signum)


def main(argv=None, root=None):
    options = parse(list(sys.argv[1:] if argv is None else argv))
    root = Path(root or Path(__file__).resolve().parent.parent)
    started = datetime.now().astimezone()
    previous = {number: signal.signal(number, on_signal) for number in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)}
    run = None
    try:
        config = load_config(root)
        if options.verb == "help" or options.list:
            verbs = VERBS if options.verb == "help" else (options.verb,)
            listing = {verb: [step["name"] for step in config.get(verb, [])] for verb in verbs}
            for verb, names in listing.items():
                if names or (verb == "doctor" and config.get("tool")):
                    say("INFO", f"scripts/{verb}.sh: {', '.join(names) or 'tools, services, files'}")
            if wants_json(options):
                sys.stdout.write(json.dumps({"verbs": {verb: names for verb, names in listing.items() if names}}) + "\n")
            return EXIT_OK
        run = Run(root, config, options.verb, options)
        try:
            if options.dry_run:
                run.execute()
            else:
                with lock(run.state, options.verb):
                    run.execute()
        except Stop as error:
            run.fail(error.code, options.verb, error.message, error.hint)
        except Interrupted as error:
            stopped_dev = options.verb == "dev" and error.signum == signal.SIGINT
            if not stopped_dev:
                run.fail(EXIT_INTERRUPTED if error.signum == signal.SIGINT else EXIT_TERMINATED, options.verb, "stopped by a signal", "run it again, because unfinished steps did not complete")
        result = run.result(started)
        if run.code == EXIT_OK:
            say("SUCCESS", f"{options.verb} {result['status']} in {result['seconds']}s")
        else:
            say("FAILED", f"{options.verb} failed with exit {run.code} ({result['reason']})")
        emit(result, run.state, options)
        return run.code
    except Stop as error:
        say("FAILED", error.message)
        if error.hint:
            say("HINT", error.hint)
        emit({"verb": options.verb, "status": "failed", "exit_code": error.code, "reason": EXIT_NAMES[error.code], "failures": [{"step": options.verb, "message": error.message, "hint": error.hint}], "next": [error.hint] if error.hint else []}, None, options)
        return error.code
    finally:
        for number, handler in previous.items():
            signal.signal(number, handler)


if __name__ == "__main__":
    raise SystemExit(main())
