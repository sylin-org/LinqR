"""Publish when both the version tag and a successful main push exist, in either order."""

import json
import os
from pathlib import Path
import subprocess
import tomllib


def verified(run, commit):
    return (
        run["path"] == ".github/workflows/ci.yml"
        and run["event"] == "push"
        and run["head_branch"] == "main"
        and run["head_sha"] == commit
        and run["conclusion"] == "success"
    )


def tag_commit(refs, tag):
    # Annotated tags have a separate peeled commit. Lightweight tags point directly to it.
    entries = {ref: sha for sha, ref in (line.split() for line in refs.splitlines())}
    return entries.get(tag + "^{}", entries.get(tag))


def tag_matches(tag, commit):
    refs = subprocess.check_output(["git", "ls-remote", "origin", tag, tag + "^{}"], text=True)
    return tag_commit(refs, tag) == commit


def head():
    return subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()


def ready(tag, commit):
    if os.environ["GITHUB_EVENT_NAME"] == "push":
        if os.environ["GITHUB_REF"] != tag or not tag_matches(tag, commit):
            raise SystemExit("Release tag must match the workspace version and checked-out commit")
        repo = os.environ["GITHUB_REPOSITORY"]
        url = f"repos/{repo}/actions/workflows/ci.yml/runs?event=push&branch=main&head_sha={commit}&per_page=1"
        runs = json.loads(subprocess.check_output(["gh", "api", url]))["workflow_runs"]
        return bool(runs) and verified(runs[0], commit)
    if os.environ["GITHUB_EVENT_NAME"] == "workflow_run":
        event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text())
        return verified(event["workflow_run"], commit) and tag_matches(tag, commit)
    return False


def main():
    commit = head()
    version = tomllib.loads(Path("Cargo.toml").read_text())["workspace"]["package"]["version"]
    tag = f"refs/tags/v{version}"
    if not ready(tag, commit):
        print(f"::notice::No matching tag and successful main run yet for {commit}")
        return
    with open(os.environ["GITHUB_OUTPUT"], "a") as output:
        print(f"tag={tag}", file=output)
        print(f"commit={commit}", file=output)


if __name__ == "__main__":
    main()
