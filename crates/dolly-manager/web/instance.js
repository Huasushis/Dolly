// The page of one instance.
import {
  button, bytes, change, confirm, count, explain, fieldControl, h, labelled, look, mayOperate, meters, note,
  operationControl, parseDocument, repeat, run, setText, short, state, table, when,
} from "./page.js";
import { t } from "./text.js";
import { Draft, health, instanceHealth, modulesOf } from "./draft.js";
import { lineChart } from "./chart.js";
import { changePanel, editor } from "./editor.js";

const TABS = {
  overview: ["Overview", overview],
  connections: ["Connections", connections],
  logs: ["Logs", logs],
  actions: ["Actions", actions],
  history: ["History", history],
  deployment: ["Permissions", deployment],
  events: ["Events", events],
  operations: ["All operations", operations],
};

export function instancePage(name, tab, app) {
  const [, make] = TABS[tab] ?? TABS.overview;
  const sign = state("busy", "…");
  const facts = h("span", { class: "quiet" });
  const trouble = h("p", { class: "card trouble", hidden: true });
  const buttons = h("div", { class: "row" });
  // The first status can add a line above the tabs on narrow screens.
  // Do not offer a click target until its position is known.
  const nav = h("nav", { class: "tabs", hidden: true, "aria-label": t("Instance {0}", name) }, Object.entries(TABS)
    .filter(([key]) => mayOperate() || key !== "operations")
    .map(([key, [title]]) => h("a", { href: `#/instance/${name}/${key}`, "aria-current": key === (TABS[tab] ? tab : "overview") ? "page" : undefined }, t(title))));
  const content = h("div", { class: "content" });
  const element = h("div", {}, h("header", { class: "title" }, h("h1", {}, name), sign, facts, buttons), trouble, nav, content);

  const act = (operation, args = {}, text) => (event) => run(event, async () => {
    const { iid, seq } = context.status;
    const receipt = await change(operation, { instance: iid, seq, args });
    const result = receipt.result;
    if (receipt.state === "applying") {
      note(t("Accepted. The instance is working on it."));
    } else if (operation === "restart-module" && result?.gen && result.previousGen != null) {
      note(t("{0} started process {1}.", result.module, result.gen));
    } else if (operation === "pause" && result?.lastExchange != null) {
      note(t("Paused after {0} exchanges. Modules allowed to exchange messages: {1}.",
        result.lastExchange, result.exchangeAllowed.join(", ") || t("none")));
    } else {
      note(text ?? t("Done."));
    }
    await refresh();
    return receipt;
  });
  const context = { name, app, act, status: undefined, cleanup: [], refresh: () => refresh() };

  const offered = [];
  const offer = (label, action, when, symbol, style) => {
    const b = button(label, action, { hidden: true, symbol, class: style });
    offered.push([b, when]);
    buttons.append(b);
  };
  if (mayOperate()) {
    const runs = (s) => s.observed?.state === "running";
    offer(t("Start"), act("start"), (s) => s.wanted === "stopped" || s.blocked, "start", "positive");
    offer(t("Pause"), act("pause"), (s) => runs(s) && !s.worker?.paused?.length, "pause");
    offer(t("Continue"), act("resume"), (s) => runs(s) && s.worker?.paused?.length, "start", "positive");
    offer(t("Restart"), act("restart"), (s) => s.wanted === "running" && runs(s), "restart");
    offer(t("Stop"), act("stop"), (s) => s.wanted === "running", "stop", "danger");
    offer(t("Forget"), async (event) => {
      const question = t("The manager forgets {0}. Its directory stays, and it can be registered again.", name);
      if (await confirm(question, t("Forget")) && (await act("forget")(event))) location.hash = "#/";
    }, (s) => s.wanted === "stopped" && s.observed?.state === "stopped", "remove", "danger");
  }

  let part;
  const refresh = async (signal) => {
    let status;
    try {
      status = await look("status", { instance: context.status?.iid ?? name }, signal);
    } catch (error) {
      if (signal?.aborted) return;
      sign.show("critical", error.code === "NOT_FOUND" ? t("unknown") : t("no answer"));
      setText(facts, explain(error));
      nav.hidden = false;
      return;
    }
    // Keep the page bound to the instance we opened, even if its name is reused.
    context.status = status;
    context.instance = status.iid;
    const [kind, word] = instanceHealth(status);
    sign.show(kind, t(word));
    setText(facts, [status.worker?.label, status.since && t("since {0}", when(status.since)),
      status.observed?.cfg && t("version {0}", status.observed.cfg),
      status.worker?.paused?.length && t("paused: {0}", status.worker.paused.join(", "))].filter(Boolean).join(" · "));
    const reason = status.blocked ?? status.observed?.reason;
    trouble.hidden = !reason;
    setText(trouble, reason ?? "");
    for (const [b, when] of offered) b.hidden = !when(status);
    nav.hidden = false;
    part ??= make(context, content);
    part?.update?.(status);
  };
  const stop = repeat(2, refresh);
  return {
    element,
    close: () => { stop(); for (const f of context.cleanup) f(); },
  };
}

// ----- overview -----

function overview({ name, instance, act, cleanup }, content) {
  const tile = (label) => {
    const value = h("strong", {}, "–");
    const element = h("div", { class: "tile" }, h("span", {}, label), value);
    element.show = (text) => setText(value, text);
    return element;
  };
  const tiles = {
    messages: tile(t("Messages per second")), waiting: tile(t("Waiting messages")),
    memory: tile(t("Memory of the modules")), store: tile(t("Size of the database")),
  };
  const charts = [lineChart(t("Messages per second")), lineChart(t("Processor use in percent of one core"))];
  cleanup.push(() => charts.forEach((c) => c.close()));
  const waits = h("ul", { class: "effects" });
  const changeable = mayOperate();
  const modules = table([
    { title: t("Module"), make: ([m]) => h("a", { href: `#/instance/${name}/logs?${m}` }, m) },
    { title: t("State"), make: ([, m]) => {
      const element = state(...health([m]));
      element.update = ([, now]) => { const [kind, word] = health([now]); element.show(kind, t(word)); };
      element.update([, m]);
      return element;
    } },
    { title: t("Processes so far"), class: "number", text: ([, m]) => count(m.gen) },
    { title: t("Saved steps"), class: "number", text: ([, m]) => count(m.v) },
    { title: t("Inputs with messages"), text: ([, m]) => m.ready.join(", ") },
    { title: t("Memory"), class: "number", text: ([, m]) => (m.usage ? bytes(m.usage.memoryBytes) : "") },
    { title: t("Metrics"), class: "wrap", text: ([, m]) => Object.values(m.metrics ?? {}).filter((x) => x.value !== null)
      .map((x) => `${x.summary}: ${count(x.value)}`).join("; ") },
    { title: t("Last problem"), class: "problem", text: ([, m]) => m.error ?? "" },
    ...(changeable ? [{ title: t("Controls"), class: "controls", make: ([m, { gen }]) => {
      const target = gen ? { module: m, gen } : { module: m };
      return h("div", { class: "row" },
        button(t("New process"), act("restart-module", target), { symbol: "restart" }),
        button(t("Isolate"), async (event) => {
          const question = t("{0} is ended and stays ended until it gets a new process. Messages for it wait.", m);
          if (await confirm(question, t("Isolate"))) await act("quarantine-module", target)(event);
        }));
    } }] : []),
  ], { empty: t("The instance is not running.") });
  const queues = meters();
  const loops = table([
    { title: t("Loop"), text: ([members]) => members.join(", ") },
    { title: t("May still send"), class: "number", text: ([, left]) => count(left) },
    ...(changeable ? [{ title: t("Controls"), class: "controls", make: ([members]) => {
      const budget = h("input", { type: "number", min: 1, max: 1_000_000, required: true, value: 1000, "aria-label": t("New budget") });
      return h("div", { class: "row" }, budget, button(t("Refill"), (event) => {
        if (budget.reportValidity()) act("refill", { budget: budget.valueAsNumber, members })(event);
      }));
    } }] : []),
  ]);
  const paced = table([
    { title: t("Loop"), class: "wrap", text: (l) => l.members.join(", ") },
    { title: t("Rate"), text: (l) => t("1 every {0} ms", count(l.period_ms)) },
    { title: t("Available / burst limit"), class: "number", text: (l) => `${count(l.available)} / ${count(l.burst)}` },
    { title: t("Rate limit wait"), class: "number", text: (l) => l.retry_ms ? t("{0} ms", count(l.retry_ms)) : null },
    { title: t("Published"), class: "number", text: (l) => count(l.published) },
  ]);
  const finiteSection = h("section", { class: "budget", hidden: true }, h("h2", {}, t("Loops · fixed budget")), loops);
  const paceSection = h("section", { class: "paced", hidden: true }, h("h2", {}, t("Loops · continuous")), paced);
  content.replaceChildren(
    h("div", { class: "tiles" }, Object.values(tiles)),
    h("div", { class: "charts" }, charts),
    h("section", {}, h("h2", {}, t("Modules")), modules), finiteSection, paceSection,
    // These come and go. Below all buttons, they do not move any of them.
    waits,
    h("section", {}, h("h2", {}, t("Queues")), queues));

  let before;
  let graph;
  let known;
  const measure = (w) => {
    const now = {
      time: performance.now() / 1000, epoch: w.epoch, published: w.counters.published,
      cpu: Object.fromEntries(Object.entries(w.modules).map(([m, { gen, usage }]) => [`${m} ${gen}`, usage?.cpuMs ?? 0])),
    };
    const old = before;
    before = now;
    if (old?.epoch !== now.epoch) return;
    const seconds = now.time - old.time;
    if (seconds < 0.5) { before = old; return; }
    const rate = (now.published - old.published) / seconds;
    // A new process begins at zero.
    const cpu = Object.entries(now.cpu).reduce((sum, [key, ms]) => sum + Math.max(0, ms - (old.cpu[key] ?? 0)), 0);
    tiles.messages.show(short(rate));
    charts[0].push(Date.now() / 1000, rate);
    charts[1].push(Date.now() / 1000, cpu / seconds / 10);
  };

  const update = async (status) => {
    const w = status.worker;
    const all = Object.entries(modulesOf(status));
    modules.update(all, ([m, info]) => JSON.stringify([m, info.gen]));
    if (!w) {
      queues.update([], () => "");
      waits.replaceChildren();
      finiteSection.hidden = paceSection.hidden = true;
      for (const x of Object.values(tiles)) x.show("–");
      return;
    }
    measure(w);
    if (known !== `${w.epoch} ${w.cfg}`) {
      known = `${w.epoch} ${w.cfg}`;
      graph = await look("graph", { instance }).catch(() => undefined);
    }
    const row = (title, limit) => ([key, level]) => ({ name: `${title} ${key}`, used: level.items, bytes: level.bytes, limit: limit(key) });
    const { outputs, hubs, inputs } = w.levels;
    const perQueue = () => graph?.limits.queueItems ?? 1;
    const rows = [
      ...Object.entries(outputs).map(row(t("Output"), perQueue)),
      ...Object.entries(hubs).map(row(t("Hub"), (hub) => graph?.hubs[hub]?.capacity ?? 1)),
      ...Object.entries(inputs).map(row(t("Input"), perQueue)),
    ];
    if (graph) queues.update(rows, (r) => r.name);
    tiles.waiting.show(short(rows.filter((r) => !r.name.startsWith(t("Input"))).reduce((sum, r) => sum + r.used, 0)));
    tiles.memory.show(bytes(all.reduce((sum, [, m]) => sum + (m.usage?.memoryBytes ?? 0), 0)));
    tiles.store.show(bytes(w.levels.file_bytes));
    finiteSection.hidden = !w.levels.loops.length;
    paceSection.hidden = !w.levels.paced?.length;
    loops.update(w.levels.loops, ([members]) => members.join());
    paced.update(w.levels.paced ?? [], (l) => l.members.join());
    const because = { paused: t("it is paused"), budget: t("the budget of its loop is used up"), hub: t("a hub is full") };
    const reason = (o) => o.because === "pace" ? t("rate limit for another {0} ms", count(o.retry_ms)) : because[o.because] ?? o.because;
    waits.replaceChildren(
      ...w.interlocked.map((group) => h("li", {}, state("critical", t("{0} wait for each other. They go on only if one of them consumes a message without sending, or if a hub between them gets more capacity.", group.join(", "))))),
      ...w.waiting.map((x) => {
        const why = [...new Set(x.obstacles.map(reason))].join(", ");
        const kind = x.obstacles.every((o) => o.because === "pace") ? "busy" : "warning";
        return h("li", {}, state(kind, t("{0} cannot publish yet · {1}", x.output, why)
          + (x.for.length ? " " + t("Waiting for {0}.", x.for.join(", ")) : "")));
      }),
      ...all.flatMap(([name, { reply }]) => {
        if (!reply?.out.length) return [];
        const ports = (names) => names.map((p) => `${name}.${p}`).join(", ");
        const text = reply.in.length
          ? t("{0} can only send while consuming from {1}.", ports(reply.out), ports(reply.in))
          : t("Space on {0} is reserved for replies. Waiting for a receiver to consume a message.", ports(reply.out));
        return [h("li", { class: "reply" }, state("quiet", text))];
      }),
      ...all.flatMap(([m, { services }]) => Object.entries(services ?? {}).filter(([, s]) => s.lastError).map(([role, s]) =>
        h("li", {}, state("warning", t("{0} had a problem with its service {1}: {2}", m, role, s.lastError))))),
      ...(graph?.readable ?? []).filter((r) => r.formats !== "all").map((r) => h("li", {}, state(r.formats === "none" ? "critical" : "warning",
        r.formats === "none" ? t("{0} understands nothing of what {1} sends.", r.to, r.from) : t("{0} does not understand all formats that {1} may send.", r.to, r.from)))));
  };
  return { update };
}

// ----- connections -----

const draftKey = (iid) => `dolly-draft-${iid}`;

function connections({ instance, app, cleanup, refresh }, content) {
  let e;
  let version;
  let iid;
  const operate = mayOperate();
  const unsaved = h("p", { class: "quiet" });
  const store = () => {
    if (e.draft.isChanged) sessionStorage.setItem(draftKey(iid), JSON.stringify({ version, template: e.draft.template }));
    else sessionStorage.removeItem(draftKey(iid));
    setText(unsaved, e.draft.isChanged ? t("The draft differs from version {0}. Nothing has happened yet.", version) : "");
  };
  const current = async () => {
    const now = await look("configuration", { instance });
    version = now.cfg;
    return new Draft(now.template, app.packages, now.modules);
  };
  const open = async () => {
    const [draft, { places }] = await Promise.all([current(), look("layout", { instance })]);
    const kept = JSON.parse(sessionStorage.getItem(draftKey(iid)) ?? "null");
    if (operate && kept) {
      version = kept.version;
      draft.change((d) => {
        for (const key of Object.keys(d)) delete d[key];
        Object.assign(d, kept.template);
      });
    }
    e = editor({
      draft, places, editable: operate,
      on: {
        change: () => { store(); panel.clear(); },
        place: (p) => { if (operate) change("arrange", { instance, args: { places: p } }).catch((error) => note(explain(error), "critical")); },
      },
    });
    if (operate) store();
    content.replaceChildren(e.element, unsaved, ...(operate ? [panel.element] : []));
    latest && e.showStatus(latest);
  };
  const reload = async () => {
    sessionStorage.removeItem(draftKey(iid));
    e.load(await current());
    store();
  };
  const panel = changePanel({
    instance, title: t("Show what this changes"), args: () => ({ template: e.draft.template }), base: () => version,
    reportValidity: () => e.reportValidity(),
    done: async () => { await reload(); await refresh(); },
    tools: button(t("Discard the draft"), (event) => run(event, async () => { panel.clear(); await reload(); })),
  });
  let latest;
  let opening;
  const update = (status) => {
    latest = status;
    iid = status.iid;
    e?.showStatus(status);
    opening ??= open().catch((error) => {
      content.replaceChildren(h("p", { class: "card trouble" }, explain(error)));
      opening = undefined; // for example while the instance is starting
    });
  };
  cleanup.push(() => { e = undefined; });
  return { update };
}

// ----- logs -----

function logs({ instance, status, cleanup }, content) {
  const wanted = decodeURIComponent(location.hash.split("?")[1] ?? "");
  const module = h("select");
  let request = 0;
  const lines = h("select", {}, [50, 200, 1000].map((n) => h("option", { value: n, selected: n === 200 }, String(n))));
  const follow = h("input", { type: "checkbox", checked: true });
  const text = h("pre", { class: "log", tabindex: 0, "aria-label": t("Diagnostic output") });
  const again = async () => {
    const current = ++request;
    if (!module.value) { setText(text, t("The instance is not running.")); return; }
    try {
      const answer = await look("log", { instance, args: { module: module.value, lines: Number(lines.value) } });
      if (current !== request) return;
      setText(text, answer.lines.join("\n") || t("There is no output."));
      if (follow.checked) text.scrollTop = text.scrollHeight;
    } catch (error) {
      if (current === request) setText(text, explain(error));
    }
  };
  module.addEventListener("change", again);
  lines.addEventListener("change", again);
  const update = (now, refresh = true) => {
    const names = Object.keys(now.worker?.modules ?? {});
    if (names.join() === [...module.options].map((o) => o.value).join()) return;
    const previous = module.value || wanted;
    module.replaceChildren(...names.map((m) => h("option", { value: m, selected: m === previous }, m)));
    if (refresh) again();
  };
  update(status, false);
  cleanup.push(repeat(2, async () => { if (follow.checked) await again(); }));
  content.replaceChildren(h("div", { class: "row filters" }, labelled(t("Module"), module), labelled(t("Lines"), lines), labelled(t("Follow"), follow)), text);
  return { update };
}

// ----- actions -----

function actions({ instance, status, act, cleanup }, content) {
  const forms = h("div", { class: "cards" });
  const requests = table([
    { title: "№", class: "number", text: (r) => r.number },
    { title: t("Module"), text: (r) => r.module },
    { title: t("Action"), text: (r) => r.name },
    { title: t("Values"), text: (r) => JSON.stringify(r.values) },
    { title: t("State"), make: (r) => {
      const kinds = { waiting: "busy", done: "good", expired: "warning", cancelled: "warning" };
      const element = state(kinds[r.state] ?? "quiet", t(r.state));
      element.update = (now) => element.show(kinds[now.state] ?? "quiet", t(now.state));
      return element;
    } },
    { title: t("Requested"), text: (r) => when(r.requested) },
    { title: t("Finished"), text: (r) => when(r.finished) },
  ], { empty: t("Nobody has asked for anything yet.") });
  let runs = status.observed?.state === "running";
  let shown;
  const load = async () => {
    const answer = await look("actions", { instance });
    requests.update(answer.requests, (r) => r.number);
    if (shown === JSON.stringify(answer.offered)) return;
    shown = JSON.stringify(answer.offered);
    const all = Object.entries(answer.offered).flatMap(([module, list]) => Object.entries(list ?? {}).map((a) => [module, ...a]));
    forms.replaceChildren(...all.map(([module, action, about]) => {
      const set = {};
      const controls = Object.entries(about.fields ?? {}).map(([field, f]) =>
        fieldControl(field, f, undefined, (value) => { if (value === undefined) delete set[field]; else set[field] = value; }).element);
      return h("section", { class: "card" }, h("h3", {}, `${module}: ${action}`), h("p", {}, about.summary), controls,
        mayOperate() && button(t("Ask for it"), async (event) => {
          if (await act("action", { module, action, set }, t("The request is on its way to the module."))(event)) await load();
        }, { class: "primary", disabled: !runs }));
    }));
    if (all.length === 0) forms.replaceChildren(h("p", { class: "quiet" }, t("The packages of this instance offer no actions.")));
  };
  cleanup.push(repeat(2, load));
  content.replaceChildren(forms, h("h2", {}, t("Requests")), requests);
  return {
    update: (now) => {
      if (runs === (now.observed?.state === "running")) return;
      runs = now.observed?.state === "running";
      for (const b of forms.querySelectorAll("button")) b.disabled = !runs;
    },
  };
}

// ----- history -----

function history({ instance, app, refresh }, content) {
  const shown = h("div");
  let version;
  const panel = changePanel({
    instance, args: () => ({ version }),
    done: async () => { await load(); await refresh(); },
  });
  const show = async (cfg) => {
    const { template } = await look("configuration", { instance, args: { version: cfg } });
    const { element } = editor({ draft: new Draft(template, app.packages), editable: false });
    shown.replaceChildren(h("h2", {}, t("Version {0}", cfg)), element);
  };
  const list = table([
    { title: t("Version"), class: "number", text: (c) => c.cfg },
    { title: t("Since"), text: (c) => when(c.at) },
    { title: t("Label"), text: (c) => c.label },
    { title: t("Controls"), class: "controls", make: (c) => h("div", { class: "row" },
      button(t("Show"), (event) => run(event, () => show(c.cfg))),
      mayOperate() && button(t("Go back to it"), (event) => run(event, async () => { version = c.cfg; await panel.plan(); }))) },
  ]);
  const load = async () => {
    const { configurations } = await look("history", { instance });
    list.update(configurations, (c) => c.cfg);
  };
  content.replaceChildren(h("p", { class: "quiet" }, t("To go back means a new version that is equal to the old one. The state of the modules stays as it is.")), list, panel.element, shown);
  load().catch((error) => note(explain(error), "critical"));
}

// ----- deployment -----

function deployment({ instance, status, act, refresh }, content) {
  const text = h("textarea", { class: "json", rows: 20, spellcheck: "false", value: status.deployment ? JSON.stringify(status.deployment, null, 2) : "", disabled: !mayOperate() });
  const read = () => {
    if (text.value.trim() === "") return null;
    try {
      return parseDocument(text.value);
    } catch (error) {
      throw new Error(t("This is not JSON: {0}", error.message), { cause: error });
    }
  };
  // Nothing given means nothing changes, so an empty one has to be said.
  const panel = changePanel({
    instance, title: t("Show what this changes"), args: () => ({ deploy: read() ?? { format: 1 } }), done: refresh,
    tools: button(t("Only store it for the next start"), (event) => run(event, () => act("deploy", { deploy: read() })())),
  });
  text.addEventListener("input", panel.clear);
  content.replaceChildren(
    h("p", {}, t("Modules can only use what they are given here: services, folders, secrets, listeners and networks. Without it they have their own directories and nothing else.")),
    labelled(t("Deployment file as JSON"), text), ...(mayOperate() ? [panel.element] : []));
}

// ----- events -----

export function eventTable(instance, cleanup) {
  let rows = [];
  let after;
  const list = table([
    ...(instance ? [] : [{ title: t("Instance"), make: (e) => h("a", { href: `#/instance/${e.instance}` }, e.instance) }]),
    { title: t("Time"), text: (e) => when(e.at) },
    { title: t("What"), text: (e) => t(e.kind) },
    { title: t("Who"), text: (e) => e.by || t("the manager") },
    { title: t("Details"), class: "wrap path", text: (e) => (e.detail === null ? "" : typeof e.detail === "string" ? e.detail : JSON.stringify(e.detail)) },
  ]);
  cleanup.push(repeat(2, async (signal) => {
    const { events } = await look("events", { ...(instance && { instance }), args: after === undefined ? {} : { after } }, signal);
    if (events.length === 0 && after !== undefined) return;
    after = events.at(-1)?.id ?? 0;
    rows = [...events.toReversed(), ...rows].slice(0, 500);
    list.update(rows, (e) => e.id);
  }));
  return list;
}

function events({ instance, cleanup }, content) {
  content.replaceChildren(eventTable(instance, cleanup));
}

// ----- all operations -----

/** Forms made from the manager's table, so that nothing is missing here. */
function operations({ name, app, act }, content) {
  const offered = app.operations.filter((o) => o.isChange && o.subject === "one" && o.command === "instance");
  const place = h("div");
  const choice = h("select", {}, offered.map((o) => h("option", { value: o.name }, `${o.name}: ${t(o.summary)}`)));
  const result = h("pre", { hidden: true });
  const show = () => {
    const o = offered.find((x) => x.name === choice.value);
    result.hidden = true;
    const controls = o.fields.map((f) => operationControl({ ...f, summary: f.summary && t(f.summary) }));
    const form = h("form", { class: "card" }, h("p", {}, t(o.summary)), controls.map((c) => c.element),
      h("button", { type: "submit", class: "primary" }, t("Carry out")));
    form.addEventListener("submit", (event) => {
      event.preventDefault();
      run({ currentTarget: form.lastChild }, async () => {
        const args = Object.fromEntries(controls.map((c) => [c.name, c.read()]).filter(([, v]) => v !== undefined));
        const receipt = await act(o.name, args)();
        result.hidden = !receipt;
        setText(result, JSON.stringify(receipt, null, 2));
      });
    });
    place.replaceChildren(form);
  };
  choice.addEventListener("change", show);
  show();
  content.replaceChildren(labelled(t("Operation"), choice), place, result);
}
