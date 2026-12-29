"""Local checks only. Never sends a webhook or publishes a release."""

import json
import os
from pathlib import Path
import re
import unittest
from unittest.mock import patch

from announce import message
from release_info import notes, version


class ReleaseTests(unittest.TestCase):
    def test_fork_and_standard_tags(self):
        manifest = '[workspace.package]\nversion = "1.2.3"\n'
        changes = "# Changes\n\n## 1.2.3\n\n### Fixed\n\n- A fix\n\n## 1.2.2\n- Older\n"
        for tag in ("fork-v1.2.3", "v1.2.3"):
            with self.subTest(tag=tag), patch.dict(os.environ, {"GITHUB_REPOSITORY": "another/example"}):
                body = notes(tag, manifest, changes)
                self.assertEqual(body, "### Fixed\n\n- A fix\n")
                data = json.dumps(message(tag, body))
                self.assertIn("Smooth 1.2.3", data)
                self.assertEqual(data.count(f"https://github.com/another/example/releases/tag/{tag}"), 2)
                self.assertIn(f"https://raw.githubusercontent.com/another/example/{tag}/", data)
                self.assertNotIn("fursonek/smooth", data)
        with self.assertRaises(ValueError):
            notes("fork-v1.2.4", manifest, changes)
        with self.assertRaises(ValueError):
            notes("fork-v1.2.3", manifest, "## 1.2.3\n\n## 1.2.2\nOld notes")

    def test_unexpected_tag_or_repository(self):
        for tag in ("1.2.3", "fork-v01.2.3", "v1.2.3-rc1", "v1.2.3/extra", "fork-vv1.2.3", "v1.2.3\n"):
            with self.subTest(tag=tag), self.assertRaises(ValueError):
                version(tag)
        with patch.dict(os.environ, {"GITHUB_REPOSITORY": "../other"}), self.assertRaises(ValueError):
            message("v1.2.3", "changes")

    def test_workflows_use_fixed_revisions_and_stop_at_draft(self):
        workflows = Path(__file__).parent / "workflows"
        for path in workflows.glob("*.yml"):
            for action in re.findall(r"uses:\s*(\S+)", path.read_text("utf-8")):
                self.assertRegex(action, r"^actions/[a-z-]+@[0-9a-f]{40}$")
        release = (workflows / "release.yml").read_text("utf-8")
        self.assertIn('"fork-v*"', release)
        self.assertIn('gh release create', release)
        self.assertIn('--draft', release)
        self.assertNotIn('DISCORD_WEBHOOK', release)


if __name__ == "__main__":
    unittest.main()
