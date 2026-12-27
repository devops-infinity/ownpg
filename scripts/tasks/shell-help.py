import pathlib
import re
import subprocess
import sys

COMPLETION_FILES = {
    "bash": "ownpg.bash",
    "elvish": "ownpg.elv",
    "fish": "ownpg.fish",
    "powershell": "_ownpg.ps1",
    "zsh": "_ownpg",
}
NAMED_PAGE = re.compile(r"^ownpg\\-(\S+)\(1\)$", re.MULTILINE)


def output_of(program, *arguments):
    done = subprocess.run([program, *arguments], check=True, capture_output=True, text=True)
    if not done.stdout.strip():
        raise SystemExit(f"{program} {' '.join(arguments)} wrote nothing")
    return done.stdout


def write_pages(program, folder):
    waiting = [()]
    written = set()
    while waiting:
        command = waiting.pop()
        page = output_of(program, "man", *command)
        name = "-".join(("ownpg", *command))
        folder.joinpath(f"{name}.1").write_text(page)
        written.add(name)
        for found in NAMED_PAGE.findall(page):
            path = found.replace("\\-", "-")
            prefix = "".join(f"{word}-" for word in command)
            child = (*command, path.removeprefix(prefix))
            if "-".join(("ownpg", *child)) not in written:
                waiting.append(child)
    return len(written)


def main():
    if len(sys.argv) != 3:
        raise SystemExit("usage: python3 scripts/tasks/shell-help.py PROGRAM FOLDER")
    program, root = sys.argv[1], pathlib.Path(sys.argv[2])
    completions, pages = root / "completions", root / "man"
    for folder in (completions, pages):
        folder.mkdir(parents=True, exist_ok=True)
        for old in folder.iterdir():
            old.unlink()
    for shell, name in COMPLETION_FILES.items():
        completions.joinpath(name).write_text(output_of(program, "completions", shell))
    count = write_pages(program, pages)
    print(f"wrote {len(COMPLETION_FILES)} completion scripts and {count} manual pages")


main()
