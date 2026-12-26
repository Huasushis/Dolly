"""Random and exhaustive graphs: the Rust check against the reference model."""
import json
import random
from common import random_graph, run_example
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


def main():
    rng = random.Random(11)
    exhaustive = list(every_assignment())
    cases = exhaustive + [random_graph(rng) for _ in range(20000)]
    valid = [0, 0]
    answers = map(json.loads, run_example("dolly-graph", "check_graph", map(json.dumps, cases)))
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
