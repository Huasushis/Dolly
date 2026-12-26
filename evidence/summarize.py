"""Prints the results of the benchmark as Markdown tables.

    python3 evidence/summarize.py evidence/benchmark.jsonl
"""

import json
import statistics
import sys
from collections import defaultdict

STAGES = {"queueToSave": "until saved", "saveToPublish": "until on the hub",
          "publishToReceive": "until received", "receiveToConsume": "until consumed"}
PATTERNS = ["steady 30%", "steady 70%", "steady 110%", "burst 30%", "slow receiver"]


def middle(group, key):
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


def main():
    with open(sys.argv[1]) as file:
        machine, *lines = map(json.loads, file)
    groups = defaultdict(list)
    for line in lines:
        groups[line["pairs"], line["bytes"], line["pattern"]].append(line)
    sizes = sorted({(p, b) for p, b, _ in groups})
    print(json.dumps(machine), "\n")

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
    table(["Pairs", "Bytes", *PATTERNS],
          [[p, b, *(times(groups[p, b, x], "total", ["p50", "p95", "p99"]) for x in PATTERNS)]
           for p, b in sizes])

    print("### Where the time goes at 70 %\n")
    print("Milliseconds, p50 / p99.\n")
    table(["Pairs", "Bytes", *STAGES.values()],
          [[p, b, *(times(groups[p, b, "steady 70%"], s, ["p50", "p99"]) for s in STAGES)]
           for p, b in sizes])

    print("### Overload at 110 %\n")
    table(["Pairs", "Bytes", "Messages/s", "Most waiting messages", "Longest time to drain ms"],
          [[p, b, middle(g, "perSecond"), max(x["peakWaiting"] for x in g),
            max(x["drainMs"] for x in g)]
           for p, b in sizes for g in [groups[p, b, "steady 110%"]]])

    print(f"{len(lines)} runs, {sum(x['messages'] for x in lines)} messages, each consumed once. "
          f"Failed transactions: {sum(x['failed'] for x in lines)}. "
          f"Grants without effect: {sum(x['idleGrants'] for x in lines)}. "
          f"Longest single step: {max(x['longestStepMs'] for x in lines)} ms. "
          f"Longest flush: {max(x['longestFlushMs'] for x in lines)} ms.")


if __name__ == "__main__":
    main()
