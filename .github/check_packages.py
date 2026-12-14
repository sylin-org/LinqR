"""Verify the direct runtime dependencies and contents of the public archives."""

import json
from pathlib import Path
import subprocess
import tarfile


def cargo(*args):
    return subprocess.check_output(["cargo", *args], text=True)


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

meta = json.loads(cargo("metadata", "--locked", "--no-deps", "--format-version", "1"))
packages = Path(meta["target_directory"]) / "package" / "tmp-crate"
for crate in meta["packages"]:
    if crate["publish"] != ["crates-io"]:
        continue
    stem = f"{crate['name']}-{crate['version']}"
    with tarfile.open(packages / f"{stem}.crate") as archive:
        for name in ("LICENSE-MIT", "LICENSE-APACHE"):
            content = archive.extractfile(f"{stem}/{name}").read()
            if content != Path(name).read_bytes():
                raise SystemExit(f"Wrong {name} in {stem}")
        print(f"Verified {stem}")
