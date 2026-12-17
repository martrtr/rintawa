"""Exercise the built setup only on a disposable Windows Actions runner."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time
import winreg

if os.environ.get("GITHUB_ACTIONS") != "true" or os.environ.get("RINTAWA_TEST_RUNNER") != "github-hosted":
    raise SystemExit("A disposable GitHub-hosted runner is required")

SETUP = Path("dist/RintawaSetup.exe").resolve()
SILENT = ["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"]
MENU = Path(os.environ["APPDATA"]) / "Microsoft/Windows/Start Menu/Programs/Rintawa.lnk"


def user_path():
    with winreg.OpenKey(winreg.HKEY_CURRENT_USER, "Environment") as key:
        try:
            return winreg.QueryValueEx(key, "Path")[0]
        except FileNotFoundError:
            return ""


def exercise(root):
    app = root / "Programs with spaces" / "Rintawa"
    profile = root / "Home with spaces"
    os.environ["RINTAWA_HOME"] = str(profile)
    core = app / "rintawa.exe"
    launcher = app / "rintawa-launcher.exe"
    prior = user_path()

    def cli(*args):
        return subprocess.check_output([core, *args], text=True, timeout=120)

    def install(*args, success=True):
        result = subprocess.run([SETUP, *SILENT, f"/DIR={app}", *args, f"/LOG={root / 'setup.log'}"], timeout=120)
        if (result.returncode == 0) != success:
            log = (root / "setup.log").read_text(encoding="utf-8-sig", errors="replace")
            print(ascii(log[-3000:]))
            raise RuntimeError(f"Unexpected setup status {result.returncode}")

    def remove():
        subprocess.run([app / "unins000.exe", *SILENT], check=True, timeout=120)
        # Inno's original process exits before its temporary copy removes the
        # uninstaller and releases the two installation locks.
        for _ in range(100):
            if not any(app.glob("*")):
                break
            time.sleep(0.1)
        else:
            raise RuntimeError(f"Uninstall left files behind: {list(app.glob('*'))}")
        assert not MENU.exists()
        assert str(app) not in user_path().split(";")
        assert prior.rstrip(";") == user_path().rstrip(";")

    app.mkdir(parents=True)
    (app / "foreign").touch()
    install(success=False)
    assert not core.exists() and not profile.exists()
    (app / "foreign").unlink()
    install("/LANG=ru", "/MERGETASKS=addpath,desktopicon")
    assert str(app) in user_path().split(";") and MENU.exists()
    policy = json.loads(cli("--build-info"))[1]
    assert policy["identity"]["commit"] == os.environ["GITHUB_SHA"]
    assert json.loads(subprocess.check_output([launcher, "--build-info"]))[1] == policy
    selection = json.loads(cli("launcher", "list"))
    assert selection["selected"] in selection["approved"] and not selection["stale"]
    assert json.loads(cli("native", "list"))["current"]
    template = cli("template-list")
    assert "Text Roleplay" in template
    cli("world-create", "--template", template.split()[0], "--approve-runtime-permissions")
    orphan = profile / "world-staging/world-interrupted"
    orphan.mkdir()
    (orphan / "partial").touch()
    cli("run", "--once")
    assert not orphan.exists()
    print("Verified signed pair, desktop permissions and World creation")

    process = subprocess.Popen([launcher])
    try:
        for _ in range(60):
            assert process.poll() is None
            if list(profile.glob("frontend-*/browser.exe")):
                break
            time.sleep(1)
        else:
            raise RuntimeError("Native browser was not launched")
        install(success=False)
        assert process.poll() is None
    finally:
        if process.poll() is None:
            subprocess.run(["taskkill", "/PID", str(process.pid), "/T", "/F"], check=True)
            process.wait(timeout=20)

    cli("launcher", "select", "terminal")
    baseline = profile / "profiles/baseline.toml"
    saved = baseline.read_bytes()
    install("/LANG=en")
    assert json.loads(cli("launcher", "list"))["selected"] == "terminal"
    assert user_path().split(";").count(str(app)) == 1
    remove()
    assert saved == baseline.read_bytes()
    print("Verified busy refusal, reinstall, PATH and Home preservation")

    os.environ["RINTAWA_HOME"] = str(root / "Bare")
    install("/MERGETASKS=!recommended,!addpath,!desktopicon")
    assert not cli("template-list").strip()
    assert json.loads(cli("launcher", "list"))["selected"] == "terminal"
    assert str(app) not in user_path().split(";")
    remove()
    print("Verified CLI-only setup")


with tempfile.TemporaryDirectory() as temp:
    exercise(Path(temp))
