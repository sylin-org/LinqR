"""Check release versions with Python 3.11+. Use --sync to refresh example locks."""

import argparse
from pathlib import Path
import re
import subprocess
import tomllib

ROOT = Path(__file__).resolve().parents[1]


def load(path):
    with (ROOT / path).open("rb") as file:
        return tomllib.load(file)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sync", action="store_true", help="update local LinqR packages in examples")
    args = parser.parse_args()
    workspace = load("Cargo.toml")["workspace"]
    version = workspace["package"]["version"]
    members = {load(f"{path}/Cargo.toml")["package"]["name"] for path in workspace["members"]}
    errors = []
    for name, dep in workspace["dependencies"].items():
        if name in members and "version" in dep and dep["version"] != f"={version}":
            errors.append(f"Cargo.toml: expected {name} pin ={version}")

    changelog = (ROOT / "CHANGELOG.md").read_text(encoding="utf-8")
    latest = re.search(r"^## (\d+\.\d+\.\d+\S*)", changelog, re.MULTILINE)
    if not latest or latest[1] != version:
        errors.append(f"CHANGELOG.md: expected latest release {version}")

    examples = sorted(path.parent.relative_to(ROOT) for path in ROOT.glob("examples/*/Cargo.toml"))
    for directory in [Path("."), *examples]:
        lock = directory / "Cargo.lock"
        if args.sync and directory in examples:
            subprocess.run(["cargo", "update", "--offline", "-p", "linqr", "--manifest-path",
                            directory / "Cargo.toml"], cwd=ROOT, check=True)
        if not (ROOT / lock).is_file():
            errors.append(f"{lock}: missing lockfile")
            continue
        required = {"linqr"} if directory in examples else members.copy()
        for package in load(lock)["package"]:
            name = package["name"]
            if name in members:
                required.discard(name)
                if package["version"] != version:
                    errors.append(f"{lock}: {name} {package['version']} instead of {version}")
        if required:
            errors.append(f"{lock}: missing {', '.join(sorted(required))}")

    if errors:
        raise SystemExit("\n".join(errors))
    print(f"Release {version} matches the workspace, changelog and {len(examples)} example locks.")


if __name__ == "__main__":
    main()
