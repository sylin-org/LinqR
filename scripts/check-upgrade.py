"""Build downstream crates, then exchange SQLite files and cursors."""

import argparse
from pathlib import Path
import os
import shutil
import subprocess
from tempfile import TemporaryDirectory

ROOT = Path(__file__).resolve().parents[1]
SOURCE = ROOT / "integration" / "upgrade"
CRATES = {"linqr": "core", "linqr-store": "storage", "linqr-sqlite": "adapters"}


def build(work, name, release=None):
    deps = []
    for package, tier in CRATES.items():
        spec = (f'version = "={release}"' if release else
                f'path = "{(ROOT / tier / package).as_posix()}"')
        if package == "linqr":
            spec += ', features = ["guard"]'
        deps.append(f'{package} = {{ {spec} }}')
    manifest = work / "Cargo.toml"
    manifest.write_text("""[workspace]
members = ["adapter"]
resolver = "3"

[package]
name = "sample-reader"
version = "0.0.0"
edition = "2024"
publish = false

[features]
legacy-traversal = []

[dependencies]
linqr.workspace = true
linqr-store.workspace = true
linqr-sqlite.workspace = true
sample-adapter = { path = "adapter" }

[workspace.dependencies]
""" + "\n".join(deps) + "\n", encoding="utf8")
    target = ROOT / "target"
    env = dict(os.environ, CARGO_TARGET_DIR=str(target))
    command = ["cargo", "build", "--manifest-path", str(manifest)]
    if release and tuple(map(int, release.split("."))) < (0, 4, 3):
        command.extend(["--features", "legacy-traversal"])
    subprocess.run(command, cwd=ROOT, env=env, check=True)
    suffix = ".exe" if os.name == "nt" else ""
    binary = work / (name + suffix)
    shutil.copy2(target / "debug" / ("sample-reader" + suffix), binary)
    return binary


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", default="0.4.1", help="published crates.io version")
    args = parser.parse_args()
    target = ROOT / "target"
    target.mkdir(exist_ok=True)
    with TemporaryDirectory(dir=target, prefix="upgrade-") as directory:
        work = Path(directory)
        (work / "src").mkdir()
        (work / "adapter" / "src").mkdir(parents=True)
        shutil.copy2(SOURCE / "main.rs", work / "src" / "main.rs")
        shutil.copy2(SOURCE / "adapter.rs", work / "adapter" / "src" / "lib.rs")
        (work / "adapter" / "Cargo.toml").write_text("""[package]
name = "sample-adapter"
version = "0.0.0"
edition = "2024"
publish = false

[dependencies]
linqr.workspace = true
linqr-store.workspace = true
""", encoding="utf8")
        # Keep transitive resolutions where possible. Both binaries use the same adapter
        # and exercise the traversal spelling supported by their LinqR release.
        shutil.copy2(ROOT / "Cargo.lock", work / "Cargo.lock")
        released = build(work, "released", args.baseline)
        candidate = build(work, "candidate")
        answers = []
        for writer, reader in [(released, candidate), (candidate, released)]:
            db = work / (writer.stem + ".sqlite")
            for binary, mode in [(writer, "write"), (reader, "read")]:
                answer = subprocess.check_output([binary, mode, db], text=True).strip()
                print(binary.stem, mode, answer)
                answers.append(answer)
        if len(set(answers)) != 1:
            raise SystemExit("Downstream observations differ")
        print(f"Upgrade from {args.baseline} and reverse handoff passed")


if __name__ == "__main__":
    main()
