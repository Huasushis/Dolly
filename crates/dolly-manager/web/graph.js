// Draws a draft and lets somebody change it with the pointer or the keyboard.
import { h, svg, setText, count } from "./page.js";
import { t } from "./text.js";
import { BOX, GRID, HUB, arrange, boxHeight, health, modulesOf, splitAddress } from "./draft.js";

const SIGNS = { good: "✓", warning: "!", critical: "✕", quiet: "○", busy: "…" };
// Measure long labels with the same font as the graph, including wide characters.
const measure = document.createElement("canvas").getContext("2d");
function cut(text, width, font) {
  measure.font = `${font} system-ui, sans-serif`;
  if (measure.measureText(text).width <= width) return text;
  const chars = [];
  for (const c of text) {
    if (measure.measureText(chars.join("") + c + "…").width > width) break;
    chars.push(c);
  }
  return chars.join("") + "…";
}

/**
 * `on.select(kind, name)` is told what was chosen, `on.change()` that the draft
 * was changed, `on.place(places)` that something was moved. If `editable` is
 * false, everything can be moved, but nothing connected.
 */
export function graphView({ editable, on }) {
  const canvas = svg("svg", { class: "graph", role: "group", "aria-label": t("Modules and connections") });
  const instructions = editable ? t("Drag an output to an input or hub, or click both ends. Double-click a line to remove it.")
    : t("Choose a module or hub to see its settings.");
  const hint = h("p", { class: "hint", role: "status" }, instructions);
  const scale = h("span", { class: "scale" }, "100%");
  const empty = h("p", { class: "empty" }, t("Add a module to start drawing."));
  const element = h("div", { class: "canvas" }, canvas, empty);
  let draft;
  let places = {};
  let stored = {};
  let status;
  let chosen;
  let begun; // the end that a new connection starts at
  let zoom = 1;

  const boxOf = new Map();
  const show = () => {
    cancel();
    const focused = canvas.contains(document.activeElement) && document.activeElement?.closest?.("[data-key]")?.dataset.key;
    places = arrange(draft, stored);
    boxOf.clear();
    const boxes = draft.boxes();
    empty.hidden = boxes.length > 0;
    for (const box of boxes) boxOf.set(box.name, box);
    const hubs = Object.entries(draft.section("hubs"));
    canvas.replaceChildren(
      ...hubs.flatMap(([name, hub]) => [
        ...hub.from.map((a) => wire(name, "from", a)),
        ...hub.to.map((a) => wire(name, "to", a)),
      ]),
      ...hubs.map(([name, hub]) => hubNode(name, hub)),
      ...boxes.map(boxNode),
    );
    resize();
    showStatus();
    markChoice();
    if (focused) canvas.querySelector(`[data-key="${CSS.escape(focused)}"]`)?.focus({ preventScroll: true });
  };

  const resize = () => {
    let [right, bottom] = [0, 0];
    for (const [id, [x, y]] of Object.entries(places)) {
      const hub = id.startsWith("hub:");
      right = Math.max(right, x + (hub ? HUB.width : BOX.width));
      bottom = Math.max(bottom, y + (hub ? HUB.height : boxHeight(boxOf.get(id))));
    }
    const [width, height] = [right + 32, Math.max(bottom + 32, 160)];
    canvas.setAttribute("viewBox", `0 0 ${width} ${height}`);
    canvas.setAttribute("width", width * zoom);
    canvas.setAttribute("height", height * zoom);
    setText(scale, `${Math.round(zoom * 100)}%`);
  };

  // ----- places of ports and wires -----

  const portPlace = (address, side) => {
    const [name, port] = splitAddress(address);
    const box = boxOf.get(name);
    if (!box) return undefined;
    const [x, y] = places[name];
    return [x + (side === "in" ? 0 : BOX.width), y + BOX.head + box[side].indexOf(port) * BOX.port + BOX.port / 2];
  };
  const hubPlace = (name, side) => {
    const [x, y] = places[`hub:${name}`];
    return [x + (side === "from" ? 0 : HUB.width), y + HUB.height / 2];
  };
  const curve = ([x1, y1], [x2, y2]) => {
    const reach = Math.max(32, Math.min(160, Math.abs(x2 - x1) / 2));
    return `M${x1},${y1}C${x1 + reach},${y1} ${x2 - reach},${y2} ${x2},${y2}`;
  };
  const wirePath = (hub, side, address) => {
    const port = portPlace(address, side === "from" ? "out" : "in");
    if (!port) return "";
    const center = hubPlace(hub, side);
    const [[x1, y1], [x2, y2]] = side === "from" ? [port, center] : [center, port];
    // Route feedback and long connections below the boxes they would cross.
    let bottom = 0;
    if (x2 <= x1) {
      const name = splitAddress(address)[0];
      bottom = Math.max(places[name][1] + boxHeight(boxOf.get(name)), center[1] + HUB.height / 2);
    } else if (x2 - x1 > HUB.width) {
      for (const [id, [x, y]] of Object.entries(places)) {
        if (x <= x1 || x >= x2 || y > Math.max(y1, y2)) continue;
        const height = id.startsWith("hub:") ? HUB.height : boxHeight(boxOf.get(id));
        if (y + height >= Math.min(y1, y2)) bottom = Math.max(bottom, y + height);
      }
    }
    if (!bottom) return curve([x1, y1], [x2, y2]);
    const route = Math.max(y1, y2, bottom) + 16;
    if (x2 > x1) {
      return `M${x1},${y1} C${x1 + 32},${y1} ${x1 + 16},${route} ${x1 + 48},${route} H${x2 - 48} C${x2 - 16},${route} ${x2 - 32},${y2} ${x2},${y2}`;
    }
    return `M${x1},${y1} c32,0 32,${route - y1} 0,${route - y1} H${x2} C${x2 - 32},${route} ${x2 - 32},${y2} ${x2},${y2}`;
  };

  const wire = (hub, side, address) => {
    const d = wirePath(hub, side, address);
    const remove = () => {
      if (!editable) return;
      draft.disconnect(hub, side, address);
      on.change();
    };
    const text = side === "from" ? `${address} → ${hub}` : `${hub} → ${address}`;
    return svg("g", {
      class: "wire", "data-wire": JSON.stringify([hub, side, address]), "data-key": `wire ${text}`,
      tabindex: editable ? 0 : undefined, role: editable ? "button" : undefined,
      "aria-label": editable ? t("Connection {0}. Press Delete to remove it.", text) : text,
      on: {
        dblclick: remove,
        keydown: (e) => { if (["Delete", "Backspace"].includes(e.key)) { e.preventDefault(); remove(); } },
      },
    }, svg("title", {}, editable ? t("{0}: double-click to remove", text) : text),
    svg("path", { class: "reach", d }), svg("path", { class: "seen", d }));
  };

  // ----- boxes -----

  const boxNode = (box) => {
    const [x, y] = places[box.name];
    const height = boxHeight(box);
    const ports = ["in", "out"].flatMap((side) => box[side].map((port, i) => {
      const address = `${box.name}.${port}`;
      const place = [side === "in" ? 0 : BOX.width, BOX.head + i * BOX.port + BOX.port / 2];
      const what = side === "in" ? t("Input {0}", address) : t("Output {0}", address);
      return svg("g", {
        class: `port ${side}`, "data-key": `${side} ${address}`, transform: `translate(${place})`,
        tabindex: editable ? 0 : undefined, role: editable ? "button" : undefined, "aria-label": what,
        on: editable ? endEvents({ side, address }) : {},
      }, svg("title", {}, what),
      svg("rect", { class: "reach", x: side === "in" ? -14 : -BOX.width / 2 + 2, y: -15, width: BOX.width / 2 + 12, height: 30 }),
      svg("circle", { class: "halo", r: 13 }), svg("circle", { class: "seen", r: 6 }),
      svg("text", { x: side === "in" ? 14 : -14, y: 4, "text-anchor": side === "in" ? "start" : "end" }, cut(port, BOX.width / 2 - 18, "600 12px")));
    }));
    return svg("g", {
      class: `box ${box.kind}`, "data-box": box.name, "data-key": `box ${box.name}`, transform: `translate(${x},${y})`,
      tabindex: 0, role: "button", "aria-label": `${box.label}, ${box.name}`,
      on: nodeEvents(box.name, () => choose(box.kind, box.name)),
    }, svg("title", {}, `${box.name}: ${box.label}`),
    box.kind === "copy" && svg("rect", { class: "behind", x: 5, y: 5, width: BOX.width, height, rx: 2 }),
    svg("rect", { class: "body", width: BOX.width, height, rx: 2 }),
    svg("path", { class: "divider", d: `M0,${BOX.head}H${BOX.width}` }),
    svg("text", { class: "name", x: 14, y: 22 }, cut(box.label, BOX.width - 48, "600 14px")),
    svg("text", { class: "detail", x: 14, y: 40 }, cut(`${box.name} · ${box.detail}`, BOX.width - 28, "12px")),
    svg("g", { class: "sign", transform: `translate(${BOX.width - 18},18)` }, svg("title"), svg("circle", { r: 8 }), svg("text", { y: 4, "text-anchor": "middle" })),
    ports);
  };

  const hubNode = (name, hub) => {
    const [x, y] = places[`hub:${name}`];
    return svg("g", {
      class: "hub", "data-hub": name, "data-key": `hub ${name}`, transform: `translate(${x},${y})`,
      tabindex: 0, role: "button", "aria-label": t("Hub {0}, room for {1} messages", name, hub.capacity),
      on: nodeEvents(`hub:${name}`, () => (begun ? finish({ hub: name }) : choose("hub", name)), { hub: name }),
    }, svg("rect", { class: "body", width: HUB.width, height: HUB.height, rx: 2 }),
    svg("text", { class: "name", x: HUB.width / 2, y: 19, "text-anchor": "middle" }, cut(name, HUB.width - 24, "600 13px")),
    svg("rect", { class: "track", x: 24, y: 28, width: HUB.width - 48, height: 4, rx: 2 }),
    svg("rect", { class: "fill", x: 24, y: 28, width: 0, height: 4, rx: 2 }),
    svg("title"));
  };

  // ----- choosing and moving -----

  const choose = (kind, name) => {
    cancel();
    chosen = kind && { kind, name };
    markChoice();
    on.select(kind, name);
  };
  const markChoice = () => {
    for (const node of canvas.querySelectorAll("[data-box], [data-hub]")) {
      const [kind, name] = node.dataset.hub !== undefined ? ["hub", node.dataset.hub] : ["box", node.dataset.box];
      const is = chosen?.name === name && (chosen.kind === "hub") === (kind === "hub");
      node.classList.toggle("chosen", is);
      node.setAttribute("aria-pressed", is);
    }
  };

  const pointer = (event) => {
    const area = canvas.getBoundingClientRect();
    return [(event.clientX - area.left) / zoom, (event.clientY - area.top) / zoom];
  };

  const move = (id, x, y) => {
    const place = [x, y].map((n) => Math.max(16, Math.round(n / GRID) * GRID));
    places[id] = place;
    stored = { ...stored, [id]: place };
    const isHub = id.startsWith("hub:");
    const node = canvas.querySelector(isHub ? `[data-hub="${CSS.escape(id.slice(4))}"]` : `[data-box="${CSS.escape(id)}"]`);
    node.setAttribute("transform", `translate(${place})`);
    for (const w of canvas.querySelectorAll("[data-wire]")) {
      const d = wirePath(...JSON.parse(w.dataset.wire));
      for (const path of w.querySelectorAll("path")) path.setAttribute("d", d);
    }
  };
  const moved = () => {
    resize();
    // Only what exists. Everything keeps its place from now on.
    stored = { ...places };
    on.place(stored);
  };

  const nodeEvents = (id, act, end) => ({
    pointerdown: (event) => {
      const node = event.currentTarget;
      node.dataset.moved = "";
      if (event.button !== 0 || !event.isPrimary || (begun && end)) return;
      cancel();
      node.setPointerCapture(event.pointerId);
      const start = pointer(event);
      const [x, y] = places[id];
      let isMoved = false;
      const drag = (e) => {
        if (e.pointerId !== event.pointerId) return;
        const now = pointer(e);
        const [dx, dy] = [now[0] - start[0], now[1] - start[1]];
        if (!isMoved && Math.hypot(dx, dy) < 4) return;
        isMoved = true;
        move(id, x + dx, y + dy);
      };
      const drop = (e) => {
        if (e.pointerId !== event.pointerId) return;
        window.removeEventListener("pointermove", drag);
        window.removeEventListener("pointerup", drop);
        window.removeEventListener("pointercancel", drop);
        node.dataset.moved = isMoved ? "yes" : "";
        if (isMoved) moved();
      };
      window.addEventListener("pointermove", drag);
      window.addEventListener("pointerup", drop);
      window.addEventListener("pointercancel", drop);
    },
    click: (event) => { if (!event.currentTarget.dataset.moved) act(); },
    keydown: (event) => {
      const step = { ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1] }[event.key];
      if (event.key === "Enter" || event.key === " ") {
        event.preventDefault();
        act();
      } else if (step && event.target === event.currentTarget) {
        event.preventDefault();
        move(id, places[id][0] + step[0] * 2 * GRID, places[id][1] + step[1] * 2 * GRID);
        moved();
      }
    },
  });

  // ----- connecting -----

  // Both ways work: drag from one end to the other, or choose one after the
  // other, which also works with the keyboard.
  const line = svg("path", { class: "new" });
  const same = (a, b) => a.side === b.side && a.address === b.address;
  let dragging;
  const begin = (end) => {
    begun = end;
    element.classList.add("connecting");
    const side = end.side === "out" ? "in" : "out";
    for (const node of canvas.querySelectorAll(`.port.${side}, .hub`)) node.classList.add("target");
    const start = canvas.querySelector(`[data-key="${end.side} ${CSS.escape(end.address)}"]`);
    start.classList.add("start");
    setText(hint, t("Now choose where {0} leads. Escape cancels.", end.address));
  };
  const cancel = () => {
    dragging?.abort();
    begun = undefined;
    line.remove();
    element.classList.remove("connecting");
    for (const node of canvas.querySelectorAll(".target, .start")) node.classList.remove("target", "start");
    setText(hint, instructions);
  };
  const finish = (end) => {
    const start = begun;
    cancel();
    if (!start || same(start, end)) return;
    const hub = draft.connect(start, end);
    if (hub === undefined) {
      setText(hint, t("Connect an output with an input, or one of them with a hub."));
      return;
    }
    on.change();
    setText(hint, t("Connected through hub {0}. Double-click a line to remove it.", hub));
  };
  const activate = (end) => begun ? finish(end) : begin(end);
  const endEvents = (end) => ({
    pointerdown: (event) => {
      event.stopPropagation();
      if (event.button !== 0 || !event.isPrimary) return;
      if (begun) {
        if (same(begun, end)) cancel();
        return;
      }
      begin(end);
      event.currentTarget.setPointerCapture(event.pointerId);
      const from = portPlace(end.address, end.side);
      dragging = new AbortController();
      const options = { signal: dragging.signal };
      const drag = (e) => {
        if (e.pointerId !== event.pointerId) return;
        const to = pointer(e);
        line.setAttribute("d", end.side === "out" ? curve(from, to) : curve(to, from));
        if (!line.isConnected) canvas.append(line);
      };
      const drop = (e) => {
        if (e.pointerId !== event.pointerId) return;
        dragging.abort();
        line.remove();
        const target = document.elementFromPoint(e.clientX, e.clientY)?.closest(".port, .hub");
        if (!target || !canvas.contains(target)) { cancel(); return; }
        if (target.dataset.hub) { finish({ hub: target.dataset.hub }); return; }
        const [side, address] = target.dataset.key.split(" ");
        if (!same(end, { side, address })) finish({ side, address });
      };
      window.addEventListener("pointermove", drag, options);
      window.addEventListener("pointerup", drop, options);
      window.addEventListener("pointercancel", cancel, options);
      window.addEventListener("blur", cancel, options);
      window.addEventListener("keydown", (e) => { if (e.key === "Escape") cancel(); }, options);
    },
    click: (event) => {
      event.stopPropagation();
      // Pointer capture sends the click that follows a drag back to its start.
      if (!event.detail || (begun && !same(begun, end))) activate(end);
    },
    keydown: (event) => {
      if (event.key !== "Enter" && event.key !== " ") return;
      event.preventDefault();
      event.stopPropagation();
      activate(end);
    },
  });
  element.addEventListener("keydown", (event) => { if (event.key === "Escape") cancel(); });
  element.addEventListener("click", (event) => {
    if (event.target !== canvas && event.target !== element) return;
    if (begun) cancel();
    else choose();
  });

  // ----- what is happening -----

  const showStatus = () => {
    const modules = modulesOf(status);
    for (const node of canvas.querySelectorAll("[data-box]")) {
      const sign = node.querySelector(".sign");
      const members = boxOf.get(node.dataset.box).members.map((m) => modules[m]);
      sign.style.display = members.some(Boolean) ? "" : "none";
      const [kind, word] = health(members);
      sign.dataset.kind = kind;
      setText(sign.querySelector("title"), t(word));
      setText(sign.querySelector("text"), SIGNS[kind]);
    }
    const hubs = status?.worker?.levels?.hubs;
    for (const node of canvas.querySelectorAll("[data-hub]")) {
      const name = node.dataset.hub;
      const { capacity } = draft.section("hubs")[name];
      const waiting = hubs?.[name]?.items ?? 0;
      const share = Math.min(1, waiting / capacity);
      node.querySelector(".fill").setAttribute("width", share * (HUB.width - 48));
      node.classList.toggle("full", share >= 1);
      setText(node.querySelector("title"), t("{0} of {1} messages wait here", count(waiting), count(capacity)));
    }
  };

  const setZoom = (factor) => {
    zoom = Math.min(2, factor);
    resize();
  };

  return {
    element, hint, scale,
    fit: () => {
      const { width, height } = canvas.viewBox.baseVal;
      setZoom(Math.min(1, (element.clientWidth - 1) / width, (element.clientHeight - 1) / height));
      element.scrollTo(0, 0);
    },
    show: (d, s) => { draft = d; if (s) stored = s; show(); },
    showStatus: (s) => { status = s; if (draft) showStatus(); },
    choose,
    zoomIn: () => setZoom(zoom * 1.25),
    zoomOut: () => setZoom(Math.max(Math.min(0.3, zoom), zoom / 1.25)),
    rearrange: () => { stored = {}; show(); on.place({ ...places }); },
  };
}
