"""Check every workspace package on the Rust version its manifest declares."""

import json
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[1]


def run(*command, **options):
    return subprocess.run(command, cwd=ROOT, **options)


def packages(manifest):
    meta = run("cargo", "metadata", "--locked", "--no-deps", "--format-version", "1",
               "--manifest-path", str(manifest), check=True, capture_output=True, text=True)
    for package in json.loads(meta.stdout)["packages"]:
        if not package["rust_version"]:
            raise SystemExit(f"{package['name']} declares no rust-version")
        yield package


declared = {}
examples = {}
for package in packages(ROOT / "Cargo.toml"):
    declared.setdefault(package["rust_version"], []).append(package["name"])
for manifest in sorted((ROOT / "examples").glob("*/Cargo.toml")):
    [example] = packages(manifest)
    examples.setdefault(example["rust_version"], []).append(manifest)

# A declared version covers the package's tests, examples and benchmarks with all their
# dependencies, so each group is checked alone on its own compiler.
for version in sorted(declared.keys() | examples.keys(), key=lambda v: [int(part) for part in v.split(".")]):
    names = sorted(declared.get(version, []))
    print(f"Rust {version}: {' '.join(names)}", flush=True)
    if run("rustup", "run", version, "rustc", "--version", capture_output=True).returncode != 0:
        run("rustup", "toolchain", "install", version, "--profile", "minimal", "--no-self-update",
            check=True)
    for manifest in examples.get(version, []):
        print(f"Rust {version}: {manifest.relative_to(ROOT)}", flush=True)
        run("cargo", f"+{version}", "check", "--locked", "--manifest-path", str(manifest),
            "--all-targets", "--all-features", check=True)
    if not names:
        continue
    selected = [argument for name in names for argument in ("-p", name)]
    # The empty live harness is never a sufficient MSRV check. Compile each
    # fixture on its driver's floor, even if that driver's tests stop using it.
    for driver, feature in (("linqr-sqlx", "postgres"), ("linqr-mongodb", "mongo")):
        if driver in names:
            if "linqr-live" not in names:
                selected.extend(("-p", "linqr-live"))
            selected.extend(("--features", f"linqr-live/{feature}"))
    run("cargo", f"+{version}", "check", "--locked", "--all-targets", *selected, check=True)
