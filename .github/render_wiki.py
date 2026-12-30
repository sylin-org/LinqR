#!/usr/bin/env python3
"""Render docs/wiki as the pages the GitHub wiki serves, or compare them with a wiki checkout.

A lesson link becomes a wiki URL. A link into the repository becomes a link to that file on the
main branch. The example and source markers stay in the repository.

Missing or out-of-tree repository links fail the check before any pages are written.
"""
import argparse
import re
import sys
from pathlib import Path, PurePosixPath

ROOT = Path(__file__).resolve().parent.parent
SOURCE = ROOT / "docs" / "wiki"
REPOSITORY = "https://github.com/sylin-org/LinqR"
LINK = re.compile(r"\]\(([^)\s]+)\)")
MARKER = re.compile(r"<!-- (?:example: [a-z0-9_]+|source: [\w./-]+) -->")

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("out", nargs="?", type=Path, help="write the rendered pages into this directory")
parser.add_argument("--check", type=Path, help="compare the rendered pages with this wiki checkout")
args = parser.parse_args()
if not args.out and not args.check:
    parser.error("give an output directory, --check or both")

pages = {path.name: path.read_text(encoding="utf-8").replace("\r\n", "\n") for path in sorted(SOURCE.glob("*.md"))}
for required in ("Home.md", "_Sidebar.md"):
    if not pages.get(required, "").strip():
        sys.exit(f"Missing or empty wiki source: {required}")
warnings = []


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
        if not (ROOT / resolved).exists():
            warnings.append(f"{name}: {resolved} is not in this checkout")
        return f"]({REPOSITORY}/blob/main/{resolved}{fragment})"

    lines = [line for line in text.split("\n") if not MARKER.fullmatch(line.strip())]
    return LINK.sub(link, "\n".join(lines))


output = {name: rendered(name, text) for name, text in pages.items()}
for warning in dict.fromkeys(warnings):
    print(f"warning: {warning}", file=sys.stderr)

if warnings:
    sys.exit(1)

if args.out:
    args.out.mkdir(parents=True, exist_ok=True)
    for name, text in output.items():
        (args.out / name).write_text(text, encoding="utf-8", newline="\n")
    print(f"Rendered {len(output)} pages into {args.out}.")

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
    print("The wiki checkout matches docs/wiki.")
