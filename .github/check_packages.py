"""Verify the direct runtime dependencies and contents of the public archives."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import tarfile
from tempfile import TemporaryDirectory

ROOT = Path(__file__).resolve().parents[1]


def cargo(*args):
    return subprocess.check_output(["cargo", *args], cwd=ROOT, text=True)


def verify_dependencies():
    for crate, expected in (
        ("linqr", {"linqr-macros"}),
        ("linqr-store", {"linqr", "linqr-store-macros"}),
    ):
        flags = ["--all-features"] if crate == "linqr-store" else []
        tree = cargo("tree", "--locked", "-p", crate, "-e", "normal", "--depth", "1",
                     "--prefix", "none", "--format", "{p}", *flags)
        direct = {line.split()[0] for line in tree.splitlines()[1:]}
        if direct != expected:
            raise SystemExit(f"Unexpected runtime dependencies for {crate} {direct}")


def verify_archives(target):
    meta = json.loads(cargo("metadata", "--locked", "--no-deps", "--format-version", "1"))
    packages = target / "package" / "tmp-crate"
    for crate in meta["packages"]:
        if crate["publish"] != ["crates-io"]:
            continue
        stem = f"{crate['name']}-{crate['version']}"
        with tarfile.open(packages / f"{stem}.crate") as archive:
            for name in ("LICENSE-MIT", "LICENSE-APACHE"):
                content = archive.extractfile(f"{stem}/{name}").read()
                if content != (ROOT / name).read_bytes():
                    raise SystemExit(f"Wrong {name} in {stem}")
            if crate["name"] == "linqr":
                skill = archive.extractfile(f"{stem}/SKILL.md").read()
                if skill != (ROOT / "skills/linqr/SKILL.md").read_bytes():
                    raise SystemExit(f"Wrong SKILL.md in {stem}")
                # The skill tells an agent which release to depend on.
                if f'linqr = "={crate["version"]}"'.encode() not in skill:
                    raise SystemExit(f"SKILL.md does not pin linqr {crate['version']}")
            print(f"Verified {stem}")


parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--allow-dirty", action="store_true", help="include local changes in the dry run")
args = parser.parse_args()
verify_dependencies()
cache = ROOT / "target"
cache.mkdir(exist_ok=True)
if cache.resolve() != cache:
    raise SystemExit(f"Expected a local Cargo directory at {cache}")

# A fresh temporary registry prevents Cargo from reusing an earlier archive
# with the same crate version. Always remove this run's cache, including on error.
with TemporaryDirectory(dir=cache, prefix="packages-") as directory:
    command = ["cargo", "publish", "--locked", "--workspace", "--registry", "crates-io", "--dry-run"]
    if args.allow_dirty:
        command.append("--allow-dirty")
    env = dict(os.environ, CARGO_TARGET_DIR=directory, TMPDIR=directory, TEMP=directory, TMP=directory)
    subprocess.run(command, cwd=ROOT, env=env, check=True)
    verify_archives(Path(directory))
