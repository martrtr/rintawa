"""Prepare an offline Inno Setup payload from the tested pair and signed kit."""
import base64
import json
from pathlib import Path
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import zipfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from application_feed import digest, probe, check_ci_build

KIT_PUBLIC = "MCowBQYDK2VwAyEAdVd3R0RZkT/g6we0mbSqZIeY0aymxN9e368sM3RhZow="
KIT_URL = "https://github.com/martrtr/rtwKit/releases/download/recommended-dev"
PLATFORM = "windows-x86_64"


def download(name, dest, limit):
    subprocess.run(["curl.exe", "-q", "-fsSL", "--proto", "=https", "--retry", "3",
                    "--max-filesize", str(limit), "--max-time", "300",
                    "-o", dest, f"{KIT_URL}/{name}"], check=True)
    if not 0 < dest.stat().st_size <= limit:
        raise ValueError("Unexpected download size")


def fetch_kit(work):
    download(f"{PLATFORM}.json", work / "index", 131072)
    envelope = json.loads((work / "index").read_bytes())
    for name in ("manifest", "signature"):
        (work / name).write_bytes(base64.b64decode(envelope[name], validate=True))
    (work / "public.der").write_bytes(base64.b64decode(KIT_PUBLIC))
    subprocess.run(["openssl", "pkeyutl", "-verify", "-rawin", "-pubin", "-keyform", "DER",
                    "-inkey", "public.der", "-sigfile", "signature", "-in", "manifest"],
                   check=True, cwd=work)
    kit = json.loads((work / "manifest").read_bytes())
    if (kit["format"] != 1 or kit["platform"] != PLATFORM or kit["channel"] != "dev"
            or not re.fullmatch("sha256:[a-f0-9]{64}", kit["digest"])
            or not 0 < kit["bytes"] <= 256 * 1024**2):
        raise ValueError("Incompatible recommended kit")
    bundle = work / "kit.zip"
    download(kit["digest"][7:] + ".zip", bundle, kit["bytes"])
    if bundle.stat().st_size != kit["bytes"] or digest(bundle) != kit["digest"]:
        raise ValueError("Invalid kit digest")
    print("Recommended kit", kit["commit"])
    return kit


def prepare_seed(core, work, output, kit):
    def cli(*args):
        return subprocess.check_output([core, "--home", work / "profile", *args],
                                       text=True, encoding="utf-8", timeout=120)

    instances = {}
    preferences = []
    installed = []
    seed = output / "recommended"
    with zipfile.ZipFile(work / "kit.zip") as archive:
        png = archive.read("icon.png")
        # A single 256px PNG entry in the ICO directory.
        header = struct.pack("<HHHBBBBHHII", 0, 1, 1, 0, 0, 0, 0, 1, 32, len(png), 22)
        (output / "rintawa.ico").write_bytes(header + png)
        for package in kit["packages"]:
            name = package["file"]
            if not re.fullmatch(r"[a-zA-Z0-9-]+\.rtw", name):
                raise ValueError("Invalid package name")
            path = work / name
            path.write_bytes(archive.read(name))
            if digest(path) != package["digest"]:
                raise ValueError(f"Invalid package digest for {name}")
            if "id" not in package:  # Templates are installed on demand.
                continue
            installed.append(package["digest"][7:])
            if "runtime" not in package:
                cli("package-install", path)
                continue
            result = dict(line.split(" = ", 1) for line in cli("install", path).splitlines() if " = " in line)
            if result["subject"] != package["id"] or result["digest"] != package["digest"]:
                raise ValueError(f"Unexpected activation for {name}")
            instance = result["instance"]
            instances[name] = instance, result["digest"]
            for component, grants in package["runtime"].items():
                for grant in grants:
                    cli("grant-runtime", instance, component, grant)
            for component, values in package.get("preferences", {}).items():
                for key, value in values.items():
                    preferences.append({"scope-id": "host", "instance-id": instance,
                                        "component-id": component, "key": key, "value": value})

    profile = work / "profile"
    with (profile / "profiles/baseline.toml").open("a", encoding="utf-8") as stream:
        for row in preferences:
            stream.write("\n[[preferences]]\n")
            for key, value in row.items():
                stream.write(f"{key} = {json.dumps(value)}\n")
    name, component = kit["updater"]
    instance, pin = instances[name]
    cli("native", "grant", instance, component, "rintawa.application.replace", "--digest", pin)
    name, component = kit["frontend"]
    instance, pin = instances[name]
    cli("launcher", "approve", instance, component, "--trust-native-code", "--digest", pin)
    cli("launcher", "select", f"{instance}/{component}")

    # Never ship the build machine's Home. Only export the selected immutable
    # artifacts and the CLI-generated settings for this exact desktop.
    files = ["profiles/baseline.toml", "startup.json", "native-trust.json"]
    files.extend(f"artifacts/sha256/{pin}.rtw" for pin in installed)
    for name in files:
        (seed / name).parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(profile / name, seed / name)
    cli("launcher", "select", "terminal")
    (output / "terminal").mkdir()
    shutil.copyfile(profile / "startup.json", output / "terminal/startup.json")


if __name__ == "__main__":
    output = Path(sys.argv[1]).resolve()
    policy = probe(output)
    check_ci_build(policy, PLATFORM)
    with tempfile.TemporaryDirectory() as directory:
        work = Path(directory)
        prepare_seed(output / "rintawa.exe", work, output, fetch_kit(work))
