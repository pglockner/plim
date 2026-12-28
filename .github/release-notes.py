"""Print one version's section of CHANGELOG.md, or fail: release-notes.py v0.5.4"""

import pathlib
import sys

version = sys.argv[1].removeprefix("v")
out = []
capturing = False
for line in pathlib.Path("CHANGELOG.md").read_text(encoding="utf-8").splitlines():
    if line.startswith("## "):
        if capturing:
            break
        # The whole word, so 0.5.1 does not match 0.5.10.
        capturing = line.split()[1:2] == [version]
    elif capturing:
        out.append(line)
body = "\n".join(out).strip()
if not body:
    sys.exit(f"::error::CHANGELOG.md has no notes under '## {version}'")
print(body)
