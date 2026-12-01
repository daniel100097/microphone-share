#!/usr/bin/env python3
"""Install Microphone Share for the current desktop user."""
import fcntl
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
from pathlib import Path
from urllib.request import Request, urlopen

APP = "microphone-share"
ASSET = APP + "-linux-x86_64.tar.gz"
LATEST = "https://api.github.com/repos/daniel100097/microphone-share/releases/latest"


def xdg_dir(variable, fallback):
    path = Path(os.environ.get(variable, ""))
    return path if path.is_absolute() else Path.home() / fallback


def replace_file(path, data, mode):
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=path.parent) as temp:
        staged = Path(temp) / "new"
        staged.write_bytes(data)
        staged.chmod(mode)
        staged.replace(path)


def refresh(root, background=False):
    """Serialize checks. Publish the tested binary with a same-filesystem rename."""
    with (root / "update.lock").open("a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | (fcntl.LOCK_NB if background else 0))
        except BlockingIOError:
            return

        stamp = root / "release.sha256"
        binary = root / APP
        if background and binary.exists() and stamp.exists():
            if 0 <= time.time() - stamp.stat().st_mtime < 86400:
                return
            stamp.touch()  # Throttle offline and failed background checks as well.

        request = Request(LATEST, headers={"User-Agent": APP, "Accept": "application/vnd.github+json"})
        with urlopen(request, timeout=30) as response:
            release = json.load(response)
        asset = next((a for a in release["assets"] if a["name"] == ASSET), None)
        if not asset or not re.fullmatch(r"sha256:[0-9a-f]{64}", asset.get("digest") or ""):
            raise ValueError(f"GitHub has no verified {ASSET} download for this release")
        digest = asset["digest"]
        if binary.is_file() and stamp.exists() and stamp.read_text() == digest:
            stamp.touch()
            return

        with tempfile.TemporaryDirectory(dir=root) as temp:
            archive = Path(temp) / "download"
            check = hashlib.sha256()
            with urlopen(asset["browser_download_url"], timeout=30) as response, archive.open("wb") as file:
                while chunk := response.read(1024 * 1024):
                    check.update(chunk)
                    file.write(chunk)
            if "sha256:" + check.hexdigest() != digest:
                raise ValueError("The release download failed its SHA-256 check")
            staged = Path(temp) / APP
            with tarfile.open(archive, "r:gz") as tar:
                member = tar.getmember(APP)
                if not member.isfile():
                    raise ValueError("The release archive has no regular application binary")
                with tar.extractfile(member) as source, staged.open("wb") as output:
                    shutil.copyfileobj(source, output)
            staged.chmod(0o755)
            subprocess.run([staged, "--help"], check=True, stdout=subprocess.DEVNULL, timeout=20)
            # If interrupted between writes, the next check downloads and verifies again.
            stamp.unlink(missing_ok=True)
            staged.replace(binary)
            replace_file(stamp, digest.encode(), 0o644)


def desktop_directory():
    # xdg-user-dir knows the user's localized or relocated Desktop directory.
    if shutil.which("xdg-user-dir"):
        result = subprocess.run(["xdg-user-dir", "DESKTOP"], capture_output=True, text=True)
        path = Path(result.stdout.rstrip("\n"))
        if result.returncode == 0 and path.is_absolute():
            return path

    config = xdg_dir("XDG_CONFIG_HOME", ".config") / "user-dirs.dirs"
    if config.is_file():
        for line in config.read_text().splitlines():
            match = re.fullmatch(r'\s*XDG_DESKTOP_DIR="(.*)"\s*', line)
            if match:
                value = match[1]
                if value == "$HOME":
                    return Path.home()  # XDG uses the home directory to mean disabled.
                if value.startswith("$HOME/"):
                    value = str(Path.home()) + value[5:]
                return Path(re.sub(r'\\(["`$\\])', r"\1", value))
    return Path.home() / "Desktop"


def desktop_exec(path):
    # Exec has two escaping layers (desktop-entry strings and command arguments).
    arg = re.sub(r'(["`$\\])', r'\\\1', str(path).replace("%", "%%"))
    return '"' + arg.replace("\\", "\\\\").replace("\n", r"\n").replace("\r", r"\r") + '"'


def install():
    if sys.platform != "linux" or platform.machine() not in ("x86_64", "amd64"):
        raise ValueError("The published binary requires x86-64 Linux")
    data = xdg_dir("XDG_DATA_HOME", ".local/share")
    root = data / APP
    root.mkdir(parents=True, exist_ok=True)
    refresh(root)
    launcher = root / "install.py"
    replace_file(launcher, Path(__file__).read_bytes(), 0o755)
    entry = (
        "[Desktop Entry]\nType=Application\nName=Microphone Share\n"
        "Comment=Share audio with another computer\nIcon=audio-input-microphone\n"
        f"Exec={desktop_exec(launcher)} --launch\nTerminal=false\n"
        "Categories=AudioVideo;Audio;Network;\nStartupWMClass=microphone-share\n"
    ).encode()
    menu = data / "applications" / (APP + ".desktop")
    replace_file(menu, entry, 0o644)
    print(f"Installed application launcher: {menu}")
    desktop = desktop_directory()
    if desktop.is_absolute() and desktop != Path.home():
        shortcut = desktop / menu.name
        replace_file(shortcut, entry, 0o755)
        if shutil.which("gio"):
            subprocess.run(["gio", "set", str(shortcut), "metadata::trusted", "true"],
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        print(f"Installed desktop shortcut: {shortcut}")


def main(args):
    if not args:
        install()
    elif args == ["--check"]:
        refresh(Path(__file__).resolve().parent, background=True)
    elif args[0] == "--launch":
        helper = Path(__file__).resolve()
        try:
            subprocess.Popen([sys.executable, helper, "--check"], cwd="/", start_new_session=True,
                             stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        except OSError:
            pass  # The installed app also works when the updater cannot start.
        binary = str(helper.with_name(APP))
        os.execv(binary, [binary, *args[1:]])
    else:
        sys.exit("Usage: python3 install.py")


if __name__ == "__main__":
    try:
        main(sys.argv[1:])
    except (OSError, ValueError, KeyError, tarfile.TarError, subprocess.SubprocessError) as error:
        sys.exit(f"Microphone Share installer: {error}")
