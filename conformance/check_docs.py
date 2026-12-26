"""Checks that the documentation fits the repository.

- Links to files and headings lead somewhere.
- A code block after `<!-- file: PATH -->` is an exact part of that file.
- JSON blocks are valid JSON.
- `dolly` commands in shell blocks exist, with the options they use.
"""

import json
import re
import shlex
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BLOCK = re.compile(r"(?:<!-- file: (\S+) -->\n+)?```(\w*)\n(.*?)^```$", re.S | re.M)
LINK = re.compile(r"\[[^\]]*\]\(([^)\s]+)\)")


def anchor(heading):
    """The name GitHub gives to a heading."""
    text = re.sub(r"[^\w\- ]", "", heading.strip().lower().replace("`", ""))
    return text.replace(" ", "-")


def anchors(text):
    without_code = BLOCK.sub("", text)
    return {anchor(h) for h in re.findall(r"^#+ (.+)$", without_code, re.M)}


def commands():
    """Options of each command, from the generated reference."""
    text = (ROOT / "docs/cli.md").read_text()
    found = {}
    for section in text.split("\n## ")[1:]:
        name = section.split("`")[1]
        found[name] = set(re.findall(r"(?<![\w-])--?[a-z][a-z-]*", section))
    return found


def check_command(line, known):
    words = shlex.split(line, comments=True)
    options = [w.split("=")[0] for w in words if w.startswith("-")]
    general = {"--home", "--json", "--help", "--version"}
    name = next((" ".join(words[:n]) for n in (3, 2) if " ".join(words[:n]) in known), None)
    if name is None:
        return [] if set(words[1:]) <= general else [f"no such command: {line}"]
    return [f"{name} has no option {o}" for o in options if o not in known[name] | general]


def check(path, known):
    text = path.read_text()
    problems = []
    for file, language, body in BLOCK.findall(text):
        if file and body not in (ROOT / file).read_text():
            problems.append(f"block differs from {file}: {body[:60]!r}")
        if language == "json":
            try:
                json.loads(body)
            except ValueError as e:
                problems.append(f"invalid JSON ({e}): {body[:60]!r}")
        if language == "sh":
            for line in body.replace("\\\n", " ").splitlines():
                if line.startswith("dolly "):
                    problems += check_command(line, known)
    for link in LINK.findall(BLOCK.sub("", text)):
        if re.match(r"[a-z]+:", link):
            continue
        target, _, name = link.partition("#")
        file = (path.parent / target).resolve() if target else path
        if not file.exists():
            problems.append(f"broken link: {link}")
        elif name and name not in anchors(file.read_text()):
            problems.append(f"no such heading: {link}")
    return problems


def main():
    known = commands()
    files = [p for p in ROOT.rglob("*.md")
             if not {"target", "node_modules", ".git"} & set(p.relative_to(ROOT).parts)]
    bad = 0
    for path in sorted(files):
        for problem in check(path, known):
            print(f"{path.relative_to(ROOT)}: {problem}")
            bad += 1
    print(f"documentation: {len(files)} files, {bad} problems")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
