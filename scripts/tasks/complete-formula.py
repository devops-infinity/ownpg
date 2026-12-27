import pathlib
import sys

BEFORE = "    # Homebrew will automatically install these, so we don't need to do that\n"
HELP_FILES = '''    bash_completion.install "completions/ownpg.bash" => "ownpg"
    zsh_completion.install "completions/_ownpg"
    fish_completion.install "completions/ownpg.fish"
    man1.install Dir["man/*.1"]

'''

if len(sys.argv) != 2:
    raise SystemExit("usage: python3 scripts/tasks/complete-formula.py FORMULA")
formula = pathlib.Path(sys.argv[1])
text = formula.read_text()
if HELP_FILES not in text:
    if text.count(BEFORE) != 1:
        raise SystemExit(f"{formula} has no single place for the shell completions and the manual pages")
    formula.write_text(text.replace(BEFORE, HELP_FILES + BEFORE))
