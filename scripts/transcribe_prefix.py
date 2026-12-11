#!/usr/bin/env python3
"""Prebuilt transcribe.cpp install prefixes for `TRANSCRIBE_DIR`.

transcribe-cpp-sys builds transcribe.cpp + ggml from source with CMake unless
TRANSCRIBE_DIR points at an install prefix (include/, lib/transcribe-link.json,
bin/ for shared builds). This script produces, pins and fetches such prefixes.
See docs/superpowers/plans/2026-12-10-transcribe-prebuilt.md.

  harvest  (CI) build medict-core in release, copy transcribe-cpp-sys's install
           tree out of its OUT_DIR and pack it with a prefix.json.
  lock     (CI) write transcribe-prefix.lock from harvested archives.
  fetch    (dev/CI) download the pinned prefix for this machine, verify it and
           print the TRANSCRIBE_DIR to export.

Postures: "cpu" = what `--no-default-features` links (static, CPU backend);
"gpu" = what the default `gpu` feature links (Windows/Linux: shared library
with dynamic backends incl. Vulkan; macOS arm64: static with Metal).

Standard library only (Python 3.11+ for tomllib).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LOCK = ROOT / "transcribe-prefix.lock"
CACHE = ROOT / ".transcribe"
SYS_PKG = "transcribe-cpp-sys"
POSTURES = ("cpu", "gpu")
# The static cpu posture has a single CPU backend, and on Windows/Linux the sys
# crate leaves GGML_NATIVE on: a harvested prefix would be tuned to the CI
# runner (AVX-512 on some) and SIGILL elsewhere. Pin x86-64-v3 instead (every
# x86 CPU since Haswell / Zen 1). The gpu posture picks the ISA at runtime, and
# macOS is already pinned by the sys crate.
X86_CPU_FLOOR = [
    "-DTRANSCRIBE_X86_CONSERVATIVE=ON",
    "-DGGML_NATIVE=OFF",
    "-DGGML_SSE42=ON",
    "-DGGML_AVX=ON",
    "-DGGML_AVX2=ON",
    "-DGGML_FMA=ON",
    "-DGGML_F16C=ON",
    "-DGGML_BMI2=ON",
]
# Directories of the sys crate's OUT_DIR that make up the install prefix
# (OUT_DIR also holds the CMake build tree, which is not shipped).
PREFIX_DIRS = ("include", "lib", "lib64", "bin", "share")


def die(msg: str) -> None:
    print(f"error: {msg}", file=sys.stderr)
    sys.exit(1)


def sha256(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def host_target() -> str:
    out = subprocess.run(["rustc", "-vV"], check=True, capture_output=True, text=True).stdout
    for line in out.splitlines():
        if line.startswith("host: "):
            return line.split(": ", 1)[1].strip()
    die("could not read the host target from `rustc -vV`")
    return ""


def sys_version_from_cargo_lock() -> str:
    lock = tomllib.loads((ROOT / "Cargo.lock").read_text(encoding="utf-8"))
    versions = {p["version"] for p in lock.get("package", []) if p["name"] == SYS_PKG}
    if len(versions) != 1:
        die(f"expected exactly one {SYS_PKG} in Cargo.lock, found {sorted(versions) or 'none'}")
    return versions.pop()


def archive_name(version: str, target: str, posture: str) -> str:
    return f"transcribe-prefix-{version}-{target}-{posture}.tar.gz"


# --- harvest -------------------------------------------------------------------


def is_sys_package(package_id: str) -> bool:
    """Matches both Cargo package-id formats: `<source>#name@ver` and `name ver (<source>)`."""
    return f"#{SYS_PKG}@" in package_id or package_id.startswith(f"{SYS_PKG} ")


def cpu_floor(posture: str, target: str) -> list[str]:
    """CMake flags that make the posture portable across CPUs of the target."""
    return X86_CPU_FLOOR if posture == "cpu" and target.startswith("x86_64-") and "apple" not in target else []


def cargo_sys_out_dir(posture: str, cmake_args: list[str]) -> Path:
    """Builds medict-core for `posture` and returns transcribe-cpp-sys's OUT_DIR."""
    for var in ("TRANSCRIBE_DIR", "TRANSCRIBE_CMAKE_ARGS", "CMAKE_ARGS"):
        if os.environ.get(var):
            die(f"unset {var}: harvest decides how transcribe.cpp is built")
    env = dict(os.environ, TRANSCRIBE_CMAKE_ARGS=" ".join(cmake_args)) if cmake_args else None
    cmd = ["cargo", "build", "--release", "--locked", "-p", "medict-core", "--message-format=json-render-diagnostics"]
    cmd += ["--features", "gpu"] if posture == "gpu" else ["--no-default-features"]
    print("+", " ".join(cmd), file=sys.stderr)
    if cmake_args:
        print("+ TRANSCRIBE_CMAKE_ARGS=" + " ".join(cmake_args), file=sys.stderr)
    proc = subprocess.Popen(cmd, cwd=ROOT, env=env, stdout=subprocess.PIPE, text=True, encoding="utf-8")
    out_dir = None
    assert proc.stdout is not None
    for line in proc.stdout:
        if not line.startswith("{"):
            continue
        msg = json.loads(line)
        if msg.get("reason") == "build-script-executed" and is_sys_package(msg.get("package_id", "")):
            out_dir = Path(msg["out_dir"])
    if proc.wait() != 0:
        die("cargo build failed")
    if out_dir is None:
        die(f"cargo did not report a build-script run for {SYS_PKG}")
    return out_dir


def toolchain_info() -> dict:
    info = {"rustc": subprocess.run(["rustc", "-V"], capture_output=True, text=True).stdout.strip()}
    cmake = shutil.which("cmake")
    if cmake:
        info["cmake"] = subprocess.run([cmake, "--version"], capture_output=True, text=True).stdout.splitlines()[0]
    for var in ("VCToolsVersion", "VisualStudioVersion", "VULKAN_SDK"):
        if os.environ.get(var):
            info[var] = os.environ[var]
    if sys.platform == "linux":
        info["glibc"] = platform.libc_ver()[1]
    if sys.platform == "darwin":
        info["macos"] = platform.mac_ver()[0]
    return info


def cmd_harvest(args: argparse.Namespace) -> None:
    target = host_target()
    version = sys_version_from_cargo_lock()
    cmake_args = cpu_floor(args.posture, target)
    out_dir = cargo_sys_out_dir(args.posture, cmake_args)
    manifest_path = next((out_dir / d / "transcribe-link.json" for d in ("lib", "lib64")
                          if (out_dir / d / "transcribe-link.json").is_file()), None)
    if manifest_path is None:
        die(f"no lib/transcribe-link.json under {out_dir}")
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    if manifest.get("version") != version:
        die(f"link manifest version {manifest.get('version')} != Cargo.lock {SYS_PKG} {version}")
    abihash = (out_dir / "include" / "transcribe.abihash").read_text(encoding="utf-8").strip()

    meta = {
        "sys_version": version,
        "target": target,
        "posture": args.posture,
        "abihash": abihash,
        "shared": manifest.get("shared"),
        "backend_dl": manifest.get("backend_dl"),
        "backends": manifest.get("backends"),
        "cmake_args": cmake_args,
        "toolchain": toolchain_info(),
        "source": {
            "repository": os.environ.get("GITHUB_REPOSITORY"),
            "commit": os.environ.get("GITHUB_SHA"),
            "run": os.environ.get("GITHUB_RUN_ID"),
        },
    }

    args.out.mkdir(parents=True, exist_ok=True)
    name = archive_name(version, target, args.posture)
    dest = args.out / name
    top = name.removesuffix(".tar.gz")
    with tempfile.TemporaryDirectory() as tmp:
        staging = Path(tmp) / top
        staging.mkdir()
        for d in PREFIX_DIRS:
            if (out_dir / d).is_dir():
                shutil.copytree(out_dir / d, staging / d)
        (staging / "prefix.json").write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8")
        with tarfile.open(dest, "w:gz") as tar:
            tar.add(staging, arcname=top)
    digest = sha256(dest)
    (args.out / f"{name}.sha256").write_text(f"{digest}  {name}\n", encoding="utf-8")
    print(json.dumps({"archive": str(dest), "sha256": digest, **meta}, indent=2))


# --- lock ----------------------------------------------------------------------


def read_prefix_json(archive: Path) -> dict:
    with tarfile.open(archive, "r:gz") as tar:
        member = next((m for m in tar.getmembers() if m.name.count("/") == 1 and m.name.endswith("/prefix.json")), None)
        if member is None:
            die(f"{archive.name}: no prefix.json")
        f = tar.extractfile(member)
        assert f is not None
        return json.load(f)


def cmd_lock(args: argparse.Namespace) -> None:
    archives = sorted(args.dir.glob("transcribe-prefix-*.tar.gz"))
    if not archives:
        die(f"no transcribe-prefix-*.tar.gz in {args.dir}")
    metas = [(a, read_prefix_json(a)) for a in archives]
    versions = {m["sys_version"] for _, m in metas}
    abihashes = {m["abihash"] for _, m in metas}
    if len(versions) != 1 or len(abihashes) != 1:
        die(f"archives disagree: versions {versions}, abihashes {abihashes}")
    lines = [
        "# Pinned prebuilt transcribe.cpp prefixes for TRANSCRIBE_DIR.",
        "# Generated by `scripts/transcribe_prefix.py lock`; do not edit by hand.",
        "# Fetch one with `python scripts/transcribe_prefix.py fetch --posture cpu|gpu`.",
        f'tag = "{args.tag}"',
        f'sys_version = "{versions.pop()}"',
        f'abihash = "{abihashes.pop()}"',
    ]
    for archive, meta in metas:
        lines += [
            "",
            "[[artifact]]",
            f'target = "{meta["target"]}"',
            f'posture = "{meta["posture"]}"',
            f'url = "{args.base_url.rstrip("/")}/{archive.name}"',
            f'sha256 = "{sha256(archive)}"',
        ]
    args.output.write_text("\n".join(lines) + "\n", encoding="utf-8")
    print(f"wrote {args.output} ({len(metas)} artifacts)")


# --- fetch ---------------------------------------------------------------------


def safe_extract(archive: Path, dest: Path) -> None:
    with tarfile.open(archive, "r:gz") as tar:
        tar.extractall(dest, filter="data")


def verify_prefix(prefix: Path, lock: dict, target: str, posture: str) -> None:
    meta = json.loads((prefix / "prefix.json").read_text(encoding="utf-8"))
    got = (meta["sys_version"], meta["target"], meta["posture"], meta["abihash"])
    want = (lock["sys_version"], target, posture, lock["abihash"])
    if got != want:
        die(f"prefix {prefix} is {got}, lock wants {want}")
    abihash = (prefix / "include" / "transcribe.abihash").read_text(encoding="utf-8").strip()
    if abihash != lock["abihash"]:
        die(f"{prefix}: include/transcribe.abihash {abihash} != lock {lock['abihash']}")
    if not any((prefix / d / "transcribe-link.json").is_file() for d in ("lib", "lib64")):
        die(f"{prefix}: no lib/transcribe-link.json")


def cmd_fetch(args: argparse.Namespace) -> None:
    if not LOCK.is_file():
        die(f"{LOCK.name} not found: no prebuilt prefixes are pinned yet")
    lock = tomllib.loads(LOCK.read_text(encoding="utf-8"))
    cargo_version = sys_version_from_cargo_lock()
    if lock["sys_version"] != cargo_version:
        die(f"{LOCK.name} pins {SYS_PKG} {lock['sys_version']} but Cargo.lock has {cargo_version}: "
            "rebuild the prefixes (transcribe-prefix workflow) and regenerate the lock")
    target = args.target or host_target()
    artifact = next((a for a in lock.get("artifact", [])
                     if a["target"] == target and a["posture"] == args.posture), None)
    if artifact is None:
        die(f"no {args.posture} prefix pinned for {target}; build from source (unset TRANSCRIBE_DIR)")

    name = artifact["url"].rsplit("/", 1)[1]
    root = CACHE / lock["tag"]
    prefix = root / name.removesuffix(".tar.gz")
    if not (prefix / "prefix.json").is_file():
        root.mkdir(parents=True, exist_ok=True)
        archive = root / name
        if not archive.is_file() or sha256(archive) != artifact["sha256"]:
            print(f"downloading {artifact['url']}", file=sys.stderr)
            part = archive.with_suffix(".part")
            with urllib.request.urlopen(artifact["url"]) as r, open(part, "wb") as f:
                shutil.copyfileobj(r, f)
            part.replace(archive)
        digest = sha256(archive)
        if digest != artifact["sha256"]:
            archive.unlink()
            die(f"{name}: sha256 {digest} != pinned {artifact['sha256']}")
        staging = root / (prefix.name + ".extracting")
        shutil.rmtree(staging, ignore_errors=True)
        safe_extract(archive, staging)
        shutil.rmtree(prefix, ignore_errors=True)
        (staging / prefix.name).replace(prefix)
        shutil.rmtree(staging, ignore_errors=True)
        archive.unlink()
    verify_prefix(prefix, lock, target, args.posture)

    path = str(prefix.resolve())
    if args.github_env:
        with open(os.environ["GITHUB_ENV"], "a", encoding="utf-8") as f:
            f.write(f"TRANSCRIBE_DIR={path}\n")
    if args.print_path:
        print(path)
    else:
        print(f"TRANSCRIBE_DIR={path}")
        print(f"  PowerShell: $env:TRANSCRIBE_DIR = '{path}'", file=sys.stderr)
        print(f"  bash:       export TRANSCRIBE_DIR='{path}'", file=sys.stderr)
        feature = "--features gpu" if args.posture == "gpu" else "--no-default-features"
        print(f"  then build with {feature}", file=sys.stderr)


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True)

    h = sub.add_parser("harvest", help="build from source and pack the install prefix (CI)")
    h.add_argument("--posture", choices=POSTURES, required=True)
    h.add_argument("--out", type=Path, default=ROOT / "target" / "transcribe-prefix")
    h.set_defaults(func=cmd_harvest)

    lk = sub.add_parser("lock", help="write transcribe-prefix.lock from harvested archives (CI)")
    lk.add_argument("--dir", type=Path, required=True)
    lk.add_argument("--tag", required=True)
    lk.add_argument("--base-url", required=True)
    lk.add_argument("--output", type=Path, default=LOCK)
    lk.set_defaults(func=cmd_lock)

    f = sub.add_parser("fetch", help="download and verify the pinned prefix")
    f.add_argument("--posture", choices=POSTURES, required=True)
    f.add_argument("--target", help="Rust target triple (default: rustc host)")
    f.add_argument("--github-env", action="store_true", help="also append TRANSCRIBE_DIR to $GITHUB_ENV")
    f.add_argument("--print-path", action="store_true", help="print only the prefix path")
    f.set_defaults(func=cmd_fetch)

    args = p.parse_args()
    args.func(args)


if __name__ == "__main__":
    main()
