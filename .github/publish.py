"""Publish the verified workspace from a release tag, with resumable uploads."""

import hashlib
import json
import os
from pathlib import Path
import subprocess
import time
from urllib.error import HTTPError
from urllib.request import Request, urlopen

from release_gate import head, tag_matches


def release_order(packages):
    public = {p["name"]: p for p in packages if p["publish"] == ["crates-io"]}
    ordered = {}
    visiting = set()

    def visit(name):
        if name in ordered:
            return
        if name in visiting:
            raise SystemExit(f"Published dependencies form a cycle through {name}")
        visiting.add(name)
        package = public[name]
        for dep in package["dependencies"]:
            if dep.get("path"):
                # Cargo omits unversioned path dev-dependencies from archives.
                # In particular, linqr tests use linqr-fixture, which needs linqr.
                if dep["kind"] == "dev" and dep["req"] == "*":
                    continue
                if dep["name"] in public:
                    visit(dep["name"])
                else:
                    raise SystemExit(f"{name} depends on private crate {dep['name']}")
        visiting.remove(name)
        ordered[name] = package["version"]

    # Make the standalone ticket example usable as early as possible.
    visit("linqr-sqlite")
    for name in public:
        visit(name)
    return ordered


def registry_status(name, version, target):
    url = f"https://index.crates.io/{name[:2]}/{name[2:4]}/{name}"
    req = Request(url, headers={"User-Agent": "LinqR (https://github.com/sylin-org/LinqR)"})
    try:
        with urlopen(req, timeout=30) as response:
            entry = next((v for v in map(json.loads, response) if v["vers"] == version), None)
    except HTTPError as e:
        if e.code == 404:
            return "new"
        raise
    if entry is None:
        return "update"
    # Only resume the same release. A name or version match alone is insufficient.
    subprocess.run(["cargo", "package", "--locked", "-p", name, "--no-verify"], check=True)
    archive = target / "package" / f"{name}-{version}.crate"
    if entry["yanked"] or hashlib.sha256(archive.read_bytes()).hexdigest() != entry["cksum"]:
        raise SystemExit(f"{name} {version} is yanked or differs from this checkout")
    return "verified"


def publish(name, token):
    # CI builds the complete set of archives before the token becomes available.
    args = ["cargo", "publish", "--locked", "--registry", "crates-io", "-p", name, "--no-verify"]
    for attempt in range(3):
        result = subprocess.run(args, env={**os.environ, "CARGO_REGISTRY_TOKEN": token},
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        print(result.stdout, flush=True)
        if result.returncode == 0:
            return attempt > 0
        if "429" not in result.stdout or attempt == 2:
            result.check_returncode()
        print("Registry rate limit reached. Retrying in ten minutes.", flush=True)
        time.sleep(605)


def main():
    token = os.environ.pop("CARGO_REGISTRY_TOKEN", "")
    meta = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]))
    ordered = release_order(meta["packages"])
    print("Release order:", ", ".join(ordered), flush=True)
    tag = os.environ.get("RELEASE_REF")
    if not token or not tag or any(tag != f"refs/tags/v{v}" for v in ordered.values()):
        raise SystemExit("Expected a matching version tag and registry token")
    if not tag_matches(tag, head()):
        raise SystemExit("Release tag no longer matches this commit")
    throttled = False
    for name, version in ordered.items():
        status = registry_status(name, version, Path(meta["target_directory"]))
        if status == "verified":
            print(f"Verified existing {name} {version}", flush=True)
            continue
        # Once throttled, pace new names at the registry's default refill rate.
        if status == "new" and throttled:
            print(f"Waiting ten minutes for the next new crate ({name})", flush=True)
            time.sleep(605)
        if publish(name, token) and status == "new":
            throttled = True


if __name__ == "__main__":
    main()
