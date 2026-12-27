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


def check_result(package, result, expected):
    """A command must account for each requested case exactly once."""
    try:
        cases = json.loads(result.stdout)
    except ValueError:
        print(f"{package.name}: {result.stderr or result.stdout or 'no result'}")
        return False
    if not isinstance(cases, list) or not all(
            isinstance(c, dict) and isinstance(c.get("case"), str)
            and isinstance(c.get("passed"), bool) for c in cases):
        print(f"{package.name}: invalid case results")
        return False
    found = sorted(c["case"] for c in cases)
    if not expected or found != sorted(expected):
        print(f"{package.name}: expected {sorted(expected)}, got {found}")
        return False
    failed = [c for c in cases if not c["passed"]]
    for c in failed:
        print(f"{package.name}/{c['case']}: step {c.get('step')}: {c.get('message')}")
        print("\n".join(f"    | {line}" for line in c.get("log", [])[-15:]))
    if result.returncode:
        print(f"{package.name}: exited with {result.returncode}: {result.stderr}")
    print(f"{package.name}: {len(cases) - len(failed)} of {len(cases)} cases passed")
    return not failed and result.returncode == 0


def run(package):
    directory = SDK / "cases" if package.name in ("python", "node", "rust") else package / "tests"
    expected = [file.stem for file in directory.glob("*.json")]
    command = [str(DOLLY), "--json", "module", "test", str(package)]
    result = subprocess.run(command, capture_output=True, text=True, timeout=120)
    return check_result(package, result, expected)


def scaffold(language, directory):
    """Build the unmodified package that a module author gets."""
    package = directory / f"new-{language}"
    subprocess.run([DOLLY, "module", "new", package, "--language", language], check=True,
                   stdout=subprocess.DEVNULL)
    if language != "rust":
        return package
    for name in ("Cargo.toml", "src/lib.rs", "src/connection.rs"):
        assert (package / "sdk" / name).read_bytes() == (ROOT / "sdk/rust" / name).read_bytes()
    environment = {**os.environ, "CARGO_TARGET_DIR": str(ROOT / "target/scaffold")}
    subprocess.run(["sh", package / "build.sh"], check=True, env=environment,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    return package / "package"


def current_values(root, packages):
    """Three writers, three readers, two hubs and one value per output."""
    def ask(*args):
        command = [DOLLY, "--home", root / "home", "--json", *args]
        result = subprocess.run(command, capture_output=True, text=True, timeout=60)
        assert result.returncode == 0, (args, result.stdout, result.stderr)
        return json.loads(result.stdout)

    for package in packages:
        copy = shutil.copytree(package, root / package.name)
        path = copy / "dolly-package.json"
        manifest = json.loads(path.read_text())
        manifest["name"] = "current-" + package.name
        path.write_text(json.dumps(manifest))
        ask("package", "install", copy)
    instance = root / "test"
    ask("init", instance, SDK / "current.json")
    observed = {}
    for restart in (False, True):
        ask("run", instance, "--quiet", "--until-idle", "--deadline", "20")
        modules = ask("inspect", instance)["modules"]
        for name in ("P", "N", "R"):
            state = modules[name]["state"]
            assert state["readings"] == [17, 21, 21] and state["echoes"] == 3, modules
            if restart:
                # One initial observation per new process. Repeating a write does not notify.
                assert state["updates"] == observed[name] + 1, state
            observed[name] = state["updates"]
    print("current values: Python, Node and Rust agree on fan-in, sources and restart")


def upgrade_examples(root):
    """A fresh install and an upgrade must both work with the shipped packages."""
    def ask(*args):
        command = [DOLLY, "--home", root / "home", "--json", *args]
        done = subprocess.run(command, capture_output=True, text=True, timeout=60)
        assert done.returncode == 0, (args, done.stdout, done.stderr)
        return json.loads(done.stdout)

    # Model an existing library without requiring Git history in the checkout.
    names = ("clock", "meter", "tally", "wordcount")
    current = [ROOT / "examples/packages" / name for name in names]
    template = ROOT / "examples/templates/two-meters.json"
    installed = []
    instances = {}
    for release in ("1.0.0", "1.0.1"):
        previous = []
        for package in current:
            copy = shutil.copytree(package, root / release / package.name)
            file = copy / "dolly-package.json"
            manifest = json.loads(file.read_text())
            manifest.update(release=release, summary="Earlier example")
            file.write_text(json.dumps(manifest))
            previous.append(copy)
        installed.extend(ask("package", "install", *previous))
        instance = root / f"existing-{release}"
        ask("init", instance, template)
        ask("run", instance, "--until-idle", "--deadline", "20", "--quiet")
        instances[instance] = release

    new = ask("package", "install", *current)
    versions = {(p["package"], p["release"]): p["digest"] for p in installed + new}
    assert len(versions) == 3 * len(current)
    assert {(p["package"], p["release"]): p["digest"] for p in ask("package", "list")} == versions
    fresh = root / "fresh"
    ask("init", fresh, template)
    latest = {p["package"]: p["release"] for p in new}
    for instance in [*instances, fresh]:
        ask("run", instance, "--until-idle", "--deadline", "20", "--quiet")
        modules = ask("inspect", instance)["modules"]
        for m in modules.values():
            expected = instances.get(instance, latest[m["package"]])
            assert m["release"] == expected, m
        totals = (10, 25) if instance == fresh else (30, 75)
        assert (modules["U"]["state"], modules["V"]["state"]) == totals, modules
    print("examples: upgrading preserves both old releases and the existing instances' states")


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
        upgrade_examples(Path(directory) / "upgrade")
        packages = [assemble(language, Path(directory)) for language in ("python", "node", "rust")]
        current_values(Path(directory) / "current", packages)
        new = [scaffold(language, Path(directory)) for language in ("python", "node", "rust")]
        ok = all(list(pool.map(run, packages + new + examples)))
    sys.exit(0 if ok else 1)
