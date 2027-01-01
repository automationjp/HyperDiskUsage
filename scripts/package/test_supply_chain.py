"""Focused offline regression checks for release trust boundaries."""

import hashlib
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
REV = "5f36fca6f955c727e4ffa2dbd7d4784568f2690c"
# Windows resolves a bare "bash" to System32 (WSL) before PATH, where these
# scripts do not exist; every expected failure would then pass without running.
BASH = shutil.which("bash") or "bash"


def shell_path(path, flag="-u"):
    """Spell a path as Git Bash does; flag "-w" converts back. Identity on Unix."""
    if os.name != "nt":
        return str(path)
    return subprocess.run(
        ["cygpath", flag, str(path)], capture_output=True, text=True, check=True
    ).stdout.strip()


class SupplyChainTests(unittest.TestCase):
    def test_appimage_invalid_tools_stop_before_build(self):
        with tempfile.TemporaryDirectory() as td:
            base = Path(td)
            cargo = base / "cargo"
            cargo.write_text('#!/bin/sh\ntouch "$MARKER"\n')
            cargo.chmod(0o700)
            env = dict(
                os.environ,
                PATH=f"{td}:/usr/bin:/bin",
                MARKER=str(base / "built"),
                LINUXDEPLOY="",
                APPIMAGETOOL="",
                LINUXDEPLOY_SHA256="",
                APPIMAGETOOL_SHA256="",
            )
            result = subprocess.run(
                [BASH, str(ROOT / "scripts/package/appimage.sh")],
                env=env,
                capture_output=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(b"explicit absolute regular local files", result.stderr)
            self.assertFalse((base / "built").exists())

    def test_no_mutable_downloads(self):
        for name in ("release.sh", "appimage.sh", "verified-appimage-tools.sh"):
            with self.subTest(script=name):
                source = (ROOT / "scripts/package" / name).read_text()
                # Guard both entry points and staging: alternate download tools
                # or mutable release URLs must not silently restore network fetches.
                self.assertNotRegex(
                    source, r"\b(?:curl|wget)\b|\bgh\s+release\s+download\b"
                )
                self.assertNotRegex(
                    source, r"/(?:download/continuous|releases/latest)(?:/|\b)"
                )
        self.assertIn(
            "verified-appimage-tools.sh",
            (ROOT / "scripts/package/appimage.sh").read_text(),
        )

    def test_tools_fail_closed_and_stage_only_verified_bytes(self):
        helper = ROOT / "scripts/package/verified-appimage-tools.sh"
        with tempfile.TemporaryDirectory() as td:
            base = Path(td)
            tool = base / "reviewed tool"
            tool.write_text('#!/bin/sh\necho NEVER_EXECUTE > "$MARKER"\n')
            digest = hashlib.sha256(tool.read_bytes()).hexdigest()
            env = dict(
                os.environ, TMPDIR=shell_path(td), MARKER=str(base / "executed")
            )
            source = shell_path(tool)
            for hashes in [("", digest), ("0" * 64, digest), (digest, "0" * 64)]:
                result = subprocess.run(
                    [BASH, str(helper), source, hashes[0], source, hashes[1]],
                    env=env,
                    capture_output=True,
                    text=True,
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("SHA256", result.stderr)
                self.assertFalse(list(base.glob("hyperdu-appimage.*")))
                self.assertEqual(tool.stat().st_mode & 0o111, 0)
            # A preinstalled executable is subject to the same check and is
            # never overwritten or chmodded, even when its digest is wrong.
            tool.chmod(0o700)
            # Windows cannot store 0o700, so compare with what the OS recorded.
            mode = tool.stat().st_mode
            before = tool.read_bytes()
            rejected = subprocess.run(
                [BASH, str(helper), source, "0" * 64, source, digest],
                env=env,
                capture_output=True,
            )
            self.assertNotEqual(rejected.returncode, 0)
            self.assertEqual(tool.read_bytes(), before)
            self.assertEqual(tool.stat().st_mode, mode)
            self.assertFalse(list(base.glob("hyperdu-appimage.*")))
            result = subprocess.run(
                [BASH, str(helper), source, digest, source, digest],
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            staged = Path(shell_path(result.stdout.strip(), "-w"))
            try:
                for name in ("linuxdeploy", "appimagetool"):
                    self.assertEqual((staged / name).read_bytes(), tool.read_bytes())
                    self.assertEqual(
                        subprocess.run(
                            [BASH, "-c", 'test -x "$1"', "-", shell_path(staged / name)]
                        ).returncode,
                        0,
                    )
                self.assertFalse((base / "executed").exists())
            finally:
                shutil.rmtree(staged)

    def test_plugin_remote_rev_and_local_path(self):
        source = ROOT / "plugin/skills/disk-space-triage/scripts"
        self.assertIn("--rev $SourceRev", (source / "setup-hyperdu.ps1").read_text())
        self.assertIn(REV, (source / "setup-hyperdu.ps1").read_text())
        for local in (False, True):
            with tempfile.TemporaryDirectory() as td:
                base = Path(td)
                scripts = base / "plugin/skills/disk-space-triage/scripts"
                scripts.mkdir(parents=True)
                shutil.copy(source / "setup-hyperdu.sh", scripts)
                if local:
                    (base / "hyperdu").mkdir()
                    (base / "hyperdu/Cargo.toml").touch()
                bins = base / "bin"
                bins.mkdir()
                cargo = bins / "cargo"
                cargo.write_text(
                    '#!/bin/sh\nprintf "%s\\n" "$@" > "$ARGS"\ntouch "$INSTALLED"\n'
                )
                hyperdu = bins / "hyperdu"
                hyperdu.write_text(
                    '#!/bin/sh\n[ -f "$INSTALLED" ] || exit 1\necho "Usage: hyperdu mcp"\n'
                )
                cargo.chmod(0o700)
                hyperdu.chmod(0o700)
                env = dict(
                    os.environ,
                    PATH=f"{bins}:/usr/bin:/bin",
                    ARGS=str(base / "args"),
                    INSTALLED=str(base / "installed"),
                    # The script prepends this; keep a real hyperdu out of the test.
                    CARGO_HOME=shell_path(base / "cargo-home"),
                )
                result = subprocess.run(
                    ["sh", str(scripts / "setup-hyperdu.sh")],
                    env=env,
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                args = (base / "args").read_text().splitlines()
                self.assertEqual(args[:3], ["install", "--locked", "--force"])
                if local:
                    self.assertEqual(args[3:], ["--path", shell_path(base / "hyperdu")])
                else:
                    self.assertEqual(
                        args[3:],
                        [
                            "--git",
                            "https://github.com/automationjp/HyperDiskUsage",
                            "--rev",
                            REV,
                            "hyperdu",
                        ],
                    )


if __name__ == "__main__":
    unittest.main()
