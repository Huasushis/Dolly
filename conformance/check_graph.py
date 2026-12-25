"""Random and exhaustive graphs: the Rust check against the reference model."""
import json
import random
from common import run_example
import graph as model


def every_assignment():
    """All ways to put 3 outputs and 3 inputs on the two sides of 2 hubs."""
    outs, ins = ["A.x", "A.y", "B.x"], ["C.p", "C.q", "D.p"]
    ports = {"A": {"in": [], "out": ["x", "y"]}, "B": {"in": [], "out": ["x"]},
             "C": {"in": ["p", "q"], "out": []}, "D": {"in": ["p"], "out": []}}
    pick = lambda names, bits: [n for k, n in enumerate(names) if bits >> k & 1]
    for n in range(4096):
        hubs = {}
        for hub, bits in (("H", n & 63), ("J", n >> 6)):
            if bits:
                hubs[hub] = {"from": pick(outs, bits & 7), "to": pick(ins, bits >> 3), "capacity": 2}
        yield {"rev": 1, "ports": ports, "hubs": hubs, "feedback": []}


def random_graph(rng):
    names = [f"I{k}" for k in range(rng.randint(1, 7))]
    ports = {i: {"in": ["p", "q"][:rng.randint(0, 2)], "out": ["x", "y"][:rng.randint(0, 2)]}
             for i in names}
    outs = [f"{i}.{p}" for i in names for p in ports[i]["out"]]
    ins = [f"{i}.{p}" for i in names for p in ports[i]["in"]]
    hubs = {}
    if outs and ins:
        for h in range(rng.randint(0, 6)):
            hubs[f"H{h}"] = {"from": rng.sample(outs, rng.randint(1, min(3, len(outs)))),
                             "to": rng.sample(ins, rng.randint(1, min(3, len(ins)))),
                             "capacity": rng.randint(1, 4)}
    g = {"rev": 1, "ports": ports, "hubs": hubs, "feedback": []}
    edges = {i: set() for i in names}
    for h in hubs.values():
        for u in h["from"]:
            edges[u.split(".")[0]].update(v.split(".")[0] for v in h["to"])
    g["feedback"] = [{"members": list(c), "budget": rng.randint(1, 9)}
                     for c in model.components(edges)]
    if rng.random() < .15 and g["feedback"]:
        g["feedback"].pop()
    if rng.random() < .1:
        g["feedback"].append({"members": rng.sample(names, 1), "budget": 1})
    return g


def main():
    rng = random.Random(11)
    exhaustive = list(every_assignment())
    cases = exhaustive + [random_graph(rng) for _ in range(20000)]
    valid = [0, 0]
    answers = map(json.loads, run_example("dolly-graph", "check", map(json.dumps, cases)))
    for n, (g, a) in enumerate(zip(cases, answers, strict=True)):
        try:
            routes, paths, caps = model.plan(g)
        except ValueError as e:
            assert "error" in a, (e, g)
            continue
        assert "error" not in a, (a, g)
        valid[n >= 4096] += 1
        assert a["routes"] == {u: sorted(h) for u, h in routes.items()}
        assert {(u, v): h for u, v, h in a["paths"]} == paths
        assert [[list(c), b] for c, b in sorted(caps.items())] == a["loops"]
        charged = {}
        for i, part in enumerate(sorted(caps)):
            for u, v in paths:
                if u.split(".")[0] in part and v.split(".")[0] in part:
                    charged[u] = i
        assert a["charged"] == charged, g
    assert valid[0] == 1131, valid
    print(f"graph: 4096 assignments ({valid[0]} valid) and 20000 random graphs ({valid[1]} valid) equal")


if __name__ == "__main__":
    main()
