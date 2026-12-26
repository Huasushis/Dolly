"""Random call sequences: the Rust arbiter against the reference model."""
import random
from common import run_example
from arbiter import Arbiter


def trace(rng, calls, results):
    ids = [chr(97 + i) for i in range(rng.randint(1, 8))]
    shares = {i: rng.randint(1, 12) for i in ids}
    model = Arbiter(shares)
    calls.append("reset")
    calls.extend(f"register {i} {w}" for i, w in shares.items())
    now, ticket = 0, None
    for _ in range(rng.randint(50, 400)):
        i = rng.choice(ids)
        kind = rng.random()
        if kind < .35:
            calls.append(f"request {i}")
            model.request(i)
        elif kind < .43:
            on = rng.random() < .7
            calls.append(f"allow {i} {int(on)}")
            model.allow(i, on)
        elif kind < .50:
            until = now + rng.randint(0, 25)
            calls.append(f"limit {i} {until}")
            model.limit(i, until)
        elif kind < .57:
            due = None if rng.random() < .2 else now + rng.randint(0, 40)
            calls.append(f"timer {i} {'-' if due is None else due}")
            model.timer(i, due)
        else:
            now += rng.choice([0, 0, 1, 2, 9])
            if ticket is None:
                calls.append(f"grant {now}")
                ticket = model.grant(now)
                results.append("none" if ticket is None else " ".join(map(str, ticket)))
            else:
                again = rng.random() < .3
                calls.append(f"finish {now} {int(again)}")
                model.finish(ticket, now, again)
                results.append(model.q[ticket[0]].v)
                ticket = None


def main():
    rng = random.Random(7)
    calls, expected = [], []
    for _ in range(1500):
        trace(rng, calls, expected)
    actual = run_example("dolly-schedule", "replay_schedule", calls)
    assert len(actual) == len(expected)
    for n, (a, e) in enumerate(zip(actual, expected)):
        if not isinstance(e, str):
            units, scale = map(int, a.split("/"))
            assert units * e.denominator == e.numerator * scale, (n, a, e)
        else:
            assert a == e, (n, a, e)
    grants = sum(isinstance(e, str) and e != "none" for e in expected)
    print(f"schedule: 1500 sequences, {grants} grants and charges equal, "
          f"{expected.count('none')} empty grants equal")


if __name__ == "__main__":
    main()
