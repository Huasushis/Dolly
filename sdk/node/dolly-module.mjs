/**
 * Write a Dolly module in JavaScript.
 *
 * Copy this file into your package, next to your program. It needs Node.js 20
 * or newer and nothing else.
 *
 *     import { Module } from "./dolly-module.mjs";
 *
 *     const module = new Module({ inputs: { x: ["json"] }, outputs: { y: ["json"] } });
 *
 *     module.onMessage("x", { sends: "y" }, (step) => {
 *       step.state = (step.state ?? 0) + 1; // how many so far
 *       step.send("y", { v: step.message.data.v * 2 });
 *     });
 *
 *     await module.run();
 *
 * A handler works on one *step*. When it returns (or its promise resolves),
 * three things are saved together or not at all: the new state, the removal
 * of the message it was called for, and the message it sent. If the program
 * dies first, none of them happened and the handler is called again after the
 * restart. Handlers never overlap.
 *
 * The full guide is docs/module-guide.md in the Dolly repository.
 */

import fs from "node:fs";
import { Console } from "node:console";

export const VERSION = "1.1.0";

const MAX_FRAME = 1 << 20;
const MAX_WAIT_MS = 60_000;
const MAX_IN_FLIGHT = 8;
const CHUNK = 65_536;

/** Format of the entries of a message that are attachments. */
export const BYTES = "bytes/1";

/** The host refused a request. Nothing was changed. */
export class Refused extends Error {
  constructor(op, { code, message = "", retry = false }) {
    super(`${op}: ${code}: ${message}`);
    this.name = "Refused";
    Object.assign(this, { op, code, retry });
  }
}

/** The connection to the host ended. */
export class Disconnected extends Error {
  constructor(message) {
    super(message);
    this.name = "Disconnected";
  }
}

/**
 * Contents that are too large for a message, such as an image.
 *
 * `handle` is a name for the contents. The attachment can be sent in a message
 * or kept in the state, which stores the handle. The contents can be read while
 * the message that brought it is waiting, and as long as the module holds it,
 * see `Step.hold`.
 */
export class Attachment {
  #connection;

  constructor(connection, handle) {
    this.#connection = connection;
    this.handle = handle;
  }

  toJSON() {
    return this.handle;
  }

  toString() {
    return this.handle;
  }

  /** Resolves with the contents, or a part of them, as a `Buffer`. */
  async read(offset = 0, length = Infinity) {
    const parts = [];
    while (length > 0) {
      const answer = await this.#connection.request("read", {
        attachment: this.handle, offset, length: Math.min(length, CHUNK),
      });
      const data = Buffer.from(answer.data, "base64");
      parts.push(data);
      offset += data.length;
      length -= data.length;
      if (data.length === 0 || offset >= answer.size) break;
    }
    return Buffer.concat(parts);
  }
}

/** Finds what JSON or the host would reject, while the caller is known. */
function check(value, path) {
  switch (typeof value) {
    case "string":
      if (!value.isWellFormed()) throw new TypeError(`${path}: not valid Unicode`);
      return;
    case "boolean":
      return;
    case "number":
      if (!Number.isFinite(value)) throw new RangeError(`${path}: ${value} is not finite`);
      if (Number.isInteger(value) && !Number.isSafeInteger(value) && Math.abs(value) < 1e21) {
        throw new RangeError(`${path}: ${value} exceeds the exact integer range; use a string`);
      }
      return;
    case "object":
      if (value === null || value instanceof Attachment) return;
      if (Array.isArray(value)) {
        for (let i = 0; i < value.length; i++) check(value[i], `${path}[${i}]`);
        return;
      }
      if (![Object.prototype, null].includes(Object.getPrototypeOf(value))) {
        throw new TypeError(`${path}: only plain objects can be saved or sent`);
      }
      for (const [k, v] of Object.entries(value)) {
        check(k, `${path} key`);
        check(v, `${path}[${JSON.stringify(k)}]`);
      }
      return;
    default:
      throw new TypeError(`${path}: ${typeof value} cannot be saved or sent`);
  }
}

/**
 * Requests to the host. Most modules only need `Module`. The operations are
 * described in docs/protocol.md.
 */
export class Connection {
  #writer;
  #open = new Map();
  #lastId = 0;
  #closed = null;
  #queued = [];
  /** Called for every notice from the host. */
  onEvent = () => {};

  constructor(reader, writer) {
    this.#writer = writer;
    writer.on?.("error", () => {});
    this.#read(reader);
  }

  /**
   * Uses the pipes the host connected to this process. Afterwards
   * `console.log` writes to the log instead of damaging the protocol.
   */
  static standard() {
    globalThis.console = new Console(process.stderr, process.stderr);
    const writer = { write: process.stdout.write.bind(process.stdout), on() {} };
    process.stdout.on("error", () => {});
    process.stdout.write = process.stderr.write.bind(process.stderr);
    return new Connection(process.stdin, writer);
  }

  /**
   * Sends a request. Resolves with the `ok` part of the answer.
   * For a message reference from `apply`, the `status` field returned by
   * `await request("status", { ref })` is `queued`, `published`, `expired` or
   * `unknown`. An expired receipt says nothing about delivery.
   */
  request(op, parameters = {}) {
    return new Promise((resolve, reject) => {
      this.#queued.push({ op, parameters, resolve, reject });
      this.#send();
    });
  }

  #send() {
    while (this.#queued.length > 0 && (this.#closed || this.#open.size < MAX_IN_FLIGHT)) {
      const { op, parameters, resolve, reject } = this.#queued.shift();
      if (this.#closed) {
        reject(this.#closed);
        continue;
      }
      const id = ++this.#lastId;
      let body;
      try {
        body = Buffer.from(JSON.stringify({ id, op, p: parameters }));
      } catch (error) {
        // Queued requests may be encoded later by the reader.
        reject(error);
        continue;
      }
      if (body.length > MAX_FRAME) {
        const message = `the request has ${body.length} bytes`;
        reject(new Refused(op, { code: "TOO_LARGE", message }));
        continue;
      }
      this.#open.set(id, { op, resolve, reject });
      const header = Buffer.alloc(4);
      header.writeUInt32BE(body.length);
      this.#writer.write(Buffer.concat([header, body]));
    }
  }

  async #read(reader) {
    let reason = "the host closed the connection";
    try {
      let pending = [];
      let size = 0;
      for await (const chunk of reader) {
        pending.push(chunk);
        size += chunk.length;
        while (size >= 4) {
          let all = pending.length === 1 ? pending[0] : Buffer.concat(pending);
          const length = all.readUInt32BE(0);
          if (length === 0 || length > MAX_FRAME) throw new Error("the host sent a bad frame");
          pending = [all];
          if (size < 4 + length) break;
          this.#deliver(JSON.parse(all.toString("utf8", 4, 4 + length)));
          all = all.subarray(4 + length);
          pending = [all];
          size = all.length;
        }
      }
    } catch (error) {
      reason = error.message;
    }
    this.#closed = new Disconnected(reason);
    for (const { reject } of this.#open.values()) reject(this.#closed);
    this.#open.clear();
    this.#send();
    this.onEvent("disconnected");
  }

  #deliver(frame) {
    if ("event" in frame) {
      this.onEvent(frame.event);
      return;
    }
    const { op, resolve, reject } = this.#open.get(frame.id);
    this.#open.delete(frame.id);
    if ("ok" in frame) resolve(frame.ok);
    else reject(new Refused(op, frame.error));
    this.#send();
  }
}

/** What a handler sees and decides. Saved as a whole when it returns. */
export class Step {
  #module;
  kept = false;
  sent = null;
  /** Handles of the attachments this module holds. */
  held;

  constructor(module, state, message = null, action = null, held = []) {
    this.#module = module;
    this.held = new Set(held);
    /** The saved state of this module: any JSON value, `null` at first. */
    this.state = state;
    /**
     * The message this step is about, or `null`:
     * `port`, `ref` (the same after a restart, so it can serve as a key that
     * keeps an external effect from happening twice), `data`, `type`,
     * `alt`, and `missing` (entries in a format this input does not accept).
     * Entries in the format `bytes/1` are `Attachment`.
     */
    this.message = message;
    /** What an operator asked for, in handlers for actions: `name`, `values`. */
    this.action = action;
    this.source = null;
    this.changes = new Map();
    this.snapshots = new Map();
  }

  /** Read the values at an input without consuming them. */
  async current(port) {
    if (!this.snapshots.has(port)) {
      this.snapshots.set(port, this.#module.connection.request("current", { in: port }).then(r => r.values));
    }
    return structuredClone(await this.snapshots.get(port));
  }

  /** Commit an output's current value with this step. null withdraws it. */
  setCurrent(port, value) {
    if (!Object.hasOwn(this.#module.outputs, port)) throw new RangeError("Unknown output");
    check(value, "current");
    this.changes.set(port, structuredClone(value));
  }

  /**
   * Sends a message when the step is saved. At most one per step. `type` names
   * the format of entries that are neither plain text nor plain JSON. `alt`
   * describes entries for readers that do not know their format. An
   * `Attachment` needs no `type`. Nothing is sent if the output is not
   * connected.
   */
  send(port, data, { type, alt } = {}) {
    if (this.sent) throw new Error("a step can send one message; keep the rest in the state");
    if (!Object.hasOwn(this.#module.outputs, port)) {
      throw new RangeError(`"${port}" is not an output of this module`);
    }
    const value = { data };
    const attachments = Object.keys(data).filter((k) => data[k] instanceof Attachment);
    type = { ...Object.fromEntries(attachments.map((k) => [k, BYTES])), ...type };
    if (Object.keys(type).length > 0) value.type = type;
    if (alt && Object.keys(alt).length > 0) value.alt = alt;
    check(value, "message");
    this.sent = { out: port, value: JSON.parse(JSON.stringify(value)) };
  }

  /** Leaves the message waiting. The handler is called for it again after
   * something else changed. */
  keep() {
    this.kept = true;
  }

  /** Keeps an attachment readable for this module from this step on, also
   * after a restart, until `release`. */
  hold(attachment) {
    this.held.add(String(attachment));
  }

  /** Ends `hold`. Contents that nobody needs any more are deleted. */
  release(attachment) {
    this.held.delete(String(attachment));
  }
}

/**
 * Connects handlers to the host and runs them one at a time.
 *
 * `inputs` and `outputs` list the ports from the package manifest with the
 * formats read or sent there. The two built-in formats are `text` for strings
 * and `json` for everything else.
 */
export class Module {
  #sources = [];
  #nextSource = 0;
  #starting = [];
  #ending = [];
  #soon = [];
  #timers = [];
  #alarmAt = null;
  #background = 0;
  #stopping = false;
  #waiting = null;
  #notifyLocal = () => {};
  #fixed;

  constructor({ inputs = {}, outputs = {}, connection, config } = {}) {
    if (!config) {
      const number = process.env.DOLLY_CONFIG_FD;
      if (number === undefined) {
        console.error("This program is a Dolly module. Start it with: dolly module test");
        process.exit(1);
      }
      config = JSON.parse(fs.readFileSync(Number(number), "utf8"));
      fs.closeSync(Number(number));
    }
    /** The whole startup configuration. */
    this.config = config;
    /** Name of this module in its instance. */
    this.name = config.module;
    /** Parameters, by field name. */
    this.values = config.values;
    /** Addresses of bound services, by role. */
    this.services = config.services;
    /** Paths of the folders this module was given, by role. */
    this.folders = config.folders ?? {};
    /**
     * Passwords, keys and similar, by role, without a final line break. Not
     * part of `config`, so that printing that does not reveal them.
     */
    this.secrets = {};
    for (const [role, number] of Object.entries(config.secrets ?? {})) {
      this.secrets[role] = fs.readFileSync(number, "utf8").replace(/\r?\n$/, "");
      fs.closeSync(number); // also for programs started later
    }
    /**
     * Sockets that already accept connections, by role. Pass one to `listen`
     * of a server: `server.listen(module.listeners.http)`.
     */
    this.listeners = config.listeners ?? {};
    this.inputs = inputs;
    this.outputs = outputs;
    this.connection = connection ?? Connection.standard();
  }

  // ----- what can cause a step -----

  /**
   * Calls the handler for the first waiting message of an input. If the
   * handler sends to an output, name it in `sends`. It is then only called
   * while the output has room, including room available only if this step
   * consumes the message. Calling `keep` gives up that option.
   */
  onMessage(port, options, handler) {
    if (typeof options === "function") [options, handler] = [{}, options];
    if (!Object.hasOwn(this.inputs, port)) {
      throw new RangeError(`"${port}" is not an input of this module`);
    }
    this.#register({ port, sends: options.sends, handler });
  }

  /** Calls the handler while an output has room. If it does not send anything
   * it is called again after something changed. */
  onWritable(port, handler) {
    this.#register({ sends: port, handler });
  }

  /** Observe the initial non-empty set, then changes and withdrawals. */
  onChange(port, options, handler) {
    if (!Object.hasOwn(this.inputs, port)) throw new RangeError("Unknown input");
    if (typeof options === "function") [options, handler] = [{}, options];
    this.#register({ watch: port, seen: 0, sends: options.sends, handler });
  }

  /**
   * Calls the handler when an operator asks for this action. Every action in
   * the package manifest needs one. What was asked is in `step.action`, and is
   * done when the step is saved. `sends` as for `onMessage`.
   */
  onAction(name, options, handler) {
    if (typeof options === "function") [options, handler] = [{}, options];
    this.#register({ action: name, sends: options.sends, handler });
  }

  #register(source) {
    const { sends } = source;
    if (sends !== undefined && !Object.hasOwn(this.outputs, sends)) {
      throw new RangeError(`"${sends}" is not an output of this module`);
    }
    // `tried` is the control counter at which the handler had nothing to do.
    this.#sources.push({ ...source, tried: null });
  }

  /** Calls the handler once per process, before any other. */
  onStart(handler) {
    this.#starting.push(handler);
  }

  /** Calls the handler before an orderly end. Not called after a crash. */
  onStop(handler) {
    this.#ending.push(handler);
  }

  /** Calls the handler repeatedly. Calls that are overdue are not made up for. */
  every(seconds, handler) {
    this.#timers.push({ at: performance.now() + seconds * 1000, handler, period: seconds * 1000 });
  }

  /** Calls the handler once, later. Forgotten when the process ends: to
   * survive a restart, keep the time in the state and use `onStart`. */
  callLater(seconds, handler) {
    this.#timers.push({ at: performance.now() + seconds * 1000, handler, period: null });
    this.#notifyLocal();
  }

  /** Calls the handler as one of the next steps. */
  callSoon(handler) {
    this.#soon.push(handler);
    this.#notifyLocal();
  }

  /**
   * Lets `work()` run while the module continues, then calls
   * `then(step, { value })` or `then(step, { error })`. Unfinished work is lost
   * when the process ends: record what has to be repeated in the state before,
   * and start it again in `onStart`.
   */
  inBackground(work, then) {
    this.#background++;
    const finished = (result) => {
      this.#background--;
      this.callSoon((step) => then(step, result));
    };
    Promise.resolve()
      .then(work)
      .then((value) => finished({ value }), (error) => finished({ error }));
  }

  /**
   * Stores contents that are too large for a message, a `Buffer` or
   * `Uint8Array` of up to 1 GiB. Send the resulting `Attachment` or `Step.hold`
   * it: otherwise it is deleted when this process ends.
   */
  async storeAttachment(contents) {
    const data = Buffer.from(contents.buffer, contents.byteOffset, contents.byteLength);
    const { attachment } = await this.#patiently("begin", { size: data.length });
    for (let offset = 0; offset < data.length; offset += CHUNK) {
      const chunk = data.toString("base64", offset, Math.min(offset + CHUNK, data.length));
      await this.#patiently("put", { attachment, offset, data: chunk });
    }
    return this.attachment(attachment);
  }

  /** Waits while there is no room, unless the module is told to stop. */
  async #patiently(op, parameters) {
    for (let pause = 10; ; pause = Math.min(pause * 2, 1000)) {
      try {
        return await this.connection.request(op, parameters);
      } catch (error) {
        if (!(error instanceof Refused) || !error.retry || this.#stopping) throw error;
        await new Promise((resolve) => setTimeout(resolve, pause));
      }
    }
  }

  /** The attachment with this handle, for example from the state. */
  attachment(handle) {
    return new Attachment(this.connection, handle);
  }

  /** Whether an input or output is connected to anything in this instance. */
  connected(port) {
    const ends = this.config.connected;
    return ends.in.includes(port) || ends.out.includes(port);
  }

  /** Ends `run` after the current step. */
  stop() {
    this.#stopping = true;
    this.#notifyLocal();
  }

  // ----- the loop -----

  /** Runs until the host stops the module. */
  async run() {
    this.connection.onEvent = (name) => {
      if (name === "stopping" || name === "disconnected") this.stop();
    };
    const able = this.#sources.map((s) => s.action);
    const missing = (this.config.actions ?? []).filter((a) => !able.includes(a));
    if (missing.length > 0) {
      throw new Error(`no handler for the actions ${missing.join(", ")}, see Module.onAction`);
    }
    const answer = await this.connection.request("hello", {
      major: 1, minor: 0, features: ["events/1", "actions/1", BYTES, "current/1"],
      in: this.inputs, out: this.outputs,
    });
    this.#fixed = { gen: answer.gen, rev: answer.rev };
    if (this.#sources.some(s => s.watch) && !answer.features?.includes("current/1")) {
      throw new Error("This host does not support current/1");
    }
    for (const handler of this.#starting) {
      await this.#step(await this.connection.request("get"), handler);
    }
    // An on-demand module ends after this time without work.
    const linger = this.config.start === "on-demand" ? 5000 : null;
    let idleSince = performance.now();
    while (!this.#stopping) {
      const now = await this.connection.request("get");
      if (await this.#runOne(now)) {
        idleSince = performance.now();
        continue;
      }
      let limit = null;
      if (linger !== null && this.#timers.length === 0 && this.#background === 0) {
        limit = idleSince + linger;
        if (performance.now() >= limit) break;
      }
      await this.#sleep(now.clock, limit);
    }
    for (const handler of this.#ending) {
      await this.#step(await this.connection.request("get"), handler);
    }
    await this.connection.request("bye");
    process.stdin.destroy();
  }

  /** Performs at most one step. Every cause gets its turn. */
  async #runOne(now) {
    const causes = this.#sources.length + 2;
    for (let offset = 0; offset < causes; offset++) {
      const i = (this.#nextSource + offset) % causes;
      let done;
      if (i < this.#sources.length) {
        done = await this.#trySource(this.#sources[i], now);
      } else if (i === this.#sources.length) {
        done = this.#soon.length > 0 && (await this.#step(now, this.#soon.shift()));
      } else {
        done = await this.#runTimer(now);
      }
      if (done) {
        this.#nextSource = i + 1;
        return true;
      }
    }
    return false;
  }

  async #trySource(source, now) {
    const { port, sends, action, handler } = source;
    if (source.tried === now.clock) return false;
    if (sends !== undefined && !canSend(now, sends, port)) {
      const produces = port === undefined && action === undefined && source.watch === undefined;
      if (produces || this.config.connected.out.includes(sends)) return false;
    }
    if (source.watch !== undefined) {
      if ((now.current?.[source.watch] ?? 0) === source.seen) return false;
      const snapshot = await this.connection.request("current", { in: source.watch });
      if (snapshot.version === source.seen) return false;
      source.seen = snapshot.version;
      return this.#step(now, step => {
        step.snapshots.set(source.watch, snapshot.values);
        return handler(step);
      });
    }
    if (action !== undefined) {
      if (now.action?.name !== action) return false;
      const { token, name, values } = now.action;
      return this.#step(now, handler, null, token, source, { name, values });
    }
    if (port === undefined) return this.#step(now, handler, null, undefined, source);
    if (!now.ready.includes(port)) return false;
    const head = await this.connection.request("peek", { in: port });
    if (head.empty) return false;
    // The first message or the room available for sending may have changed.
    if (head.clock !== now.clock && sends !== undefined && this.config.connected.out.includes(sends)) {
      now = await this.connection.request("get");
      // End this round so no other handler runs on the stale view.
      if (!canSend(now, sends, port)) return true;
    }
    const { token, ref, data, type, alt, missing } = head;
    for (const [key, value] of Object.entries(data)) {
      if (type[key] === BYTES) data[key] = this.attachment(value);
    }
    return this.#step(now, handler, { port, ref, data, type, alt, missing }, token, source, null, head.source);
  }

  async #runTimer(now) {
    this.#timers.sort((a, b) => a.at - b.at);
    const first = this.#timers[0];
    if (!first || first.at > performance.now()) return false;
    this.#timers.shift();
    if (first.period !== null) {
      this.#timers.push({ ...first, at: performance.now() + first.period });
    }
    return this.#step(now, first.handler);
  }

  async #step(now, handler, message = null, token, source, action = null, origin = null) {
    const before = JSON.stringify(now.state);
    const step = new Step(this, now.state, message, action, now.held);
    step.source = origin;
    await handler(step);
    if (step.state === undefined) step.state = null;
    check(step.state, "state");
    const command = { ...this.#fixed, n: now.v + 1, state: step.state };
    if (token !== undefined && !step.kept) command.take = token;
    if (step.sent && this.config.connected.out.includes(step.sent.out)) command.send = step.sent;
    const moves = "take" in command || "send" in command;
    const held = [...step.held].sort();
    if (JSON.stringify(held) !== JSON.stringify([...(now.held ?? [])].sort())) command.hold = held;
    if (step.changes.size) command.current = Object.fromEntries(step.changes);
    const saves = moves || "hold" in command || "current" in command || JSON.stringify(step.state) !== before;
    // Do not call again until something other than this step changed.
    if (source && !moves) source.tried = now.clock + Number(saves);
    if (saves) await this.#save(command, "take" in command ? source?.port : undefined);
    return true;
  }

  /** Repeats the identical command until it is stored. Gives up when the
   * module is told to stop: the step then never happened. */
  async #save(command, takeInput) {
    let lastRetry;
    for (let pause = 10; ; ) {
      try {
        await this.connection.request("apply", command);
        return;
      } catch (error) {
        if (!(error instanceof Refused) || !error.retry) throw error;
        if (this.#stopping) return;
        if (error.code === "WOULD_BLOCK") {
          // A change elsewhere may wake us while this send still has no room.
          let now;
          for (;;) {
            if (this.#stopping) return;
            now = await this.connection.request("get");
            if (canSend(now, command.send.out, takeInput)) break;
            await this.#waitForChange(now.clock, null, () => this.#stopping);
          }
          // Space can return within one batch without a clock change.
          // Retry once immediately, then back off on the same view.
          if (now.clock !== lastRetry) {
            lastRetry = now.clock;
            pause = 10;
            continue;
          }
        }
        await new Promise((resolve) => setTimeout(resolve, pause));
        pause = Math.min(pause * 2, 1000);
      }
    }
  }

  async #sleep(clock, limit) {
    let wanted = this.#timers.length > 0 ? Math.min(...this.#timers.map((t) => t.at)) : null;
    // A pending alarm tells the host that this module is not idle.
    if (wanted === null && this.#background > 0) {
      wanted = this.#alarmAt ?? performance.now() + 3_600_000;
    }
    if (wanted !== this.#alarmAt) {
      let afterMs = null;
      if (wanted !== null) {
        afterMs = Math.min(Math.max(0, Math.ceil(wanted - performance.now())), 86_400_000);
      }
      await this.connection.request("wake", { afterMs });
      this.#alarmAt = wanted;
    }
    await this.#waitForChange(clock, limit, () => this.#stopping || this.#soon.length > 0);
    if (wanted !== null && performance.now() >= wanted) this.#alarmAt = null;
  }

  /** Returns when the host's counter differs from `clock`, when `local` holds,
   * or at `limit`. */
  async #waitForChange(clock, limit, local) {
    if (!this.#waiting) {
      const waiting = { done: false };
      waiting.answer = this.connection
        .request("wait", { seen: clock, timeoutMs: MAX_WAIT_MS })
        .finally(() => (waiting.done = true));
      this.#waiting = waiting;
    }
    const waiting = this.#waiting;
    if (!waiting.done && !local()) {
      let timer;
      const woken = new Promise((resolve) => {
        this.#notifyLocal = resolve;
        if (limit !== null) timer = setTimeout(resolve, Math.max(0, limit - performance.now()));
      });
      await Promise.race([waiting.answer.catch(() => {}), woken]);
      clearTimeout(timer);
      this.#notifyLocal = () => {};
    }
    if (waiting.done) {
      this.#waiting = null;
      await waiting.answer;
    }
  }
}

function canSend(now, output, takeInput) {
  return now.writable.includes(output) || (takeInput !== undefined &&
    now.reply?.in.includes(takeInput) && now.reply.out.includes(output));
}
