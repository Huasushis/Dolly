"""Prints the results of the benchmark as Markdown tables.

    python3 evidence/summarize.py evidence/benchmark.jsonl
"""

import itertools
import json
import math
import statistics
import sys
from collections import defaultdict

STAGES = {"queueToSave": "until saved", "saveToPublish": "until on the hub",
          "publishToReceive": "until received", "receiveToConsume": "until consumed"}
WORKLOADS = ("steady", "burst", "slow receiver")
RATES = (30, 70, 110)
MATRIX = [f"{workload} {rate}%" for workload in WORKLOADS for rate in RATES]
SHORT = ["steady 70%", "burst 30%", "slow receiver"]


def check_matrix(machine, lines):
    """Reject partial or duplicate rounds from current benchmark modes."""
    mode = machine.get("mode")
    if mode is None:
        return  # Historical files do not declare a mode or an offered rate.
    if mode not in ("short", "sample", "full"):
        raise ValueError(f"unknown benchmark mode {mode}")
    pairs, sizes, seeds = [1, 8, 64], [64, 4096, 131072], range(1, 6)
    if mode == "short":
        seeds = [1]
    if mode == "sample":
        pairs, sizes, seeds = [1], [64], [1]
    patterns = SHORT if mode == "short" else MATRIX
    expected = set(itertools.product(pairs, sizes, seeds, ["flood", *patterns]))
    rows = {(x["pairs"], x["bytes"], x["seed"], x["pattern"]): x for x in lines}
    if rows.keys() != expected or len(rows) != len(lines):
        raise ValueError(f"{mode} requires {len(expected)} distinct measurements, "
                         f"got {len(lines)} rows, {len(expected - rows.keys())} missing, "
                         f"{len(rows.keys() - expected)} unexpected, {len(lines) - len(rows)} duplicates")
    for (pairs, size, seed, pattern), row in rows.items():
        by_hub = row["verifiedDeliveriesByHub"]
        if (set(by_hub) != {f"H{i}" for i in range(pairs)}
                or any(type(n) is not int or n < 0 for n in by_hub.values())
                or sum(by_hub.values()) != row["verifiedDeliveries"]):
            raise ValueError("per-hub delivery counts do not match")
        if type(row["wouldBlock"]) is not int or row["wouldBlock"] < 0:
            raise ValueError("invalid count of blocked attempts")
        if pattern == "flood":
            if row["targetPerSecond"] is not None or row["plannedMessages"] is not None:
                raise ValueError("calibration must run without a target rate")
            continue
        rate = row["targetPerSecond"]
        capacity = rows[pairs, size, seed, "flood"]["perSecond"]
        if pattern == "slow receiver":
            percent = 70
            expected_rate = min(pairs * 250, capacity * 0.7)
        else:
            percent = int(pattern.split()[-1].strip("%"))
            expected_rate = capacity * percent / 100
            if mode != "short" and rate != rows[pairs, size, seed, f"steady {percent}%"]["targetPerSecond"]:
                raise ValueError(f"workloads disagree on the target rate for {percent}%")
        # Calibration throughput in the file was rounded to the nearest 1/s.
        tolerance = 0.5 * percent / 100 + 1e-9
        if not math.isfinite(rate) or rate <= 0 or abs(rate - expected_rate) > tolerance:
            raise ValueError(f"target rate inconsistent with calibration for {pattern}")
        window = 0.8 if mode == "short" else 1.0
        planned = max(1, math.floor(rate * window + 0.5))
        if planned != row["plannedMessages"] or planned != row["messages"]:
            raise ValueError(f"planned and measured message counts differ for {pattern}")


def temperature_summary(machine):
    field = "temperatureLimitsMilliCelsius"
    if field not in machine:
        return "Temperature limits were not recorded."
    limits = machine[field]
    if not limits:
        return "Temperature limits were unavailable."
    return (f"The file lists {len(limits)} temperature thresholds, "
            f"{min(limits.values()) / 1000:g} to {max(limits.values()) / 1000:g} °C across devices. "
            "These do not show whether throttling occurred.")


def middle(group, key):
    if any(x[key] is None for x in group):
        return "unavailable"
    return round(statistics.median(x[key] for x in group))


def median(group, key):
    return statistics.median(x[key] for x in group)


def spread(group, key):
    values = [x[key] for x in group]
    return f"{statistics.median(values):g} ({min(values):g} to {max(values):g})"


def times(group, stage, quantiles):
    """Median of the runs for each quantile, in milliseconds."""
    values = [statistics.median(x[stage][q] for x in group) / 1000 for q in quantiles]
    return " / ".join(f"{v:.1f}" if v < 100 else f"{v:.0f}" for v in values)


def table(header, rows):
    print("| " + " | ".join(header) + " |")
    print("|" + "---|" * len(header))
    for row in rows:
        print("| " + " | ".join(map(str, row)) + " |")
    print()


def delivery_summary(lines):
    """Older records contain timings, but no independent delivery counts."""
    verified = 0
    for line in lines:
        if "verifiedDeliveries" not in line:
            continue
        count = line["verifiedDeliveries"]
        if type(count) is not int or count <= 0 or count != line["messages"]:
            raise ValueError("verified deliveries do not match the number of messages")
        verified += 1
    if not verified:
        return "No per-message delivery counts in these records."
    if verified != len(lines):
        return f"Only {verified} of {len(lines)} runs verified every delivery."
    return "Each message was published, received and consumed exactly once."


def main():
    with open(sys.argv[1]) as file:
        machine, *lines = map(json.loads, file)
    check_matrix(machine, lines)
    delivery = delivery_summary(lines)
    groups = defaultdict(list)
    for line in lines:
        groups[line["pairs"], line["bytes"], line["pattern"]].append(line)
    sizes = sorted({(p, b) for p, b, _ in groups})
    print(json.dumps({k: v for k, v in machine.items() if k != "temperatureLimitsMilliCelsius"}), "\n")
    print(temperature_summary(machine), "\n")

    print("### Sending as fast as possible\n")
    print("Median of the rounds, and the lowest and highest.\n")
    table(["Pairs", "Bytes", "Messages/s", "Processor", "Memory MiB", "Written per message KiB",
           "Commits per flush", "Flush ms", "Longest wait for a turn ms"],
          [[p, b, spread(g, "perSecond"), f"{middle(g, 'cpuPercent')} %",
            middle(g, "peakMemoryMiB"), round(middle(g, "writtenPerMessage") / 1024),
            median(g, "commitsPerFlush"), spread(g, "meanFlushMs"),
            max(x["longestWaitMs"] for x in g)] for p, b in sizes for g in [groups[p, b, "flood"]]])

    print("### From the planned moment of sending until consumed\n")
    print("Milliseconds, p50 / p95 / p99.\n")
    present = {line["pattern"] for line in lines}
    patterns = [name for name in [*MATRIX, "slow receiver"] if name in present]
    quantiles = ["p50", "p95", "p99"]
    width = 3 if len(patterns) > 5 else 5
    for start in range(0, len(patterns), width):
        batch = patterns[start:start + width]
        table(["Pairs", "Bytes", *batch],
              [[p, b, *(times(groups[p, b, x], "total", quantiles) for x in batch)]
               for p, b in sizes])

    if machine.get("mode"):
        print("### Offered and completed load\n")
        print("Median target and completed messages per second. Maxima for the number of "
              "attempts blocked by full queues, messages waiting and drain time.\n")
        table(["Pairs", "Bytes", "Workload", "Target/s", "Completed/s", "Blocked attempts",
               "Most waiting", "Drain ms"],
              [[p, b, name, middle(g, "targetPerSecond"), middle(g, "perSecond"),
                max(x["wouldBlock"] for x in g), max(x["peakWaiting"] for x in g),
                max(x["drainMs"] for x in g)]
               for p, b in sizes for name in patterns for g in [groups[p, b, name]]])
        print("### Where the time goes\n")
        print("Milliseconds, p50 / p95 / p99.\n")
        table(["Pairs", "Bytes", "Workload", *STAGES.values()],
              [[p, b, name, *(times(groups[p, b, name], s, quantiles) for s in STAGES)]
               for p, b in sizes for name in patterns])
    else:
        print("### Where the time goes at 70 %\n")
        print("Milliseconds, p50 / p99.\n")
        table(["Pairs", "Bytes", *STAGES.values()],
              [[p, b, *(times(groups[p, b, "steady 70%"], s, ["p50", "p99"]) for s in STAGES)]
               for p, b in sizes])

        if "steady 110%" in patterns:
            print("### Overload at 110 %\n")
            table(["Pairs", "Bytes", "Messages/s", "Most waiting messages", "Longest time to drain ms"],
                  [[p, b, middle(g, "perSecond"), max(x["peakWaiting"] for x in g),
                    max(x["drainMs"] for x in g)]
                   for p, b in sizes for g in [groups[p, b, "steady 110%"]]])

    print(f"{len(lines)} runs, {sum(x['messages'] for x in lines)} messages. {delivery} "
          f"Failed transactions: {sum(x['failed'] for x in lines)}. "
          f"Grants without effect: {sum(x['idleGrants'] for x in lines)}. "
          f"Longest single step: {max(x['longestStepMs'] for x in lines)} ms. "
          f"Longest flush: {max(x['longestFlushMs'] for x in lines)} ms.")


if __name__ == "__main__":
    main()
