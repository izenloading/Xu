#!/usr/bin/env python3
"""Build a self-contained archive from an explicit allowlist, with dependency notices."""

import argparse
import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import re
import subprocess
import tarfile
import tempfile

ROOT = Path(__file__).resolve().parents[1]
PACKAGE = "xu-code"
BINARY = "xu"
DOCS = (
    "README.md", "README.zh-CN.md", "LICENSE.md", "NOTICE.md", "SECURITY.md",
    "CHANGELOG.md", "CONTRIBUTING.md", "docs/guide.zh-CN.md", "docs/rpc.md",
    "docs/providers.md", "examples/rpc_client.py", "scripts/smoke.py",
    "assets/brand/xu.svg", "assets/brand/xu-dark.svg",
)
NOTICE = re.compile(r"^(?:unlicen[cs]e|licen[cs]e|copyright|copying|notices?)(?:[._-]|$)", re.I)


def command(*args):
    return subprocess.check_output(args, cwd=ROOT, text=True)


def build_env():
    """Panic locations in stripped executables can still contain local paths."""
    env = os.environ.copy()
    encoded = env.get("CARGO_ENCODED_RUSTFLAGS")
    flags = encoded.split("\x1f") if encoded else env.get("RUSTFLAGS", "").split()
    # rustc uses the last matching prefix. Prefer the most specific mappings.
    paths = [(Path.home(), "/build/home")]
    for variable in ("CARGO_HOME", "RUSTUP_HOME"):
        if variable in env:
            paths.append((Path(env[variable]).resolve(), f"/build/{variable.lower()}"))
    paths.append((ROOT, f"/build/{PACKAGE}"))
    for path, label in paths:
        if path.is_absolute() and path.parent != path:
            flags.append(f"--remap-path-prefix={path}={label}")
    env["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join(flags)
    return env


def release_binary(binary, host, triple, version):
    with tempfile.TemporaryDirectory() as staging:
        candidate = binary
        if host.endswith("-apple-darwin") and triple.endswith("-apple-darwin"):
            # Native object paths can survive Rust's path remapping in the debug map.
            # Work on a copy so development artifacts and signatures are left intact.
            candidate = Path(staging) / BINARY
            subprocess.run(["/usr/bin/strip", "-S", "-x", "-o", candidate, binary], check=True)
            subprocess.run(["/usr/bin/codesign", "--force", "--sign", "-", "--timestamp=none",
                            candidate], check=True)
            subprocess.run(["/usr/bin/codesign", "--verify", "--strict", candidate], check=True)
        if triple == host and command(str(candidate), "--version").strip() != f"{BINARY} {version}":
            raise RuntimeError("The binary version differs from Cargo.toml")
        content = candidate.read_bytes()
        for path in (ROOT, Path.home()):
            if path.parent != path and os.fsencode(path) + b"/" in content:
                raise RuntimeError("Release executable still contains a local build path")
        return content


def third_party(packages):
    """Collect the actual license files shipped with the locked packages for this target."""
    sections = {}
    lines = ["# Cargo dependency notices", "",
             "This list includes build and test dependencies for the selected target.", "",
             "| Crate | Version | Manifest license | Texts |", "| --- | --- | --- | --- |"]
    for package in sorted(packages, key=lambda p: (p["name"], p["version"])):
        if not package["source"]:
            continue
        folder = Path(package["manifest_path"]).parent
        files = {p for p in folder.iterdir() if NOTICE.search(p.name) and p.is_file()}
        if package.get("license_file"):
            files.add(folder / package["license_file"])
        if not files:
            raise RuntimeError(f"No license file for {package['name']}. Review before packaging.")
        refs = []
        for path in sorted(files):
            text = path.read_text(encoding="utf-8").strip()
            index = sections.setdefault(text, len(sections) + 1)
            refs.append(f"[{path.name}](#text-{index})")
        lines.append("| {} | {} | {} | {} |".format(
            package["name"], package["version"], package.get("license") or "See text",
            ", ".join(refs)))
    for text, index in sections.items():
        fence = chr(96) * (1 + max([3] + [len(s) for s in re.findall(chr(96) + "+", text)]))
        lines.extend(["", f"## Text {index}", "", fence, text, fence])
    return ("\n".join(lines) + "\n").encode()


def package(target, zig):
    host = next(line.split()[1] for line in command("rustc", "-vV").splitlines()
                if line.startswith("host:"))
    triple = target or host
    if not re.fullmatch(r"[A-Za-z0-9_]+(?:-[A-Za-z0-9_]+)+", triple):
        raise ValueError("Supply a Rust target triple")
    if zig and not target:
        raise ValueError("--zig needs --target")
    args = ["cargo", "zigbuild" if zig else "build", "--locked", "--release", "--bin", BINARY]
    if target:
        args.extend(["--target", target])
    env = build_env()
    if host.endswith("-apple-darwin") and triple.endswith("-apple-darwin"):
        env["CARGO_PROFILE_RELEASE_STRIP"] = "none"
    subprocess.run(args, check=True, cwd=ROOT, env=env)
    meta = json.loads(command("cargo", "metadata", "--locked", "--format-version", "1",
                              "--filter-platform", triple))
    local = [p for p in meta["packages"] if not p["source"]]
    if len(local) != 1 or local[0]["name"] != PACKAGE:
        raise RuntimeError("Unexpected local dependencies in the release graph")
    version = local[0]["version"]
    binary = Path(meta["target_directory"]) / (target or "") / "release" / BINARY
    data = {p: (ROOT / p).read_bytes() for p in DOCS}
    data[BINARY] = release_binary(binary, host, triple, version)
    data["THIRD_PARTY_NOTICES.md"] = third_party(meta["packages"])
    out = ROOT / "dist"
    out.mkdir(exist_ok=True)
    name = f"{PACKAGE}-{version}-{triple}"
    archive = out / (name + ".tar.gz")
    # Explicit metadata avoids the packager's username, home directory and extended attributes.
    with tempfile.TemporaryDirectory(dir=out) as temp:
        tmp = Path(temp) / archive.name
        with tmp.open("wb") as stream, gzip.GzipFile(filename="", fileobj=stream, mode="wb", mtime=0) as zipped:
            with tarfile.open(fileobj=zipped, mode="w", format=tarfile.USTAR_FORMAT) as tar:
                for entry, body in sorted(data.items()):
                    header = tarfile.TarInfo(f"{name}/{entry}")
                    header.mode = 0o755 if entry == BINARY else 0o644
                    header.size = len(body)
                    tar.addfile(header, io.BytesIO(body))
        with tarfile.open(tmp, "r:gz") as tar:
            for entry, body in data.items():
                archived = tar.extractfile(f"{name}/{entry}")
                if archived is None or archived.read() != body:
                    raise RuntimeError(f"Archive validation failed for {entry}")
        sha = hashlib.sha256(tmp.read_bytes()).hexdigest()
        checksum = Path(temp) / (archive.name + ".sha256")
        checksum.write_text(f"{sha}  {archive.name}\n", encoding="ascii")
        os.replace(tmp, archive)
        os.replace(checksum, out / checksum.name)
    print(archive)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", help="Rust target triple, defaults to the host")
    parser.add_argument("--zig", action="store_true", help="Cross-compile with cargo-zigbuild")
    options = parser.parse_args()
    package(options.target, options.zig)
