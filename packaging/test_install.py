"""Run with python3 -B packaging/test_install.py. All desktop files go in a temporary HOME."""
import fcntl
import hashlib
import io
import json
import os
import subprocess
import sys
import tarfile
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

import install


def make_archive(path, binary, kind=tarfile.REGTYPE):
    with tarfile.open(path, "w:gz") as tar:
        member = tarfile.TarInfo(install.APP)
        member.type = kind
        member.size = len(binary) if kind == tarfile.REGTYPE else 0
        member.linkname = "/etc/passwd" if kind == tarfile.SYMTYPE else ""
        tar.addfile(member, io.BytesIO(binary))
    return "sha256:" + hashlib.sha256(path.read_bytes()).hexdigest()


class DesktopInstallTest(unittest.TestCase):
    def test_install_update_and_failure(self):
        with tempfile.TemporaryDirectory() as temp:
            home = Path(temp)
            data = home / "application data"
            env = {"HOME": temp, "XDG_DATA_HOME": str(data), "XDG_CONFIG_HOME": str(home / ".config")}
            with patch.dict(os.environ, env):
                config = home / ".config" / "user-dirs.dirs"
                config.parent.mkdir()
                config.write_text('XDG_DESKTOP_DIR="$HOME/Bureau partagé"\n')
                root = data / install.APP
                launcher = root / "install.py"
                binary = root / install.APP
                archive = home / install.ASSET
                metadata = home / "latest.json"

                def publish(digest):
                    metadata.write_text(json.dumps({"assets": [{"name": install.ASSET,
                        "digest": digest, "browser_download_url": archive.as_uri()}]}))

                initial = b'#!/bin/sh\nprintf "v1 %s\\n" "$@"\n'
                updated = initial.replace(b"v1", b"v2")
                publish(make_archive(archive, initial))
                # The installed launcher uses this on-disk fixture even in its detached update process.
                installer = home / "install.py"
                installer.write_text(Path(install.__file__).read_text().replace(install.LATEST, metadata.as_uri()))

                def run_installer(check=True):
                    return subprocess.run([sys.executable, installer], check=check,
                                          capture_output=True, text=True, timeout=5)

                run_installer()
                run_installer()
                shortcut = home / "Bureau partagé" / "microphone-share.desktop"
                menu = data / "applications" / shortcut.name
                self.assertEqual(shortcut.read_bytes(), menu.read_bytes())
                self.assertIn(f'Exec="{launcher}" --launch', menu.read_text())
                self.assertTrue(os.access(shortcut, os.X_OK))
                stamp = root / "release.sha256"
                metadata.unlink()
                os.utime(stamp, (1, 1))  # Force an offline update check.
                output = subprocess.check_output([launcher, "--launch", "one argument"], text=True, timeout=5)
                self.assertEqual(output, "v1 one argument\n")

                new_digest = make_archive(archive, updated)
                publish(new_digest)
                with (root / "update.lock").open() as lock:
                    fcntl.flock(lock, fcntl.LOCK_EX)  # Let an outstanding offline check finish.
                    os.utime(stamp, (1, 1))
                subprocess.run([launcher, "--launch", "--help"], check=True, capture_output=True, timeout=5)
                deadline = time.monotonic() + 5
                while time.monotonic() < deadline:
                    try:
                        if stamp.read_text() == new_digest:
                            break
                    except FileNotFoundError:
                        pass
                    time.sleep(0.05)
                self.assertEqual(stamp.read_text(), new_digest)
                self.assertEqual(subprocess.check_output([binary, "--help"]), b"v2 --help\n")
                publish("sha256:" + 64 * "0")
                self.assertIn("SHA-256", run_installer(check=False).stderr)
                publish(make_archive(archive, b"", tarfile.SYMTYPE))
                self.assertIn("regular", run_installer(check=False).stderr)
                publish(make_archive(archive, b"broken binary"))
                self.assertNotEqual(run_installer(check=False).returncode, 0)
                self.assertEqual(binary.read_bytes(), updated)
                self.assertEqual(stamp.read_text(), new_digest)


if __name__ == "__main__":
    unittest.main()
