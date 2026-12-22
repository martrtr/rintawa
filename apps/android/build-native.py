"""Build the Rust Host with the same NDK and minimum API as the Android app."""
import os
from pathlib import Path
import platform
import subprocess
import sys

abi, ndk, output = sys.argv[1:]
target = {"arm64-v8a": "aarch64-linux-android", "x86_64": "x86_64-linux-android"}[abi]
host = {"Linux": "linux", "Darwin": "darwin", "Windows": "windows"}[platform.system()]
tools = Path(ndk) / "toolchains/llvm/prebuilt" / (host + "-x86_64") / "bin"
arch = target.replace("-", "_")
compiler = str(tools / (target + "29-clang"))
env = dict(os.environ)
env.update({
    "CC_" + arch: compiler,
    "CXX_" + arch: compiler + "++",
    "AR_" + arch: str(tools / "llvm-ar"),
    "CARGO_TARGET_" + arch.upper() + "_LINKER": compiler,
    "CARGO_TARGET_" + arch.upper() + "_RUSTFLAGS": "-C link-arg=-Wl,-z,max-page-size=16384",
})
root = Path(__file__).resolve().parents[2]
build = Path(env.get("CARGO_TARGET_DIR", root / "target")).resolve()
subprocess.run(["cargo", "build", "--locked", "--release", "--target", target,
                "--target-dir", build, "-p", "rintawa-android"], env=env, cwd=root, check=True)
lib = "librintawa_android.so"
dest = Path(output) / abi / lib
dest.parent.mkdir(parents=True, exist_ok=True)
subprocess.run([tools / "llvm-strip", "--strip-unneeded", "-o", dest, build / target / "release" / lib], check=True)
