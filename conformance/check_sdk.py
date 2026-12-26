"""Runs the SDK cases against the Python, Node.js and Rust versions of the same
module, and the cases of the example packages."""

import json
import os
import shutil
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from common import ROOT, build_binary

SDK = ROOT / "conformance/sdk"
COPIES = {
    "python": ROOT / "sdk/python/dolly_module.py",
    "node": ROOT / "sdk/node/dolly-module.mjs",
}


def assemble(language, directory):
    """Puts the package together as an author would ship it."""
    package = directory / language
    if language == "rust":
        package.mkdir()
        shutil.copy(SDK / "rust/dolly-package.json", package)
        shutil.copy(build_binary("sdk-probe", "probe"), package / "probe")
    else:
        shutil.copytree(SDK / language, package)
        shutil.copy(COPIES[language], package)
    shutil.copytree(SDK / "cases", package / "tests")
    return package


def run(package):
    command = [str(DOLLY), "--json", "module", "test", str(package)]
    result = subprocess.run(command, capture_output=True, text=True, timeout=120)
    try:
        cases = json.loads(result.stdout)
    except ValueError:
        raise SystemExit(f"{package.name}: {result.stderr or result.stdout}") from None
    failed = [c for c in cases if not c["passed"]]
    for c in failed:
        print(f"{package.name}/{c['case']}: step {c['step']}: {c['message']}")
        print("\n".join(f"    | {line}" for line in c["log"][-15:]))
    print(f"{package.name}: {len(cases) - len(failed)} of {len(cases)} cases passed")
    return not failed


def scaffold(language, directory):
    """A new package, created as a module author would. The Rust one uses the
    library from this directory instead of the published one."""
    package = directory / f"new-{language}"
    subprocess.run([DOLLY, "module", "new", package, "--language", language], check=True,
                   stdout=subprocess.DEVNULL)
    if language != "rust":
        return package
    manifest = package / "Cargo.toml"
    published = 'git = "https://github.com/Huasushis/Dolly"'
    text = manifest.read_text()
    assert published in text, text
    manifest.write_text(text.replace(published, f"path = {json.dumps(str(ROOT / 'sdk/rust'))}"))
    environment = {**os.environ, "CARGO_TARGET_DIR": str(ROOT / "target/scaffold")}
    subprocess.run(["sh", package / "build.sh"], check=True, env=environment,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    return package / "package"


if __name__ == "__main__":
    DOLLY = build_binary("dolly-cli", "dolly")
    examples = [*sorted((ROOT / "examples/packages").iterdir()), ROOT / "conformance/minimal"]
    for package in examples:
        for name in ("dolly_module.py", "dolly-module.mjs"):
            copy = package / name
            original = next(o for o in COPIES.values() if o.name == name)
            if copy.exists() and copy.read_bytes() != original.read_bytes():
                raise SystemExit(f"{copy} differs from {original}")
    with tempfile.TemporaryDirectory() as directory, ThreadPoolExecutor(4) as pool:
        packages = [assemble(language, Path(directory)) for language in ("python", "node", "rust")]
        new = [scaffold(language, Path(directory)) for language in ("python", "node", "rust")]
        ok = all(list(pool.map(run, packages + new + examples)))
    sys.exit(0 if ok else 1)
