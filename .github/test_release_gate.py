"""Exercise both release event orders without a checkout, network or credentials."""

import json
import os
import unittest
from unittest.mock import patch

import release_gate as gate

TAG = "refs/tags/v1.2.3"
RUN = dict(path=".github/workflows/ci.yml", event="push", head_branch="main",
           head_sha="abc", conclusion="success")


class ReleaseGate(unittest.TestCase):
    def test_only_verified_main_push_for_exact_commit(self):
        self.assertTrue(gate.verified(RUN, "abc"))
        for change in (dict(event="pull_request"), dict(event="workflow_dispatch"),
                       dict(head_branch="dev"), dict(head_sha="def"), dict(path="other.yml"),
                       dict(conclusion=None), dict(conclusion="failure"), dict(conclusion="cancelled")):
            with self.subTest(change=change):
                self.assertFalse(gate.verified(RUN | change, "abc"))

    def test_peel_annotated_tags(self):
        self.assertIsNone(gate.tag_commit("", TAG))
        self.assertEqual(gate.tag_commit(f"abc\t{TAG}\n", TAG), "abc")
        self.assertEqual(gate.tag_commit(f"obj\t{TAG}\nabc\t{TAG}^{{}}\n", TAG), "abc")

    @patch.dict(os.environ, GITHUB_EVENT_NAME="push", GITHUB_REF=TAG, GITHUB_REPOSITORY="owner/repo")
    @patch("release_gate.tag_matches", return_value=True)
    @patch("subprocess.check_output")
    def test_tag_arrives(self, api, matches):
        for runs, expected in [([], False), ([RUN | dict(conclusion=None)], False), ([RUN], True)]:
            api.return_value = json.dumps(dict(workflow_runs=runs))
            self.assertEqual(gate.ready(TAG, "abc"), expected)
        with self.assertRaises(SystemExit):
            gate.ready("refs/tags/v1.2.4", "abc")
        matches.return_value = False
        with self.assertRaises(SystemExit):
            gate.ready(TAG, "abc")

    @patch.dict(os.environ, GITHUB_EVENT_NAME="workflow_run", GITHUB_EVENT_PATH="event.json")
    @patch("pathlib.Path.read_text", return_value=json.dumps(dict(workflow_run=RUN)))
    @patch("release_gate.tag_matches", side_effect=[False, True])
    def test_main_finishes(self, matches, event):
        self.assertFalse(gate.ready(TAG, "abc"))
        self.assertTrue(gate.ready(TAG, "abc"))
        self.assertFalse(gate.ready(TAG, "other"))


if __name__ == "__main__":
    unittest.main()
