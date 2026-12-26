"""Random histories: the Rust store against the reference ledger.

After every operation the result and the complete visible state must agree:
generations, versions, private state, queue lengths, loop budgets, the first
waiting message of every input, and whether an exchange is possible.
"""
import json
import random
import sys
import tempfile
from pathlib import Path
from common import random_graph, run_example
from graph import plan
from ledger import Fail, Ledger, enc

CODES = {"fenced": "FENCED", "version": "VERSION", "conflict": "CONFLICT", "not head": "NOT_HEAD",
         "no route": "NO_ROUTE", "would block": "WOULD_BLOCK"}
VALUES = [None, 0, -7, 1.5, "", "text", [], [1, [2]], {}, {"b": 1, "a": {"é": None}}, True]


def heads(d, module, port):
    """Candidates before a client sees a message. Session tests cover repeated peek."""
    address = f"{module}.{port}"
    hubs = sorted(h for h, z in d.g["hubs"].items() if address in z["to"])
    last = (d.one("select h from consumed where port=?", address) or [""])[0]
    for h in [h for h in hubs if h > last] + [h for h in hubs if h <= last]:
        row = d.peek(module, h, address)
        if row:
            yield (h, address, row[0]), json.loads(row[4])


def show(d):
    modules = {}
    for i in sorted(d.g["ports"]):
        gen, v, state, paused, _ = d.meta(i)
        first = [next(heads(d, i, p), (None, None))[1] for p in d.g["ports"][i]["in"]]
        modules[i] = [gen, v, "null" if state is None else state, bool(paused), bool(d.options(i)), first]
    count = lambda sql, *a: d.one("select count(*) from " + sql, *a)[0]
    return {
        "modules": modules,
        "outputs": {u: count("outq where src=?", u) for u in d.route},
        "hubs": {h: head - d.one("select min(pos) from subs where h=?", h)[0]
                 for h, head in list(d.sql("select h,head from hubs"))},
        "inputs": {f"{h}/{p}": count("inbox where h=? and port=?", h, p)
                   for h, p in list(d.sql("select h,port from subs"))},
        "loops": [[json.loads(c), left] for c, left in d.sql("select comp,remaining from fuel order by comp")],
    }


def history(rng, folder, number, calls, expected):
    while True:
        g = random_graph(rng)
        try:
            plan(g)
        except ValueError:
            continue
        if g["hubs"]:
            break
    items = rng.randint(1, 3)
    path = str(Path(folder) / f"{number}.db")
    d = Ledger(path, g, items)
    d.sql("pragma synchronous=off")
    names = sorted(g["ports"])
    spent, last = {}, {}

    def record(call, result):
        calls.append(json.dumps(call))
        expected.append([result, show(d)])

    # The reference counts generations from 1, the store from the first start.
    calls.append(json.dumps({"do": "new", "graph": g, "items": items}))
    expected.append(None)
    for m in names:
        calls.append(json.dumps({"do": "start", "m": m}))
        expected.append(None)

    for _ in range(rng.randint(30, 90)):
        m = rng.choice(names)
        gen, v = d.meta(m)[:2]
        kind = rng.random()
        if kind < .5:
            use = gen if rng.random() < .97 else gen + 1
            try:
                result = d.step(m, use)
            except Fail as e:
                result = CODES[str(e)]
            record({"do": "exchange", "m": m, "gen": use}, result)
        elif kind < .93:
            if m in last and rng.random() < .12:
                call = dict(last[m], gen=gen)  # repeat after a lost answer
                if rng.random() < .3:
                    call["state"] = rng.choice(VALUES)
            else:
                call = {"do": "commit", "m": m, "gen": gen if rng.random() < .97 else gen - 1,
                        "n": v + (1 if rng.random() < .95 else rng.randint(0, 3)),
                        "state": rng.choice(VALUES)}
                if g["ports"][m]["in"] and rng.random() < .6:
                    call["take"] = "spent" if rng.random() < .06 else rng.choice(g["ports"][m]["in"])
                if g["ports"][m]["out"] and rng.random() < .6:
                    value = {"data": {"k": rng.choice(VALUES), "t": "x"}}
                    if rng.random() < .3:
                        value.update(type={"t": "f/1"}, alt={"k": "words"})
                    call["send"] = [rng.choice(g["ports"][m]["out"]), value]
            take = None
            if "take" in call:
                if call["take"] == "spent":
                    if spent.get("module") != m:
                        continue
                    take = spent["key"]
                else:
                    take = next(heads(d, m, call["take"]), [None])[0]
                    if take is None:
                        some = next(iter(g["hubs"]))
                        take = (some, f"{m}.{call['take']}", -1)
            send = (f"{m}.{call['send'][0]}", call["send"][1]) if "send" in call else None
            try:
                result = d.local(m, call["gen"], call["n"], call["state"], take=take, send=send)
                if take:
                    spent.update(module=m, key=take)
                last[m] = dict(call, **({"take": "spent"} if take else {}))
            except Fail as e:
                result = CODES[str(e)]
            record(call, result)
        elif kind < .96:
            on = rng.random() < .5
            d.pause(m, on)
            record({"do": "pause", "m": m, "on": on}, "ok")
        elif kind < .98:
            record({"do": "start", "m": m}, d.restart(m))
        else:
            before = {name: d.meta(name) for name in names}
            d.close()
            d = Ledger(path, g, items)
            d.sql("pragma synchronous=off")
            # An adapter used to erase the reference's last move here.
            assert d.db.total_changes == 0, "reopening wrote to the reference database"
            assert before == {name: d.meta(name) for name in names}, "reference state changed on reopen"
            record({"do": "reopen"}, "ok")
    d.audit()
    d.close()


def main(histories=400):
    rng = random.Random(29)
    calls, expected = [], []
    with tempfile.TemporaryDirectory() as folder:
        for n in range(histories):
            history(rng, folder, n, calls, expected)
        actual = run_example("dolly-store", "replay", calls, folder)
    kinds = {}
    for n, (call, e, a) in enumerate(zip(calls, expected, actual, strict=True)):
        if e is None:
            continue
        a = json.loads(a)
        assert enc(a) == enc(e), f"line {n}: {call}\nreference {enc(e)}\nstore     {enc(a)}"
        label = "start" if isinstance(e[0], int) else e[0].split("/")[0]
        kinds[label] = kinds.get(label, 0) + 1
    for needed in ("T", "R", "ok", "duplicate", "idle", "paused", *CODES.values()):
        assert kinds.get(needed), f"{needed} never happened"
    print(f"store: {histories} histories, {sum(e is not None for e in expected)} operations equal")
    print("       " + ", ".join(f"{k} {v}" for k, v in sorted(kinds.items())))


if __name__ == "__main__":
    main(*map(int, sys.argv[1:]))
