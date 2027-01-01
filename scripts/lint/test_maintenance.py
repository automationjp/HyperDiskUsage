"""Offline guards for documented Rust floors and the build-only Snap helper."""
import re
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


class MaintenanceTests(unittest.TestCase):
    def test_documented_floor_matches_manifests(self):
        """The setup guides must state the Rust versions the crates declare."""
        declared = {
            name: tomllib.loads((ROOT / name / 'Cargo.toml').read_text())['package']['rust-version']
            for name in ('hyperdu-core', 'hyperdu', 'hyperdu-gui')
        }
        for guide in ('docs/setup.md', 'docs/en/setup.md', 'docs/zh-CN/setup.md'):
            with self.subTest(guide=guide):
                rows = re.findall(r'^\| `(hyperdu[\w-]*)`[^|]*\| ([\d.]+) \|$',
                                  (ROOT / guide).read_text(encoding='utf-8'), re.M)
                self.assertEqual(dict(rows), declared)

    def test_snap_helper_does_not_publish(self):
        """The Snap build helper must stay a build-only, disposable-runner script."""
        script = (ROOT / 'scripts/package/snap-ci.sh').read_text()
        self.assertIn('snapcraft pack --use-lxd', script)
        self.assertNotRegex(script, r'snapcraft\s+(upload|push|login)\b')
        self.assertIn('github-hosted', script)


if __name__ == '__main__':
    unittest.main()
