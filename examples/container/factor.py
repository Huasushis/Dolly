"""A tiny service: answers the line `SCALE/1` with `SCALE/1 3`."""

import argparse
import signal
import socketserver
import sys


class Answer(socketserver.StreamRequestHandler):
    timeout = 5

    def handle(self):
        if self.rfile.readline(64) == b"SCALE/1\n":
            self.wfile.write(b"SCALE/1 %d\n" % arguments.factor)


class Server(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True


parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--listen", default="127.0.0.1")
parser.add_argument("--port", type=int, default=17800)
parser.add_argument("--factor", type=int, default=3)
arguments = parser.parse_args()
# As the first process of a container it would otherwise ignore the request to stop.
signal.signal(signal.SIGTERM, lambda *_: sys.exit())
with Server((arguments.listen, arguments.port), Answer) as server:
    print("listening on", *server.server_address, flush=True)
    server.serve_forever()
