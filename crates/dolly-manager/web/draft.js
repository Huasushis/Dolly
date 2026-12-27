// A template that somebody is editing. Knows nothing about the page, so that
// it can be tested without a browser.
//
// What a template may contain is decided by the manager, which checks every
// draft. Here is only what is needed to draw it and to change it sensibly.

/** Waiting messages that a new hub has room for. */
export const CAPACITY = 16;
/** What a loop may send before somebody has to refill its budget. */
export const BUDGET = 1000;
/** A proposed rate only when the user explicitly chooses continuous operation. */
export const PACE = Object.freeze({ burst: 4, period_ms: 1000 });

export const splitAddress = (address) => {
  const dot = address.indexOf(".");
  return dot < 0 ? [address, ""] : [address.slice(0, dot), address.slice(dot + 1)];
};

const byRelease = (a, b) => {
  const [x, y] = [a, b].map((p) => p.release.split(".").map(Number));
  return x[0] - y[0] || x[1] - y[1] || x[2] - y[2];
};

export class Draft {
  /**
   * `packages` are the manifests of the installed packages. `kept` holds the
   * modules of the instance: without a release in the template, each one keeps
   * the release it has.
   */
  constructor(template, packages, kept = {}) {
    this.template = structuredClone(template);
    this.packages = packages;
    this.kept = kept;
    this.start = JSON.stringify(this.template);
    this.past = [];
    this.future = [];
  }

  get isChanged() {
    return JSON.stringify(this.template) !== this.start;
  }

  /** Every change goes through here. If `f` throws, nothing has changed. */
  change(f) {
    const before = JSON.stringify(this.template);
    try {
      f(this.template);
    } catch (error) {
      this.template = JSON.parse(before);
      throw error;
    }
    if (JSON.stringify(this.template) !== before) {
      this.past.push(before);
      this.future.length = 0;
    }
  }

  undo() {
    if (!this.past.length) return;
    this.future.push(JSON.stringify(this.template));
    this.template = JSON.parse(this.past.pop());
  }

  redo() {
    if (!this.future.length) return;
    this.past.push(JSON.stringify(this.template));
    this.template = JSON.parse(this.future.pop());
  }

  section(name) {
    return this.template[name] ?? {};
  }

  // ----- looking -----

  manifest(entry, name) {
    const all = this.packages.filter((p) => p.name === entry.package);
    const old = this.kept[name];
    const release = entry.release ?? (old?.package === entry.package ? old.release : undefined);
    return release ? all.find((p) => p.release === release) : all.sort(byRelease).at(-1);
  }

  /** The draft with the releases that the modules of the instance have. */
  pinned() {
    const pinned = structuredClone(this.template);
    for (const [name, entry] of Object.entries(pinned.modules ?? {})) {
      const release = this.manifest(entry, name)?.release;
      if (release) entry.release ??= release;
    }
    for (const [component, definition] of Object.entries(pinned.components ?? {})) {
      const copies = Object.entries(pinned.copies ?? {}).filter(([, c]) => c.component === component);
      for (const [name, entry] of Object.entries(definition.modules ?? {})) {
        const releases = new Set(copies.map(([copy]) => this.manifest(entry, copy + "-" + name)?.release));
        // A single component definition cannot express different releases per copy.
        if (releases.size === 1) {
          const [release] = releases;
          if (release) entry.release ??= release;
        }
      }
    }
    return pinned;
  }

  /** What is drawn as a box: modules, and copies of components as a whole. */
  boxes() {
    const modules = Object.entries(this.section("modules")).map(([name, entry]) => {
      const manifest = this.manifest(entry, name);
      return {
        name, kind: "module", label: entry.label, detail: entry.package, manifest,
        in: this.portsOf(name, "in", manifest?.ports.in ?? []),
        out: this.portsOf(name, "out", manifest?.ports.out ?? []),
        members: [name],
      };
    });
    const copies = Object.entries(this.section("copies")).map(([name, copy]) => {
      const component = this.section("components")[copy.component];
      return {
        name, kind: "copy", label: copy.label, detail: copy.component, component,
        in: this.portsOf(name, "in", Object.keys(component?.ports?.in ?? {})),
        out: this.portsOf(name, "out", Object.keys(component?.ports?.out ?? {})),
        members: Object.keys(component?.modules ?? {}).map((m) => `${name}-${m}`),
      };
    });
    return [...modules, ...copies];
  }

  /** The offered ports, and those that are connected although nobody offers
   *  them: the mistake has to be visible. */
  portsOf(name, side, offered) {
    const used = Object.values(this.section("hubs"))
      .flatMap((h) => h[side === "in" ? "to" : "from"])
      .map(splitAddress).filter(([box]) => box === name).map(([, port]) => port);
    return [...new Set([...offered, ...used])];
  }

  freeName(wanted) {
    const base = (wanted.replace(/[^A-Za-z0-9_-]/g, "") || "M").replace(/^[^A-Za-z]+/, "M").slice(0, 50);
    const taken = new Set([...Object.keys(this.section("modules")), ...Object.keys(this.section("copies")),
      ...Object.keys(this.section("hubs"))]);
    if (!taken.has(base)) return base;
    let number = 2;
    while (taken.has(`${base}${number}`)) number += 1;
    return `${base}${number}`;
  }

  // ----- modules and copies -----

  addModule(packageName) {
    const name = this.freeName(packageName[0].toUpperCase() + packageName.slice(1));
    this.change((t) => { (t.modules ??= {})[name] = { package: packageName, label: name }; });
    return name;
  }

  addCopy(component) {
    const name = this.freeName(component[0].toUpperCase() + component.slice(1));
    this.change((t) => { (t.copies ??= {})[name] = { component, label: name }; });
    return name;
  }

  /** Removes a module or copy with its connections. */
  remove(name) {
    const removed = new Set(this.boxes().find((b) => b.name === name)?.members);
    this.change((t) => {
      delete t.modules?.[name];
      delete t.copies?.[name];
      for (const hub of Object.values(t.hubs ?? {})) {
        for (const side of ["from", "to"]) hub[side] = hub[side].filter((a) => splitAddress(a)[0] !== name);
      }
      dropUseless(t);
      if (t.feedback) t.feedback = t.feedback.filter((f) => !f.members.some((m) => removed.has(m)));
    });
  }

  /** For Dolly another name is another module: the old one loses its state. */
  setLabel(name, label) {
    this.change((t) => { (t.modules?.[name] ?? t.copies[name]).label = label; });
  }

  setRelease(name, release) {
    this.change((t) => {
      if (release) t.modules[name].release = release;
      else delete t.modules[name].release;
    });
  }

  /** `value` undefined means the default. `inside` is a module of a component. */
  setValue(name, field, value, inside) {
    this.change((t) => {
      const entry = t.modules?.[name] ?? t.copies[name];
      const set = (entry.set ??= {});
      const values = inside ? (set[inside] ??= {}) : set;
      if (value === undefined) delete values[field];
      else values[field] = value;
      if (inside && Object.keys(values).length === 0) delete set[inside];
      if (Object.keys(set).length === 0) delete entry.set;
    });
  }

  /** What applies where a module says nothing itself. */
  sharedValue(packageName, field) {
    return this.section("defaults")[packageName]?.[field];
  }

  // ----- connections -----

  /**
   * Connects two ends, in any order. An end is `{ side: "in" | "out", address }`
   * for a port or `{ hub }` for a hub. Two ports get a hub of their own.
   * Returns the name of the hub, or undefined if these cannot be connected.
   */
  connect(a, b) {
    if (a.side === "in" || b.side === "out") [a, b] = [b, a];
    if (a.hub && b.side === "in") return this.join(a.hub, "to", b.address);
    if (b.hub && a.side === "out") return this.join(b.hub, "from", a.address);
    if (a.side !== "out" || b.side !== "in") return undefined;
    const known = Object.entries(this.section("hubs"))
      .find(([, h]) => h.from.includes(a.address) && h.to.includes(b.address));
    if (known) return known[0];
    const name = this.freeName(splitAddress(a.address)[1]);
    this.change((t) => {
      (t.hubs ??= {})[name] = { from: [a.address], to: [b.address], capacity: CAPACITY };
    });
    return name;
  }

  join(hub, side, address) {
    this.change((t) => {
      if (!t.hubs[hub][side].includes(address)) t.hubs[hub][side].push(address);
    });
    return hub;
  }

  disconnect(hub, side, address) {
    this.change((t) => {
      t.hubs[hub][side] = t.hubs[hub][side].filter((a) => a !== address);
      dropUseless(t);
    });
  }

  removeHub(hub) {
    this.change((t) => { delete t.hubs[hub]; });
  }

  setCapacity(hub, capacity) {
    this.change((t) => { t.hubs[hub].capacity = capacity; });
  }

  // ----- loops -----

  /** Replacing the whole entry keeps budget and pace mutually exclusive. */
  setLoop(members, limit, component) {
    this.change((t) => {
      const owner = component == null ? t : t.components[component];
      const entries = owner.feedback ??= [];
      const index = entries.findIndex((f) => sameMembers(f.members, members));
      const entry = { members: [...members].sort(), ...structuredClone(limit) };
      if (index < 0) entries.push(entry);
      else entries[index] = entry;
    });
  }

  dropLoop(members, component) {
    this.change((t) => {
      const owner = component == null ? t : t.components[component];
      owner.feedback = owner.feedback.filter((f) => !sameMembers(f.members, members));
    });
  }

  /** Loops that exist but are not permitted, and permissions without a loop. */
  compareLoops(loops) {
    const permitted = this.template.feedback ?? [];
    // The manager reports the expanded graph. Each copy already has the
    // limits declared in its component, with the copy name on each member.
    const inherited = Object.entries(this.section("copies")).flatMap(([name, copy]) =>
      (this.section("components")[copy.component]?.feedback ?? []).map((f) =>
        f.members.map((member) => `${name}-${member}`)));
    const known = [...permitted.map((f) => f.members), ...inherited];
    return {
      open: loops.filter((l) => !known.some((members) => sameMembers(members, l))),
      stale: permitted.filter((f) => !loops.some((l) => sameMembers(f.members, l))),
    };
  }
}

const sameMembers = (a, b) => [...a].sort().join() === [...b].sort().join();

/** A hub needs both sides. */
function dropUseless(t) {
  for (const [name, hub] of Object.entries(t.hubs ?? {})) {
    if (hub.from.length === 0 || hub.to.length === 0) delete t.hubs[name];
  }
}

// ----- places -----

export const BOX = { width: 192, head: 52, port: 32 };
export const HUB = { width: 112, height: 44 };
export const GRID = 8;
const GAP = { x: 72, y: 32 };

export const boxHeight = (box) => BOX.head + Math.max(box.in.length, box.out.length, 1) * BOX.port + 4;

/** A place for everything, in columns from the first sender to the last
 *  reader. What somebody has moved stays where it is. */
export function arrange(draft, places = {}) {
  const nodes = new Map();
  const boxes = draft.boxes();
  for (const box of boxes) nodes.set(box.name, { height: boxHeight(box), next: [] });
  const hubs = Object.entries(draft.section("hubs"));
  for (const [name, hub] of hubs) {
    const next = hub.to.map((a) => splitAddress(a)[0]).filter((n) => nodes.has(n));
    nodes.set(`hub:${name}`, { height: HUB.height, next });
  }
  for (const [name, hub] of hubs) {
    for (const address of hub.from) nodes.get(splitAddress(address)[0])?.next.push(`hub:${name}`);
  }
  // The longest way from a sender, where the last connection of a loop is
  // left out.
  const order = [];
  const seen = new Map();
  const visit = (id) => {
    seen.set(id, "open");
    const node = nodes.get(id);
    node.next = [...new Set(node.next)].filter((n) => seen.get(n) !== "open");
    for (const n of node.next) if (!seen.has(n)) visit(n);
    seen.set(id, "done");
    order.unshift(id);
  };
  const reached = new Set([...nodes.values()].flatMap((n) => n.next));
  for (const id of nodes.keys()) if (!reached.has(id)) visit(id);
  for (const id of nodes.keys()) if (!seen.has(id)) visit(id);
  const column = new Map(order.map((id) => [id, 0]));
  for (const id of order) {
    for (const n of nodes.get(id).next) column.set(n, Math.max(column.get(n), column.get(id) + 1));
  }

  // Leave room for the first hub before a connection is drawn.
  const sends = boxes.some((box) => box.out.length && !box.in.length);
  if (sends) {
    for (const box of boxes) {
      if (box.in.length && !nodes.get(box.name).next.length && !reached.has(box.name)) {
        column.set(box.name, 2);
      }
    }
  }
  const widths = [BOX.width, HUB.width];
  for (const [id, c] of column) widths[c] = Math.max(widths[c] ?? 0, id.startsWith("hub:") ? HUB.width : BOX.width);
  const isPlace = (p) => Array.isArray(p) && p.length === 2 && p.every((n) => Number.isFinite(n) && n >= 0 && n < 20000);
  const result = {};
  const taken = [];
  const put = (id, x, y) => {
    result[id] = [x, y];
    taken.push({ x, y, width: id.startsWith("hub:") ? HUB.width : BOX.width, height: nodes.get(id).height });
  };
  for (const id of nodes.keys()) if (isPlace(places[id])) put(id, ...places[id]);
  for (const id of nodes.keys()) {
    if (Object.hasOwn(result, id)) continue;
    const c = column.get(id);
    const x = Math.round((GAP.y + widths.slice(0, c).reduce((sum, w) => sum + w + GAP.x, 0)) / GRID) * GRID;
    let y = GAP.y;
    if (id.startsWith("hub:")) {
      // Place the hub between its ports, including those moved by hand.
      const hub = draft.section("hubs")[id.slice(4)];
      const centers = [[hub.from, "out"], [hub.to, "in"]].flatMap(([addresses, side]) =>
        addresses.flatMap((address) => {
          const [name, port] = splitAddress(address);
          const box = boxes.find((b) => b.name === name);
          if (!box) return [];
          return [result[name][1] + BOX.head + (box[side].indexOf(port) + 0.5) * BOX.port];
        }));
      if (centers.length) {
        const middle = (Math.min(...centers) + Math.max(...centers)) / 2;
        y = Math.round((middle - HUB.height / 2) / GRID) * GRID;
      }
    }
    // Below whatever is there already.
    for (;;) {
      const { height } = nodes.get(id);
      const other = taken.find((o) => x < o.x + o.width && o.x < x + widths[c] && y < o.y + o.height + GAP.y && o.y < y + height + GAP.y);
      if (!other) break;
      y = Math.ceil((other.y + other.height + GAP.y) / GRID) * GRID;
    }
    put(id, x, y);
  }
  return result;
}

// ----- states -----

/** The modules in the status of an instance, each with whether it is paused. */
export function modulesOf(status) {
  const paused = new Set(status?.worker?.paused);
  return Object.fromEntries(Object.entries(status?.worker?.modules ?? {}).map(([name, m]) => {
    const waits = status.worker.waiting?.filter((w) => w.module === name);
    const rateLimited = !!waits?.length && waits.every((w) => w.obstacles.every((o) => o.because === "pace"));
    return [name, { ...m, paused: paused.has(name), rateLimited }];
  }));
}

/** The state of a box in one word, for the worst of its modules. */
export function health(modules) {
  const rank = (m) => {
    if (m.phase === "quarantined") return ["critical", "quarantined"];
    if (m.phase === "backoff") return ["critical", "backoff"];
    if (m.paused) return ["quiet", "paused"];
    if (m.doing === "interlocked") return ["critical", "interlocked"];
    if (m.doing === "blocked" && m.rateLimited) return ["busy", "rate limited"];
    if (["blocked", "spinning"].includes(m.doing)) return ["warning", m.doing];
    if (m.phase === "starting") return ["busy", "starting"];
    if (["asleep", "finished", "stopped"].includes(m.phase)) return ["quiet", m.phase];
    return ["good", m.doing ?? "ready"];
  };
  const order = ["critical", "warning", "busy", "good", "quiet"];
  const all = modules.filter(Boolean).map(rank);
  all.sort((a, b) => order.indexOf(a[0]) - order.indexOf(b[0]));
  return all[0] ?? ["quiet", "stopped"];
}

/** The state of an instance in one word, from the list or the status. */
export function instanceHealth(instance) {
  const seen = instance.observed ?? {};
  if (instance.blocked) return ["critical", "blocked"];
  if (seen.state === "unresolved") return ["critical", "unresolved"];
  if (seen.state === "running") {
    if (seen.stopping) return ["busy", "stopping"];
    if (seen.attention?.length) return ["warning", "attention"];
    if (!seen.ready) return ["busy", "starting"];
    return instance.wanted === "running" ? ["good", "running"] : ["busy", "stopping"];
  }
  if (seen.state === "stopped") return instance.wanted === "running" ? ["busy", "starting"] : ["quiet", "stopped"];
  return ["busy", seen.state ?? "unknown"];
}
