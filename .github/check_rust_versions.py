"""Check every workspace package on the Rust version its manifest declares."""

import json
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[1]


def run(*command, **options):
    return subprocess.run(command, cwd=ROOT, **options)


meta = json.loads(run("cargo", "metadata", "--locked", "--no-deps", "--format-version", "1",
                      check=True, capture_output=True, text=True).stdout)
declared = {}
for package in meta["packages"]:
    if not package["rust_version"]:
        raise SystemExit(f"{package['name']} declares no rust-version")
    declared.setdefault(package["rust_version"], []).append(package["name"])

# A declared version covers the package's tests, examples and benchmarks with all their
# dependencies, so each group is checked alone on its own compiler.
for version in sorted(declared, key=lambda v: [int(part) for part in v.split(".")]):
    names = sorted(declared[version])
    print(f"Rust {version}: {' '.join(names)}", flush=True)
    if run("rustup", "run", version, "rustc", "--version", capture_output=True).returncode != 0:
        run("rustup", "toolchain", "install", version, "--profile", "minimal", "--no-self-update",
            check=True)
    selected = [argument for name in names for argument in ("-p", name)]
    # The empty live harness is never a sufficient MSRV check. Compile each
    # fixture on its driver's floor, even if that driver's tests stop using it.
    for driver, feature in (("linqr-sqlx", "postgres"), ("linqr-mongodb", "mongo")):
        if driver in names:
            if "linqr-live" not in names:
                selected.extend(("-p", "linqr-live"))
            selected.extend(("--features", f"linqr-live/{feature}"))
    run("cargo", f"+{version}", "check", "--locked", "--all-targets", *selected, check=True)
