# ruff: noqa
# fmt: off
import sys

try:
    import tomllib
except ModuleNotFoundError:
    sys.stderr.write("[FAILED] devkit needs Python 3.11 or newer\n[HINT] put a newer python3 first on PATH\n")
    if "--json" in sys.argv or not sys.stdout.isatty():
        sys.stdout.write('{"result_version": 1, "verb": null, "status": "failed", "exit_code": 3, "reason": "missing_tool", "project": "", "stack": [], "started_at": "", "seconds": 0, "steps": [], "failures": [{"step": "python", "code": "missing_tool", "message": "devkit needs Python 3.11 or newer"}], "warnings": [], "next": [{"command": null, "reason": "put a newer python3 first on PATH", "who": "agent"}]}\n')
    raise SystemExit(3) from None

import argparse
import contextlib
import errno
import http.client
import ipaddress
import json
import os
import re
import secrets
import shlex
import shutil
import signal
import socket
import stat
import subprocess
import tempfile
import textwrap
import threading
import time
import traceback
from collections import deque
from dataclasses import dataclass
from datetime import datetime
from fnmatch import fnmatch
from hashlib import sha256
from pathlib import Path
from urllib.parse import parse_qsl, unquote, urlsplit

IS_WINDOWS = sys.platform == "win32"
if IS_WINDOWS:
    import msvcrt
else:
    import fcntl

# Contract: verbs, exit codes, config keys, result schema

VERBS = ("setup", "doctor", "dev", "verify", "install", "smoke", "rehearse", "release", "publish", "db")
EFFECTS = ("local", "destructive", "remote")
STATED_EFFECT_VERBS = ("release", "publish")
OWN_LOCK_VERBS = ("doctor", "dev")
RESULT_VERSION = 1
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
STOP_SIGNALS = tuple(getattr(signal, name) for name in ("SIGINT", "SIGTERM", "SIGHUP", "SIGQUIT") if hasattr(signal, name))
# Windows locks bytes against reading too, so the lock sits far behind the text that names the holder.
WINDOWS_LOCK_PLACE = 1 << 30
LOCK_TAKEN = PermissionError if IS_WINDOWS else BlockingIOError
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
PROJECT_KEYS = {"name": str, "version": str, "stack": list, "max_parallel": int}
TABLE_KEYS = {"tool": {"name": str}, "service": {"name": str, "port": int}, "file": {"path": str}}
ALLOWED_TABLE_KEYS = {"tool": {"name", "hint", "optional"}, "service": {"name", "host", "port", "hint"}, "file": {"path", "hint", "keys"}}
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
    "needs_verify": bool,
    "clean_tree": bool,
    "background": bool,
    "ready_port": int,
    "services": list,
    "stop_secs": int,
    "count": str,
    "min_count": int,
    "database_env": str,
    "env_file": str,
    "artifacts": list,
    "check": list,
    "needs": list,
    "exclusive": bool,
    "paths": list,
    "critical": bool,
    "cache_dirs": list,
    "ready_url": str,
    "ready_status": int,
}
NAME_OR_LIST_KEYS = ("database_env",)
VERB_ONLY_KEYS = {"check": ("setup",), "exclusive": ("verify",), "paths": ("verify",), "critical": ("dev",), "cache_dirs": ("dev",)}
REMOVED_STEP_KEYS = {"dry_run_flag": "delete the dry_run_flag line: --dry-run now executes nothing, so make a preview command its own manual step"}
STEP_NAME = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]*")
NEST_LINK = re.compile(r"([a-z]+):([A-Za-z0-9][A-Za-z0-9_.-]*):[0-9a-f]{16}:(\d+(?:\.\d+)?)")
RECORD_FILES = {"verify": "verify-passed.json", "rehearse": "rehearsed.json"}
TAIL_LINES = 40
LINE_LIMIT = 400
LINE_BYTES = 1 << 20
OUTPUT_LIMIT = 8000
FOLLOWING_VERBS = ("setup", "doctor", "verify", "install", "smoke", "rehearse")
TERMINAL_CODES = re.compile(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\r")
DEFAULT_TIMEOUT_SECONDS = 3600
READY_TIMEOUT_SECONDS = 60
STOP_GRACE_SECONDS = 10
OUTPUT_GRACE_SECONDS = 5
LOCK_WAIT_SECONDS = 0.5
PLAN_LIFETIME_SECONDS = 3600
VERIFY_LIFETIME_SECONDS = 86400
KILL_WAIT_SECONDS = 2
CHECK_TIMEOUT_SECONDS = 120
DEFAULT_PARALLEL = 2
DEV_LOG_MAX_BYTES = 20_000_000
REWRITE_HINT = "let the build step write it again, or clear the output folder first, then rehearse"
PLAN_NOTE = "a plan id stops drift and mistakes; it does not prove that a person agreed"
GIT_LOCATION_VARIABLES = {
    "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_CEILING_DIRECTORIES", "GIT_COMMON_DIR", "GIT_DIR", "GIT_DISCOVERY_ACROSS_FILESYSTEM", "GIT_GRAFT_FILE", "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE", "GIT_INTERNAL_SUPER_PREFIX", "GIT_NAMESPACE", "GIT_NO_REPLACE_OBJECTS", "GIT_OBJECT_DIRECTORY", "GIT_PREFIX", "GIT_QUARANTINE_PATH", "GIT_REPLACE_REF_BASE", "GIT_SHALLOW_FILE", "GIT_WORK_TREE",
}
GIT_SETTINGS = {"GIT_CONFIG", "GIT_CONFIG_PARAMETERS", "GIT_CONFIG_COUNT"}
TREE_REFUSALS = {
    "nogit": ("this project is not a git checkout", "run git init here, or remove this guard from the step in scripts/devkit.toml"),
    "nohead": ("no commit exists yet, so no tree can be clean", "make a first commit, or remove this guard from the step in scripts/devkit.toml"),
    "hidden": ("git hides changes to some tracked files (skip-worktree or assume-unchanged)", "list them with: git ls-files -v | grep '^[a-zS]', then clear each with git update-index --no-skip-worktree --no-assume-unchanged FILE"),
    "dirty": ("the working tree is not a clean git tree", "commit or set aside the changes first"),
}
SECRET_SHAPES = re.compile(
    r"(?<![A-Za-z0-9])(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|glpat-[\w-]{16,}|npm_[A-Za-z0-9]{20,}|pypi-[\w-]{20,}|cio[A-Za-z0-9]{32,}"
    r"|sk-[\w-]{20,}|[rs]k_(?:live|test)_[A-Za-z0-9]{10,}|whsec_[\w+/=-]{16,}|xox[a-z]-[\w-]{10,}|A[KS]IA[A-Z0-9]{16}|AIza[\w-]{30,}|hf_[A-Za-z0-9]{20,}|eyJ[\w-]{8,}\.[\w-]{8,}\.[\w-]{5,})"
)
SECRET_WORD = r"(?:password|passwd|secret|token|api[_-]?key|private[_-]?key|access[_-]?key|authorization)"
PUBLIC_KEY = r"(?:(?:vite|next_public|expo_public)_[a-z0-9_-]{0,80}|[a-z0-9_-]{0,80}(?:public|publishable)[a-z0-9_-]{0,80})_keys?(?![a-z0-9_-])"
SHORTEST_KEY_LENGTH = 12
REDACTIONS = (
    (re.compile(r"-----BEGIN [A-Z ]*PRIVATE KEY-----.*?(?:-----END [A-Z ]*PRIVATE KEY-----|\Z)", re.DOTALL), "[REDACTED]"),
    (re.compile(rf"(?i)((?<![a-z0-9_-])(?!{PUBLIC_KEY})[a-z0-9_-]*{SECRET_WORD}[a-z0-9_-]{{0,80}}[\"']?\s*[=:]\s*)(?!\[REDACTED\])(?:(?:bearer|basic|digest|token)\s+)?(?:\"[^\"]*\"|'[^']*'|[^\s\"']+)"), r"\1[REDACTED]"),
    (re.compile(rf"(?i)((?<![a-z0-9_-])(?!{PUBLIC_KEY})[a-z0-9_-]*_key[\"']?\s*[=:]\s*)(?!\[REDACTED\])(?:\"[^\"]{{{SHORTEST_KEY_LENGTH},}}\"|'[^']{{{SHORTEST_KEY_LENGTH},}}'|[^\s\"']{{{SHORTEST_KEY_LENGTH},}})"), r"\1[REDACTED]"),
    (re.compile(rf"(?i)((?<![\w-])--?[a-z0-9-]*(?:{SECRET_WORD}[a-z0-9-]{{0,80}}|(?<=-)(?:pass|key|otp))(?:\s+|=))(?!-|\[REDACTED\])(?:\"[^\"]*\"|'[^']*'|[^\s\"']+)"), r"\1[REDACTED]"),
    (re.compile(r"(?i)\bbearer\s+[a-z0-9._~+/=-]{8,}"), "Bearer [REDACTED]"),
    (re.compile(r"(?i)((?<![a-z0-9+.-])[a-z][a-z0-9+.-]*://[^/\s:@]*:)[^@\s/]+@"), r"\1[REDACTED]@"),
    (SECRET_SHAPES, "[REDACTED]"),
)
KEY_START = re.compile(r"-----BEGIN [A-Z ]*PRIVATE KEY-----")
KEY_END = re.compile(r"-----END [A-Z ]*PRIVATE KEY-----")
KEY_BODY = re.compile(r"[\s|>\"']*(?:[A-Za-z0-9+/=]*|(?:Proc-Type|DEK-Info): .*)[\s\"']*")
SECRET_NAME = re.compile(r"(?i)(?:password|passwd|passphrase|secret|token|(?:api|access|private|signing|encryption|master|service)_?key|(?:^|_)(?:pass|pwd|auth|dsn|credential))s?(?:_|$)")
SECRET_PLACE = re.compile(r"(?i)_(?:file|path|dir|sock|url|name|id|ttl|expiry|port|host)$")
URL_PASSWORD = re.compile(r"(?i)(?<![a-z0-9+.-])[a-z][a-z0-9+.-]*://[^/\s:@]*:([^@\s/]+)@")
SHORTEST_SECRET_LENGTH = 6
PUBLIC_VALUES = {"postgres", "password", "secret", "changeme", "development", "production", "localhost", "example", "default", "enabled", "disabled", "valkey"}
KNOWN_SECRETS = set()
DATABASE_PORTS = {"postgres": 5432, "postgresql": 5432, "mysql": 3306, "mariadb": 3306, "redis": 6379, "rediss": 6379, "valkey": 6379, "valkeys": 6379, "mongodb": 27017}
DATABASE_FILE_SCHEMES = {"sqlite", "sqlite3", "file"}
GAP = r"[\"'`,\s\[]+"
OPTIONS = rf"(?:{GAP}[-+][^\s\"'`,\[]+(?:{GAP}(?![-+]|run(?![\w-]))[^\s\"'`,\[]+)?)*"
VERSION_SUFFIX = r"(?:@[^\s\"'`,;&|\[]+)?"
GIT_OPTIONS = rf"(?:{GAP}(?:(?:-C|-c|--git-dir|--work-tree){GAP}[^\s\"'`,\[]+|-(?!C\b|c\b|-git-dir\b(?!=)|-work-tree\b(?!=))[^\s\"'`,\[]+))*"
REMOTE_COMMAND = re.compile(
    rf"(?<![\w.-])(?:git{GIT_OPTIONS}(?:{GAP}lfs)?{GAP}push"
    rf"|(?:npm|pnpm|yarn|bun|cargo|uv){VERSION_SUFFIX}{OPTIONS}(?:{GAP}workspace{GAP}[^\s\"'`,\[]+)?(?:{GAP}(?:npm|stage|ws|workspaces))?{GAP}(?:un)?publish"
    rf"|twine{VERSION_SUFFIX}{OPTIONS}{GAP}(?:upload|publish)"
    rf"|cargo{OPTIONS}{GAP}release(?:{GAP}[^\s\"'`,;&|\[]+)*?{GAP}(?:--execute|-[a-wyz]*x[a-z]*)"
    rf"|gh{OPTIONS}{GAP}release{OPTIONS}{GAP}(?:create|new|upload|delete|delete-asset|edit)"
    rf"|(?:docker|podman){OPTIONS}(?:{GAP}(?:image|compose|manifest))?{OPTIONS}{GAP}push"
    rf"|(?:docker|podman){GAP}(?:buildx{GAP})?(?:build|bake)\b.*?--push"
    rf"|mcp-publisher{VERSION_SUFFIX}{OPTIONS}{GAP}publish)(?![\w.-])"
)
ARGUMENT_GAP = r"(?:[ \t\"'`]+|[\s\"'`\[]*,[\s\"'`\[]*)"
PLAIN_WORDS = rf"(?:{ARGUMENT_GAP}(?!--[\s\"'`,])(?:\$\{{[^}}]*\}}|\$\([^()]*\)|\$(?=\w)|[^\s\"'`,$(){{}}\[\];&|#?])+)*?{ARGUMENT_GAP}"
PREVIEW_FLAG = re.compile(rf"{PLAIN_WORDS}--dry-run(?:=true)?(?=[\s\"'`,)\]}};&|]|$)(?![\"'`]*\s+(?:if|false)\b)")
LOCAL_REGISTRY = re.compile(rf"{PLAIN_WORDS}--registry(?:=[\"']?|{ARGUMENT_GAP})https?://(?:localhost|127\.0\.0\.1|\[::1\])(?::[\w${{}}]+)?(?:/[^\s\"'`]*)?(?=[\s\"'`,)\]}};&|]|$)")
FOLDER_PUSH = re.compile(rf"(?:{ARGUMENT_GAP}(?!-o\b|--(?:push-option|repo|receive-pack|exec)(?![\w=-]))-[\w=-]+)*{ARGUMENT_GAP}(?:file:///|\.{{0,2}}/|~/|\$(?:\w+|\{{\w+\}})/)")
SYNTAX_CHECK = re.compile(r"[\s({!]*(?:(?:if|then|else|do)\s+)*(?:\S*/)?(?:(?:ba|z|da)?sh(?:\s+-[euvx]+)*\s+-[euvx]*n[euvx]*|python[\d.]*\s+-m\s+py_compile)\s")
PREVIEW_TOOLS = {"git": "", "npm": "", "pnpm": "", "bun": "", "cargo": "", "uv": "", "yarn": "npm", "docker": "compose", "podman": "compose"}
SHELL_SEGMENT = re.compile(r"(?:\"(?:\\.|[^\"\\])*\"|'[^']*'|[^;&|\"']|[\"'])+")
MESSAGE_CALL = re.compile(r"^[\s({!]*(?:then\s+|else\s+|do\s+)?(?:echo|printf|print|log\w*|console\.\w+|say|info|note|hint|warn\w*|error|err|die|fail\w*|success|usage|abort)\b")
CALLED_FILE = re.compile(r"^[\s({!]*(?:(?:\w+=\S*|if|then|else|do|source|\.|exec|command|sudo|time|env|nice|nohup|bash|sh|zsh|python3?|node|bun|bunx|tsx|deno|uv|run|-\S+)\s+)*[\"']?([^\s\"']+\.(?:sh|bash|zsh|py|ts|mts|cts|js|mjs|cjs)|[^\s\"'=]*/[^\s\"']+)[\"']?(?=\s|$)")
SOURCED_FILE = re.compile(r"^\s*(?:source|\.)\s+.*?([\w.-]+\.(?:sh|bash|zsh))[\"']?\s*$")
SCRIPT_FILE = re.compile(r".+\.(?:sh|bash|zsh|py|ts|mts|cts|js|mjs|cjs)$")
SHELL_FILE = re.compile(r".+\.(?:sh|bash|zsh)$")
SHELL_LINE = re.compile(r"#!.*\b(?:ba|z|da)?sh\b")
TEST_FILE = re.compile(r"(?:^test_|_test\.|\.test\.|\.spec\.)")
PACKAGE_MANAGERS = {"npm", "pnpm", "yarn", "bun"}
RUNNER_CALL = re.compile(r"(?<![\w./-])(npm|pnpm|yarn|bun|make|just)(?=[\s\"']|$)")
RUNNER_FILES = {"make": ("GNUmakefile", "makefile", "Makefile"), "just": ("justfile", "Justfile", ".justfile")}
FOLDER_OPTIONS = {"-w", "--workspace", "--filter", "-F", "--cwd", "-C", "--dir", "--directory", "--prefix"}
EVERY_PACKAGE_OPTIONS = {"-r", "--recursive", "-ws", "--workspaces"}
LIBRARY_FOLDERS = {".git", "node_modules", "target", "vendor", ".venv", ".next"}
GUARD_FOLDER = "devkit-guard"
GUARDED_TOOLS = ("git", "npm", "npx", "pnpm", "yarn", "bun", "bunx", "cargo", "uv", "uvx", "twine", "gh", "docker", "podman", "mcp-publisher")
PUSH_RULE = "url.devkit-refused://.pushInsteadOf"
PUSH_HELPER = "git-remote-devkit-refused"
NETWORK_PREFIXES = ("https://", "http://", "ssh://", "git@")
FILE_READERS = {"shellcheck", "shfmt", "ruff", "eslint", "prettier", "biome", "mypy", "pyright", "basedpyright", "cat", "ls", "wc", "test"}
NO_DOWNLOADS_ENV = {"RUSTUP_AUTO_INSTALL": "0", "COREPACK_ENABLE_NETWORK": "0", "MISE_AUTO_INSTALL": "0", "MISE_NOT_FOUND_AUTO_INSTALL": "0", "UV_PYTHON_DOWNLOADS": "never", "UV_OFFLINE": "1"}
VERSION_TERM = re.compile(r"(\^|~=|~>|~|>=|<=|===|==|=|!=|>|<)?\s*v?(\d+|[xX*])(?:\.(\d+|[xX*]))?(?:\.(\d+|[xX*]))?(?:[-+.]?[0-9A-Za-z][\w.+-]*)?(?=\s|$)")
SERVICE_REPLIES = {
    **dict.fromkeys(("postgres", "postgresql"), ("PostgreSQL", b"\x00\x00\x00\x08\x04\xd2\x16\x2f", (b"S", b"N"))),
    **dict.fromkeys(("valkey", "redis"), ("Valkey", b"PING\r\n", (b"+PONG", b"-NOAUTH", b"-NOPERM"))),
}
STATUS_WORDS = {"passed": "ok", "ready": "ok", "unchanged": "ok", "failed": "failed", "interrupted": "failed", "skipped": "not run", "stopped": "stopped", "planned": "planned", "running": "running"}
WORD_COLORS = {"ok": "32", "warning": "33", "failed": "1;31"}
WORD_ORDER = ("ok", "warning", "failed", "not run", "stopped", "planned", "running")
STEP_STATUSES = tuple(STATUS_WORDS)
DONE_STATUSES = ("passed", "ready", "unchanged")
TEXT_SCHEMA = {"type": "string"}
TEXT_LIST_SCHEMA = {"type": "array", "items": TEXT_SCHEMA}
RESULT_SCHEMA = {
    "$schema": "https://json-schema.org/draft/2020-12/schema",
    "title": "devkit result",
    "type": "object",
    "required": ["result_version", "verb", "status", "exit_code", "reason", "project", "stack", "started_at", "seconds", "steps", "failures", "warnings", "next"],
    "properties": {
        "result_version": {"const": RESULT_VERSION},
        "verb": {"enum": [*VERBS, None]},
        "status": {"enum": ["running", "planned", "passed", "failed", "interrupted"]},
        "exit_code": {"type": ["integer", "null"]},
        "reason": TEXT_SCHEMA,
        "project": TEXT_SCHEMA,
        "stack": TEXT_LIST_SCHEMA,
        "started_at": TEXT_SCHEMA,
        "seconds": {"type": "number"},
        "pid": {"type": "integer"},
        "steps": {"type": "array", "items": {
            "type": "object",
            "required": ["name", "status"],
            "properties": {
                "name": TEXT_SCHEMA, "status": {"enum": list(STEP_STATUSES)}, "seconds": {"type": "number"}, "count": {"type": "integer"}, "exit_code": {"type": ["integer", "null"]}, "command": TEXT_SCHEMA, "log": TEXT_SCHEMA, "nested": TEXT_SCHEMA, "note": TEXT_SCHEMA,
                "effect": {"enum": list(EFFECTS)}, "needs_approval": {"type": "boolean"}, "removes": {"type": "array", "items": TEXT_SCHEMA}, "would_refuse": TEXT_SCHEMA, "refusal_hint": TEXT_SCHEMA, "pid": {"type": "integer"}, "ready": TEXT_SCHEMA,
            },
            "additionalProperties": False,
        }},
        "failures": {"type": "array", "items": {
            "type": "object",
            "required": ["step", "code", "message"],
            "properties": {"step": TEXT_SCHEMA, "code": TEXT_SCHEMA, "message": TEXT_SCHEMA, "hint": TEXT_SCHEMA, "fix": TEXT_SCHEMA, "log": TEXT_SCHEMA, "tail": TEXT_LIST_SCHEMA},
            "additionalProperties": False,
        }},
        "warnings": TEXT_LIST_SCHEMA,
        "next": {"type": "array", "items": {
            "type": "object",
            "required": ["command", "reason", "who"],
            "properties": {"command": {"type": ["string", "null"]}, "reason": TEXT_SCHEMA, "who": {"enum": ["agent", "owner"]}},
            "additionalProperties": False,
        }},
        "plan": {
            "type": "object",
            "required": ["id", "expires_at", "command", "note"],
            "properties": {"id": TEXT_SCHEMA, "expires_at": TEXT_SCHEMA, "command": TEXT_SCHEMA, "note": TEXT_SCHEMA},
            "additionalProperties": False,
        },
        "truncated": {"type": "boolean"},
        "full_result": TEXT_SCHEMA,
    },
    "additionalProperties": False,
}


# Errors and signals

class Stop(Exception):
    def __init__(self, code, message, hint="", command=None, who="agent"):
        super().__init__(message)
        self.code = code
        self.message = message
        self.hint = hint
        self.command = command
        self.who = who


class Interrupted(BaseException):
    def __init__(self, signum):
        super().__init__(signum)
        self.signum = signum


class Parser(argparse.ArgumentParser):
    def error(self, message):
        raise Stop(EXIT_USAGE, message, f"run {self.prog} --help for the flags", f"{self.prog} --help")


class Held:
    depth = 0
    signum = 0


def on_signal(signum, _frame):
    for stop_signal in STOP_SIGNALS:
        signal.signal(stop_signal, signal.SIG_IGN)
    if Held.depth:
        Held.signum = signum
        return
    raise Interrupted(signum)


@contextlib.contextmanager
def hold_signals():
    Held.depth += 1
    try:
        yield
    finally:
        Held.depth -= 1
    if Held.signum and not Held.depth:
        signum, Held.signum = Held.signum, 0
        raise Interrupted(signum)


@contextlib.contextmanager
def take_signals():
    held_depth, Held.depth = Held.depth, 0
    try:
        if Held.signum:
            signum, Held.signum = Held.signum, 0
            raise Interrupted(signum)
        yield
    finally:
        Held.depth = held_depth


def next_step_advice(sent_steps, advice):
    return {"hint": f"check the remote before anything else, because {', '.join(sent_steps)} had started", "who": "owner"} if sent_steps else {"hint": advice}


def signal_stop(error, sent_steps=()):
    return Stop(EXIT_INTERRUPTED if error.signum == signal.SIGINT else EXIT_TERMINATED, "stopped by a signal", **next_step_advice(sent_steps, "run it again, because unfinished steps did not complete"))


def internal_stop(error):
    put(sys.stderr, redact(traceback.format_exc()))
    return Stop(EXIT_FAILURE, f"the engine itself failed: {type(error).__name__}: {error}", "report this with the lines above; nothing after this point ran")


def file_stop(root, error, sent_steps=()):
    return Stop(EXIT_FAILURE, f"could not use {error.filename or root}: {error.strerror or error}", **next_step_advice(sent_steps, "fix the path or its permissions, then run this again"))


# Text: secrets out, status words in

class Cleaner:
    def __init__(self):
        self.is_in_key = False

    def clean(self, line):
        line = TERMINAL_CODES.sub("", line).rstrip("\n")
        if self.is_in_key:
            self.is_in_key = not KEY_END.search(line) and KEY_BODY.fullmatch(line) is not None
            if self.is_in_key or KEY_END.search(line):
                return "[REDACTED]"
        self.is_in_key = KEY_START.search(line) is not None and not KEY_END.search(line)
        return redact(line)


def is_secret(name, env_value):
    if re.fullmatch(PUBLIC_KEY, name, re.IGNORECASE):
        return False
    if re.search(r"(?i)_key$", name):
        return len(env_value) >= SHORTEST_KEY_LENGTH or SECRET_NAME.search(name) is not None
    return SECRET_NAME.search(name) is not None and not SECRET_PLACE.search(name)


def learn_secrets(environment):
    for name, env_value in environment.items():
        secret_candidates = [unquote(word) for word in URL_PASSWORD.findall(env_value)] + URL_PASSWORD.findall(env_value)
        if name != "PWD" and is_secret(name, env_value):
            secret_candidates += [env_value, *(line for line in env_value.splitlines() if len(line) > 16)]
        KNOWN_SECRETS.update(candidate for candidate in secret_candidates if len(candidate) >= SHORTEST_SECRET_LENGTH and candidate.lower() not in PUBLIC_VALUES)


def redact(text):
    for secret in sorted(KNOWN_SECRETS, key=len, reverse=True):
        text = text.replace(secret, "[REDACTED]")
    for pattern, replacement in REDACTIONS:
        text = pattern.sub(replacement, text)
    return text


def display_command(words):
    return redact(shlex.join(redact(word) for word in words))


def redact_all(value):
    if isinstance(value, str):
        return redact(value)
    if isinstance(value, list):
        return [redact_all(item) for item in value]
    if isinstance(value, dict):
        return {key: redact_all(item) for key, item in value.items()}
    return value


def clean(line):
    line = Cleaner().clean(line)
    return line if len(line) <= LINE_LIMIT else line[:LINE_LIMIT] + " [cut]"


def put(stream, text):
    try:
        stream.write(text)
        stream.flush()
    except BrokenPipeError:
        null = os.open(os.devnull, os.O_WRONLY)
        os.dup2(null, stream.fileno())
        os.close(null)


def tell(text=""):
    put(sys.stderr, redact(text) + "\n")


def tell_row(word, name, note=""):
    label = word.ljust(9)
    if word in WORD_COLORS and sys.stderr.isatty() and not os.environ.get("NO_COLOR") and os.environ.get("TERM") != "dumb":
        label = f"\033[{WORD_COLORS[word]}m{label}\033[0m"
    put(sys.stderr, f"  {label} {redact(f'{name}  {note}' if note else name)}\n")


def explain(text, indent):
    lead = " " * indent
    if sys.stderr.isatty():
        with contextlib.suppress(OSError):
            width = min(100, os.get_terminal_size(sys.stderr.fileno()).columns or 100)
            text = textwrap.fill(redact(text), max(width - indent, 20), subsequent_indent=f"{lead}  ", break_long_words=False, break_on_hyphens=False)
    tell(lead + text)


def show_problem(problem_number, failure, commands, with_tail):
    tell(f"  {problem_number}. {failure['step']}")
    explain(f"cause: {failure['message']}", 5)
    hint, fix = failure.get("hint", ""), failure.get("fix") or commands.get(failure.get("hint"))
    if hint or fix:
        explain(f"fix: {hint or 'run this command'}", 5)
    if fix:
        tell(f"       {fix}")
    tell(f"     code: {failure['code']}")
    if "log" in failure:
        tell(f"     log: {failure['log']}")
    for line in failure.get("tail", []) if with_tail else []:
        tell(f"       | {line}")


def show_next(result):
    told_texts = {failure.get(key) for failure in result["failures"] for key in ("hint", "fix")}
    actions = [next_action for next_action in result["next"] if next_action["reason"] not in told_texts and next_action["command"] not in told_texts - {None}]
    if actions:
        tell("\nNext:")
    for next_action in actions:
        explain(f"{'for the owner: ' if next_action['who'] == 'owner' else ''}{next_action['reason']}", 2)
        if next_action["command"]:
            tell(f"    {next_action['command']}")


def outcome_line(result):
    words = [STATUS_WORDS[step["status"]] for step in result["steps"]] + ["warning"] * len(result["warnings"])
    refused_count = sum("would_refuse" in step for step in result["steps"])
    counts = [f"{words.count(word)} {word}{'s' if word == 'warning' and words.count(word) > 1 else ''}" for word in WORD_ORDER if word in words] + ([f"{refused_count} would be refused"] if refused_count else [])
    is_plan = refused_count > 0 or result["status"] == "planned"
    timing_phrase = ("" if result["verb"] == "doctor" else ". Nothing ran") if is_plan else f" in {result['seconds']}s" if result["status"] != "running" else ""
    return f"Result: {result['status']}{timing_phrase}. {', '.join(counts) or 'No step ran'}."


def show_result(result, with_tail):
    commands = {next_action["reason"]: next_action["command"] for next_action in result["next"]}
    if result["failures"]:
        tell("\nProblems:")
    for problem_number, failure in enumerate(result["failures"], 1):
        show_problem(problem_number, failure, commands, with_tail)
    show_next(result)
    tell(("\n" if result["failures"] or result["next"] else "") + outcome_line(result))


# Files and git

def digest(value):
    return sha256(json.dumps(value, sort_keys=True).encode()).hexdigest()


def file_digest(path):
    return sha256(path.read_bytes()).hexdigest()


def write_json(path, data):
    pending = path.with_name(f".{path.name}.tmp")
    descriptor = os.open(pending, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(descriptor, "w", encoding="utf-8") as handle:
        handle.write(json.dumps(data, indent=2) + "\n")
        handle.flush()
        os.fsync(handle.fileno())
    os.replace(pending, path)


def read_saved(path):
    try:
        saved = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}
    return saved if isinstance(saved, dict) else {}


def git(root, *args):
    if not shutil.which("git"):
        return None
    environment = {name: env_value for name, env_value in os.environ.items() if name not in GIT_LOCATION_VARIABLES | GIT_SETTINGS}
    environment["GIT_OPTIONAL_LOCKS"] = "0"
    command = ["git", "-C", str(root), "-c", "status.showUntrackedFiles=all", "-c", "core.fsmonitor=false", *args]
    try:
        completed = subprocess.run(command, capture_output=True, text=True, encoding="utf-8", errors="surrogateescape", env=environment, stdin=subprocess.DEVNULL, check=False, timeout=60)
    except (OSError, subprocess.TimeoutExpired):
        return None
    return completed.stdout.rstrip("\n") if completed.returncode == 0 else None


def hidden_entries(root):
    listed = git(root, "ls-files", "-v", "-z", "--", ":/")
    if listed is None:
        return None
    return [index_entry[2:] for index_entry in listed.split("\0") if index_entry and (index_entry[0] == "S" or index_entry[0].islower())]


def changed_entries(root, patterns=()):
    return git(root, "status", "--porcelain", "-z", "--untracked-files=all", "--ignore-submodules=none", "--no-renames", "--", *(f":(glob){pattern}" for pattern in patterns))


def tree_state(root):
    if git(root, "rev-parse", "--git-dir") is None:
        return "nogit"
    if git(root, "rev-parse", "--verify", "HEAD") is None:
        return "nohead"
    hidden_paths = hidden_entries(root)
    if hidden_paths:
        return "hidden"
    return "clean" if hidden_paths == [] and changed_entries(root) == "" else "dirty"


def clean_tree_id(root):
    return git(root, "rev-parse", "HEAD^{tree}") if tree_state(root) == "clean" else None


def tree_refusal(root):
    state = tree_state(root)
    return None if state == "clean" else Stop(EXIT_REFUSED, *TREE_REFUSALS[state])


def tree_fingerprint(root):
    if git(root, "rev-parse", "--git-dir") is None:
        return "nogit:" + digest({str(path.relative_to(root)): file_digest(path) for path in sorted((root / "scripts").rglob("*")) if path.is_file() and "__pycache__" not in path.parts})
    tree = clean_tree_id(root)
    if tree:
        return tree
    top = Path(git(root, "rev-parse", "--show-toplevel") or root)
    changed_files = sorted({*(top / name for name in changed_names(root)), *(root / name for name in hidden_entries(root) or [])})
    content_digests = {os.fsencode(path).hex(): file_digest(path) for path in changed_files if path.is_file()}
    return "changed:" + digest([git(root, "rev-parse", "HEAD^{tree}"), os.fsencode(git(root, "ls-files", "--stage", "-z", "--", ":/") or "").hex(), os.fsencode(changed_entries(root) or "").hex(), content_digests])


def clear_folder(path):
    for place in (path.parent, path):
        if place.is_symlink():
            place.unlink()
    shutil.rmtree(path, ignore_errors=True)


def changed_names(root, patterns=()):
    return [status_entry[3:] for status_entry in (changed_entries(root, patterns) or "").split("\0") if len(status_entry) > 3]


def artifact_hashes(root, pattern):
    files = {path for match in root.glob(pattern) for path in ([match] if match.is_file() else match.rglob("*")) if path.is_file()}
    return {str(path.relative_to(root)): file_digest(path) for path in sorted(files)}


def folder_links(root, patterns):
    return sorted({str(path.relative_to(root)) for pattern in patterns for match in root.glob(pattern) if match.is_dir() for path in match.rglob("*") if path.is_symlink() and path.is_dir()})


# State: results, records, and locks

def state_directory(root):
    path = git(root, "rev-parse", "--git-path", "devkit")
    if path is None:
        user_id = 0 if IS_WINDOWS else os.getuid()
        base = Path(tempfile.gettempdir()) / f"devkit-{user_id}"
        base.mkdir(parents=True, exist_ok=True, mode=0o700)
        base_stat = base.lstat()
        if not stat.S_ISDIR(base_stat.st_mode) or base_stat.st_uid != user_id:
            raise Stop(EXIT_REFUSED, f"{base} is a link or belongs to another user", "remove it, or set TMPDIR to a private folder, then run this again")
        directory = base / sha256(str(root).encode()).hexdigest()[:16]
    else:
        directory = (root / path).resolve()
    directory.mkdir(parents=True, exist_ok=True, mode=0o700)
    return directory


def nest_chain(root):
    if os.environ.get("DEVKIT_ROOT") != str(root):
        return [], ""
    nest = os.environ.get("DEVKIT_NEST", "")
    links = [NEST_LINK.fullmatch(link) for link in nest.split("/")]
    if not all(link and link.group(1) in VERBS for link in links):
        return [], ""
    return [(link.group(1), link.group(2)) for link in links], nest


def shutdown_limit(nest):
    if not nest:
        return float("inf")
    limit = float(NEST_LINK.fullmatch(nest.rpartition("/")[2]).group(3))
    return limit - min(KILL_WAIT_SECONDS, limit / 2)


def result_directory(base, chain):
    for verb, step in chain:
        base = base / verb / "nested" / step
    base.mkdir(parents=True, exist_ok=True, mode=0o700)
    return base


def windows_lock(handle, mode):
    previous_offset = os.lseek(handle.fileno(), 0, os.SEEK_CUR)
    os.lseek(handle.fileno(), WINDOWS_LOCK_PLACE, os.SEEK_SET)
    try:
        msvcrt.locking(handle.fileno(), mode, 1)
    finally:
        os.lseek(handle.fileno(), previous_offset, os.SEEK_SET)


def try_lock(handle, is_shared=False):
    try:
        if IS_WINDOWS:
            windows_lock(handle, msvcrt.LK_NBLCK)
        else:
            fcntl.flock(handle, (fcntl.LOCK_SH if is_shared else fcntl.LOCK_EX) | fcntl.LOCK_NB)
    except LOCK_TAKEN:
        return False
    return True


def unlock(handle):
    if IS_WINDOWS:
        windows_lock(handle, msvcrt.LK_UNLCK)


def lock_is_held(path):
    try:
        with open(path, encoding="utf-8") as handle:
            is_free = try_lock(handle, is_shared=True)
            if is_free:
                unlock(handle)
            return not is_free
    except FileNotFoundError:
        return False


@contextlib.contextmanager
def lock(state, name, verb=""):
    directory = state / f"{name}.lock"
    directory.mkdir(parents=True, exist_ok=True, mode=0o700)
    path = directory / "lock"
    with open(path, "a+", encoding="utf-8") as handle:
        deadline = time.monotonic() + LOCK_WAIT_SECONDS
        while not try_lock(handle):
            if time.monotonic() >= deadline:
                holder = read_saved(path)
                raise Stop(EXIT_REFUSED, f"another run holds the {name} lock: {holder.get('verb') or 'unknown'} (PID {holder.get('pid', 'unknown')})", "wait for that run to finish, then run this again")
            time.sleep(0.05)
        token = secrets.token_hex(16)
        handle.seek(0)
        handle.truncate()
        handle.write(json.dumps({"pid": os.getpid(), "verb": verb or name, "token": token}))
        handle.flush()
        try:
            yield token
        finally:
            unlock(handle)


def parent_lock_token(base):
    token = os.environ.get("DEVKIT_LOCK_TOKEN", "")
    path = base / "project.lock" / "lock"
    return token if token and read_saved(path).get("token") == token and lock_is_held(path) else ""


def process_fields(pid):
    with contextlib.suppress(OSError):
        return Path(f"/proc/{pid}/stat").read_text(encoding="utf-8", errors="replace").rpartition(")")[2].split()
    return []


def is_process_alive(pid):
    if IS_WINDOWS:
        # Signal 0 is Ctrl-C on Windows, so there the lock alone says whether a run still goes on.
        return True
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        pass
    return process_fields(pid)[:1] != ["Z"]


def has_group(group):
    try:
        os.killpg(group, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        pass
    return True


def process_start(pid):
    if sys.platform == "linux":
        return "".join(process_fields(pid)[19:20])
    completed = run_probe("/", "env", "LC_ALL=C", "TZ=UTC", "ps", "-o", "lstart=", "-p", str(pid))
    return completed.stdout.strip() if completed and completed.returncode == 0 else ""


def processes_of(nest):
    nest_processes = {}
    for folder in Path("/proc").glob("[0-9]*") if sys.platform == "linux" else ():
        with contextlib.suppress(OSError):
            variables = (folder / "environ").read_bytes().split(b"\0")
            chain = next((variable for variable in variables if variable.startswith(b"DEVKIT_NEST=")), b"").partition(b"=")[2].decode("utf-8", "replace")
            if chain == nest or chain.startswith(f"{nest}/"):
                nest_processes[int(folder.name)] = os.getpgid(int(folder.name)), (folder / "comm").read_text(encoding="utf-8", errors="replace").strip()
    return nest_processes


def group_remains(group_record):
    group, started_at = group_record["group"], process_start(group_record["group"])
    if started_at:
        return started_at == group_record["started"]
    if not has_group(group):
        return False
    return sys.platform != "linux" or any(member == group for member, _ in processes_of(group_record["nest"]).values())


def refuse_leftovers(base):
    for path in base.rglob("processes.json"):
        saved = read_saved(path)
        engine_pid, engine_started_at = saved.get("engine"), saved.get("engine_started")
        if not isinstance(engine_pid, int) or (is_process_alive(engine_pid) and process_start(engine_pid) == engine_started_at):
            continue
        for group_record in saved.get("groups", []):
            if group_remains(group_record):
                stop_advice = "stop it with everything it started, then run this again" if group_record["effect"] == "local" else "find out what it already did, then stop it"
                raise Stop(EXIT_REFUSED, f"an earlier {saved['verb']} run was cut off, and its step {group_record['step']} still runs as PID {group_record['group']}", f"{stop_advice}; when it still runs after that, use kill -KILL -{group_record['group']}", f"kill -TERM -{group_record['group']}", "agent" if group_record["effect"] == "local" else "owner")


def read_result(state, verb):
    saved = read_saved(state / f"{verb}.json")
    if saved.get("status") != "running":
        return saved or None
    pid = saved.get("pid")
    if isinstance(pid, int) and is_process_alive(pid) and lock_is_held(state / f"{verb}.lock" / "lock"):
        return saved
    cut_steps = [step["name"] for step in saved.get("steps", []) if step.get("status") == "running"]
    message = f"the run with PID {pid} ended before it wrote a result" + (f", during {', '.join(cut_steps)}" if cut_steps else "")
    steps = [{**step, "status": "interrupted"} if step.get("status") == "running" else step for step in saved.get("steps", [])]
    return {**saved, "status": "interrupted", "exit_code": None, "reason": "interrupted", "steps": steps, "failures": [{"step": cut_steps[0] if cut_steps else verb, "code": "interrupted", "message": message}], "next": [action(None, "read the step log, and check what a remote or destructive step already did, before running it again", "owner")]}


def settle_results(state):
    for verb in VERBS:
        saved = read_result(state, verb)
        if saved and saved.get("status") == "interrupted":
            write_json(state / f"{verb}.json", saved)


def running_dev_refusal(state):
    saved = read_result(state, "dev") or {}
    if saved.get("status") != "running":
        return None
    parts = [f"{step['name']}{' on ' + step['ready'] if step.get('ready') else ''}" for step in saved["steps"]]
    return Stop(EXIT_REFUSED, f"dev is already running here with PID {saved.get('pid')} since {saved.get('started_at')}: {', '.join(parts) or 'still starting'}", "use that one: this shows its processes and logs, and only its owner stops it", "scripts/dev.sh --last")


def action(command, reason, who="agent"):
    return {"command": command, "reason": reason, "who": who}


def blank_result(root, verb, started_at, **overrides):
    result = {
        "result_version": RESULT_VERSION, "verb": verb if verb in VERBS else None, "status": "failed", "exit_code": EXIT_FAILURE, "reason": "step_failed", "project": root.name, "stack": [],
        "started_at": started_at.isoformat(timespec="seconds"), "seconds": round((datetime.now().astimezone() - started_at).total_seconds(), 1), "steps": [], "failures": [], "warnings": [], "next": [],
    }
    return {**result, **overrides}


# Config: read and validate scripts/devkit.toml

def is_words(value):
    return isinstance(value, list) and bool(value) and all(isinstance(word, str) and word for word in value)


def ready_place(step):
    if "ready_url" in step:
        return step["ready_url"]
    return f"port {step['ready_port']}" if "ready_port" in step else ""


def ready_port(step):
    return urlsplit(step["ready_url"]).port or 80 if "ready_url" in step else step.get("ready_port")


def database_names(step):
    env_names = step.get("database_env", [])
    return [env_names] if isinstance(env_names, str) else env_names


def validate_step(verb, step):
    label = f"[[{verb}]] {step.get('name', '(unnamed)')}"
    for key, value in step.items():
        if key in REMOVED_STEP_KEYS:
            raise Stop(EXIT_CONFIG, f"{label} has a removed key: {key}", REMOVED_STEP_KEYS[key])
        if key not in STEP_KEYS:
            raise Stop(EXIT_CONFIG, f"{label} has an unknown key: {key}", f"allowed keys: {', '.join(sorted(STEP_KEYS))}")
        kinds = (STEP_KEYS[key], list) if key in NAME_OR_LIST_KEYS else (STEP_KEYS[key],)
        if type(value) not in kinds:
            raise Stop(EXIT_CONFIG, f"{label} key {key} must be a {' or a '.join(kind.__name__ for kind in kinds)}")
        if verb not in VERB_ONLY_KEYS.get(key, VERBS):
            raise Stop(EXIT_CONFIG, f"{label} has {key}, which belongs on a {' or '.join(VERB_ONLY_KEYS[key])} step")
    if not step.get("name") or not step.get("run"):
        raise Stop(EXIT_CONFIG, f"{label} needs a name and a run list")
    if not STEP_NAME.fullmatch(step["name"]):
        raise Stop(EXIT_CONFIG, f"{label} name must be one word of letters, digits, dots, hyphens, or _", "step names are given on the command line, as in scripts/verify.sh format")
    if not is_words(step["run"]):
        raise Stop(EXIT_CONFIG, f"{label} run must be a list of non-empty strings", "put pipes and redirects in a file under scripts/tasks/")
    for key in ("check", "needs", "paths", "cache_dirs"):
        if key in step and not is_words(step[key]):
            raise Stop(EXIT_CONFIG, f"{label} {key} must be a list of non-empty strings")
    if not all(is_folder_inside(name) for name in step.get("cache_dirs", [])):
        raise Stop(EXIT_CONFIG, f"{label} cache_dirs must name folders below the folder the step runs in, with no wildcard", 'for example cache_dirs = [".next"]')
    if not all(isinstance(key, str) and isinstance(env_value, str) for key, env_value in step.get("env", {}).items()):
        raise Stop(EXIT_CONFIG, f"{label} env must map strings to strings")
    if any(key.startswith("DEVKIT_") for key in step.get("env", {})):
        raise Stop(EXIT_CONFIG, f"{label} env sets a DEVKIT_ name", "those names belong to the engine, so pick another one")
    if not all(isinstance(name, str) and name for name in step.get("services", [])):
        raise Stop(EXIT_CONFIG, f"{label} services must be a list of service names")
    for key in ("timeout_secs", "stop_secs", "min_count"):
        if key in step and step[key] < 1:
            raise Stop(EXIT_CONFIG, f"{label} {key} must be at least 1")
    if step.get("effect", "local") not in EFFECTS:
        raise Stop(EXIT_CONFIG, f"{label} effect must be one of {', '.join(EFFECTS)}")
    validate_ready(verb, step, label)
    validate_guards(verb, step, label)


def validate_ready(verb, step, label):
    is_server = verb == "dev" or step.get("background")
    if "ready_port" in step and not 1 <= step["ready_port"] <= 65535:
        raise Stop(EXIT_CONFIG, f"{label} ready_port must be between 1 and 65535")
    if step.get("background") and "ready_port" not in step and "ready_url" not in step:
        raise Stop(EXIT_CONFIG, f"{label} is a background step and needs ready_port or ready_url")
    if "ready_url" in step:
        try:
            parts = urlsplit(step["ready_url"])
            is_valid_url = parts.scheme == "http" and parts.port != 0 and not parts.username and is_loopback(parts.hostname or "")
        except ValueError:
            is_valid_url = False
        if not is_valid_url or not is_server or "ready_port" in step:
            raise Stop(EXIT_CONFIG, f"{label} ready_url must be one http address on this machine, on a dev or background step, with no ready_port beside it", 'for example ready_url = "http://127.0.0.1:3000/health"')
    if "ready_status" in step and ("ready_url" not in step or not 100 <= step["ready_status"] <= 599):
        raise Stop(EXIT_CONFIG, f"{label} ready_status is the HTTP status that ready_url must answer, so it needs ready_url and a number from 100 to 599")


def validate_guards(verb, step, label):
    if step.get("effect", "local") != "local" and (verb == "dev" or step.get("background")):
        raise Stop(EXIT_CONFIG, f"{label} is {step['effect']}, but a dev or background step must be local", "move the action into a step that runs to its end")
    if "count" in step:
        try:
            group_count = re.compile(step["count"]).groups
        except re.error as error:
            raise Stop(EXIT_CONFIG, f"{label} count is not a valid pattern: {error}") from None
        if group_count != 1:
            raise Stop(EXIT_CONFIG, f"{label} count needs exactly one group, around the number", r"for example count = '^test result: ok\. (\d+) passed;'")
        if verb == "dev" or step.get("background"):
            raise Stop(EXIT_CONFIG, f"{label} has a count, but a dev or background step never ends with a result")
    if "min_count" in step and "count" not in step:
        raise Stop(EXIT_CONFIG, f"{label} has min_count without count")
    names = database_names(step)
    if not all(isinstance(name, str) and re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", name) for name in names) or len(set(names)) != len(names):
        raise Stop(EXIT_CONFIG, f"{label} database_env must be the name of one variable, or a list of different names", 'for example database_env = "DATABASE_URL", or database_env = ["DATABASE_URL", "TEST_DATABASE_URL"]; a step that uses no database says database_env = []')
    if "env_file" in step and (not names or not step["env_file"]):
        raise Stop(EXIT_CONFIG, f"{label} env_file is the file that holds database_env, so it needs both")
    if "artifacts" in step:
        if step.get("effect") != "remote":
            raise Stop(EXIT_CONFIG, f"{label} has artifacts, which belong on a remote step")
        if not is_words(step["artifacts"]) or not all(is_inside_pattern(pattern) for pattern in step["artifacts"]):
            raise Stop(EXIT_CONFIG, f"{label} artifacts must be a list of paths or patterns inside the project", 'for example artifacts = ["dist/*.whl"]')


def is_folder_inside(name):
    path = Path(name)
    return bool(path.parts) and not path.is_absolute() and ".." not in path.parts and not re.search(r"[*?\[]", name)


def is_inside_pattern(pattern):
    path = Path(pattern)
    if path.is_absolute() or ".." in path.parts or not path.parts:
        return False
    try:
        next(Path(os.devnull).glob(pattern), None)
    except (ValueError, NotImplementedError):
        return False
    except OSError:
        pass
    return True


def validate_needs(verb, steps):
    earlier_steps = {}
    for step in steps:
        label = f"[[{verb}]] {step['name']}"
        for need in step.get("needs", []):
            if verb == "dev" or need not in earlier_steps:
                raise Stop(EXIT_CONFIG, f"{label} needs {need}, which is not a step above it", "name a step of the same verb that stands higher in scripts/devkit.toml; dev steps start in file order and take no needs")
            if earlier_steps[need].get("manual") and not step.get("manual"):
                raise Stop(EXIT_CONFIG, f"{label} needs {need}, which is manual and runs only when named", "make both manual, or neither")
        earlier_steps[step["name"]] = step


def read_config(root):
    path = root / "scripts" / "devkit.toml"
    try:
        return tomllib.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        raise Stop(EXIT_CONFIG, f"missing {path.relative_to(root)}", "create it with the standardizing-dev-scripts kit (kit.py init), then edit it") from None
    except OSError as error:
        raise Stop(EXIT_CONFIG, f"could not read {path.relative_to(root)}: {error.strerror or error}", "fix the path or its permissions, then run this again") from None
    except UnicodeDecodeError:
        raise Stop(EXIT_CONFIG, "devkit.toml is not UTF-8 text", "save scripts/devkit.toml as UTF-8, then run this again") from None
    except tomllib.TOMLDecodeError as error:
        raise Stop(EXIT_CONFIG, f"devkit.toml does not parse: {error}", "move scripts/devkit.toml aside, rerun the kit init command to redraft it, then copy your steps back") from None


def validate_project(config):
    unknown_tables = sorted(set(config) - TOP_KEYS)
    if unknown_tables:
        raise Stop(EXIT_CONFIG, f"devkit.toml has unknown tables: {', '.join(unknown_tables)}", f"verbs are: {', '.join(VERBS)}")
    project = config.get("project", {})
    if not isinstance(project, dict):
        raise Stop(EXIT_CONFIG, "project must be written as a [project] table", "write [project] with name and stack, then one [[tool]] or [[VERB]] table per entry")
    unknown_keys = sorted(set(project) - set(PROJECT_KEYS))
    if unknown_keys:
        raise Stop(EXIT_CONFIG, f"[project] has unknown keys: {', '.join(unknown_keys)}", f"allowed keys: {', '.join(PROJECT_KEYS)}")
    for key in ("name", "version"):
        if key in project and not isinstance(project[key], str):
            raise Stop(EXIT_CONFIG, f"[project] {key} must be a string", f'write {key} as a quoted string, for example {key} = "1.0.0"')
    stack = project.get("stack", [])
    if not isinstance(stack, list) or not all(isinstance(technology, str) for technology in stack):
        raise Stop(EXIT_CONFIG, "[project] stack must be a list of strings", "write stack as a list, for example stack = [\"rust\"]")
    limit = project.get("max_parallel", DEFAULT_PARALLEL)
    if type(limit) is not int or limit < 1:
        raise Stop(EXIT_CONFIG, "[project] max_parallel must be a whole number of at least 1", f"leave it out for {DEFAULT_PARALLEL} steps at a time")


def validate_tables(config):
    for key in (*TABLE_KEYS, *VERBS):
        tables = config.get(key, [])
        if not isinstance(tables, list) or not all(isinstance(table, dict) for table in tables):
            raise Stop(EXIT_CONFIG, f"{key} must be written as [[{key}]] tables", f"write each {key} entry as its own [[{key}]] table")
    for key, required in TABLE_KEYS.items():
        allowed = f"allowed keys: {', '.join(sorted(ALLOWED_TABLE_KEYS[key]))}"
        for table in config.get(key, []):
            extra_keys = sorted(set(table) - ALLOWED_TABLE_KEYS[key])
            if extra_keys:
                raise Stop(EXIT_CONFIG, f"[[{key}]] has unknown keys: {', '.join(extra_keys)}", allowed)
            if any(type(table.get(name)) is not kind for name, kind in required.items()):
                needs = ", ".join(f"{name} ({kind.__name__})" for name, kind in required.items())
                raise Stop(EXIT_CONFIG, f"every [[{key}]] table needs {needs}", allowed)
            if "hint" in table and type(table["hint"]) is not str:
                raise Stop(EXIT_CONFIG, f"every [[{key}]] hint must be a string")
            if key == "tool" and "optional" in table and type(table["optional"]) is not bool:
                raise Stop(EXIT_CONFIG, "every [[tool]] optional must be true or false")
            if key == "service" and (("host" in table and type(table["host"]) is not str) or not 1 <= table["port"] <= 65535):
                raise Stop(EXIT_CONFIG, "every [[service]] needs a host string and a port between 1 and 65535")
            if key == "file" and "keys" in table and (not is_words(table["keys"]) or not all(re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", name) for name in table["keys"])):
                raise Stop(EXIT_CONFIG, "every [[file]] keys must be a list of variable names", 'for example keys = ["DATABASE_URL"], and never a value')


def validate_config(config):
    validate_project(config)
    validate_tables(config)
    services = {service["name"] for service in config.get("service", [])}
    for verb in VERBS:
        steps = config.get(verb, [])
        for step in steps:
            validate_step(verb, step)
            missing_services = [name for name in step.get("services", []) if name not in services]
            if missing_services:
                raise Stop(EXIT_CONFIG, f"[[{verb}]] {step['name']} names an undeclared service: {', '.join(missing_services)}", "add a [[service]] table with that name, or fix the step services list")
        if len(steps) != len({step["name"] for step in steps}):
            raise Stop(EXIT_CONFIG, f"[[{verb}]] step names must be unique", "rename one of the steps in scripts/devkit.toml")
        validate_needs(verb, steps)
    if config.get("dev") and not any(step.get("critical", True) for step in config["dev"]):
        raise Stop(EXIT_CONFIG, "every [[dev]] step has critical = false, so dev would never end", "leave critical out of the step the others exist for")
    return config


def load_config(root):
    return validate_config(read_config(root))


# Guard: a step that is not an approved remote step finds these wrappers first in PATH.
# They judge the real arguments. A call by absolute path, a tool that calls a registry itself, and a
# login shell with another PATH get past them. A push that git itself starts meets PUSH_RULE instead.

GUARD = r"""#!/bin/sh
dk_tool=${0##*/}
dk_places=$PATH:${0%/*}

find_tool() {
	IFS=:
	set -f
	for dk_place in $PATH; do
		dk_real=${dk_place:-.}/$dk_tool
		case $dk_place in */devkit-guard | */devkit-guard/) ;; *) [ -f "$dk_real" ] && [ -x "$dk_real" ] && break ;; esac
		dk_real=''
	done
	set +f
	unset IFS
	[ -n "$dk_real" ] && return
	printf '%s: not found\n' "$dk_tool" >&2
	exit 127
}

pass() {
	find_tool
	exec "$dk_real" "$@"
}

refuse() {
	printf 'devkit: %s was refused, because only an approved remote step may run it\n' "$1" >&2
	IFS=:
	set -f
	for dk_place in $dk_places; do
		case $dk_place in */devkit-guard | */devkit-guard/) printf '%s\n' "$1" >>"${dk_place%/}/../refused" ;; esac
	done
	exit 7
}

only_reads() {
	case $1 in add | am | apply | archive | backfill | bisect | blame | branch | bundle | cat-file | check-attr | check-ignore | check-ref-format | checkout | cherry | cherry-pick | clean | clone | commit | commit-tree | config | count-objects | credential | describe | diff | diff-files | diff-index | diff-tree | difftool | fast-export | fast-import | fetch | fetch-pack | for-each-ref | format-patch | fsck | gc | grep | hash-object | help | history | hook | index-pack | init | interpret-trailers | log | ls-files | ls-remote | ls-tree | maintenance | merge | merge-base | merge-file | merge-tree | mergetool | mktag | mktree | mv | name-rev | notes | pack-objects | pack-refs | patch-id | prune | pull | range-diff | read-tree | rebase | reflog | refs | remote | repack | replace | rerere | reset | restore | rev-list | rev-parse | revert | rm | shortlog | show | show-ref | sparse-checkout | stash | status | stripspace | submodule | switch | symbolic-ref | tag | unpack-objects | update-index | update-ref | var | verify-commit | verify-pack | verify-tag | version | whatchanged | worktree | write-tree | 'subtree add' | 'subtree pull' | 'subtree merge' | 'subtree split') return 0 ;; esac
	return 1
}

drop_push_rules() {
	while [ "${GIT_CONFIG_COUNT:-0}" -gt 0 ] 2>/dev/null && eval "[ \"\$GIT_CONFIG_KEY_$((GIT_CONFIG_COUNT - 1))\" = url.devkit-refused://.pushInsteadOf ]"; do
		GIT_CONFIG_COUNT=$((GIT_CONFIG_COUNT - 1))
	done
}

judge_git() {
	dk_command='' dk_preview='' dk_last=''
	for dk_word; do
		case $dk_last in -C | -c | --git-dir | --work-tree | --namespace | --config-env | --super-prefix | --attr-source | -o | --push-option | --repo | --receive-pack | --exec) dk_last='' && continue ;; esac
		case $dk_word in
		--) break ;;
		--dry-run) dk_preview=1 ;;
		--no-d*) dk_preview='' ;;
		-*) ;;
		*) case $dk_command:$dk_last in :*) dk_command=$dk_word ;; lfs:lfs | subtree:subtree) dk_command="$dk_command $dk_word" ;; esac ;;
		esac
		dk_last=$dk_word
	done
	[ -n "$dk_command" ] || pass "$@"
	only_reads "$dk_command" && pass "$@"
	find_tool
	if [ "$dk_command" = "$1" ]; then
		dk_alias=$("$dk_real" config --get "alias.$1" 2>/dev/null)
		case $dk_alias in '' | !*) ;; *) dk_command=${dk_alias%%[!a-z-]*} ;; esac
		only_reads "$dk_command" && pass "$@"
	fi
	case $dk_command$dk_preview in
	push1 | 'lfs push1' | 'lfs pre-push1') drop_push_rules && pass "$@" ;;
	'lfs push' | 'lfs pre-push') refuse "git $dk_command" ;;
	'lfs '*) pass "$@" ;;
	esac
	dk_trace=${0%/*}/../push.$$
	GIT_ALLOW_PROTOCOL=file LANGUAGE=en GIT_TRACE2_EVENT=$dk_trace "$dk_real" "$@"
	dk_status=$?
	dk_refused=''
	if grep -q "transport '[^']*' not allowed" "$dk_trace" 2>/dev/null; then
		grep -Eq '"cmd_name".*"name":"(push|send-pack|http-push)"' "$dk_trace" && dk_refused=push || dk_refused=fetch
	fi
	rm -f "$dk_trace"
	case $dk_refused in
	push) refuse "git $dk_command to an address on the network" ;;
	fetch) printf 'devkit: git %s reached for the network inside a command of its own, which this guard does not let through, so call git fetch or git pull itself\n' "$dk_command" >&2 ;;
	esac
	exit "$dk_status"
}

is_loopback() {
	dk_host=${1#sparse+}
	case $dk_host in http://* | https://* | docker://*) dk_host=${dk_host#*://} ;; esac
	case ${dk_host%%/*} in
	*@*) return 1 ;;
	localhost | localhost:* | 127.0.0.1 | 127.0.0.1:* | '[::1]' | '[::1]:'*) return 0 ;;
	esac
	return 1
}

note_target() {
	if ! is_loopback "$1"; then
		dk_local=no
	elif [ -z "$dk_local" ]; then
		dk_local=yes
	fi
}

find_command() {
	dk_name=$dk_tool dk_hit='' dk_kind='' dk_chain='' dk_unsure='' dk_starts=''
	case $dk_tool in npx | bunx | uvx) dk_name='' dk_starts=1 ;; esac
	for dk_word; do
		case $dk_starts:${dk_word%%@*} in 1:npm | 1:pnpm | 1:yarn | 1:bun | 1:cargo | 1:uv | 1:twine | 1:mcp-publisher) dk_name=${dk_word%%@*} dk_chain="$dk_chain${dk_word%%@*} " dk_unsure='' && continue ;; esac
		case $dk_name:$dk_word in
		*:-- | *:-*=* | *:-s | *:--silent | *:-q | *:--quiet | *:-v | *:--verbose | *:-D | *:--debug | *:--no-* | *:--yes | *:-y | *:--recursive | *:--locked | *:--offline | *:--frozen | *:--workspaces | *:-ws | *:--if-present | *:true | *:false | pnpm:-r | pnpm:-w) dk_unsure='' && continue ;;
		*:-*) dk_unsure=1 && continue ;;
		cargo:+*) continue ;;
		npm:pub | npm:publ | npm:publi | npm:publis | npm:publish | npm:unp* | pnpm:publish | pnpm:unpublish | yarn:publish | bun:publish | cargo:publish | uv:publish | mcp-publisher:publish | twine:upload) dk_hit="$dk_tool $dk_chain$dk_word" && return ;;
		docker:push | podman:push) dk_kind=image dk_hit="$dk_tool $dk_chain$dk_word" && return ;;
		docker:build | docker:bake | docker:b | podman:build) dk_kind=build ;;
		cargo:release) dk_kind=release ;;
		gh:create | gh:new | gh:upload | gh:delete | gh:delete-asset | gh:edit) case $dk_chain in *release*) dk_hit="gh release $dk_word" && return ;; esac ;;
		npm:exec | npm:x | pnpm:dlx | pnpm:exec | yarn:dlx | yarn:exec | bun:x | uv:run) [ -n "$dk_unsure" ] || dk_name='' && dk_starts=1 dk_chain="$dk_chain$dk_word " dk_unsure='' && continue ;;
		npm:stage | pnpm:recursive | pnpm:multi | pnpm:m | yarn:npm | yarn:workspaces | yarn:foreach | cargo:ws | cargo:workspaces | docker:image | docker:compose | docker:manifest | docker:buildx | docker:builder | podman:image | podman:compose | podman:manifest | gh:release | uv:tool) dk_chain="$dk_chain$dk_word " dk_unsure='' && continue ;;
		yarn:workspace) dk_chain="$dk_chain$dk_word " dk_unsure=1 && continue ;;
		esac
		[ -n "$dk_unsure" ] || return
		dk_unsure=''
	done
}

read_flags() {
	dk_preview='' dk_local='' dk_last='' dk_images=''
	for dk_word; do
		case $dk_starts:${dk_word%%@*} in "1:$dk_name") dk_preview='' dk_local='' ;; esac
		case "$dk_name $dk_last" in
		"npm --registry" | "pnpm --registry" | "bun --registry" | "cargo --index" | "uv --publish-url" | "twine --repository-url") note_target "$dk_word" ;;
		"docker -t" | "docker --tag" | "podman -t" | "podman --tag") [ "$dk_kind" != build ] || note_target "$dk_word" ;;
		*" --dry-run") [ "$dk_word" != false ] || dk_preview='' ;;
		esac
		dk_last=$dk_word
		case $dk_word in
		--) break ;;
		--dry-run | --dry-run=true) dk_preview=1 ;;
		--dry* | --no-d*) dk_preview='' ;;
		esac
		case $dk_name:$dk_word in
		npm:--registry=* | pnpm:--registry=* | bun:--registry=* | cargo:--index=* | uv:--publish-url=* | twine:--repository-url=*) note_target "${dk_word#*=}" ;;
		cargo:--execute | cargo:-x* | cargo:-[!-]*x*) [ "$dk_kind" != release ] || refuse "cargo release --execute" ;;
		esac
		case $dk_kind:$dk_word in
		build:--push | build:--push=true) dk_hit="$dk_tool build --push" ;;
		build:*type=registry* | build:*push=true*) dk_hit="$dk_tool build --push" dk_local=no ;;
		build:--tag=*) note_target "${dk_word#*=}" ;;
		build:-t?*) dk_local=no ;;
		image:push) dk_images=1 ;;
		image:-*) ;;
		image:*) [ -z "$dk_images" ] || note_target "$dk_word" ;;
		esac
	done
}

[ "$dk_tool" != git-remote-devkit-refused ] || refuse "git push to an address on the network"
[ "$dk_tool" != git ] || judge_git "$@"
find_command "$@"
read_flags "$@"
[ -n "$dk_hit" ] || pass "$@"
case "$dk_preview:$dk_name $dk_chain" in
"1:npm "* | "1:pnpm "* | "1:bun "* | "1:cargo "* | "1:uv " | "1:yarn "*"npm " | "1:docker "*"compose " | "1:podman "*"compose ") pass "$@" ;;
esac
[ "$dk_local" = yes ] || refuse "$dk_hit"
case $dk_name in
npm | pnpm | bun)
	# A scope in .npmrc can name another registry than --registry does, so only this machine stays reachable.
	export npm_config_proxy=http://127.0.0.1:9 npm_config_https_proxy=http://127.0.0.1:9 npm_config_noproxy=localhost,127.0.0.1,::1
	export HTTP_PROXY=$npm_config_proxy HTTPS_PROXY=$npm_config_proxy NO_PROXY=$npm_config_noproxy http_proxy=$npm_config_proxy https_proxy=$npm_config_proxy no_proxy=$npm_config_noproxy
	;;
esac
pass "$@"
"""


def without_guards(path):
    return os.pathsep.join(folder for folder in path.split(os.pathsep) if Path(folder).name != GUARD_FOLDER)


def write_guard(place, search_path):
    folder, script = place / GUARD_FOLDER, place / "guard"
    if os.pathsep in str(folder):
        raise OSError(errno.EINVAL, "a folder with a colon in its name cannot stand in PATH", str(folder))
    clear_folder(place)
    folder.mkdir(parents=True, mode=0o700)
    script.write_text(GUARD, encoding="utf-8")
    script.chmod(0o700)
    for name in (*GUARDED_TOOLS, PUSH_HELPER):
        if shutil.which("git" if name == PUSH_HELPER else name, path=search_path):
            (folder / name).symlink_to("../guard")
    if not os.access(script, os.X_OK):
        raise OSError(errno.EACCES, "the state folder does not let a program run, so the publish guard cannot work", str(script))
    return str(folder)


def push_settings(environment, is_guarded):
    count_text = environment.get("GIT_CONFIG_COUNT") or "0"
    setting_names = [(f"GIT_CONFIG_KEY_{index}", f"GIT_CONFIG_VALUE_{index}") for index in range(int(count_text) if re.fullmatch(r"[0-9]{1,4}", count_text) else 0)]
    if not re.fullmatch(r"[0-9]{1,4}", count_text) or not all(key_name in environment and value_name in environment for key_name, value_name in setting_names):
        return environment
    pairs = [(environment[key_name], environment[value_name]) for key_name, value_name in setting_names if environment[key_name] != PUSH_RULE]
    pairs += [(PUSH_RULE, start) for start in NETWORK_PREFIXES] if is_guarded else []
    settings = {name: setting for index, pair in enumerate(pairs) for name, setting in zip((f"GIT_CONFIG_KEY_{index}", f"GIT_CONFIG_VALUE_{index}"), pair)}
    other_variables = {name: env_value for name, env_value in environment.items() if name != "GIT_CONFIG_COUNT" and not any(name in pair_names for pair_names in setting_names)}
    return {**other_variables, **settings, **({"GIT_CONFIG_COUNT": str(len(pairs))} if pairs else {})}


# Guard: remote commands in the text of a step

def package_file(folder):
    try:
        package = json.loads((folder / "package.json").read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}
    return package if isinstance(package, dict) else {}


def member_packages(root):
    packages = {}
    for directory, names, files in os.walk(root):
        folder = Path(directory)
        place = folder.relative_to(root)
        names[:] = sorted(name for name in names if name not in LIBRARY_FOLDERS and not name.startswith(".")) if len(place.parts) < 4 else []
        if "package.json" in files and place.parts:
            packages[folder] = {str(package_file(folder).get("name")), str(place)}
    return packages


def recipes(text):
    recipe_table, body = {}, None
    for line_number, line in shell_lines(text):
        if line[:1].isspace():
            if body is not None and line.strip():
                body.append((line_number, line.strip().lstrip("@-+")))
            continue
        header = None if re.match(r"[\w.-]+\s*[?+!:]*=", line) else re.match(r"([^\s:][^:]*):{1,2}(.*)", line)
        body = [] if header else None
        for name in header.group(1).split() if header else ():
            needs, _, inline_command = header.group(2).partition(";")
            recipe_parts = recipe_table.setdefault(name.lstrip("@"), ([], []))
            recipe_parts[0].extend(re.findall(r"[\w./-]+", needs.partition("#")[0]))
            recipe_parts[1].append(body)
            if inline_command.strip():
                recipe_parts[1].append([(line_number, inline_command.strip())])
    return recipe_table


def shell_lines(text):
    start, joined = 1, ""
    for line_number, line in enumerate(text.splitlines(), 1):
        if not joined:
            start = line_number
        if line.endswith("\\"):
            joined += line[:-1] + " "
            continue
        if not (joined + line).lstrip().startswith("#"):
            yield start, joined + line
        joined = ""
    if joined:
        yield start, joined


def resolved_script(root, folder, script_folder, word):
    scripts = root / "scripts"
    word = re.sub(r"^\$\{?\w+[^/]*/", "", word)
    for path in (script_folder / word, folder / word, root / word, script_folder / Path(word).name):
        with contextlib.suppress(OSError, ValueError):
            path = path.resolve()
            if path.is_file() and path.is_relative_to(root) and not LIBRARY_FOLDERS & set(path.relative_to(root).parts) and not TEST_FILE.search(path.name) and not (path.parent == scripts and (path.stem in VERBS or path.name == "devkit.py")):
                return path
    return None


@dataclass(frozen=True)
class Source:
    label: str
    line_number: int
    text: str
    is_shell: bool = True


class StepSources:
    def __init__(self, root, step):
        self.root = root.resolve()
        self.folder = self.script_folder = self.root / step.get("cwd", ".")
        self.files = set()
        self.visited_targets = set()
        self.sources = []
        run = step["run"]
        self.scan_command("the command", 0, shlex.join(run))
        if Path(run[0]).name not in FILE_READERS and not SYNTAX_CHECK.match(shlex.join(run)):
            for word in run:
                if SCRIPT_FILE.match(word) or os.sep in word:
                    self.scan_file(resolved_script(self.root, self.folder, self.script_folder, word))

    @contextlib.contextmanager
    def inside(self, folder, script_folder):
        previous_folders = self.folder, self.script_folder
        self.folder, self.script_folder = folder, script_folder
        yield
        self.folder, self.script_folder = previous_folders

    def label(self, path):
        return os.path.relpath(path, self.root)

    def scan_command(self, label, line_number, text):
        for segment in SHELL_SEGMENT.findall(text):
            self.sources.append(Source(label, line_number, segment))
            for call in RUNNER_CALL.finditer(segment):
                if not is_shell_note(segment, call.start()):
                    words = re.findall(r"[^\s\"'`()]+", segment[call.end():])
                    (self.recipe_call if call.group(1) in RUNNER_FILES else self.package_call)(call.group(1), words)
            called = None if SYNTAX_CHECK.match(segment) else CALLED_FILE.match(segment) or SOURCED_FILE.match(segment)
            if called:
                self.scan_file(resolved_script(self.root, self.folder, self.script_folder, called.group(1)))

    def package_call(self, package_manager, words):
        places, names, is_everywhere = [], [], False
        rest = iter(words)
        for word in rest:
            option, _, value = word.partition("=")
            if word == "--":
                break
            if option in FOLDER_OPTIONS and (package_manager, option) != ("pnpm", "-w"):
                places.append(value or next(rest, ""))
            elif option in EVERY_PACKAGE_OPTIONS:
                is_everywhere = True
            elif not word.startswith("-"):
                names.append(word)
        if package_manager == "yarn" and names[:1] == ["workspace"]:
            places, names = names[1:2], names[2:]
        if names[:1] in (["run"], ["run-script"]):
            names = names[1:]
        elif package_manager == "bun" and names[:1] in (["test"], ["build"]):
            return
        for folder in self.package_folders(places, is_everywhere) if names else ():
            self.scan_package_script(folder, names[0])

    def package_folders(self, places, is_everywhere):
        if not places and not is_everywhere:
            return [self.folder]
        manifest_folders = [path for place in places for path in (self.folder / place, self.root / place) if (path / "package.json").is_file()]
        if manifest_folders:
            return manifest_folders[:1] if len(places) == 1 else manifest_folders
        patterns = [place.strip(".^{}!").strip("/") for place in places] or ["*"]
        return [folder for folder, names in member_packages(self.root).items() if any(fnmatch(name, pattern) for name in names for pattern in patterns)]

    def scan_package_script(self, folder, name):
        scripts = package_file(folder).get("scripts")
        path = (folder / "package.json").resolve()
        for script in (f"pre{name}", name, f"post{name}") if isinstance(scripts, dict) else ():
            if isinstance(scripts.get(script), str) and (path, script) not in self.visited_targets:
                self.visited_targets.add((path, script))
                self.files.add(path)
                with self.inside(folder, folder):
                    self.scan_command(f"{self.label(path)} {script}", 0, scripts[script])

    def recipe_call(self, runner, words):
        folder, path, names = self.folder, None, []
        rest = iter(words)
        for word in rest:
            if word in ("-C", "--directory", "-d", "--working-directory"):
                folder = folder / next(rest, "")
            elif word in ("-f", "--file", "--justfile"):
                path = next(rest, "")
            elif not word.startswith("-") and "=" not in word:
                names.append(word)
        path = next((folder / name for name in ([path] if path else RUNNER_FILES[runner]) if (folder / name).is_file()), None)
        if path is None:
            return
        path = path.resolve()
        found = recipes(path.read_text(encoding="utf-8", errors="replace"))
        self.files.add(path)
        for name in names or [name for name in found if not name.startswith(".")][:1]:
            self.scan_recipe(path, found, name)

    def scan_recipe(self, path, found, name):
        if name not in found or (path, name) in self.visited_targets:
            return
        self.visited_targets.add((path, name))
        needs, bodies = found[name]
        for need in needs:
            self.scan_recipe(path, found, need)
        with self.inside(path.parent, path.parent):
            for line_number, line in (line for body in bodies for line in body):
                self.scan_command(self.label(path), line_number, line)

    def scan_file(self, path):
        if path is None or path in self.visited_targets:
            return
        self.visited_targets.add(path)
        self.files.add(path)
        try:
            text = path.read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError):
            return
        label = self.label(path)
        if not SHELL_FILE.match(path.name) and not SHELL_LINE.match(text):
            if SCRIPT_FILE.match(path.name) or text.startswith("#!"):
                self.sources.append(Source(label, 1, text, is_shell=False))
            return
        with self.inside(self.folder, path.parent):
            for line_number, line in shell_lines(text):
                self.scan_command(label, line_number, line)


def is_shell_note(text, position):
    quote_levels, index = [["", 0]], 0
    while index < position:
        char, level = text[index], quote_levels[-1]
        if level[0] == "'":
            level[0] = "" if char == "'" else "'"
        elif char == "\\":
            index += 1
        elif text.startswith("$(", index) or (char == "(" and not level[0]):
            index += char == "$"
            quote_levels.append(["", index + 1])
        elif char == "`" and len(level) == 2 or char == ")" and not level[0] and len(quote_levels) > 1:
            if char == "`":
                quote_levels.append(["", index + 1, "`"])
            else:
                quote_levels.pop()
        elif char == "`":
            quote_levels.pop()
        elif char == '"' or (char == "'" and not level[0]):
            level[0] = "" if level[0] else char
        elif char == "#" and not level[0] and (index == 0 or text[index - 1].isspace()):
            index = text.find("\n", index)
            if index < 0 or index >= position:
                return True
            level[1] = index + 1
        elif char in ";&|\n" and not level[0]:
            level[1] = index + 1
        index += 1
    quote, start = quote_levels[-1][:2]
    return bool(quote) and MESSAGE_CALL.match(text[start:position]) is not None


def is_code_note(text, position):
    line = text[text.rfind("\n", 0, position) + 1:position]
    is_message = MESSAGE_CALL.match(line) is not None and any(line.count(quote) % 2 for quote in "\"'`")
    return is_message or line.lstrip().startswith(("#", "//", "/*", "* "))


def stays_here(text, match):
    words = re.findall(r"[A-Za-z][\w-]*", match.group())
    arguments_start = match.start() + re.match(rf"[\w-]+{VERSION_SUFFIX}", match.group()).end()
    if words[0] == "git" and "lfs" not in words and FOLDER_PUSH.match(text, match.end()):
        return True
    if words[0] in ("npm", "pnpm", "bun") and LOCAL_REGISTRY.match(text, arguments_start):
        return True
    return "release" not in words and PREVIEW_TOOLS.get(words[0], "-") in ("", *words) and PREVIEW_FLAG.match(text, arguments_start) is not None


def remote_command(root, step):
    for source in StepSources(root, step).sources:
        for match in REMOTE_COMMAND.finditer(source.text):
            if (is_shell_note if source.is_shell else is_code_note)(source.text, match.start()) or stays_here(source.text, match):
                continue
            call_text = " ".join(re.findall(r"(?<!@)\b[A-Za-z][\w-]*", match.group()))
            line_number = source.line_number + source.text.count("\n", 0, match.start())
            return f"{source.label}{f':{line_number}' if source.line_number else ''}", call_text if len(call_text) < 60 else call_text.split()[0] + " " + call_text.split()[-1]
    return None


def effect_problems(root, verb, steps):
    problems, warnings = [], []
    for step in steps:
        label = f"[[{verb}]] {step['name']}"
        found = remote_command(root, step) if step.get("effect") != "remote" else None
        if verb in STATED_EFFECT_VERBS and "effect" not in step and not found:
            problems.append({"code": "effect_missing", "step": step["name"], "message": f"{label} does not state its effect", "fix": 'add effect = "local", "destructive", or "remote" to the step in scripts/devkit.toml'})
        if found and verb not in STATED_EFFECT_VERBS:
            warnings.append(f"{label} holds {found[1]} in {found[0]}, so a guard judges each such call when the step runs")
        elif found:
            problems.append({"code": "effect_not_remote", "step": step["name"], "message": f'{label} runs a remote command and is not marked effect = "remote": {found[1]} in {found[0]}', "fix": 'set effect = "remote" on the step, or move the remote command into a step and a task file of its own'})
        found = remote_command(root, {**step, "run": step["check"]}) if "check" in step else None
        if found:
            warnings.append(f"{label}: its check holds {found[1]} in {found[0]}, and a check only looks, so a guard judges each such call")
    return problems, warnings


# Guard: the verify pass and the rehearsed files

def run_probe(root, *command):
    try:
        return subprocess.run(command, cwd=root, capture_output=True, text=True, encoding="utf-8", errors="replace", stdin=subprocess.DEVNULL, check=False, timeout=20, env={**os.environ, **NO_DOWNLOADS_ENV})
    except (OSError, subprocess.TimeoutExpired):
        return None


def tool_version(root, name):
    path = shutil.which(name, path=without_guards(os.environ.get("PATH", os.defpath)))
    if path is None:
        return "missing"
    completed = run_probe(root, path, "--version")
    line = next((line.strip() for line in (completed.stdout + "\n" + completed.stderr).splitlines() if line.strip()), "") if completed else ""
    if line and completed.returncode == 0:
        return line
    file_stat = Path(path).resolve().stat()
    return f"{Path(path).resolve()} {file_stat.st_size} {file_stat.st_mtime_ns}"


def tree_facts(root):
    return {"tree": clean_tree_id(root), "engine": file_digest(Path(__file__)), "config": file_digest(root / "scripts" / "devkit.toml")}


def verify_facts(root, config):
    steps = {step["name"]: step["run"] for step in config.get("verify", [])}
    return {**tree_facts(root), "steps": {name: digest(run) for name, run in steps.items()}, "tools": {tool["name"]: tool_version(root, tool["name"]) for tool in config.get("tool", [])}}


def first_difference(saved_facts, current_facts):
    for key, label in (("tree", "the git tree"), ("engine", "scripts/devkit.py"), ("steps", "the command of verify step"), ("config", "scripts/devkit.toml"), ("tools", "the version of tool")):
        saved_value, current_value = saved_facts.get(key), current_facts.get(key)
        if saved_value == current_value:
            continue
        if isinstance(current_value, dict):
            saved_value = saved_value if isinstance(saved_value, dict) else {}
            return f"{label} {next(name for name in sorted({*saved_value, *current_value}) if saved_value.get(name) != current_value.get(name))}"
        return label
    return ""


def verify_refusal(root, base, config):
    refusal = tree_refusal(root)
    if refusal:
        return refusal, []
    rerun_advice = ("run scripts/verify.sh on the clean tree, then run this again", "scripts/verify.sh")
    try:
        saved = json.loads((base / RECORD_FILES["verify"]).read_text(encoding="utf-8"))
        age = time.time() - saved["finished_at"]
    except (OSError, ValueError, TypeError, KeyError):
        return Stop(EXIT_REFUSED, "no full verify pass is recorded for this exact tree", *rerun_advice), []
    if not 0 <= age <= VERIFY_LIFETIME_SECONDS:
        return Stop(EXIT_REFUSED, f"the recorded verify pass is not from the last {VERIFY_LIFETIME_SECONDS // 3600} hours", *rerun_advice), []
    field = first_difference(saved, verify_facts(root, config))
    if field:
        return Stop(EXIT_REFUSED, f"the recorded verify pass does not match: {field} differs", *rerun_advice), []
    return None, saved.get("manual", [])


def rehearsal_missing(config, verb, step):
    if "artifacts" not in step or config.get("rehearse"):
        return None
    return Stop(EXIT_CONFIG, f"[[{verb}]] {step['name']} sends files, and this project has no rehearse step that tests them", "add a [[rehearse]] step to scripts/devkit.toml that builds and tests those files")


def rehearsed_refusal(root, base, step):
    refusal = tree_refusal(root)
    if refusal:
        return refusal, []
    rerun_advice = ("rehearse these exact files, then make a new plan", "scripts/rehearse.sh")
    saved = read_saved(base / RECORD_FILES["rehearse"])
    if not isinstance(saved.get("artifacts"), dict):
        return Stop(EXIT_REFUSED, "no full rehearsal of these files is recorded", *rerun_advice), []
    field = first_difference(saved, tree_facts(root))
    if field:
        return Stop(EXIT_REFUSED, f"the recorded rehearsal does not match: {field} differs", *rerun_advice), []
    for pattern in step["artifacts"]:
        for name in saved.get("unwritten", {}).get(pattern, []):
            return Stop(EXIT_REFUSED, f"{name} matches the artifacts, and the rehearsal did not write it", REWRITE_HINT, "scripts/rehearse.sh"), []
        current_hashes, rehearsed_hashes = artifact_hashes(root, pattern), saved["artifacts"].get(pattern, {})
        for name in sorted({*current_hashes, *rehearsed_hashes}):
            if current_hashes.get(name) != rehearsed_hashes.get(name):
                reason = "was not there at the rehearsal" if name not in rehearsed_hashes else "was rehearsed and is gone" if name not in current_hashes else "changed after it was rehearsed"
                return Stop(EXIT_REFUSED, f"{name} {reason}", *rerun_advice), []
    return None, saved.get("manual", [])


# Guard: the database a step will reach

def is_loopback(host):
    try:
        addresses = {answer[4][0] for answer in socket.getaddrinfo(host, None)} if host == "localhost" else {host}
        return bool(addresses) and all(ipaddress.ip_address(address.partition("%")[0]).is_loopback for address in addresses)
    except (OSError, ValueError):
        return False


def is_same_host(host, declared_host):
    if host.startswith("/") or "localhost" in (host, declared_host):
        return is_loopback(declared_host)
    return is_loopback(declared_host) and ipaddress.ip_address(host) == ipaddress.ip_address(declared_host)


def env_file_value(path, name):
    assigned_values = set()
    pattern = re.compile(rf"\s*(?:export\s+)?{re.escape(name)}\s*=(.*)")
    for line in path.read_text(encoding="utf-8").splitlines():
        found = pattern.fullmatch(line)
        if not found:
            continue
        text = found.group(1).strip()
        quoted = re.fullmatch(r"'([^']*)'\s*(?:#.*)?|\"([^\"\\$]*)\"\s*(?:#.*)?", text)
        if quoted:
            assigned_values.add(quoted.group(1) if quoted.group(1) is not None else quoted.group(2))
            continue
        text = re.split(r"\s#", text)[0].strip()
        if re.search(r"[\"'$\\]", text):
            raise ValueError
        assigned_values.add(text)
    if len(assigned_values) > 1:
        raise ValueError
    return assigned_values.pop() if assigned_values else None


def database_places(database_url, environment):
    if re.search(r"[\s\\#]", database_url):
        raise ValueError
    parts = urlsplit(database_url)
    scheme = parts.scheme.split("+")[0]
    if scheme in DATABASE_FILE_SCHEMES and not parts.netloc and parts.path:
        return None
    if scheme not in DATABASE_PORTS or parts.netloc.count("@") > 1 or "@" in parts.path + parts.query or "," in parts.netloc:
        raise ValueError
    query_options = [(key.lower(), option_value) for key, option_value in parse_qsl(parts.query, keep_blank_values=True)]
    if any(key in ("service", "servicefile") for key, _ in query_options):
        raise ValueError
    hosts = [unquote(parts.hostname)] if parts.hostname else []
    hosts += [option_value for key, option_value in query_options if key in ("host", "hostaddr", "socket", "socketpath", "unix_socket")]
    ports = [parts.port] if parts.port is not None else []
    ports += [int(option_value) for key, option_value in query_options if key == "port"]
    if scheme in ("postgres", "postgresql"):
        if environment.get("PGSERVICE"):
            raise ValueError
        hosts += [environment["PGHOSTADDR"]] if environment.get("PGHOSTADDR") else []
        hosts = hosts or [environment.get("PGHOST") or "/"]
        ports = ports or [int(environment.get("PGPORT") or DATABASE_PORTS[scheme])]
    return hosts or ["localhost"], ports or [DATABASE_PORTS[scheme]]


def database_refusal(root, config, step, environment):
    names, sourced_urls, missing_file = database_names(step), {}, ""
    for name in names:
        database_url, source = environment.get(name), "the environment"
        if database_url is None and "env_file" in step:
            source = step["env_file"]
            try:
                database_url = env_file_value(root / source, name)
            except FileNotFoundError:
                missing_file = source
            except (OSError, UnicodeDecodeError):
                return Stop(EXIT_REFUSED, f"{name} is not set, and {source} could not be read", "fix the file or its permissions, then run this again"), None
            except ValueError:
                return Stop(EXIT_REFUSED, f"{name} in {source} cannot be read safely", f"write {name} once, as one plain or single-quoted value with no $ reference"), None
        if database_url:
            learn_secrets({name: database_url})
            sourced_urls[name] = database_url, source
    unset = f"{' and '.join(names)} {'is' if len(names) == 1 else 'are'} not set"
    if not sourced_urls and missing_file:
        return Stop(EXIT_REFUSED, f"{unset}, and {missing_file} does not exist", "create the env file, or set the variable, then run this again"), None
    if not sourced_urls:
        return Stop(EXIT_REFUSED, f"{unset}, so the database of this step is unknown", "set it in the environment, or name the file that holds it with env_file on the step"), None
    refusals = (address_refusal(config, name, source, database_url, environment) for name, (database_url, source) in sourced_urls.items())
    return next(filter(None, refusals), None), {name: database_url for name, (database_url, _) in sourced_urls.items()}


def address_refusal(config, name, source, database_url, environment):
    try:
        places = database_places(database_url, environment)
    except ValueError:
        return Stop(EXIT_REFUSED, f"{name} from {source} is not a database address this guard can read", "use one plain URL with a single loopback host")
    if places is None:
        return None
    hosts, ports = places
    if not all(host.startswith("/") or is_loopback(host) for host in hosts):
        return Stop(EXIT_REFUSED, f"{name} from {source} does not point at this machine", 'point it at the local database; a step for a database elsewhere is effect = "remote" with no database_env', who="owner")
    services = config.get("service", [])
    if not all(any(service["port"] == port and is_same_host(host, service.get("host", "127.0.0.1")) for service in services) for host in hosts for port in ports):
        return Stop(EXIT_REFUSED, f"{name} from {source} points at a host and port that no [[service]] declares", "add the local database as a [[service]] in scripts/devkit.toml, or fix the variable")
    return None


# Machine: ports, services, tools, and env keys

def port_answers(host, port):
    try:
        with socket.create_connection((host, port), timeout=1):
            return True
    except OSError:
        return False


def port_holder(port):
    listing = run_probe("/", "lsof", "-nP", f"-iTCP:{port}", "-sTCP:LISTEN", "-Fpc")
    pid_match = re.search(r"^p(\d+)$", listing.stdout, re.MULTILINE) if listing else None
    name_match = re.search(r"^c(.+)$", listing.stdout, re.MULTILINE) if listing else None
    if not pid_match:
        listing = run_probe("/", "ss", "-ltnpH", f"sport = :{port}")
        name_match = pid_match = re.search(r'\("([^"]+)",pid=(\d+)', listing.stdout) if listing else None
    if not pid_match:
        return "a process this user cannot see"
    holder_pid = pid_match.group(pid_match.lastindex)
    cwd_listing = run_probe("/", "lsof", "-a", "-p", holder_pid, "-d", "cwd", "-Fn")
    holder_folder = re.search(r"^n(.+)$", cwd_listing.stdout, re.MULTILINE).group(1) if cwd_listing and "\nn" in cwd_listing.stdout else ""
    with contextlib.suppress(OSError):
        holder_folder = os.readlink(f"/proc/{holder_pid}/cwd")
    return f"{name_match.group(1) if name_match else 'a process'} (PID {holder_pid}){f' in {holder_folder}' if holder_folder else ''}"


def cache_refusal(folder, name):
    place = folder / name
    if place.is_symlink() or (place.exists() and not place.is_dir()):
        return Stop(EXIT_REFUSED, f"{name} is not a plain folder, so --fresh leaves it alone", "remove it by hand after a look at it")
    if place.exists() and git(folder, "check-ignore", "--quiet", "--", name) is None:
        return Stop(EXIT_REFUSED, f"git does not ignore {name}, so --fresh leaves it alone", "--fresh removes only build output that git ignores: add the folder to .gitignore, or take it out of cache_dirs")
    if git(folder, "ls-files", "--", name):
        return Stop(EXIT_REFUSED, f"git tracks files in {name}, so --fresh leaves it alone", "take the folder out of cache_dirs")
    return None


def port_refusal(step):
    port = ready_port(step)
    if port is None or not port_answers("localhost", port):
        return None
    return Stop(EXIT_PORT_BUSY, f"port {port} is already in use by {port_holder(port)}", step.get("hint", "leave that process alone; if it is your own copy, stop it, then run this again"))


def ready_problem(step):
    if "ready_url" not in step:
        return "" if port_answers("localhost", step["ready_port"]) else f"nothing answered on port {step['ready_port']}"
    url, wanted = step["ready_url"], step.get("ready_status", 200)
    parts = urlsplit(url)
    connection = http.client.HTTPConnection(parts.hostname, ready_port(step), timeout=10)
    try:
        connection.request("GET", (parts.path or "/") + (f"?{parts.query}" if parts.query else ""))
        status = connection.getresponse().status
    except (OSError, http.client.HTTPException):
        return f"nothing answered at {url}"
    finally:
        connection.close()
    return "" if status == wanted else f"{url} answered HTTP {status}, and {wanted} is expected"


def service_problem(service):
    host, port = service.get("host", "127.0.0.1"), service["port"]
    if service["name"] not in SERVICE_REPLIES:
        return "" if port_answers(host, port) else f"no answer on port {port}"
    product, question, answers = SERVICE_REPLIES[service["name"]]
    try:
        with socket.create_connection((host, port), timeout=2) as connection:
            connection.sendall(question)
            reply = connection.recv(64)
    except ConnectionRefusedError:
        return f"no answer on port {port}"
    except OSError:
        return f"port {port} is open, but {product} does not reply on it"
    return "" if reply.startswith(answers) else f"port {port} is open, but what replies there is not a ready {product}"


def version_numbers(text):
    found = re.search(r"\d+(?:\.\d+)*", text)
    return [int(part) for part in found.group().split(".")][:3] if found else []


def term_fits(found, sign, numbers, is_python):
    def after(index):
        return ([*numbers[:index], numbers[index] + 1] + [0, 0])[:3]

    if not numbers:
        return True
    low = (numbers + [0, 0])[:3]
    if is_python and sign in (">", "<="):
        numbers = low
    last = len(numbers) - 1
    first_nonzero = next((index for index, part in enumerate(numbers) if part), last)
    return {
        "": low <= found < after(last), "!=": not low <= found < after(last), ">=": found >= low, "<": found < low, ">": found >= after(last), "<=": found < after(last),
        "~": low <= found < after(min(1, last)), "^": low <= found < after(first_nonzero), "~=": low <= found < after(max(last - 1, 0)),
    }[sign.replace("~>", "~") if sign not in ("=", "==", "===") else ""]


def version_fits(found, wanted, is_python=False):
    found = (found + [0, 0])[:3]
    fits = []
    for choice in re.sub(r"(\S+)\s+-\s+(\S+)", r">=\1 <=\2", wanted).split("||"):
        rest, terms = choice.replace(",", " ").strip(), []
        while rest:
            term = VERSION_TERM.match(rest)
            if not term:
                raise ValueError(wanted)
            parts = [part for part in term.groups()[1:] if part]
            numbers = [int(part) for part in parts[:next((index for index, part in enumerate(parts) if not part.isdigit()), len(parts))]]
            terms.append(term_fits(found, term.group(1) or "", numbers, is_python))
            rest = rest[term.end():].lstrip()
        fits.append(all(terms))
    return any(fits)


def wanted_versions(root):
    versions = []
    for name, tool in ((".nvmrc", "node"), (".python-version", "python")):
        with contextlib.suppress(OSError, UnicodeDecodeError):
            versions.append((tool, next(iter((root / name).read_text(encoding="utf-8").split()), ""), name))
    for name, table, key, tool in (("rust-toolchain.toml", "toolchain", "channel", "rustc"), ("pyproject.toml", "project", "requires-python", "python")):
        with contextlib.suppress(OSError, ValueError):
            section = tomllib.loads((root / name).read_text(encoding="utf-8")).get(table)
            versions.append((tool, section.get(key) if isinstance(section, dict) else None, f"{name} {key}"))
    package = read_saved(root / "package.json")
    package_manager = package.get("packageManager")
    if isinstance(package_manager, str) and "@" in package_manager:
        versions.append((package_manager.partition("@")[0], package_manager.partition("@")[2].partition("+")[0], "package.json packageManager"))
    engines = package.get("engines")
    versions += [(tool, engines[tool], f"package.json engines.{tool}") for tool in ("node", *sorted(PACKAGE_MANAGERS)) if tool in engines] if isinstance(engines, dict) else []
    return [(tool, wanted, source) for tool, wanted, source in versions if isinstance(wanted, str) and re.search(r"\d", wanted)]


def installed_version(root, tool):
    if tool != "python":
        completed = run_probe(root, tool, "--version")
    elif (root / "uv.lock").is_file() and shutil.which("uv"):
        completed = run_probe(root, "uv", "python", "find", "--show-version")
    else:
        completed = run_probe(root, "python3", "--version")
    return version_numbers(completed.stdout) if completed and completed.returncode == 0 else []


def check_version(root, tool, rules):
    found = installed_version(root, tool)
    if not found:
        return "failed", f"no installed version answers, and {rules[0][2]} asks for {rules[0][1]}"
    text = ".".join(map(str, found))
    for _, wanted, source in rules:
        try:
            if not version_fits(found, wanted, tool == "python"):
                return "failed", f"version {text} is installed, and {source} asks for {wanted}"
        except ValueError:
            return "skipped", f"{source} asks for {tool} {wanted}, which this check cannot compare with {text}"
    return "passed", f"{text}, as {' and '.join(source for _, _, source in rules)} asks"


def missing_keys(path, names):
    present_names = set()
    for line in path.read_text(encoding="utf-8").splitlines():
        found = re.match(r"\s*(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*=\s*(?=[^\s#])(?!(?:''|\"\")\s*(?:#|$))", line)
        if found:
            present_names.add(found.group(1))
    return [name for name in names if name not in present_names]


def command_exists(root, step):
    program = step["run"][0]
    if os.sep in program:
        path = root / step.get("cwd", ".") / program
        return path.is_file() and os.access(path, os.X_OK)
    return shutil.which(program, path=step.get("env", {}).get("PATH")) is not None


def file_problem(path, names):
    if not path.exists():
        return "is missing"
    try:
        missing_names = missing_keys(path, names) if path.is_file() else []
    except UnicodeDecodeError:
        return "is not UTF-8 text, so its keys could not be read"
    except OSError as error:
        return f"could not be read: {error.strerror or error}"
    return f"has no value for {', '.join(missing_names)}" if missing_names else ""


def tool_hint(config, name):
    for tool in config.get("tool", []):
        if tool.get("name") == name:
            return tool.get("hint", "")
    return ""


# Processes: start in a group, log, stop the whole group

@dataclass(eq=False)
class Job:
    step: dict
    process: subprocess.Popen
    writer: threading.Thread
    log: Path
    started_at: float
    deadline: float
    grace_seconds: float
    nest: str
    refusal_log: Path
    process_started_at: str
    was_killed: bool = False


def signal_group(process, signal_number):
    with contextlib.suppress(ProcessLookupError, PermissionError):
        os.killpg(process.pid, signal_number)


def is_group_alive(process):
    process.poll()
    return has_group(process.pid)


def stop_jobs(jobs):
    started_at = time.monotonic()
    waiting_jobs = [job for job in jobs if is_group_alive(job.process)]
    for job in waiting_jobs:
        signal_group(job.process, signal.SIGTERM)
    while waiting_jobs:
        time.sleep(0.05)
        for job in list(waiting_jobs):
            if not is_group_alive(job.process):
                waiting_jobs.remove(job)
            elif time.monotonic() - started_at >= job.grace_seconds:
                signal_group(job.process, signal.SIGKILL)
                job.was_killed = True
                if time.monotonic() - started_at >= job.grace_seconds + KILL_WAIT_SECONDS:
                    waiting_jobs.remove(job)


class LogWriter(threading.Thread):
    def __init__(self, stream, handle, echo_label="", limit=0):
        super().__init__(daemon=True)
        self.stream = stream
        self.handle = handle
        self.echo_label = echo_label
        self.limit = limit
        self.problem = ""

    def run(self):
        cleaner = Cleaner()
        size = 0
        for raw in iter(lambda: self.stream.readline(LINE_BYTES), b""):
            line = cleaner.clean(raw.decode("utf-8", "replace"))
            if self.echo_label:
                put(sys.stderr, f"[{self.echo_label}] {line}\n")
            elif line.startswith("[PLAN] "):
                explain(line.removeprefix("[PLAN] "), 4)
            try:
                if self.limit and size > self.limit:
                    self.handle.seek(0)
                    self.handle.truncate()
                    size = self.handle.write(b"[the output before this line was dropped to keep this file small]\n")
                size += self.handle.write(line.encode("utf-8") + b"\n")
            except OSError as error:
                self.problem = error.strerror or str(error)
        self.handle.close()
        self.stream.close()


def open_log(path):
    return os.fdopen(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "wb", buffering=0)


def read_tail(path):
    lines = deque(maxlen=TAIL_LINES)
    with contextlib.suppress(FileNotFoundError), open(path, encoding="utf-8", errors="replace") as handle:
        for line in handle:
            lines.append(clean(line))
    return list(lines)


def read_marked(path, marker):
    messages = []
    with contextlib.suppress(FileNotFoundError), open(path, encoding="utf-8", errors="replace") as handle:
        for line in handle:
            line = clean(line)
            if line.startswith(marker):
                messages.append(line[len(marker):].strip())
    return messages


def read_count(path, pattern):
    pattern = re.compile(pattern)
    counted_total = None
    with open(path, encoding="utf-8", errors="replace") as handle:
        for line in handle:
            match = pattern.search(line.rstrip("\n"))
            if match:
                counted_total = (counted_total or 0) + int((match.group(1) or "").replace(",", ""))
    return counted_total


# One run of one verb

class Run:
    def __init__(self, root, config, verb, options, started_at=None):
        self.root = root
        self.config = config
        self.verb = verb
        self.options = options
        self.started_at = started_at or datetime.now().astimezone()
        self.base = state_directory(root)
        self.chain, self.nest = nest_chain(root)
        self.shutdown_limit = shutdown_limit(self.nest)
        self.state = result_directory(self.base, self.chain)
        self.logs = self.state / verb
        self.logs.mkdir(exist_ok=True, mode=0o700)
        self.steps = []
        self.failures = []
        self.warnings = []
        self.hints = []
        self.resumes = []
        self.absent_steps = set()
        self.touched_steps = set()
        self.live_jobs = []
        self.database_urls = {}
        self.code = EXIT_OK
        self.reason = ""
        self.scratch = None
        self.lock_token = ""
        self.approval = None
        self.approved_steps = []
        self.approval_spent = False
        self.plan_offer = None
        self.is_over = False
        self.last_record = {}
        self.record_opened_ns = 0
        self.process_started_at = process_start(os.getpid())

    @contextlib.contextmanager
    def locked(self):
        self.lock_token = parent_lock_token(self.base)
        with contextlib.ExitStack() as lock_stack:
            if not self.lock_token and self.verb not in OWN_LOCK_VERBS:
                self.lock_token = lock_stack.enter_context(lock(self.base, "project", self.verb))
            try:
                lock_stack.enter_context(lock(self.state, self.verb))
            except Stop as stop:
                raise (running_dev_refusal(self.state) if self.verb == "dev" else None) or stop from None
            yield

    # What a run records and prints

    def record(self, name, status, **facts):
        self.steps.append({"name": name, "status": status, **facts})

    def skip(self, step, note):
        self.record(step["name"], "skipped", note=note)
        tell_row("not run", step["name"], note)

    def fail(self, step_name, stop, fix="", log=None):
        fix = "" if step_name in self.sent_steps() else fix
        failure = {"step": step_name, "code": EXIT_NAMES.get(stop.code, "step_failed"), "message": redact(stop.message)}
        if stop.hint:
            failure["hint"] = stop.hint
        if fix:
            failure["fix"] = fix
        if log is not None:
            failure["log"] = str(log)
            failure["tail"] = read_tail(log)
        self.failures.append(failure)
        if self.code == EXIT_OK:
            self.code = stop.code
        tell_row("failed", step_name, stop.message)
        if fix:
            self.hints.append(action(fix, f"repairs {step_name}", "owner" if self.effect_of(step_name) != "local" or REMOTE_COMMAND.search(fix) else "agent"))
        elif stop.hint:
            self.hints.append(action(stop.command, stop.hint, stop.who))

    def sent_steps(self):
        return sorted(name for name in self.touched_steps if self.effect_of(name) == "remote")

    def warn(self, message):
        message = redact(message)
        if message not in self.warnings:
            self.warnings.append(message)
            tell_row("warning", message)

    def snapshot(self, status, exit_code, reason):
        project = self.config.get("project", {})
        step_order = [step["name"] for step in self.config.get(self.verb, [])]
        steps = sorted(self.steps, key=lambda step_record: step_order.index(step_record["name"]) if step_record["name"] in step_order else -1)
        return blank_result(self.root, self.verb, self.started_at, status=status, exit_code=exit_code, reason=reason, project=project.get("name", self.root.name), stack=project.get("stack", []), steps=steps, failures=self.failures, warnings=self.warnings)

    def save_progress(self, name=""):
        progress = self.snapshot("running", None, "running")
        progress["pid"] = os.getpid()
        recorded_names = {step_record["name"] for step_record in self.steps}
        for job in self.live_jobs:
            if job.step["name"] not in recorded_names:
                progress["steps"].append({"name": job.step["name"], "status": "running", "pid": job.process.pid, "log": str(job.log), **({"ready": ready_place(job.step)} if ready_place(job.step) else {})})
        progress["steps"] += [{"name": name, "status": "running"}] if name else []
        write_json(self.state / f"{self.verb}.json", redact_all(progress))

    def begin(self):
        refuse_leftovers(self.base)
        settle_results(self.state)
        previous_result = read_result(self.state, self.verb)
        if previous_result and previous_result.get("status") == "interrupted" and previous_result["failures"]:
            self.warn(f"the last {self.verb} was cut off: {previous_result['failures'][0]['message']}")
        self.save_progress()

    # Which steps run, and in which order

    def selected_steps(self):
        steps = self.config.get(self.verb, [])
        names = [step["name"] for step in steps]
        unknown = [name for name in [*self.options.steps, *self.options.skip] if name not in names]
        if unknown:
            raise Stop(EXIT_USAGE, f"no {self.verb} step named {', '.join(unknown)}", f"steps: {', '.join(names) or 'none'}")
        chosen_names = set(self.options.steps) or {step["name"] for step in steps if not step.get("manual")}
        if self.options.changed:
            chosen_names = self.changed_steps(steps)
        server_names = {step["name"] for step in steps if step.get("background")} - chosen_names
        if server_names:
            self.warn(f"also running background steps: {', '.join(name for name in names if name in server_names)}")
        chosen_names |= server_names
        needed_names = set()
        for step in reversed(steps):
            if step["name"] in chosen_names | needed_names:
                needed_names |= set(step.get("needs", [])) - chosen_names
        needed_names -= set(self.options.skip)
        if needed_names:
            self.warn(f"also running what the chosen steps need: {', '.join(name for name in names if name in needed_names)}")
        selected_steps = [step for step in steps if step["name"] in chosen_names | needed_names and step["name"] not in self.options.skip]
        if self.options.args and (selected_steps or self.verb == "doctor") and not any(step.get("pass_args") for step in selected_steps):
            raise Stop(EXIT_USAGE, f"no selected step takes the words after --: {display_command(self.options.args)}", "leave them out, or set pass_args = true on the step in scripts/devkit.toml that needs them")
        self.warn_about_skips(steps, selected_steps)
        for step in steps if self.options.changed else ():
            if step not in selected_steps and not step.get("manual") and step["name"] not in self.options.skip:
                self.skip(step, "no changed file matches its paths")
        return selected_steps

    def warn_about_skips(self, steps, selected_steps):
        server_names = [step["name"] for step in steps if step.get("background") and step["name"] in self.options.skip]
        foreground_names = [step["name"] for step in selected_steps if not step.get("background")]
        if server_names and foreground_names:
            self.warn(f"skipping background step {', '.join(server_names)}: later steps may need it: {', '.join(foreground_names)}")
        for step in selected_steps:
            skipped_needs = [need for need in step.get("needs", []) if need in self.options.skip]
            if skipped_needs:
                self.warn(f"{step['name']} runs without {', '.join(skipped_needs)}, which it needs")

    def changed_steps(self, steps):
        if tree_state(self.root) == "nogit":
            raise Stop(EXIT_REFUSED, "--changed asks git which files changed, and this project is not a git checkout", "run the whole gate", "scripts/verify.sh")
        steps = [step for step in steps if not step.get("manual")]
        matched_paths = {name for step in steps if "paths" in step for name in changed_names(self.root, step["paths"])}
        other_paths, hidden_paths = sorted({*changed_names(self.root)} - matched_paths), hidden_entries(self.root)
        for names, why in ((other_paths, "no step names these changed files in its paths"), (hidden_paths, "git hides changes to these files")):
            if names and any("paths" in step for step in steps):
                self.warn(f"every step runs, because {why}: {', '.join(names[:10])}{f' and {len(names) - 10} more' if len(names) > 10 else ''}")
        chosen_names = {step["name"] for step in steps if other_paths or hidden_paths != [] or "paths" not in step or changed_entries(self.root, step["paths"]) != ""}
        if not chosen_names:
            raise Stop(EXIT_REFUSED, "no file changed since the last commit matches the paths of a verify step, so nothing would be checked", "run the whole gate", "scripts/verify.sh")
        return chosen_names

    def runnable_steps(self):
        steps = self.selected_steps()
        configured_steps = self.config.get(self.verb, [])
        if not steps and configured_steps and all(step.get("manual") for step in configured_steps):
            raise Stop(EXIT_USAGE, f"every {self.verb} step is manual, so name the one to run", f"steps: {', '.join(step['name'] for step in configured_steps)}")
        if not steps and self.verb != "doctor":
            kind = "process" if self.verb == "dev" else "step"
            raise Stop(EXIT_CONFIG, f"no {self.verb} {kind} is configured", f"add a [[{self.verb}]] step to scripts/devkit.toml")
        for step in steps:
            stop = self.loop_refusal(step) or rehearsal_missing(self.config, self.verb, step)
            if stop:
                raise stop
        return steps

    def loop_refusal(self, step):
        if (self.verb, step["name"]) not in self.chain:
            return None
        return Stop(EXIT_REFUSED, f"{self.verb} {step['name']} is already running further up, so it would call itself forever", "point the task at another step or command")

    def batches(self, steps):
        groups = []
        for step in steps:
            is_alone = not self.options.parallel or step.get("exclusive") or step.get("background") or step.get("effect", "local") != "local"
            if is_alone or not groups or groups[-1][1]:
                groups.append(([], is_alone))
            groups[-1][0].append(step)
        return [group for group, _ in groups]

    # What a step gets

    def command(self, step):
        command = list(step["run"])
        if step.get("pass_args"):
            command += self.options.args
        return command

    def is_approved(self, step):
        return self.approval is not None and step.get("effect") == "remote"

    def environment(self, step):
        environment = {name: env_value for name, env_value in os.environ.items() if name not in GIT_LOCATION_VARIABLES}
        is_approved = self.is_approved(step)
        environment.update(step.get("env", {}))
        environment.update(self.database_urls.get(step["name"], {}))
        environment.update({
            "DEVKIT_ROOT": str(self.root),
            "DEVKIT_VERB": self.verb,
            "DEVKIT_TMP": self.scratch or "",
            "DEVKIT_YES": "1" if self.options.yes else "0",
            "DEVKIT_STRICT": "1" if self.options.strict else "0",
            "DEVKIT_APPROVED": "1" if is_approved else "0",
            "DEVKIT_APPROVAL_ID": self.options.approve if is_approved else "",
            "DEVKIT_LOCK_TOKEN": self.lock_token,
        })
        return environment

    def directory(self, step):
        if step.get("clean_dir"):
            return tempfile.mkdtemp(prefix=f"{step['name']}-", dir=self.scratch)
        return self.root / step.get("cwd", ".")

    # What must hold before a step may run

    def check_effects(self):
        problems, warnings = effect_problems(self.root, self.verb, self.config.get(self.verb, []))
        for warning in warnings:
            self.warn(warning)
        if problems:
            raise Stop(EXIT_CONFIG, "; ".join(problem["message"] for problem in problems), "; ".join(dict.fromkeys(problem["fix"] for problem in problems)))

    def consent_refusal(self, step):
        effect = step.get("effect", "local")
        if effect == "destructive" and not self.options.yes:
            return Stop(EXIT_REFUSED, "this step is destructive and runs only with --yes", "add --yes only when the owner ordered this exact action", who="owner")
        if effect == "remote" and not self.options.dry_run and self.approval is None:
            return Stop(EXIT_REFUSED, "this step is remote and runs only with --approve ID", "make a plan with --dry-run, and approve it only when the owner ordered this exact action", self.invocation("--dry-run"))
        return None

    def refusal(self, step):
        if "artifacts" in step:
            refusal = self.artifact_refusal(step)
            if refusal:
                return refusal
        if step.get("clean_tree"):
            refusal = tree_refusal(self.root)
            if refusal:
                return refusal
        if step.get("needs_verify"):
            refusal, manual_names = verify_refusal(self.root, self.base, self.config)
            if refusal:
                return refusal
            if manual_names:
                self.warn(f"the verify pass left out manual steps: {', '.join(manual_names)}")
        for service in self.config.get("service", []):
            problem = service_problem(service) if service["name"] in step.get("services", []) else ""
            if problem:
                return Stop(EXIT_SERVICE_DOWN, f"service {service['name']}: {problem}", service.get("hint", "start the service, then run this again"))
        if database_names(step):
            refusal, database_urls = database_refusal(self.root, self.config, step, self.environment(step))
            if refusal:
                return refusal
            self.database_urls[step["name"]] = database_urls
        return None

    def artifact_refusal(self, step):
        missing_patterns = [pattern for pattern in step["artifacts"] if not artifact_hashes(self.root, pattern)]
        if missing_patterns:
            return Stop(EXIT_REFUSED, f"no file matches the artifact {', '.join(missing_patterns)}", "build the file first, then make the plan")
        links = folder_links(self.root, step["artifacts"])
        if links:
            return Stop(EXIT_REFUSED, f"{', '.join(links)} is a link to a folder, so the files behind it are not checked", "let the build step put the files themselves there, then rehearse")
        refusal, manual_names = rehearsed_refusal(self.root, self.base, step)
        if manual_names and not refusal:
            self.warn(f"the rehearsal left out manual steps: {', '.join(manual_names)}")
        return refusal

    def guard(self, step):
        refusal = self.consent_refusal(step) or self.refusal(step)
        if refusal:
            self.fail(step["name"], refusal)
        return not refusal

    # The plan a remote step runs from

    def invocation(self, *extra_flags):
        words = [f"scripts/{self.verb}.sh", *self.options.steps]
        for name in self.options.skip:
            words += ["--skip", name]
        words += ["--yes"] if self.options.yes else []
        words += ["--strict"] if self.options.strict else []
        words += [*extra_flags, *(["--", *self.options.args] if self.options.args else [])]
        return display_command(words)

    def plan_facts(self, steps):
        return {
            "verb": self.verb,
            "steps": {step["name"]: digest([self.command(step), step.get("effect", "local"), step.get("cwd", "."), step.get("clean_dir", False), step.get("env", {})]) for step in steps},
            "order": [step["name"] for step in steps],
            "commit": git(self.root, "rev-parse", "HEAD"),
            "tree": tree_fingerprint(self.root),
            "branch": git(self.root, "rev-parse", "--abbrev-ref", "HEAD"),
            "engine": file_digest(Path(__file__)),
            "config": file_digest(self.root / "scripts" / "devkit.toml"),
            "artifacts": {pattern: artifact_hashes(self.root, pattern) for step in steps for pattern in step.get("artifacts", [])},
            "scripts": {os.path.relpath(path, self.root): file_digest(path) for step in steps for path in StepSources(self.root, step).files},
        }

    def offer_plan(self, steps):
        remote_names = [step["name"] for step in steps if step.get("effect") == "remote"]
        if not remote_names:
            return
        if any("would_refuse" in step_record for step_record in self.steps):
            self.warn(f"no plan id for {', '.join(remote_names)}: clear the refusals above, then plan again")
            return
        facts = self.plan_facts(steps)
        folder = self.base / "plans"
        folder.mkdir(exist_ok=True, mode=0o700)
        now = time.time()
        for path in folder.glob("*.json"):
            if now - path.stat().st_mtime > PLAN_LIFETIME_SECONDS:
                path.unlink(missing_ok=True)
        plan_id = secrets.token_hex(8)
        write_json(folder / f"{plan_id}.json", {"created_at": now, "facts": facts})
        expires = datetime.fromtimestamp(now + PLAN_LIFETIME_SECONDS).astimezone().isoformat(timespec="seconds")
        command = self.invocation("--approve", plan_id)
        self.plan_offer = {"id": plan_id, "expires_at": expires, "command": command, "note": PLAN_NOTE}
        self.hints.append(action(command, f"runs {', '.join(remote_names)} from this exact plan once, before {expires}; {PLAN_NOTE}", "owner"))

    def refuse_plan(self, code, message):
        raise Stop(code, message, "make a new plan, and read it before it is approved", self.invocation("--dry-run"))

    def match_plan(self):
        current_facts = self.plan_facts(self.approved_steps)
        field = next((key for key in current_facts if self.approval.get(key) != current_facts[key]), None)
        if field:
            approved_scripts, current_scripts = self.approval.get("scripts") or {}, current_facts["scripts"]
            changed_scripts = [name for name in sorted({*approved_scripts, *current_scripts}) if approved_scripts.get(name) != current_scripts.get(name)]
            label = {"scripts": f"a script it runs: {', '.join(changed_scripts)}", "steps": "a step or its command", "order": "the list of steps", "engine": "scripts/devkit.py", "config": "scripts/devkit.toml"}.get(field, f"the {field}")
            self.refuse_plan(EXIT_REFUSED, f"the approved plan no longer fits, because this changed: {label}")

    def open_approval(self, steps):
        plan_id = self.options.approve
        if not plan_id:
            return
        if not any(step.get("effect") == "remote" for step in steps):
            raise Stop(EXIT_USAGE, "--approve is for a remote step, and none is selected", "leave --approve out")
        if not re.fullmatch(r"[0-9a-f]{16}", plan_id):
            self.refuse_plan(EXIT_USAGE, "--approve takes the plan id that --dry-run printed")
        try:
            saved = json.loads((self.base / "plans" / f"{plan_id}.json").read_text(encoding="utf-8"))
            facts, age = saved["facts"], time.time() - saved["created_at"]
        except (OSError, ValueError, TypeError, KeyError):
            self.refuse_plan(EXIT_REFUSED, "no plan with that id is waiting: an id works once and for one hour")
        if not 0 <= age <= PLAN_LIFETIME_SECONDS:
            self.refuse_plan(EXIT_REFUSED, "that plan is not from the last hour")
        self.approval, self.approved_steps = facts, steps
        self.match_plan()

    def spend_approval(self):
        self.match_plan()
        if self.approval_spent:
            return
        try:
            (self.base / "plans" / f"{self.options.approve}.json").unlink()
        except FileNotFoundError:
            self.refuse_plan(EXIT_REFUSED, "that plan id was already used")
        self.approval_spent = True

    # The audit log of guarded steps

    def audit(self, event, step, **facts):
        audit_line = {
            "at": datetime.now().astimezone().isoformat(timespec="milliseconds"), "event": event, "verb": self.verb, "step": step["name"], "effect": step["effect"], "command": display_command(self.command(step)),
            "commit": git(self.root, "rev-parse", "HEAD"), "branch": git(self.root, "rev-parse", "--abbrev-ref", "HEAD"), "approval": self.options.approve or None, "pid": os.getpid(), "inside": [f"{verb}:{name}" for verb, name in self.chain], **facts,
        }
        descriptor = os.open(self.base / "audit.jsonl", os.O_RDWR | os.O_APPEND | os.O_CREAT | os.O_NOFOLLOW, 0o600)
        with os.fdopen(descriptor, "r+b", buffering=0) as handle:
            size = handle.seek(0, os.SEEK_END)
            is_line_cut = size > 0 and os.pread(handle.fileno(), 1, size - 1) != b"\n"
            handle.write((b"\n" if is_line_cut else b"") + json.dumps(audit_line).encode() + b"\n")
            os.fsync(handle.fileno())

    def authorize(self, step):
        if step.get("effect", "local") == "local":
            return True
        try:
            if step["effect"] == "remote":
                self.spend_approval()
            self.audit("start", step)
        except Stop as stop:
            self.fail(step["name"], stop)
            return False
        except OSError as error:
            self.fail(step["name"], Stop(EXIT_REFUSED, f"the audit log could not be written: {error.strerror or error}", f"fix {self.base / 'audit.jsonl'}, because a {step['effect']} step never runs without its audit line"))
            return False
        self.touched_steps.add(step["name"])
        return True

    def close_audit(self, step, status, exit_code):
        if step.get("effect", "local") == "local":
            return
        try:
            self.audit("end", step, status=status, exit_code=exit_code)
        except OSError as error:
            self.fail(step["name"], Stop(EXIT_FAILURE, f"the step ran, but its audit line could not be written: {error.strerror or error}", f"fix {self.base / 'audit.jsonl'}"))

    # Running steps to their end

    def launch(self, step, log, timeout_seconds, should_echo=False):
        grace_seconds = min(step.get("stop_secs", STOP_GRACE_SECONDS), self.shutdown_limit)
        nest = f"{self.nest}{'/' if self.nest else ''}{self.verb}:{step['name']}:{secrets.token_hex(8)}:{grace_seconds:.3f}"
        environment = push_settings({**self.environment(step), "DEVKIT_NEST": nest}, not self.is_approved(step))
        place, search_path = self.logs / "guard" / step["name"], environment.get("PATH", os.defpath)
        if self.is_approved(step):
            clear_folder(place)
            environment["PATH"] = without_guards(search_path)
        else:
            environment["PATH"] = os.pathsep.join((write_guard(place, without_guards(search_path)), search_path))
        with hold_signals(), contextlib.ExitStack() as handle_stack:
            handle = handle_stack.enter_context(open_log(log))
            process = subprocess.Popen(self.command(step), cwd=self.directory(step), env=environment, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, start_new_session=True)
            handle_stack.pop_all()
            writer = LogWriter(process.stdout, handle, step["name"] if should_echo else "", DEV_LOG_MAX_BYTES if should_echo else 0)
            writer.start()
            now = time.monotonic()
            job = Job(step, process, writer, log, now, now + timeout_seconds, grace_seconds, nest, place / "refused", process_start(process.pid))
            self.live_jobs.append(job)
            self.save_processes()
        return job

    def save_processes(self):
        groups = [{"step": job.step["name"], "effect": job.step.get("effect", "local"), "group": job.process.pid, "started": job.process_started_at, "nest": job.nest} for job in self.live_jobs]
        with contextlib.suppress(OSError):
            write_json(self.logs / "processes.json", {"verb": self.verb, "engine": os.getpid(), "engine_started": self.process_started_at, "groups": groups})

    def end_jobs(self, jobs):
        with hold_signals():
            started_at = time.monotonic()
            for job in jobs:
                self.name_leftovers(job)
            stop_jobs(jobs)
            for job in jobs:
                self.live_jobs.remove(job)
                name = job.step["name"]
                job.writer.join(max(0.1, min(OUTPUT_GRACE_SECONDS, started_at + self.shutdown_limit - time.monotonic())))
                if job.was_killed:
                    self.warn(f"{name}: a process ignored SIGTERM for {job.grace_seconds:g}s and was killed")
                if job.writer.is_alive():
                    self.warn(f"{name}: a process it started still holds its output, so the log may be cut")
                if job.writer.problem:
                    self.warn(f"{name}: the log is not complete: {job.writer.problem}")
                self.name_strays(job)
            if jobs:
                self.save_processes()

    def name_leftovers(self, job):
        deadline = time.monotonic() + 0.2
        while job.process.poll() is not None and has_group(job.process.pid):
            if time.monotonic() >= deadline:
                self.warn(f"{job.step['name']}: it ended while a process it started still ran, so that process was stopped before it was done")
                return
            time.sleep(0.02)

    def name_strays(self, job):
        strays = processes_of(job.nest)
        if strays:
            time.sleep(0.2)
            strays = {pid: strays[pid] for pid in strays.keys() & processes_of(job.nest).keys()}
        if strays:
            self.warn(f"{job.step['name']}: it left a process running in a session of its own: {', '.join(f'{name} (PID {pid})' for pid, (_, name) in sorted(strays.items()))}")

    def refused_call(self, job):
        try:
            calls = list(dict.fromkeys(job.refusal_log.read_text(encoding="utf-8", errors="replace").splitlines()))
        except FileNotFoundError:
            return None
        return Stop(EXIT_REFUSED, f"it called {', '.join(calls)}, which only an approved remote step may do, so the call was refused", 'move that command into a step of its own with effect = "remote", or give it a registry on this machine')

    def wait_for_one(self, jobs):
        pause = 0.005
        while True:
            for job in jobs:
                if job.process.poll() is not None or time.monotonic() >= job.deadline:
                    return job
            time.sleep(pause)
            pause = min(pause * 2, 0.05)

    def run_steps(self, steps):
        should_keep_going = self.options.keep_going or self.verb == "doctor"
        try:
            for batch in self.batches(steps):
                self.run_batch(batch, should_keep_going)
            self.check_servers("the end of the run")
        except Interrupted:
            cut_jobs = [job for job in self.foreground() if job.process.poll() is None]
            stop_jobs(self.live_jobs)
            for job in self.foreground():
                self.conclude(job, is_interrupted=job in cut_jobs)
            raise
        finally:
            server_jobs = list(self.live_jobs)
            self.end_jobs(server_jobs)
            for job in server_jobs:
                refusal = self.refused_call(job)
                if refusal:
                    self.lose_server(job, refusal)

    def foreground(self):
        return [job for job in self.live_jobs if not job.step.get("background")]

    def run_batch(self, batch, should_keep_going):
        limit = self.config.get("project", {}).get("max_parallel", DEFAULT_PARALLEL)
        waiting_steps = list(batch)
        while waiting_steps or self.foreground():
            for step in list(waiting_steps):
                pending_names = {job.step["name"] for job in self.foreground()} | {other["name"] for other in waiting_steps}
                if len(self.foreground()) >= limit:
                    break
                if pending_names & set(step.get("needs", [])):
                    continue
                waiting_steps.remove(step)
                held_reason, absent_needs = self.held_back_reason(step, should_keep_going), self.absent_steps & set(step.get("needs", []))
                if absent_needs and not step.get("optional") and (should_keep_going or self.code == EXIT_OK):
                    self.record(step["name"], "failed")
                    self.fail(step["name"], Stop(EXIT_MISSING_TOOL, f"it needs {', '.join(sorted(absent_needs))}, which did not run because a program is missing", "install the program, or mark this step optional too"))
                elif held_reason:
                    self.absent_steps |= {step["name"]} if absent_needs else set()
                    self.skip(step, held_reason)
                else:
                    self.run_step(step)
            if self.foreground():
                job = self.wait_for_one(self.foreground())
                with hold_signals():
                    self.conclude(job)
                    self.save_progress()
                self.check_servers(job.step["name"])

    def held_back_reason(self, step, should_keep_going):
        statuses = {step_record["name"]: step_record["status"] for step_record in self.steps}
        unmet_needs = [need for need in step.get("needs", []) if need in statuses and statuses[need] not in DONE_STATUSES]
        if unmet_needs:
            return f"it needs {', '.join(unmet_needs)}, which did not pass"
        if self.code != EXIT_OK and step.get("effect", "local") != "local":
            return f"a {step['effect']} step never runs after a failure"
        return "an earlier step failed" if self.code != EXIT_OK and not should_keep_going else ""

    def run_step(self, step):
        name = step["name"]
        if "check" in step:
            is_done, refusal, log = self.run_check(step)
            if refusal:
                self.record(name, "failed")
                self.fail(name, refusal, log=log)
                return
            if is_done:
                self.record(name, "unchanged", note="its check says there is nothing to do")
                tell_row("ok", name, "unchanged: its check says there is nothing to do")
                return
        if not command_exists(self.root, step):
            self.report_missing_command(step)
            return
        self.save_progress(name)
        if not self.guard(step) or not self.authorize(step):
            self.record(name, "failed")
            return
        clear_folder(self.logs / "nested" / name)
        if step.get("background"):
            self.run_server(step)
            return
        tell_row("running", name)
        try:
            self.launch(step, self.logs / f"{name}.log", step.get("timeout_secs", DEFAULT_TIMEOUT_SECONDS))
        except OSError as error:
            self.record(name, "failed")
            self.fail(name, start_failure(step, error), step.get("fix", ""))
            self.close_audit(step, "failed", None)

    def run_check(self, step):
        probe = {**step, "name": f"{step['name']}.check", "run": step["check"], "effect": "local", "pass_args": False, "clean_dir": False}
        log = self.logs / f"{probe['name']}.log"
        if not command_exists(self.root, probe):
            return False, None, log
        try:
            job = self.launch(probe, log, CHECK_TIMEOUT_SECONDS)
        except OSError:
            return False, None, log
        self.wait_for_one([job])
        status = job.process.poll()
        self.end_jobs([job])
        return status == 0, self.refused_call(job), log

    def report_missing_command(self, step):
        program = step["run"][0]
        hint = tool_hint(self.config, program) or "install it, then run scripts/doctor.sh"
        if step.get("optional") and not self.options.strict:
            self.warn(f"{step['name']} skipped: {program} is not available")
            self.steps.append({"name": step["name"], "status": "skipped"})
            self.absent_steps.add(step["name"])
            return
        self.steps.append({"name": step["name"], "status": "failed"})
        message = f"{program} is required under --strict" if step.get("optional") else f"{program} is not available"
        self.fail(step["name"], Stop(EXIT_MISSING_TOOL, message, hint))

    def conclude(self, job, is_interrupted=False):
        step, name, status = job.step, job.step["name"], None if is_interrupted else job.process.poll()
        elapsed_seconds = round(time.monotonic() - job.started_at, 1)
        self.end_jobs([job])
        problem = self.refused_call(job)
        step_record = {"name": name, "status": "interrupted" if is_interrupted else "passed" if status == 0 and not problem else "failed", "seconds": elapsed_seconds}
        problem = problem or (self.count_problem(step, job.log, step_record) if step_record["status"] == "passed" else None)
        if step_record["status"] != "passed":
            step_record.update({"exit_code": status, "command": display_command(self.command(step)), "log": str(job.log)})
        nested = self.logs / "nested" / name
        if nested.is_dir():
            step_record["nested"] = str(nested)
        self.steps.append(step_record)
        self.close_audit(step, step_record["status"], status)
        self.read_marks(name, job.log, step_record["status"])
        if step_record["status"] == "passed":
            tell_row("ok", name, f"{elapsed_seconds}s{', counted ' + str(step_record['count']) if 'count' in step_record else ''}")
        elif is_interrupted and not problem:
            tell_row("failed", name, "stopped by a signal")
        elif problem or status is not None:
            self.fail(name, problem or Stop(EXIT_FAILURE, f"exited with status {status}", step.get("hint", "")), step.get("fix", ""), job.log)
        else:
            self.fail(name, Stop(EXIT_TIMEOUT, f"no result after {step.get('timeout_secs', DEFAULT_TIMEOUT_SECONDS)} seconds", step.get("hint", "")), step.get("fix", ""), job.log)

    def count_problem(self, step, log, step_record):
        if "count" not in step:
            return None
        hint = step.get("hint", "read the log: either nothing ran, or the count pattern in scripts/devkit.toml does not fit this tool")
        step_record["status"] = "failed"
        try:
            found = read_count(log, step["count"])
        except ValueError:
            return Stop(EXIT_FAILURE, "exited with status 0, but the count pattern caught text that is not a number", hint)
        except OSError as error:
            return Stop(EXIT_FAILURE, f"exited with status 0, but its log could not be read: {error.strerror or error}", hint)
        if found is None:
            return Stop(EXIT_FAILURE, "exited with status 0, but no line matches its count pattern, so nothing proves that it ran anything", hint)
        step_record["count"] = found
        if found < step.get("min_count", 1):
            return Stop(EXIT_FAILURE, f"exited with status 0, but counted {found}, below the minimum of {step.get('min_count', 1)}", hint)
        step_record["status"] = "passed"
        return None

    def read_marks(self, name, log, status):
        for message in read_marked(log, "[WARNING]"):
            self.warn(f"{name}: {message}")
        self.hints += [action(None, message) for message in read_marked(log, "[HINT]")]
        if status != "passed":
            self.resumes += [action(command, f"{name} stopped part way, and its task gave this command to go on", "owner") for command in read_marked(log, "[RESUME]") if command]
        if self.options.verbose:
            for line in read_tail(log):
                put(sys.stderr, f"    {line}\n")

    # Servers: background steps and dev

    def wait_until_ready(self, job):
        step, problem = job.step, ""
        while time.monotonic() < job.deadline and job.process.poll() is None:
            problem = ready_problem(step)
            if not problem and job.process.poll() is None:
                return None
            time.sleep(0.2)
        status = job.process.poll()
        hint = step.get("hint", "read the log")
        if status is not None:
            return Stop(EXIT_FAILURE, f"exited with status {status} before answering on {ready_place(step)}", hint)
        return Stop(EXIT_TIMEOUT, f"{problem or 'nothing answered on ' + ready_place(step)} within {step.get('timeout_secs', READY_TIMEOUT_SECONDS)} seconds", hint)

    def run_server(self, step):
        name, log = step["name"], self.logs / f"{step['name']}.log"
        busy = port_refusal(step)
        if busy:
            self.record(name, "failed")
            self.fail(name, busy)
            return
        tell_row("running", name)
        try:
            job = self.launch(step, log, step.get("timeout_secs", READY_TIMEOUT_SECONDS))
        except OSError as error:
            self.record(name, "failed")
            self.fail(name, start_failure(step, error), step.get("fix", ""))
            return
        problem = self.wait_until_ready(job)
        self.record(name, "ready", log=str(log), ready=ready_place(step))
        if problem:
            self.lose_server(job, problem)
        else:
            tell_row("ok", name, f"answers on {ready_place(step)}")

    def check_servers(self, moment):
        for job in [job for job in self.live_jobs if job.step.get("background")]:
            status, port, refusal = job.process.poll(), ready_port(job.step), self.refused_call(job)
            if refusal:
                self.lose_server(job, refusal)
                continue
            if status is None and any(port_answers("localhost", port) for _ in range(3)):
                continue
            failure_text = f"exited with status {status}" if status is not None else f"stopped answering on port {port}"
            self.lose_server(job, Stop(EXIT_FAILURE, f"the server {failure_text} before the run was over, seen after {moment}", job.step.get("hint", "read its log: every later step needs it running")))

    def lose_server(self, job, stop):
        name, status = job.step["name"], job.process.poll()
        if job in self.live_jobs:
            self.end_jobs([job])
        step_record = next(recorded_step for recorded_step in self.steps if recorded_step["name"] == name)
        step_record.update({"status": "failed", "exit_code": status})
        self.fail(name, stop, job.step.get("fix", ""), job.log)

    def run_dev(self, steps):
        runnable_steps = []
        for step in steps:
            if not command_exists(self.root, step):
                self.report_missing_command(step)
            elif self.guard(step):
                refusal = port_refusal(step)
                if refusal:
                    self.record(step["name"], "failed")
                    self.fail(step["name"], refusal)
                else:
                    runnable_steps.append(step)
            else:
                self.record(step["name"], "failed")
        if self.failures:
            return
        if not runnable_steps:
            raise Stop(EXIT_CONFIG, "no dev process can start", "check the [[dev]] steps in scripts/devkit.toml")
        if self.options.fresh:
            self.clear_caches(runnable_steps)
        try:
            for step in runnable_steps:
                self.start_dev(step)
                if self.failures:
                    return
            while self.live_jobs and not self.has_dev_ended():
                time.sleep(0.2)
        finally:
            self.end_dev()

    def clear_caches(self, steps):
        cache_targets = [(step, step_folder, name) for step in steps for step_folder in [self.root / step.get("cwd", ".")] for name in step.get("cache_dirs", [])]
        if not cache_targets:
            raise Stop(EXIT_CONFIG, "--fresh has nothing to remove, because no dev step that starts names cache_dirs", "add cache_dirs to the [[dev]] step in scripts/devkit.toml, or leave --fresh out")
        for _step, folder, name in cache_targets:
            refusal = cache_refusal(folder, name)
            if refusal:
                raise refusal
        for step, folder, name in cache_targets:
            if (folder / name).exists():
                shutil.rmtree(folder / name)
                tell_row("ok", step["name"], f"removed {name}, so the first start builds it again")

    def start_dev(self, step):
        name = step["name"]
        try:
            job = self.launch(step, self.logs / f"{name}.log", step.get("timeout_secs", READY_TIMEOUT_SECONDS), should_echo=True)
        except OSError as error:
            self.record(name, "failed")
            self.lose_dev(step, start_failure(step, error))
            return
        tell_row("running", name, f"PID {job.process.pid}")
        self.save_progress()
        problem = self.wait_until_ready(job) if ready_place(step) else None
        if problem:
            self.close_dev(job, "failed")
            self.lose_dev(step, problem, job.log)
        elif ready_place(step):
            tell_row("ok", name, f"answers on {ready_place(step)}")

    def has_dev_ended(self):
        ended_jobs = [job for job in self.live_jobs if job.process.poll() is not None or job.refusal_log.exists()]
        for job in ended_jobs:
            name, status, is_critical, refusal = job.step["name"], job.process.poll(), job.step.get("critical", True), self.refused_call(job)
            self.close_dev(job, "failed" if status or refusal else "passed")
            if refusal:
                self.fail(name, refusal, log=job.log)
            elif status:
                self.lose_dev(job.step, Stop(EXIT_FAILURE, f"exited with status {status}", job.step.get("hint", "")), job.log)
            else:
                self.warn(f"{name} stopped, {'stopping the others' if is_critical else 'and the others keep running'}")
        if ended_jobs:
            self.save_progress()
        return bool(self.failures) or any(job.step.get("critical", True) for job in ended_jobs)

    def lose_dev(self, step, stop, log=None):
        if step.get("critical", True):
            self.fail(step["name"], stop, step.get("fix", ""), log)
        else:
            self.warn(f"{step['name']} {stop.message}, and the others keep running{f'; its log is {log}' if log else ''}")

    def close_dev(self, job, status):
        facts = {"exit_code": job.process.poll()} if status == "failed" else {}
        self.end_jobs([job])
        self.record(job.step["name"], status, log=str(job.log), **facts)

    def end_dev(self):
        jobs = list(self.live_jobs)
        self.end_jobs(jobs)
        for job in jobs:
            refusal = self.refused_call(job)
            self.record(job.step["name"], "failed" if refusal else "stopped", log=str(job.log))
            if refusal:
                self.fail(job.step["name"], refusal, log=job.log)

    # The verbs that do more than run their steps

    def record_check(self, name, problem=None, note=""):
        self.record(name, "failed" if problem else "passed")
        if problem:
            self.fail(name, problem)
        else:
            tell_row("ok", name, note)

    def doctor_checks(self):
        if not any(self.config.get(table) for table in ("tool", "service", "file", "doctor")) and not wanted_versions(self.root):
            raise Stop(EXIT_CONFIG, "doctor has nothing to check, so its pass would prove nothing", "declare what this project needs in scripts/devkit.toml: a [[tool]], a [[service]], a [[file]], or a [[doctor]] step")
        hints = {tool["name"]: tool.get("hint", "") for tool in self.config.get("tool", [])}
        for tool in self.config.get("tool", []):
            if shutil.which(tool["name"]) or not tool.get("optional"):
                self.record_check(f"tool:{tool['name']}", None if shutil.which(tool["name"]) else Stop(EXIT_MISSING_TOOL, "not found on PATH", tool.get("hint", "")))
            else:
                self.warn(f"optional tool {tool['name']} is missing")
        self.check_versions(hints)
        for service in self.config.get("service", []):
            problem = service_problem(service)
            self.record_check(f"service:{service['name']}", Stop(EXIT_SERVICE_DOWN, problem, service.get("hint", "")) if problem else None, f"answers on port {service['port']}")
        for required_file in self.config.get("file", []):
            problem = file_problem(self.root / required_file["path"], required_file.get("keys", []))
            self.record_check(f"file:{required_file['path']}", Stop(EXIT_CONFIG, problem, required_file.get("hint", "")) if problem else None, f"holds {', '.join(required_file['keys'])}" if "keys" in required_file else "")
        self.check_dev_ports()

    def check_versions(self, hints):
        rules = {}
        for rule in wanted_versions(self.root):
            rules.setdefault(rule[0], []).append(rule)
        for tool, tool_rules in rules.items():
            if tool != "python" and shutil.which(tool) is None:
                if tool not in hints:
                    self.warn(f"{tool_rules[0][2]} asks for {tool} {tool_rules[0][1]}, and {tool} is not on PATH")
                continue
            status, text = check_version(self.root, tool, tool_rules)
            if status == "skipped":
                self.warn(text)
            else:
                self.record_check(f"version:{tool}", Stop(EXIT_MISSING_TOOL, text, f"install that version, or change {tool_rules[0][2]} when the project has moved on") if status == "failed" else None, text)

    def check_dev_ports(self):
        is_own_dev_running = running_dev_refusal(self.state) is not None
        for step in self.config.get("dev", []):
            port = ready_port(step)
            if port and port_answers("localhost", port) and not is_own_dev_running:
                self.warn(f"port {port} of dev {step['name']} is taken by {port_holder(port)}, so scripts/dev.sh would refuse to start")

    def open_record(self, steps):
        self.record_opened_ns = (self.state / f"{self.verb}.json").stat().st_ctime_ns
        self.last_record = read_saved(self.base / RECORD_FILES[self.verb])
        (self.base / RECORD_FILES[self.verb]).unlink(missing_ok=True)
        if self.options.skip:
            self.warn(f"left out by --skip: {', '.join(self.options.skip)}")
        names = [step["name"] for step in steps]
        manual_names = [step["name"] for step in self.config.get(self.verb, []) if step.get("manual") and step["name"] not in names]
        if manual_names:
            self.warn(f"manual steps not run: {', '.join(manual_names)}")
        if self.options.changed or tree_state(self.root) != "clean":
            return None
        return {**(verify_facts(self.root, self.config) if self.verb == "verify" else tree_facts(self.root)), "manual": manual_names}

    def is_partial(self):
        configured_steps = {step["name"] for step in self.config.get(self.verb, []) if not step.get("manual")}
        is_only_manual = bool(self.options.steps) and not configured_steps
        return bool(self.options.changed or self.options.skip or is_only_manual or not configured_steps <= {step_record["name"] for step_record in self.steps})

    def why_not_full(self):
        done_names = {step_record["name"] for step_record in self.steps if step_record["status"] in DONE_STATUSES}
        if self.options.changed:
            return "--changed checks only the part that changed"
        if self.options.args and any(step.get("pass_args") for step in self.config.get(self.verb, [])):
            return "words after -- changed a command"
        if self.is_partial():
            return "only some steps ran"
        return "" if len(done_names) == len(self.steps) else "not every step passed, or an optional step was skipped"

    def close_record(self, facts):
        patterns = [pattern for verb in VERBS for step in self.config.get(verb, []) for pattern in step.get("artifacts", [])]
        if self.verb == "rehearse" and not patterns:
            return
        reason, follow_up = self.why_not_full(), action(f"scripts/{self.verb}.sh", "records a pass for release, when it runs whole on a clean tree")
        if not reason and facts is None:
            reason = "the tree was not a clean committed tree at the start"
            follow_up = action(None, f"commit the work, then run scripts/{self.verb}.sh once more, because only a clean committed tree gets a pass for release", "owner")
        if not reason and any(facts[key] != current_value for key, current_value in tree_facts(self.root).items()):
            reason = "the tree changed during the run"
        links = folder_links(self.root, patterns) if self.verb == "rehearse" else []
        if not reason and links:
            reason = f"{', '.join(links)} is a link to a folder, so the files behind it are not checked"
            follow_up = action(f"scripts/{self.verb}.sh", "records a pass for release, when the build step puts the files themselves there")
        if reason:
            self.warn(f"{self.verb} passed but no pass was recorded: {reason}")
            self.hints.append(follow_up)
            return
        unwritten_names = self.record_artifacts(facts, patterns) if self.verb == "rehearse" else []
        write_json(self.base / RECORD_FILES[self.verb], {**facts, "finished_at": time.time()})
        if unwritten_names:
            self.warn(f"rehearse passed, but a release will be refused: this run did not write {', '.join(unwritten_names)}")
            self.hints.append(action("scripts/rehearse.sh", REWRITE_HINT))
            return
        names = sorted({name for files in facts.get("artifacts", {}).values() for name in files})
        tell_row("ok", f"recorded a {self.verb} pass for this tree", f"release sends only these files: {', '.join(names)}" if names else "")

    def record_artifacts(self, facts, patterns):
        previous_artifacts = self.last_record.get("artifacts", {}) if self.last_record.get("tree") == facts["tree"] else {}
        hashes_by_pattern = {pattern: artifact_hashes(self.root, pattern) for pattern in patterns}
        empty_patterns = [pattern for pattern, files in hashes_by_pattern.items() if not files]
        if empty_patterns:
            self.warn(f"no file matches {', '.join(empty_patterns)}, so the step that sends it will be refused; build it in a rehearse step")
        facts["artifacts"] = {pattern: {name: file_hash for name, file_hash in files.items() if (self.root / name).stat().st_ctime_ns >= self.record_opened_ns or previous_artifacts.get(pattern, {}).get(name) == file_hash} for pattern, files in hashes_by_pattern.items()}
        facts["unwritten"] = {pattern: sorted(files.keys() - facts["artifacts"][pattern].keys()) for pattern, files in hashes_by_pattern.items()}
        return sorted({name for names in facts["unwritten"].values() for name in names})

    # From start to result

    def tell_title(self):
        tell(f"{self.verb}: {self.config.get('project', {}).get('name', self.root.name)}{', plan only' if self.options.dry_run else ''}")

    def rehearse_plan(self):
        self.tell_title()
        self.check_effects()
        if self.verb == "doctor":
            self.doctor_checks()
        if self.verb == "dev":
            self.runnable_steps()
        self.plan()

    def planned_refusal(self, step):
        absent_needs = sorted(self.absent_steps & set(step.get("needs", [])))
        if absent_needs or not command_exists(self.root, step):
            program = step["run"][0]
            message = f"it needs {', '.join(absent_needs)}, which would not run because a program is missing" if absent_needs else f"{program} is not available"
            if step.get("optional") and not self.options.strict:
                self.absent_steps.add(step["name"])
                self.warn(f"{step['name']} would be skipped: {message}")
                return None
            return Stop(EXIT_MISSING_TOOL, message, "install the program, or mark this step optional too" if absent_needs else tool_hint(self.config, program) or "install it, then run scripts/doctor.sh")
        stop = self.loop_refusal(step) or rehearsal_missing(self.config, self.verb, step) or self.refusal(step)
        return stop or (port_refusal(step) if step.get("background") or self.verb == "dev" else None)

    def plan(self):
        steps = self.selected_steps()
        self.scratch = tempfile.gettempdir()
        for step in steps:
            command = display_command(self.command(step))
            effect = step.get("effect", "local")
            step_record = {"name": step["name"], "status": "planned", "command": command, "effect": effect}
            tell_row("planned", step["name"], "" if effect == "local" else effect)
            tell(f"              {command}")
            if self.verb == "dev" and self.options.fresh and step.get("cache_dirs"):
                step_record["removes"] = list(step["cache_dirs"])
                tell(f"              removes first: {', '.join(step['cache_dirs'])}")
            if effect == "remote":
                step_record["needs_approval"] = True
            planned_stop = self.planned_refusal(step)
            refusal = planned_stop or self.consent_refusal(step)
            if refusal:
                step_record["would_refuse"] = EXIT_NAMES.get(refusal.code, "refused")
                step_record["refusal_hint"] = refusal.hint
            if planned_stop:
                self.code = self.code or EXIT_CONFIG
                self.fail(step["name"], planned_stop)
            elif refusal:
                self.warn(f"{step['name']} would be refused: {refusal.message}")
            self.steps.append(step_record)
        for step in self.config.get(self.verb, []) if not self.options.steps else []:
            if step.get("manual") and step not in steps:
                self.skip(step, "it is manual, so it runs only when you name it")
        if steps and self.verb != "doctor" and self.absent_steps >= {step["name"] for step in steps}:
            self.code = self.code or EXIT_CONFIG
            self.fail(self.verb, self.nothing_ran_stop())
            return
        self.offer_plan(steps)

    def nothing_ran_stop(self):
        return Stop(EXIT_MISSING_TOOL, "nothing ran, because every step is optional and its program is missing", "install a program that the warnings name, or add a step that can run here")

    def execute(self):
        self.tell_title()
        self.check_effects()
        steps = self.runnable_steps()
        self.open_approval(steps)
        with tempfile.TemporaryDirectory(prefix=f"devkit-{self.verb}-") as self.scratch:
            if self.verb == "dev":
                self.run_dev(steps)
                return
            facts = self.open_record(steps) if self.verb in RECORD_FILES else None
            if self.verb == "doctor":
                self.doctor_checks()
            self.run_steps(steps)
        if self.code == EXIT_OK and self.verb != "doctor" and not any(step_record["status"] in DONE_STATUSES for step_record in self.steps):
            self.fail(self.verb, self.nothing_ran_stop())
        if self.verb in RECORD_FILES and self.code == EXIT_OK:
            self.close_record(facts)

    def rerun_action(self):
        configured_steps = {step["name"]: step for step in self.config.get(self.verb, [])}
        failed_names = [step_record["name"] for step_record in self.steps if step_record["status"] == "failed" and step_record["name"] in configured_steps]
        failed_names += [failure["step"] for failure in self.failures if failure["step"] in configured_steps and failure["step"] not in failed_names]
        allowed_effects = ("local", "destructive") if self.options.yes else ("local",)
        failed_names = [name for name in failed_names if configured_steps[name].get("effect", "local") in allowed_effects]
        if not failed_names:
            return []
        if self.verb == "dev" or all(configured_steps[name].get("background") for name in failed_names):
            return [action(self.invocation(), "runs the whole script again")]
        words = [f"scripts/{self.verb}.sh", *failed_names]
        if any(configured_steps[name].get("effect", "local") != "local" for name in failed_names):
            words.append("--yes")
        if self.options.args and any(configured_steps[name].get("pass_args") for name in failed_names):
            words += ["--", *self.options.args]
        return [action(display_command(words), "runs only what failed")]

    def next_actions(self):
        if self.code != EXIT_OK and self.sent_steps():
            done_names = {step_record["name"] for step_record in self.steps if step_record["status"] == "passed"}
            return [*self.resumes, *(action(None, f"{name} {'already did its remote work' if name in done_names else 'may have done part of its remote work: read its log'}, and check the remote before anything else", "owner") for name in self.sent_steps())]
        actions = [*self.hints, *self.resumes, *([] if self.options.dry_run else self.rerun_action())]
        if self.code == EXIT_OK and not self.options.dry_run and self.verb in FOLLOWING_VERBS and not self.is_partial():
            later_verbs = [verb for verb in FOLLOWING_VERBS[FOLLOWING_VERBS.index(self.verb) + 1:] if verb != "doctor" and any(not step.get("manual") for step in self.config.get(verb, []))]
            actions += [action(f"scripts/{verb}.sh", f"the next script after {self.verb}") for verb in later_verbs[:1]]
        return [next_action for index, next_action in enumerate(actions) if next_action not in actions[:index]]

    def effect_of(self, name):
        return next((step.get("effect", "local") for step in self.config.get(self.verb, []) if step["name"] == name), "local")

    def result(self):
        status = "failed" if self.code != EXIT_OK else "planned" if self.options.dry_run else "passed"
        outcome = {**self.snapshot(status, self.code, self.reason or EXIT_NAMES.get(self.code, "step_failed")), "next": self.next_actions()}
        return {**outcome, "plan": self.plan_offer} if self.plan_offer else outcome


def start_failure(step, error):
    where = f": {error.filename}" if error.filename else ""
    hint = step.get("hint", "check the step command and its cwd in scripts/devkit.toml")
    if error.errno == errno.EINVAL and Path(error.filename or "").name == GUARD_FOLDER:
        hint = "move the project to a folder with no colon in its path, then run this again"
    return Stop(EXIT_FAILURE, f"could not start: {error.strerror or error}{where}", hint)


# Command line

def parse(argv):
    passed_words = []
    if "--" in argv:
        index = argv.index("--")
        argv, passed_words = argv[:index], argv[index + 1:]
    verb_name = argv[0] if argv and argv[0] in VERBS else "VERB"
    parser = Parser(prog=f"scripts/{verb_name}.sh", description="Run one lifecycle verb from scripts/devkit.toml.", epilog=f"Every other step runs behind a guard that refuses to push or publish; a call by absolute path, or a tool that calls a registry itself, gets past it. Words after -- go to steps that set pass_args, and are refused when no selected step does. A remote step runs only from a plan: --dry-run prints an id, and --approve ID runs that plan once within one hour; {PLAN_NOTE}. Exit codes: 0 ok, 1 step failed, 2 usage, 3 missing tool, 4 service down, 5 config, 6 port busy, 7 refused, 8 timeout, 130 interrupted, 143 terminated. The exit code is the first failure's code; failures[] lists every failure with its own code. Example: scripts/verify.sh --keep-going")
    parser.add_argument("verb", choices=[*VERBS, "help"], help=argparse.SUPPRESS)
    parser.add_argument("steps", nargs="*", help="step names to run, with the steps they need (default: every step that is not manual)")
    parser.add_argument("-n", "--dry-run", action="store_true", help="print the plan and change nothing; with a remote step it prints the plan id, and it exits 5 when a step would be refused for more than a missing --yes or --approve")
    parser.add_argument("--yes", action="store_true", help="allow destructive steps on this machine")
    parser.add_argument("--approve", default="", metavar="ID", help="allow the remote steps of the plan with this id, once")
    parser.add_argument("--json", action="store_true", help="print the result as JSON on stdout")
    parser.add_argument("--keep-going", action="store_true", help="run every local step and collect every failure")
    parser.add_argument("--strict", action="store_true", help="fail when an optional step cannot run")
    parser.add_argument("--skip", action="append", default=[], metavar="STEP", help="leave one step out")
    if verb_name in ("verify", "VERB"):
        parser.add_argument("--changed", action="store_true", help="verify only: leave out steps whose paths match no file changed since the last commit; never records a pass")
        parser.add_argument("--parallel", action="store_true", help=f"verify only: run light steps side by side, {DEFAULT_PARALLEL} at a time unless [project] max_parallel says otherwise")
    if verb_name in ("dev", "VERB"):
        parser.add_argument("--fresh", action="store_true", help="dev only: remove the build folders named in cache_dirs, such as .next, then start")
    parser.add_argument("--list", action="store_true", help="list the steps of the verb")
    parser.add_argument("--last", action="store_true", help="print the saved result of the last run, or say that it was cut off")
    parser.add_argument("--schema", action="store_true", help="print the JSON Schema of a result")
    parser.add_argument("-v", "--verbose", action="store_true", help="print the output of passing steps")
    parser.set_defaults(changed=False, parallel=False, fresh=False)
    options = parser.parse_intermixed_args(argv)
    options.args = passed_words
    if options.approve and options.dry_run:
        parser.error("--approve runs a plan and --dry-run makes one, so give only one of them")
    if options.changed and options.steps:
        parser.error("--changed picks the steps itself, so name no step beside it")
    return options


def wants_json(options):
    return options.json or not sys.stdout.isatty()


def shorten(value, limit):
    if isinstance(value, str):
        return value if len(value) <= limit else value[:limit] + " [cut]"
    if isinstance(value, list):
        return [shorten(item, limit) for item in value]
    return {key: shorten(item, limit) for key, item in value.items()} if isinstance(value, dict) else value


def bounded_json(result, saved_path):
    text = json.dumps(result)
    if len(text) <= OUTPUT_LIMIT:
        return text
    trimmed_result = json.loads(text)
    trimmed_result["truncated"] = True
    if saved_path is not None:
        trimmed_result["full_result"] = str(saved_path)
    for kept_count in (15, 8, 3, 0):
        for failure in trimmed_result.get("failures", []):
            if "tail" in failure:
                failure["tail"] = failure["tail"][len(failure["tail"]) - min(kept_count, len(failure["tail"])):]
        if len(json.dumps(trimmed_result)) <= OUTPUT_LIMIT:
            return json.dumps(trimmed_result)
    for key, kept_count in (("steps", 10), ("warnings", 5), ("failures", 5), ("next", 5)):
        trimmed_result[key] = trimmed_result.get(key, [])[:kept_count]
        if len(json.dumps(trimmed_result)) <= OUTPUT_LIMIT:
            return json.dumps(trimmed_result)
    for limit in (400, 100, 40):
        trimmed_result.update({key: shorten(trimmed_result[key], limit) for key in ("steps", "warnings", "failures")})
        if len(json.dumps(trimmed_result)) <= OUTPUT_LIMIT:
            return json.dumps(trimmed_result)
    trimmed_result["next"] = [next_action for next_action in trimmed_result["next"] if len(next_action["command"] or "") <= LINE_LIMIT]
    return json.dumps(trimmed_result)


def print_result(result, saved_path, options):
    if wants_json(options):
        put(sys.stdout, bounded_json(redact_all(result), saved_path) + "\n")


def attempt(run, work):
    try:
        with take_signals():
            work()
    except Stop as error:
        run.fail(run.verb, error)
    except Interrupted as error:
        if run.verb != "dev" or error.signum != signal.SIGINT:
            run.fail(run.verb, signal_stop(error, run.sent_steps()))
    except OSError as error:
        run.fail(run.verb, file_stop(run.root, error, run.sent_steps()))
    except Exception as error:
        run.reason = "internal_error" if run.code == EXIT_OK else ""
        run.fail(run.verb, internal_stop(error))
        run.failures[-1]["code"] = "internal_error"


def carry_out(run, work):
    saved_path = None if run.options.dry_run else run.state / f"{run.verb}.json"
    with hold_signals():
        attempt(run, work)
        try:
            if saved_path:
                write_json(saved_path, redact_all(run.result()))
        except OSError as error:
            saved_path = None
            run.fail(run.verb, file_stop(run.root, error, run.sent_steps()))
        run.is_over = True
        Held.signum = 0
    result = run.result()
    show_result(result, not wants_json(run.options))
    print_result(result, saved_path, run.options)


def show_steps(config, options):
    verbs = VERBS if options.verb == "help" else (options.verb,)
    listing = {verb: config.get(verb, []) for verb in verbs}
    for verb, steps in listing.items():
        if steps or (verb == "doctor" and any(config.get(table) for table in TABLE_KEYS)):
            tell(f"scripts/{verb}.sh{'  checks the tools, versions, services, and files' if verb == 'doctor' else ''}")
        width = max((len(step["name"]) for step in steps), default=0)
        for step in steps:
            marks = ", ".join(mark for mark, is_marked in (("manual", step.get("manual")), (step.get("effect"), step.get("effect", "local") != "local")) if is_marked)
            tell(f"  {step['name'].ljust(width)}  {f'({marks}) ' if marks else ''}{display_command(step['run'])}")
    if wants_json(options):
        put(sys.stdout, json.dumps({"result_version": RESULT_VERSION, "verbs": {verb: [step["name"] for step in steps] for verb, steps in listing.items() if steps}}) + "\n")


def show_last(root, options):
    state = result_directory(state_directory(root), nest_chain(root)[0])
    saved_result = read_result(state, options.verb)
    if saved_result is None:
        raise Stop(EXIT_FAILURE, f"no {options.verb} result is saved here", "run the script first", f"scripts/{options.verb}.sh", "agent" if options.verb in FOLLOWING_VERBS else "owner")
    tell(f"{options.verb}: the last run, started at {saved_result.get('started_at')}")
    for step_record in saved_result.get("steps", []):
        is_live = step_record["status"] == "running"
        facts = [f"PID {step_record['pid']}" if "pid" in step_record else "", f"on {step_record['ready']}" if "ready" in step_record else "", f"{step_record['seconds']}s" if "seconds" in step_record else "", step_record.get("note", ""), f"log {step_record['log']}" if is_live and "log" in step_record else ""]
        tell_row(STATUS_WORDS.get(step_record["status"], step_record["status"]), step_record["name"], ", ".join(fact for fact in facts if fact))
    for warning in saved_result.get("warnings", []):
        tell_row("warning", warning)
    show_result(saved_result, not wants_json(options))
    print_result(saved_result, state / f"{options.verb}.json", options)


def dispatch(root, options, started_at):
    if options.schema:
        put(sys.stdout, json.dumps(RESULT_SCHEMA, indent=2) + "\n")
        return EXIT_OK
    config = load_config(root)
    if options.verb == "help" or options.list:
        show_steps(config, options)
        return EXIT_OK
    if options.last:
        show_last(root, options)
        return EXIT_OK
    if IS_WINDOWS and config.get(options.verb) and not options.dry_run:
        raise Stop(EXIT_REFUSED, "steps do not run on Windows itself, because the publish guard and the stop of everything a step started need Linux or macOS", "open the project in WSL and run this script there; --list, --dry-run, --last, and a doctor without steps of its own work on Windows too", who="owner")
    run = Run(root, config, options.verb, options, started_at)
    try:
        if options.dry_run:
            carry_out(run, run.rehearse_plan)
            return run.code
        with run.locked():
            run.begin()
            carry_out(run, run.execute)
    except Interrupted:
        if not run.is_over:
            raise
    return run.code


def refuse_run(root, options, started_at, error):
    code = getattr(error, "reason", EXIT_NAMES.get(error.code, "step_failed"))
    tell(f"error: {error.message}")
    if error.hint:
        explain(f"fix: {error.hint}", 2)
    if error.command:
        tell(f"    {error.command}")
    tell(f"  code: {code}\nResult: failed. Nothing ran.")
    failure = {"step": options.verb or "usage", "code": code, "message": error.message, **({"hint": error.hint} if error.hint else {})}
    result = blank_result(root, options.verb, started_at, exit_code=error.code, reason=code, failures=[failure], next=[action(error.command, error.hint, error.who)] if error.hint else [])
    print_result(result, None, options)
    return error.code


def main(argv=None, root=None):
    arguments = list(sys.argv[1:] if argv is None else argv)
    root = Path(root or Path(__file__).resolve().parent.parent)
    started_at = datetime.now().astimezone()
    Held.depth = Held.signum = 0
    learn_secrets(os.environ)
    caught_signals = [stop_signal for stop_signal in STOP_SIGNALS if stop_signal != getattr(signal, "SIGHUP", None) or signal.getsignal(stop_signal) is not signal.SIG_IGN]
    previous_handlers = {stop_signal: signal.signal(stop_signal, on_signal) for stop_signal in caught_signals}
    options = argparse.Namespace(verb=arguments[0] if arguments and arguments[0] in VERBS else "", json="--json" in arguments)
    try:
        options = parse(arguments)
        return dispatch(root, options, started_at)
    except Stop as error:
        return refuse_run(root, options, started_at, error)
    except Interrupted as error:
        return refuse_run(root, options, started_at, signal_stop(error))
    except OSError as error:
        return refuse_run(root, options, started_at, file_stop(root, error))
    except Exception as error:
        stop = internal_stop(error)
        stop.reason = "internal_error"
        return refuse_run(root, options, started_at, stop)
    finally:
        for stop_signal, handler in previous_handlers.items():
            signal.signal(stop_signal, handler)


def run_command_line():
    try:
        return main()
    finally:
        put(sys.stdout, "")
        put(sys.stderr, "")


if __name__ == "__main__":
    raise SystemExit(run_command_line())
