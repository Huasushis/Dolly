// Draws a draft and lets somebody change it with the pointer or the keyboard.
import { h, svg, setText, count } from "./page.js";
import { t } from "./text.js";
import { BOX, GRID, HUB, arrange, boxHeight, health, modulesOf, splitAddress } from "./draft.js";

const SIGNS = { good: "✓", warning: "!", critical: "✕", quiet: "○", busy: "…" };
const cut = (text, length) => (text.length > length ? `${text.slice(0, length - 1)}…` : text);

/**
 * `on.select(kind, name)` is told what was chosen, `on.change()` that the draft
 * was changed, `on.place(places)` that something was moved. If `editable` is
 * false, everything can be moved, but nothing connected.
 */
export function graphView({ editable, on }) {
  const canvas = svg("svg", { class: "graph", role: "group", "aria-label": t("Modules and connections") });
  const hint = h("p", { class: "quiet", role: "status" });
  const element = h("div", { class: "canvas" }, canvas);
  let draft;
  let places = {};
  let stored = {};
  let status;
  let chosen;
  let begun; // the end that a new connection starts at
  let zoom = 1;

  const boxOf = new Map();
  const show = () => {
    const focused = document.activeElement?.closest?.("[data-key]")?.dataset.key;
    places = arrange(draft, stored);
    boxOf.clear();
    const boxes = draft.boxes();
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
    if (focused) canvas.querySelector(`[data-key="${CSS.escape(focused)}"]`)?.focus();
  };

  const resize = () => {
    let [right, bottom] = [0, 0];
    for (const [id, [x, y]] of Object.entries(places)) {
      const hub = id.startsWith("hub:");
      right = Math.max(right, x + (hub ? HUB.width : BOX.width));
      bottom = Math.max(bottom, y + (hub ? HUB.height : boxHeight(boxOf.get(id))));
    }
    const [width, height] = [right + 48, Math.max(bottom + 48, 240)];
    canvas.setAttribute("viewBox", `0 0 ${width} ${height}`);
    canvas.setAttribute("width", width * zoom);
    canvas.setAttribute("height", height * zoom);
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
    return side === "from" ? curve(port, hubPlace(hub, "from")) : curve(hubPlace(hub, "to"), port);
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
        class: "port", "data-key": `${side} ${address}`, transform: `translate(${place})`,
        tabindex: editable ? 0 : undefined, role: editable ? "button" : undefined, "aria-label": what,
        on: editable ? endEvents({ side, address }) : {},
      }, svg("title", {}, what), svg("circle", { class: "reach", r: 11 }), svg("circle", { class: "seen", r: 5 }),
      svg("text", { x: side === "in" ? 12 : -12, y: 4, "text-anchor": side === "in" ? "start" : "end" }, cut(port, 11)));
    }));
    return svg("g", {
      class: `box ${box.kind}`, "data-box": box.name, "data-key": `box ${box.name}`, transform: `translate(${x},${y})`,
      tabindex: 0, role: "button", "aria-label": `${box.label}, ${box.name}`,
      on: nodeEvents(box.name, () => choose(box.kind, box.name)),
    }, svg("title", {}, `${box.name}: ${box.label}`),
    box.kind === "copy" && svg("rect", { class: "behind", x: 5, y: 5, width: BOX.width, height, rx: 8 }),
    svg("rect", { class: "body", width: BOX.width, height, rx: 8 }),
    svg("text", { class: "name", x: 12, y: 20 }, cut(box.label, 18)),
    svg("text", { class: "detail", x: 12, y: 36 }, cut(`${box.name} · ${box.detail}`, 27)),
    svg("g", { class: "sign", transform: `translate(${BOX.width - 18},18)` }, svg("title"), svg("circle", { r: 8 }), svg("text", { y: 4, "text-anchor": "middle" })),
    ports);
  };

  const hubNode = (name, hub) => {
    const [x, y] = places[`hub:${name}`];
    return svg("g", {
      class: "hub", "data-hub": name, "data-key": `hub ${name}`, transform: `translate(${x},${y})`,
      tabindex: 0, role: "button", "aria-label": t("Hub {0}, room for {1} messages", name, hub.capacity),
      on: nodeEvents(`hub:${name}`, () => (begun ? finish({ hub: name }) : choose("hub", name)), { hub: name }),
    }, svg("rect", { class: "body", width: HUB.width, height: HUB.height, rx: 20 }),
    svg("text", { class: "name", x: HUB.width / 2, y: 17, "text-anchor": "middle" }, cut(name, 13)),
    svg("rect", { class: "track", x: 24, y: 25, width: HUB.width - 48, height: 4, rx: 2 }),
    svg("rect", { class: "fill", x: 24, y: 25, width: 0, height: 4, rx: 2 }),
    svg("title"));
  };

  // ----- choosing and moving -----

  const choose = (kind, name) => {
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
    const place = [x, y].map((n) => Math.max(0, Math.round(n / GRID) * GRID));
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
    on.place({ ...places });
  };

  const nodeEvents = (id, act, end) => ({
    pointerdown: (event) => {
      const node = event.currentTarget;
      node.dataset.moved = "";
      if (event.button !== 0 || (begun && end)) return;
      const start = pointer(event);
      const [x, y] = places[id];
      let isMoved = false;
      const drag = (e) => {
        const now = pointer(e);
        const [dx, dy] = [now[0] - start[0], now[1] - start[1]];
        if (!isMoved && Math.hypot(dx, dy) < 4) return;
        isMoved = true;
        move(id, x + dx, y + dy);
      };
      const drop = () => {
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
  const begin = (end) => {
    begun = end;
    element.classList.add("connecting");
    setText(hint, t("Now choose where {0} leads. Escape cancels.", end.address));
  };
  const cancel = () => {
    begun = undefined;
    line.remove();
    element.classList.remove("connecting");
    setText(hint, "");
  };
  const finish = (end) => {
    const start = begun;
    cancel();
    if (draft.connect(start, end) === undefined) {
      setText(hint, t("Connect an output with an input, or one of them with a hub."));
      return;
    }
    on.change();
  };
  const endEvents = (end) => ({
    pointerdown: (event) => {
      if (event.button !== 0) return;
      event.stopPropagation();
      if (begun) return;
      begin(end);
      const from = portPlace(end.address, end.side);
      const drag = (e) => {
        const to = pointer(e);
        line.setAttribute("d", end.side === "out" ? curve(from, to) : curve(to, from));
        if (!line.isConnected) canvas.append(line);
      };
      const drop = (e) => {
        window.removeEventListener("pointermove", drag);
        window.removeEventListener("pointerup", drop);
        window.removeEventListener("pointercancel", drop);
        line.remove();
        const target = document.elementFromPoint(e.clientX, e.clientY)?.closest?.("[data-key]");
        const [kind, ...rest] = (target?.dataset.key ?? "").split(" ");
        const name = rest.join(" ");
        if (["in", "out"].includes(kind) && name !== end.address) finish({ side: kind, address: name });
        else if (kind === "hub") finish({ hub: name });
        else if (name !== end.address) cancel();
      };
      window.addEventListener("pointermove", drag);
      window.addEventListener("pointerup", drop);
      window.addEventListener("pointercancel", drop);
    },
    click: (event) => {
      event.stopPropagation();
      if (begun && begun.address !== end.address) finish(end);
    },
    keydown: (event) => {
      if (event.key !== "Enter" && event.key !== " ") return;
      event.preventDefault();
      event.stopPropagation();
      if (!begun) begin(end);
      else if (begun.address === end.address) cancel();
      else finish(end);
    },
  });
  element.addEventListener("keydown", (event) => { if (event.key === "Escape") cancel(); });
  canvas.addEventListener("click", (event) => {
    if (event.target !== canvas) return;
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
    zoom = Math.min(2, Math.max(0.4, factor));
    resize();
  };

  return {
    element, hint,
    show: (d, s) => { draft = d; if (s) stored = s; show(); },
    showStatus: (s) => { status = s; if (draft) showStatus(); },
    choose,
    zoomIn: () => setZoom(zoom * 1.25),
    zoomOut: () => setZoom(zoom / 1.25),
    rearrange: () => { stored = {}; show(); on.place({ ...places }); },
  };
}
