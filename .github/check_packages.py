"""Verify the direct runtime dependencies and contents of the public archives."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import tarfile
import tomllib
from tempfile import TemporaryDirectory

from publish import release_order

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


def verify_skill(archive, stem):
    source = ROOT / "skills/linqr"
    expected = {"SKILL.md"}
    expected.update(p.relative_to(source).as_posix() for p in (source / "references").rglob("*.md"))
    bundled = {
        member.name.removeprefix(f"{stem}/")
        for member in archive
        if member.isfile() and (
            member.name == f"{stem}/SKILL.md" or member.name.startswith(f"{stem}/references/")
        )
    }
    if expected != bundled:
        raise SystemExit(f"Skill files differ in {stem}: {sorted(expected ^ bundled)}")
    for name in sorted(expected):
        if archive.extractfile(f"{stem}/{name}").read() != (source / name).read_bytes():
            raise SystemExit(f"Wrong {name} in {stem}")


def verify_order(manifest, workspace, ready):
    # The normalized manifests are the registry consumer's view of the graph.
    for section in (manifest, *manifest.get("target", {}).values()):
        for kind in ("dependencies", "build-dependencies", "dev-dependencies"):
            for alias, spec in section.get(kind, {}).items():
                name = spec.get("package", alias)
                if name in workspace and name not in ready:
                    crate = manifest["package"]["name"]
                    raise SystemExit(f"Cannot publish {crate} before {name}")


def verify_archives(target):
    meta = json.loads(cargo("metadata", "--locked", "--no-deps", "--format-version", "1"))
    packages = target / "package" / "tmp-crate"
    workspace = {p["name"] for p in meta["packages"]}
    ready = set()
    for crate, version in release_order(meta["packages"]).items():
        stem = f"{crate}-{version}"
        with tarfile.open(packages / f"{stem}.crate") as archive:
            manifest = tomllib.load(archive.extractfile(f"{stem}/Cargo.toml"))
            verify_order(manifest, workspace, ready)
            ready.add(crate)
            for name in ("LICENSE-MIT", "LICENSE-APACHE"):
                content = archive.extractfile(f"{stem}/{name}").read()
                if content != (ROOT / name).read_bytes():
                    raise SystemExit(f"Wrong {name} in {stem}")
            if crate == "linqr":
                verify_skill(archive, stem)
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
