"""Random and damaged documents: the Rust JSON reader against the reference."""
import json
import random
from common import run_example
from graph import load


def reference(raw):
    """What the design accepts: strict values, at most 32 nested containers."""
    value = load(raw.decode("utf-8"))
    stack = [(value, 0)]
    while stack:
        v, depth = stack.pop()
        if isinstance(v, (dict, list)):
            if depth >= 32:
                raise ValueError("depth")
            stack.extend((c, depth + 1) for c in (v.values() if isinstance(v, dict) else v))
    return value


TEXT = ["a", "b", "", "é", "😀", "\u0000", "\n", '"', "\\", "/", "\x7f", "\u2028", "x" * 40]
NUMBERS = ["0", "-0", "1", "-1", "9007199254740991", "9007199254740992", "-9007199254740991",
           "-9007199254740992", "1.0", "0.1", "-0.0", "1e5", "1E-7", "1e308", "1e309", "1e999",
           "12345678901234567890", "123456789012345678901234567890", "01", "1.", "2.50"]


def text(rng):
    return json.dumps("".join(rng.choices(TEXT, k=rng.randint(0, 3))), ensure_ascii=rng.random() < .5)


def document(rng, depth=0):
    kind = rng.random()
    if depth > 5 or kind < .35:
        return rng.choice([text(rng), rng.choice(NUMBERS), "true", "false", "null",
                           '"\\ud83d\\ude00"', '"\\ud800"', "NaN", "-Infinity"]
                          if rng.random() < .1 else [text(rng), str(rng.randint(-99, 99)), "null"])
    space = " " * rng.randint(0, 1)
    parts = [document(rng, depth + 1) for _ in range(rng.randint(0, 4))]
    if kind < .6:
        return "[" + ("," + space).join(parts) + "]"
    return "{" + ("," + space).join(f"{text(rng)}{space}:{p}" for p in parts) + "}"


def main():
    rng = random.Random(3)
    cases = [n.encode() for n in NUMBERS]
    cases += [("[" * n + "]" * n).encode() for n in (1, 31, 32, 33, 40)]
    for _ in range(40000):
        raw = bytearray(document(rng).encode())
        if raw and rng.random() < .3:
            at = rng.randrange(len(raw))
            raw[at:at + rng.randint(0, 2)] = bytes(rng.choices(b'{}[],:"\\u0019ex\xff\x80 ', k=rng.randint(0, 2)))
        cases.append(bytes(raw))
    accepted = 0
    for raw, got in zip(cases, run_example("dolly-json", "check", [c.hex() for c in cases]), strict=True):
        try:
            expected = reference(raw)
        except (ValueError, RecursionError):
            assert got == "!", (raw, got)
            continue
        accepted += 1
        assert got != "!", raw
        same = json.loads(got)
        assert repr_sorted(same) == repr_sorted(expected), (raw, got)
    print(f"strict JSON: {len(cases)} documents, {accepted} accepted, all equal")


def repr_sorted(v):
    """Tells 1 from 1.0 and -0.0 from 0.0, which == does not."""
    return json.dumps(v, sort_keys=True)


if __name__ == "__main__":
    main()
