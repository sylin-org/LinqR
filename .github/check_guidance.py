"""Compare contributor guidance with workspace metadata and the CI gate."""

import json
from pathlib import Path
import re
import subprocess
import unittest

ROOT = Path(__file__).resolve().parents[1]


def read(path):
    return (ROOT / path).read_text(encoding="utf-8")


def inventory(start, end):
    section = read("AGENTS.md").split(start, 1)[1].split(end, 1)[0]
    return sorted(re.findall(r"`([^`]+)`", section))


def clippy(text):
    return sorted(re.findall(r"cargo clippy [^\n]+", text))


class ContributorGuidance(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        metadata = subprocess.check_output(
            ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"],
            cwd=ROOT,
        )
        cls.packages = json.loads(metadata)["packages"]
        cls.adapters = sorted(
            p["name"] for p in cls.packages
            if Path(p["manifest_path"]).is_relative_to(ROOT / "adapters")
        )

    def test_adapters(self):
        self.assertEqual(inventory("boundary bridge (", ")."), self.adapters)

    def test_optional_bridges(self):
        core = next(p for p in self.packages if p["name"] == "linqr")
        optional = {d["rename"] or d["name"] for d in core["dependencies"]
                    if d["optional"] and d["kind"] is None and d["source"]}
        bridges = sorted(name for name, features in core["features"].items()
                         if any(f"dep:{dep}" in features for dep in optional))
        self.assertEqual(inventory("optional external type bridges ", " are enabled"), bridges)

    def test_provider_rust_versions(self):
        versions = {p["name"]: p["rust_version"] for p in self.packages}
        table = read("docs/PROVIDERS.md").split("## Choose an adapter\n", 1)[1].split("### JSON request limits", 1)[0]
        documented = set()
        for line in table.splitlines():
            if not line.startswith("|"):
                continue
            _, _, dependencies, requirements, *_ = line.split("|")
            for name in re.findall(r"`(linqr[\w-]*)`", dependencies):
                with self.subTest(crate=name):
                    self.assertEqual(requirements.split("/")[0].strip(), f"`{versions[name]}`")
                documented.add(name)
        self.assertEqual(documented, {"linqr", *self.adapters})

    def test_clippy_matches_ci(self):
        commands = clippy(read(".github/workflows/ci.yml"))
        self.assertTrue(commands)
        for path in ("AGENTS.md", "CONTRIBUTING.md", "docs/VERIFICATION.md"):
            with self.subTest(path=path):
                self.assertEqual(clippy(read(path)), commands)


if __name__ == "__main__":
    unittest.main()
