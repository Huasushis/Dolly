"""One cancelled or invalid Python request must not block other requests."""

import json
import socket
import struct
import sys
import threading
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "sdk/python"))
from dolly_module import Connection, Disconnected


def check():
    client, host = socket.socketpair()
    with client, host, client.makefile("rwb") as stream, host.makefile("rwb") as peer:
        connection = Connection(stream, stream)
        closed = threading.Event()
        connection.on_event = lambda name: closed.set() if name == "disconnected" else None

        def answer(value):
            size, = struct.unpack(">I", peer.read(4))
            request = json.loads(peer.read(size))
            body = json.dumps({"id": request["id"], "ok": value}).encode()
            peer.write(struct.pack(">I", len(body)) + body)
            peer.flush()

        cancelled = connection.submit("get")
        valid = connection.submit("get")
        assert cancelled.cancel()
        answer({"clock": 1})
        answer({"clock": 2})
        assert valid.result(timeout=2) == {"clock": 2}
        assert cancelled.cancelled()

        for bad in (object(), float("nan"), "\ud800"):
            try:
                connection.submit("apply", {"state": bad})
            except (TypeError, ValueError):
                pass
            else:
                raise AssertionError("expected an encoding error")
        # All eight slots must be usable before the first answer arrives.
        batch = [connection.submit("get") for _ in range(8)]
        for clock in range(8):
            answer({"clock": clock})
        for clock, future in enumerate(batch):
            assert future.result(timeout=2) == {"clock": clock}

        for status in ("queued", "published", "expired", "unknown"):
            receipt = connection.submit("status", {"ref": "message"})
            answer({"clock": 10, "status": status})
            assert receipt.result(timeout=2)["status"] == status

        cancelled = connection.submit("get")
        valid = connection.submit("get")
        assert cancelled.cancel()
        host.shutdown(socket.SHUT_WR)
        assert closed.wait(2)
        assert cancelled.cancelled() and isinstance(valid.exception(timeout=2), Disconnected)


if __name__ == "__main__":
    check()
    print("Python continued after cancellation and encoding errors")
