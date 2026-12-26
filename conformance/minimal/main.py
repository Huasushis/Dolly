import json
import os
import struct
import sys

with os.fdopen(int(os.environ["DOLLY_CONFIG_FD"])) as f:
    config = json.load(f)
last_id = 0


def ask(op, **p):
    global last_id
    last_id += 1
    body = json.dumps({"id": last_id, "op": op, "p": p}).encode()
    sys.stdout.buffer.write(struct.pack(">I", len(body)) + body)
    sys.stdout.buffer.flush()
    header = sys.stdin.buffer.read(4)
    if not header:
        sys.exit()  # The host is stopping.
    answer = json.loads(sys.stdin.buffer.read(*struct.unpack(">I", header)))
    if "error" in answer:
        raise RuntimeError(answer["error"])
    return answer["ok"]


hello = ask("hello", major=1, minor=0, features=[], **{"in": {"x": ["json"]}, "out": {}})
while True:
    now = ask("get")
    if "x" in now["ready"]:
        head = ask("peek", **{"in": "x"})
        total = (now["state"] or 0) + head["data"]["v"]
        ask("apply", gen=hello["gen"], rev=hello["rev"], n=now["v"] + 1,
            state=total, take=head["token"])
    else:
        ask("wait", seen=now["clock"], timeoutMs=60000)
