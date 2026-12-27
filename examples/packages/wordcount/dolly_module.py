"""Write a Dolly module in Python.

Copy this file into your package, next to your program. It needs Python 3.11 or
newer and nothing else.

    import dolly_module

    module = dolly_module.Module(inputs={"x": ["json"]}, outputs={"y": ["json"]})

    @module.on_message("x", sends="y")
    def double(step):
        step.state = (step.state or 0) + 1              # how many so far
        step.send("y", {"v": step.message.data["v"] * 2})

    module.run()

A handler works on one *step*. When it returns, three things are saved together
or not at all: the new state, the removal of the message it was called for, and
the message it sent. If the program dies first, none of them happened and the
handler is called again after the restart.

The full guide is docs/module-guide.md in the Dolly repository.
"""

from __future__ import annotations

import base64
import copy
import io
import json
import os
import socket
import struct
import sys
import threading
import time
from collections import deque
from concurrent.futures import Future, ThreadPoolExecutor
from typing import Any, BinaryIO, Callable, Iterable, NamedTuple

__all__ = [
    "BYTES", "Action", "Attachment", "Connection", "Disconnected", "Message", "Module", "Refused",
    "Step",
]
__version__ = "1.1.0"

#: Format of the entries of a message that are attachments.
BYTES = "bytes/1"

_MAX_FRAME = 1 << 20
_MAX_INTEGER = (1 << 53) - 1
_MAX_WAIT_MS = 60_000
_MAX_IN_FLIGHT = 8
_CHUNK = 65_536


class Refused(Exception):
    """The host refused a request. Nothing was changed."""

    def __init__(self, op: str, code: str, message: str, retry: bool):
        super().__init__(f"{op}: {code}: {message}")
        self.op, self.code, self.message, self.retry = op, code, message, retry


class Disconnected(Exception):
    """The connection to the host ended."""


class Attachment(str):
    """Contents that are too large for a message, such as an image.

    This text is only the *handle*, a name for the contents. It can be sent in
    a message or kept in the state. The contents can be read while the message
    that brought the attachment is waiting, and as long as the module holds it,
    see `Step.hold`.
    """

    _connection: Connection

    def __deepcopy__(self, memo: dict[int, Any]) -> Attachment:
        return self

    def read(self, offset: int = 0, length: int | None = None) -> bytes:
        """Returns the contents, or a part of them."""
        parts = []
        while length is None or length > 0:
            wanted = _CHUNK if length is None else min(length, _CHUNK)
            part = {"attachment": str(self), "offset": offset, "length": wanted}
            answer = self._connection.request("read", part)
            data = base64.b64decode(answer["data"])
            parts.append(data)
            offset += len(data)
            if length is not None:
                length -= len(data)
            if not data or offset >= answer["size"]:
                break
        return b"".join(parts)


class Action(NamedTuple):
    """What an operator asked the module to do."""

    name: str
    values: dict[str, Any]


class Message(NamedTuple):
    """The first waiting message of an input."""

    port: str
    #: Identifies the message. The same after a restart, so it can serve as a
    #: key that keeps an external effect from happening twice.
    ref: str
    #: Entries in a format this input accepts. Those in the format ``bytes/1``
    #: are `Attachment`.
    data: dict[str, Any]
    #: Format of every entry in ``data``.
    type: dict[str, str]
    #: Plain-text descriptions the sender added.
    alt: dict[str, str]
    #: Entries that exist but have a format this input does not accept.
    missing: list[str]


def _check(value: Any, path: str) -> None:
    """Finds what JSON or the host would reject, while the caller is known."""
    if isinstance(value, dict):
        for key, item in value.items():
            if not isinstance(key, str):
                raise TypeError(f"{path}: key {key!r} is not a string")
            _check(item, f"{path}[{key!r}]")
    elif isinstance(value, (list, tuple)):
        for i, item in enumerate(value):
            _check(item, f"{path}[{i}]")
    elif isinstance(value, int) and abs(value) > _MAX_INTEGER:
        raise ValueError(f"{path}: {value} exceeds the exact integer range; send it as a string")


def _encode(value: Any) -> str:
    return json.dumps(value, allow_nan=False, ensure_ascii=False, separators=(",", ":"))


class Connection:
    """Requests to the host. May be used from several threads.

    Most modules only need `Module`. The operations are described in
    docs/protocol.md.
    """

    def __init__(self, reader, writer):
        self._reader, self._writer = reader, writer
        self._lock = threading.Lock()
        self._slots = threading.BoundedSemaphore(_MAX_IN_FLIGHT)
        self._open: dict[int, tuple[str, Future]] = {}
        self._last_id = 0
        self._closed: Exception | None = None
        #: Called on the reading thread for every notice from the host.
        self.on_event: Callable[[str], None] = lambda name: None
        threading.Thread(target=self._read, name="dolly-reader", daemon=True).start()

    @classmethod
    def standard(cls) -> Connection:
        """Uses the pipes the host connected to this process.

        They are moved to private descriptors first. Afterwards `print` writes
        to the log instead of damaging the protocol.
        """
        reader = os.fdopen(os.dup(0), "rb")
        writer = os.fdopen(os.dup(1), "wb")
        null = os.open(os.devnull, os.O_RDONLY)
        os.dup2(null, 0)
        os.close(null)
        sys.stdout.flush()
        os.dup2(2, 1)
        sys.stdout.reconfigure(line_buffering=True)
        return cls(reader, writer)

    def submit(self, op: str, parameters: dict[str, Any] | None = None) -> Future:
        """Sends a request without waiting. The result is the ``ok`` part."""
        future: Future = Future()
        self._slots.acquire()
        with self._lock:
            try:
                if self._closed:
                    raise self._closed
                self._last_id += 1
                body = _encode({"id": self._last_id, "op": op, "p": parameters or {}}).encode()
                if len(body) > _MAX_FRAME:
                    raise Refused(op, "TOO_LARGE", f"the request has {len(body)} bytes", False)
            except BaseException:
                # Nothing was sent, so no answer will release this slot.
                self._slots.release()
                raise
            self._open[self._last_id] = (op, future)
            try:
                self._writer.write(struct.pack(">I", len(body)) + body)
                self._writer.flush()
            except OSError:
                pass  # The reading thread notices the end and reports it.
        return future

    def request(self, op: str, parameters: dict[str, Any] | None = None) -> dict[str, Any]:
        """Sends a request and waits for its answer.

        For a message reference from ``apply``, the ``status`` field of
        ``request("status", {"ref": reference})`` is ``queued``, ``published``,
        ``expired`` or ``unknown``. An expired receipt says nothing about delivery.
        """
        return self.submit(op, parameters).result()

    def attachment(self, handle: str) -> Attachment:
        """The attachment with this handle, for example from the state."""
        attachment = Attachment(handle)
        attachment._connection = self
        return attachment

    def _read(self) -> None:
        reason = "the host closed the connection"
        try:
            while header := self._reader.read(4):
                (size,) = struct.unpack(">I", header)
                body = self._reader.read(size)
                if not 0 < size <= _MAX_FRAME or len(body) < size:
                    reason = "the host sent an incomplete frame"
                    break
                self._deliver(json.loads(body))
        except (OSError, ValueError, struct.error) as e:
            reason = str(e)
        with self._lock:
            self._closed = Disconnected(reason)
            left, self._open = self._open, {}
        for _, future in left.values():
            self._slots.release()
            if future.set_running_or_notify_cancel():
                future.set_exception(self._closed)
        self.on_event("disconnected")

    def _deliver(self, frame: dict[str, Any]) -> None:
        if "event" in frame:
            self.on_event(frame["event"])
            return
        with self._lock:
            op, future = self._open.pop(frame["id"])
        self._slots.release()
        # Cancelling a future does not cancel the request on the wire.
        if not future.set_running_or_notify_cancel():
            return
        if "ok" in frame:
            future.set_result(frame["ok"])
        else:
            e = frame["error"]
            error = Refused(op, e["code"], e.get("message", ""), e.get("retry", False))
            future.set_exception(error)


class Step:
    """What a handler sees and decides. Saved as a whole when it returns."""

    def __init__(
        self,
        module: Module,
        state: Any,
        message: Message | None = None,
        action: Action | None = None,
        held: Iterable[str] = (),
    ):
        self._module = module
        #: The saved state of this module: any JSON value, ``None`` at first.
        #: Change it in place or assign a new value.
        self.state = state
        #: The message this step is about, if there is one.
        self.message = message
        #: What an operator asked for, in handlers for actions.
        self.action = action
        self._held_before = set(held)
        self._held = set(held)
        self._kept = False
        self._sent: tuple[str, dict[str, Any]] | None = None
        #: Reader-local identifiers for the sending module and output, when available.
        self.source: dict[str, str] | None = None
        self._read: dict[str, list[dict[str, Any]]] = {}
        self._current: dict[str, Any] = {}

    def current(self, port: str) -> list[dict[str, Any]]:
        """Read this input without consuming anything. Repeated reads in a step agree."""
        if port not in self._read:
            self._read[port] = self._module.connection.request("current", {"in": port})["values"]
        return copy.deepcopy(self._read[port])

    def set_current(self, port: str, value: Any) -> None:
        """Update an output's current value with this step. None withdraws it."""
        if port not in self._module.outputs:
            raise ValueError(f"{port!r} is not an output of this module")
        _check(value, "current")
        self._current[port] = copy.deepcopy(value)

    def send(
        self,
        port: str,
        data: dict[str, Any],
        type: dict[str, str] | None = None,
        alt: dict[str, str] | None = None,
    ) -> None:
        """Sends a message when the step is saved. At most one per step.

        ``type`` names the format of entries that are neither plain text nor
        plain JSON. ``alt`` describes entries for readers that do not know
        their format. An `Attachment` needs no ``type``. Nothing is sent if the
        output is not connected.
        """
        if self._sent:
            raise RuntimeError("a step can send one message; keep the rest in the state")
        if port not in self._module.outputs:
            raise ValueError(f"{port!r} is not an output of this module")
        value: dict[str, Any] = {"data": data}
        type = {k: BYTES for k, v in data.items() if isinstance(v, Attachment)} | (type or {})
        if type:
            value["type"] = type
        if alt:
            value["alt"] = alt
        _check(value, "message")
        self._sent = (port, copy.deepcopy(value))

    def keep(self) -> None:
        """Leaves the message waiting. The handler is called for it again
        after something else changed."""
        self._kept = True

    @property
    def held(self) -> list[Attachment]:
        """The attachments this module holds."""
        return [self._module.connection.attachment(handle) for handle in sorted(self._held)]

    def hold(self, attachment: str) -> None:
        """Keeps an attachment readable for this module from this step on, also
        after a restart, until `release`."""
        self._held.add(str(attachment))

    def release(self, attachment: str) -> None:
        """Ends `hold`. Contents that nobody needs any more are deleted."""
        self._held.discard(str(attachment))


Handler = Callable[[Step], None]


def _can_send(now: dict[str, Any], output: str, take_input: str | None) -> bool:
    if output in now["writable"]:
        return True
    reply = now.get("reply")
    return (take_input is not None and reply is not None
            and take_input in reply["in"] and output in reply["out"])


class _Source:
    """Something that can cause a step."""

    def __init__(
        self,
        handler: Handler,
        port: str | None = None,
        sends: str | None = None,
        action: str | None = None,
    ):
        self.handler, self.port, self.sends, self.action = handler, port, sends, action
        #: Control counter at which the handler had nothing to do.
        self.tried: int | None = None
        self.watch: str | None = None
        self.seen = 0


class Module:
    """Connects handlers to the host and runs them one at a time.

    ``inputs`` and ``outputs`` list the ports from the package manifest with
    the formats read or sent there. The two built-in formats are ``text`` for
    strings and ``json`` for everything else.
    """

    def __init__(
        self,
        inputs: dict[str, list[str]] | None = None,
        outputs: dict[str, list[str]] | None = None,
        *,
        connection: Connection | None = None,
        config: dict[str, Any] | None = None,
    ):
        if config is None:
            number = os.environ.get("DOLLY_CONFIG_FD")
            if number is None:
                raise SystemExit("This program is a Dolly module. Start it with: dolly module test")
            with os.fdopen(int(number), "rb") as f:
                config = json.load(f)
        #: The whole startup configuration.
        self.config = config
        #: Name of this module in its instance.
        self.name: str = config["module"]
        #: Parameters, by field name.
        self.values: dict[str, Any] = config["values"]
        #: Addresses of bound services, by role.
        self.services: dict[str, dict[str, Any]] = config["services"]
        #: Paths of the folders this module was given, by role.
        self.folders: dict[str, str] = config.get("folders", {})
        #: Passwords, keys and similar, by role, without a final line break.
        #: Not part of `config`, so that printing that does not reveal them.
        self.secrets: dict[str, str] = {}
        for role, number in config.get("secrets", {}).items():
            with os.fdopen(number, "rb") as f:  # and closed for programs started later
                self.secrets[role] = f.read().decode().removesuffix("\n").removesuffix("\r")
        #: Sockets that already accept connections, by role.
        self.listeners: dict[str, socket.socket] = {}
        for role, given in config.get("listeners", {}).items():
            self.listeners[role] = socket.socket(fileno=given["fd"])
            self.listeners[role].set_inheritable(False)
        self.inputs, self.outputs = inputs or {}, outputs or {}
        self.connection = connection or Connection.standard()
        self._sources: list[_Source] = []
        self._next_source = 0
        self._starting: list[Handler] = []
        self._ending: list[Handler] = []
        self._soon: deque[Handler] = deque()
        #: Pending timers: time, handler, seconds between calls or None.
        self._timers: list[tuple[float, Handler, float | None]] = []
        self._alarm_at: float | None = None
        self._background = 0
        self._pool: ThreadPoolExecutor | None = None
        self._changed = threading.Condition()
        self._stopping = False
        self._waiting: Future | None = None

    # ----- what can cause a step -----

    def on_message(self, port: str, sends: str | None = None) -> Callable[[Handler], Handler]:
        """Calls the handler for the first waiting message of an input.

        If the handler sends to an output, name it in ``sends``. It is then
        called when the output has room, including room available only if
        this step consumes the message. Calling `keep` gives up that option.
        """
        if port not in self.inputs:
            raise ValueError(f"{port!r} is not an input of this module")
        return self._register(port, sends)

    def on_change(self, port: str, sends: str | None = None) -> Callable[[Handler], Handler]:
        """Read initial values, if any, and changes, including the last withdrawal."""
        if port not in self.inputs:
            raise ValueError(f"{port!r} is not an input of this module")
        register = self._register(None, sends)

        def add(handler: Handler) -> Handler:
            register(handler)
            self._sources[-1].watch = port
            return handler

        return add

    def on_writable(self, port: str) -> Callable[[Handler], Handler]:
        """Calls the handler while an output has room. If it does not send
        anything it is called again after something changed."""
        return self._register(None, port)

    def on_action(self, name: str, sends: str | None = None) -> Callable[[Handler], Handler]:
        """Calls the handler when an operator asks for this action. Every action
        in the package manifest needs one. What was asked is in `Step.action`,
        and is done when the step is saved."""
        return self._register(None, sends, name)

    def _register(
        self, port: str | None, sends: str | None, action: str | None = None
    ) -> Callable[[Handler], Handler]:
        if sends is not None and sends not in self.outputs:
            raise ValueError(f"{sends!r} is not an output of this module")

        def add(handler: Handler) -> Handler:
            self._sources.append(_Source(handler, port, sends, action))
            return handler

        return add

    def on_start(self, handler: Handler) -> Handler:
        """Calls the handler once per process, before any other."""
        self._starting.append(handler)
        return handler

    def on_stop(self, handler: Handler) -> Handler:
        """Calls the handler before an orderly end. Not called after a crash."""
        self._ending.append(handler)
        return handler

    def every(self, seconds: float) -> Callable[[Handler], Handler]:
        """Calls the handler repeatedly. Calls that are overdue are not made up for."""

        def add(handler: Handler) -> Handler:
            self._timers.append((time.monotonic() + seconds, handler, seconds))
            return handler

        return add

    def call_later(self, seconds: float, handler: Handler) -> None:
        """Calls the handler once, later. Forgotten when the process ends: to
        survive a restart, keep the time in the state and use `on_start`."""
        with self._changed:
            self._timers.append((time.monotonic() + seconds, handler, None))
            self._changed.notify_all()

    def call_soon(self, handler: Handler) -> None:
        """Calls the handler as one of the next steps. May be used from any thread."""
        with self._changed:
            self._soon.append(handler)
            self._changed.notify_all()

    def in_background(
        self, work: Callable[[], Any], then: Callable[[Step, Future], None]
    ) -> None:
        """Runs ``work`` on another thread while the module continues.

        ``then(step, result)`` is called with the finished future. Unfinished
        work is lost when the process ends: record what has to be repeated in
        the state before, and start it again in `on_start`.
        """
        if self._pool is None:
            self._pool = ThreadPoolExecutor(max_workers=8, thread_name_prefix="dolly-work")
        with self._changed:
            self._background += 1

        def finished(future: Future) -> None:
            with self._changed:
                self._background -= 1
                self._soon.append(lambda step: then(step, future))
                self._changed.notify_all()

        self._pool.submit(work).add_done_callback(finished)

    def store_attachment(self, contents: bytes | BinaryIO) -> Attachment:
        """Stores contents that are too large for a message, up to 1 GiB.

        ``contents`` is bytes or an open binary file, which is read from its
        current position. Send the result or `Step.hold` it: otherwise it is
        deleted when this process ends. May be used from any thread.
        """
        if isinstance(contents, (bytes, bytearray, memoryview)):
            contents = io.BytesIO(contents)
        start = contents.tell()
        size = contents.seek(0, os.SEEK_END) - start
        contents.seek(start)
        handle = self._patiently("begin", {"size": size})["attachment"]
        for offset in range(0, size, _CHUNK):
            data = contents.read(min(_CHUNK, size - offset))
            data = base64.b64encode(data).decode()
            self._patiently("put", {"attachment": handle, "offset": offset, "data": data})
        return self.connection.attachment(handle)

    def _patiently(self, op: str, parameters: dict[str, Any]) -> dict[str, Any]:
        """Waits while there is no room, unless the module is told to stop."""
        pause = 0.01
        while True:
            try:
                return self.connection.request(op, parameters)
            except Refused as e:
                if not e.retry or self._stopping:
                    raise
            time.sleep(pause)
            pause = min(pause * 2, 1.0)

    def attachment(self, handle: str) -> Attachment:
        """The attachment with this handle, for example from the state."""
        return self.connection.attachment(handle)

    def connected(self, port: str) -> bool:
        """Whether an input or output is connected to anything in this instance."""
        ends = self.config["connected"]
        return port in ends["in"] or port in ends["out"]

    def stop(self) -> None:
        """Ends `run` after the current step. May be used from any thread."""
        with self._changed:
            self._stopping = True
            self._changed.notify_all()

    # ----- the loop -----

    def run(self) -> None:
        """Runs until the host stops the module. Call this last."""
        self.connection.on_event = self._notice
        able = {s.action for s in self._sources}
        if missing := [a for a in self.config.get("actions", []) if a not in able]:
            raise SystemExit(f"no handler for the actions {missing}, see Module.on_action")
        ports = {"in": self.inputs, "out": self.outputs}
        features = ["events/1", "actions/1", BYTES, "current/1"]
        hello = {"major": 1, "minor": 0, "features": features, **ports}
        answer = self.connection.request("hello", hello)
        if any(s.watch for s in self._sources) and "current/1" not in answer.get("features", ()):
            raise RuntimeError("This host does not support current/1")
        self._fixed = {"gen": answer["gen"], "rev": answer["rev"]}
        for handler in self._starting:
            self._step(self.connection.request("get"), handler)
        # An on-demand module ends after this time without work.
        linger = 5.0 if self.config.get("start") == "on-demand" else None
        idle_since = time.monotonic()
        while not self._stopping:
            now = self.connection.request("get")
            if self._run_one(now):
                idle_since = time.monotonic()
                continue
            limit = None
            if linger is not None and not self._timers and not self._background:
                limit = idle_since + linger
                if time.monotonic() >= limit:
                    break
            self._sleep(now["clock"], limit)
        for handler in self._ending:
            self._step(self.connection.request("get"), handler)
        self.connection.request("bye")

    def _notice(self, name: str) -> None:
        if name in ("stopping", "disconnected"):
            self.stop()

    def _run_one(self, now: dict[str, Any]) -> bool:
        """Performs at most one step. Every cause gets its turn."""
        for offset in range(len(self._sources) + 2):
            i = (self._next_source + offset) % (len(self._sources) + 2)
            if i < len(self._sources):
                done = self._try_source(self._sources[i], now)
            elif i == len(self._sources):
                done = bool(self._soon) and self._step(now, self._soon.popleft())
            else:
                done = self._run_timer(now)
            if done:
                self._next_source = i + 1
                return True
        return False

    def _try_source(self, source: _Source, now: dict[str, Any]) -> bool:
        clock = now["clock"]
        produces = source.port is None and source.action is None and source.watch is None
        blocked = source.sends and not _can_send(now, source.sends, source.port) and (
            produces or source.sends in self.config["connected"]["out"]
        )
        if blocked or source.tried == clock:
            return False
        if source.watch is not None:
            port = source.watch
            if now.get("current", {}).get(port, 0) == source.seen:
                return False
            snapshot = self.connection.request("current", {"in": port})
            # The last value can disappear between get and current.
            if snapshot["version"] == source.seen:
                return False
            source.seen = snapshot["version"]
            return self._step(now, source.handler, snapshot=(port, snapshot["values"]))
        if source.action is not None:
            asked = now.get("action")
            if not asked or asked["name"] != source.action:
                return False
            action = Action(asked["name"], asked["values"])
            return self._step(now, source.handler, None, asked["token"], source, action)
        if source.port is not None:
            if source.port not in now["ready"]:
                return False
            head = self.connection.request("peek", {"in": source.port})
            if head.get("empty"):
                return False
            # The first message or the room available for sending may have changed.
            if (head["clock"] != clock and source.sends is not None
                    and source.sends in self.config["connected"]["out"]):
                now = self.connection.request("get")
                if not _can_send(now, source.sends, source.port):
                    # End this round so no other handler runs on the stale view.
                    return True
            data = {
                key: self.attachment(value) if head["type"][key] == BYTES else value
                for key, value in head["data"].items()
            }
            message = Message(
                source.port, head["ref"], data, head["type"], head["alt"], head["missing"]
            )
            return self._step(now, source.handler, message, head["token"], source, origin=head.get("source"))
        return self._step(now, source.handler, None, None, source)

    def _run_timer(self, now: dict[str, Any]) -> bool:
        with self._changed:
            self._timers.sort(key=lambda t: t[0])
            if not self._timers or self._timers[0][0] > time.monotonic():
                return False
            _, handler, period = self._timers.pop(0)
            if period is not None:
                self._timers.append((time.monotonic() + period, handler, period))
        return self._step(now, handler)

    def _step(
        self,
        now: dict[str, Any],
        handler: Handler,
        message: Message | None = None,
        token: str | None = None,
        source: _Source | None = None,
        action: Action | None = None,
        origin: dict[str, str] | None = None,
        snapshot: tuple[str, list[dict[str, Any]]] | None = None,
    ) -> bool:
        before = _encode(now["state"])
        step = Step(self, now["state"], message, action, now.get("held", ()))
        step.source = origin
        if snapshot:
            step._read[snapshot[0]] = snapshot[1]
        handler(step)
        _check(step.state, "state")
        command: dict[str, Any] = {**self._fixed, "n": now["v"] + 1, "state": step.state}
        if token is not None and not step._kept:
            command["take"] = token
        if step._sent and step._sent[0] in self.config["connected"]["out"]:
            command["send"] = {"out": step._sent[0], "value": step._sent[1]}
        if step._held != step._held_before:
            command["hold"] = sorted(step._held)
        if step._current:
            command["current"] = step._current
        moves = any(part in command for part in ("take", "send", "hold", "current"))
        saves = moves or _encode(step.state) != before
        if source and "take" not in command and "send" not in command:
            # Do not call again until something other than this step changed.
            source.tried = now["clock"] + int(saves)
        if saves:
            take_input = message.port if message is not None and "take" in command else None
            self._save(command, take_input)
        return True

    def _save(self, command: dict[str, Any], take_input: str | None) -> None:
        """Repeats the identical command until it is stored. Gives up when the
        module is told to stop: the step then never happened."""
        last_retry = None
        pause = 0.01
        while True:
            try:
                self.connection.request("apply", command)
                return
            except Refused as e:
                if not e.retry:
                    raise
                if self._stopping:
                    return
                full = e.code == "WOULD_BLOCK"
            if full:
                # A change elsewhere may wake us while this send still has no room.
                while not self._stopping:
                    now = self.connection.request("get")
                    if _can_send(now, command["send"]["out"], take_input):
                        break
                    self._wait_for_change(now["clock"], None, lambda: self._stopping)
                else:
                    return
                # Space can return within one batch without a clock change.
                # Retry once immediately, then back off on the same view.
                if now["clock"] != last_retry:
                    last_retry = now["clock"]
                    pause = 0.01
                    continue
            time.sleep(pause)
            pause = min(pause * 2, 1.0)

    def _sleep(self, clock: int, limit: float | None) -> None:
        with self._changed:
            wanted = min((t[0] for t in self._timers), default=None)
            if self._background and wanted is None:
                # A pending alarm tells the host that this module is not idle.
                wanted = self._alarm_at or time.monotonic() + 3600.0
        if wanted != self._alarm_at:
            after = None
            if wanted is not None:
                after = max(0, int((wanted - time.monotonic()) * 1000) + 1)
                after = min(after, 86_400_000)
            self.connection.request("wake", {"afterMs": after})
            self._alarm_at = wanted
        self._wait_for_change(clock, limit, self._has_news)
        if wanted is not None and time.monotonic() >= wanted:
            self._alarm_at = None

    def _has_news(self) -> bool:
        """Whether another thread left something to do."""
        first = min((t[0] for t in self._timers), default=self._alarm_at)
        return self._stopping or bool(self._soon) or first != self._alarm_at

    def _wait_for_change(
        self, clock: int, limit: float | None, local: Callable[[], bool]
    ) -> None:
        """Returns when the host's counter differs from ``clock``, when
        ``local`` holds, or at ``limit``."""
        if self._waiting is None:
            wait = {"seen": clock, "timeoutMs": _MAX_WAIT_MS}
            self._waiting = self.connection.submit("wait", wait)
            self._waiting.add_done_callback(lambda _: self._wake_loop())
        waiting = self._waiting
        with self._changed:
            while not (waiting.done() or local()):
                left = None if limit is None else limit - time.monotonic()
                if left is not None and left <= 0:
                    return
                self._changed.wait(left)
        if waiting.done():
            self._waiting = None
            waiting.result()

    def _wake_loop(self) -> None:
        with self._changed:
            self._changed.notify_all()
