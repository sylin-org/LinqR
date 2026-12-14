#!/usr/bin/env python3
"""Render docs/wiki as the pages the GitHub wiki serves, or compare them with a wiki checkout.

A lesson link becomes a wiki URL. A link into the repository becomes a link to that file at the
revision the tour pins. The `<!-- example: name -->` markers stay in the repository.

Rendering never refuses. A page that pins another revision, or a link to a file the pinned revision
lacks, is reported on standard error and rendered as written.
"""
import argparse
import re
import subprocess
import sys
from pathlib import Path, PurePosixPath

ROOT = Path(__file__).resolve().parent.parent
SOURCE = ROOT / "docs" / "wiki"
REPOSITORY = "https://github.com/sylin-org/LinqR"
LINK = re.compile(r"\]\(([^)\s]+)\)")
REVISION = re.compile(r"\b[0-9a-f]{40}\b")
MARKER = re.compile(r"<!-- example: [a-z0-9_]+ -->")

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--out", type=Path, help="write the rendered pages into this directory")
parser.add_argument("--check", type=Path, help="compare the rendered pages with this wiki checkout")
args = parser.parse_args()
if not args.out and not args.check:
    parser.error("give --out, --check or both")

pages = {path.name: path.read_text(encoding="utf-8").replace("\r\n", "\n") for path in sorted(SOURCE.glob("*.md"))}
warnings = []

# The home page names the revision. The Cargo snippets on the other pages should pin the same one.
pinned = [revision for name in ["Home.md", *pages] for revision in REVISION.findall(pages.get(name, ""))]
if not pinned:
    sys.exit("docs/wiki pins no revision to link the repository at")
revision = pinned[0]
for other in sorted(set(pinned) - {revision}):
    warnings.append(f"a page pins {other[:7]} while the home page pins {revision[:7]}")
known = subprocess.run(["git", "cat-file", "-e", f"{revision}^{{commit}}"], cwd=ROOT, capture_output=True).returncode == 0
if not known:
    warnings.append(f"the pinned revision {revision[:7]} is not in this clone, so its files were not checked")


def exists_at_revision(path: str) -> bool:
    if not known:
        return True
    found = subprocess.run(["git", "cat-file", "-e", f"{revision}:{path}"], cwd=ROOT, capture_output=True)
    return found.returncode == 0


def rendered(name: str, text: str) -> str:
    def link(match: re.Match) -> str:
        target = match.group(1)
        if re.match(r"[a-z][a-z0-9+.-]*:", target) or target.startswith("#"):
            return match.group(0)
        path, _, fragment = target.partition("#")
        fragment = f"#{fragment}" if fragment else ""
        if path in pages:
            return f"]({REPOSITORY}/wiki/{path.removesuffix('.md')}{fragment})"
        parts = []
        for part in (PurePosixPath("docs/wiki") / path).parts:
            if part == "..":
                if not parts:
                    warnings.append(f"{name}: {target} leaves the repository and stays as written")
                    return match.group(0)
                parts.pop()
            else:
                parts.append(part)
        resolved = "/".join(parts)
        if not exists_at_revision(resolved):
            warnings.append(f"{name}: {resolved} does not exist at the pinned revision {revision[:7]}")
        return f"]({REPOSITORY}/blob/{revision}/{resolved}{fragment})"

    lines = [line for line in text.split("\n") if not MARKER.fullmatch(line.strip())]
    return LINK.sub(link, "\n".join(lines))


output = {name: rendered(name, text) for name, text in pages.items()}
for warning in dict.fromkeys(warnings):
    print(f"warning: {warning}", file=sys.stderr)

if args.out:
    args.out.mkdir(parents=True, exist_ok=True)
    for name, text in output.items():
        (args.out / name).write_text(text, encoding="utf-8", newline="\n")
    print(f"Rendered {len(output)} pages at revision {revision[:7]} into {args.out}.")

if args.check:
    published = {path.name for path in args.check.glob("*.md")}
    stale = [
        name
        for name, text in output.items()
        if name not in published or (args.check / name).read_text(encoding="utf-8").replace("\r\n", "\n") != text
    ]
    extra = sorted(published - set(output))
    if stale or extra:
        for name in stale:
            print(f"differs: {name}")
        for name in extra:
            print(f"not in docs/wiki: {name}")
        sys.exit(1)
    print(f"The wiki checkout matches docs/wiki at revision {revision[:7]}.")
