"""Package a trusted native Rintawa build for a static HTTP Range server."""
import argparse
import hashlib
import json
import os
import shutil
import re
from pathlib import Path
import subprocess
import tempfile
import zipfile


def digest(path):
    with path.open("rb") as binary:
        return "sha256:" + hashlib.file_digest(binary, "sha256").hexdigest()


def package(path, identity, core, launcher, key):
    sizes = [binary.stat().st_size for binary in (core, launcher)]
    if not all(sizes) or sum(sizes) > 512 * 1024 * 1024:
        raise ValueError("Expected two nonempty binaries totaling at most 512 MiB")
    metadata = json.dumps(dict(identity=identity, core=digest(core), launcher=digest(launcher))).encode()
    with tempfile.TemporaryDirectory() as directory:
        message = Path(directory) / "message"
        message.write_bytes(b"rintawa.application@1\n" + metadata)
        signature = subprocess.check_output(["openssl", "pkeyutl", "-sign", "-rawin", "-inkey", key, "-in", message])
    if len(signature) != 64:
        raise ValueError("Expected an Ed25519 signature")
    suffix = ".exe" if identity["platform"].startswith("windows-") else ""
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED, compresslevel=5) as archive:
        archive.writestr("rtw.toml", 'format=1\ncontent="rintawa.application@1"\nentry="release.json"')
        archive.writestr("release.json", metadata)
        archive.writestr("signature.ed25519", signature)
        archive.write(core, "bin/rintawa" + suffix)
        archive.write(launcher, "bin/rintawa-launcher" + suffix)


def binaries_for(directory, platform):
    suffix = ".exe" if platform.startswith("windows-") else ""
    return [directory / (name + suffix) for name in ("rintawa", "rintawa-launcher")]


def probe(binaries):
    # Only the native builder runs the executables. The signing job consumes data.
    platform = "windows-" if os.name == "nt" else ""
    policy = None
    for path in binaries_for(binaries, platform):
        role, actual = json.loads(subprocess.check_output([path.resolve(), "--build-info"], timeout=10))
        if role != path.stem or not actual or (policy and policy != actual):
            raise ValueError(f"Wrong executable, disabled updates or mismatched build for {path}")
        policy = actual
    return policy


def check_ci_build(policy, platform):
    identity = policy["identity"]
    if (identity["commit"] != os.environ["GITHUB_SHA"]
            or identity["channel"] != os.environ["GITHUB_REF_NAME"]
            or identity["platform"] != platform
            or identity["build"] != int(os.environ["GITHUB_RUN_NUMBER"])
            or bytes(policy["key"]).hex() != os.environ["RINTAWA_UPDATE_KEY"]):
        raise ValueError("Unexpected update policy or build identity")


def build_feed(repo, binaries, key, output, *, policy=None):
    public = subprocess.check_output(["openssl", "pkey", "-in", key, "-pubout", "-outform", "DER"])[-32:]
    policy = policy or probe(binaries)
    if bytes(policy["key"]) != public:
        raise ValueError("Wrong signing key")
    identity = policy["identity"]
    if not re.fullmatch(r"[a-f0-9]{40}", identity["commit"]) or not re.fullmatch(r"[a-z0-9_-]+", identity["platform"]):
        raise ValueError("Invalid commit or platform")
    if identity["channel"] not in ("main", "dev"):
        raise ValueError("Expected a main or dev build")
    paths = binaries_for(binaries, identity["platform"])
    if subprocess.check_output(["git", "-C", repo, "rev-parse", "--is-shallow-repository"]).strip() != b"false":
        raise ValueError("A full checkout is required for commit counts")
    log = subprocess.check_output(["git", "-C", repo, "log", "--first-parent", "-256",
                                   "--format=%H %cs %P%x00%s", identity["commit"], "--"])
    history = []
    behind = 0
    for line in log.decode(errors="replace").rstrip("\n").split("\n"):
        fields, subject = line.split("\0", 1)
        commit, date, *parents = fields.split()
        history.append(dict(commit=commit, date=date, subject=subject[:240], behind=behind))
        # An integration commit can add an entire branch, not just one change.
        behind += 1 if len(parents) < 2 else int(subprocess.check_output(
            ["git", "-C", repo, "rev-list", "--count", f"{parents[0]}..{commit}"]))
    if not history or history[0]["commit"] != identity["commit"]:
        raise ValueError("Build commit missing from repository")
    index = output / identity["channel"] / (identity["platform"] + ".json")
    index.parent.mkdir(parents=True, exist_ok=True)
    archives = output / "archives"
    archives.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output) as directory:
        # Publish the archive before replacing the channel pointer.
        path = Path(directory) / "application.rtw"
        package(path, identity, *paths, key)
        checksum = digest(path)
        feed = dict(identity=identity, bytes=path.stat().st_size, digest=checksum, history=history)
        manifest = Path(directory) / "index.json"
        while len(data := json.dumps(feed, ensure_ascii=False).encode()) > 128 * 1024:
            history.pop()
        manifest.write_bytes(data)
        path.replace(archives / (checksum[7:] + ".rtw"))
        manifest.replace(index)
    return index


def stage(platform, binaries, output):
    policy = probe(binaries)
    check_ci_build(policy, platform)
    output.mkdir()
    for path in binaries_for(binaries, platform):
        shutil.copyfile(path, output / path.name)
    (output / "policy.json").write_text(json.dumps(policy))


def sign(inputs, output, key):
    for platform in ("linux-x86_64", "windows-x86_64"):
        directory = inputs / platform
        policy = json.loads((directory / "policy.json").read_bytes())
        check_ci_build(policy, platform)
        index = build_feed(Path("."), directory, key, output, policy=policy)
        print(index)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(required=True)
    local = commands.add_parser("build")
    local.set_defaults(run=build_feed)
    for name in ("repo", "binaries", "key", "output"):
        local.add_argument("--" + name, type=Path, required=True)
    native = commands.add_parser("stage")
    native.set_defaults(run=stage)
    native.add_argument("platform")
    native.add_argument("binaries", type=Path)
    native.add_argument("output", type=Path)
    signing = commands.add_parser("sign")
    signing.set_defaults(run=sign)
    signing.add_argument("inputs", type=Path)
    signing.add_argument("output", type=Path)
    signing.add_argument("key", type=Path)
    args = vars(parser.parse_args())
    args.pop("run")(**args)
