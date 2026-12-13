import datetime
import pathlib
import re

text = pathlib.Path("deny.toml").read_text()
today = datetime.date.today()
stale_entries = []
undated_entries = []
for match in re.finditer(r'\{\s*id = "(RUSTSEC-[^"]+)"(.*?)\}', text, re.S):
    identifier, body = match.group(1), match.group(2)
    stamp = re.search(r"by (\d{4}-\d{2}-\d{2})", body)
    if stamp is None:
        undated_entries.append(identifier)
        continue
    if datetime.date.fromisoformat(stamp.group(1)) < today:
        stale_entries.append(identifier)
if undated_entries:
    raise SystemExit(
        "no recheck date in the reason, so nobody is told when to look again: "
        + ", ".join(undated_entries)
    )
if stale_entries:
    raise SystemExit(
        "past the recheck date, so the suppression must be decided again: "
        + ", ".join(stale_entries)
    )
