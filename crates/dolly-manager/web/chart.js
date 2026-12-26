// A line for one series over the last minutes. The values are also available
// as a table, and with the arrow keys.
import { h, svg, short, setText } from "./page.js";
import { t } from "./text.js";

const HEIGHT = 180;
const MARGIN = { top: 12, right: 56, bottom: 24, left: 48 };
/** Readings are kept for this many seconds. */
const SPAN = 300;

/** Steps of 1, 2 or 5 times a power of ten, at most four of them. */
export function ticks(max) {
  if (!(max > 0)) return [0, 1];
  const raw = max / 4;
  const power = 10 ** Math.floor(Math.log10(raw));
  const step = [1, 2, 5, 10].find((f) => f * power >= raw) * power;
  const all = [];
  for (let i = 0; i * step < max + step; i += 1) all.push(Number((i * step).toPrecision(12)));
  return all;
}

export function lineChart(title) {
  const readings = [];
  const plot = svg("svg", { height: HEIGHT, role: "img", tabindex: 0, class: "chart" });
  const tip = h("div", { class: "tip", hidden: true }, h("strong"), h("span"));
  const body = h("tbody");
  const waiting = h("p", { class: "quiet" }, t("Collecting measurements…"));
  const element = h("figure", {},
    h("figcaption", {}, title),
    waiting,
    h("div", { class: "plot" }, plot, tip),
    h("details", { on: { toggle: () => fillTable() } }, h("summary", {}, t("Show as a table")),
      h("div", { class: "scroll short" }, h("table", {},
        h("thead", {}, h("tr", {}, h("th", { scope: "col" }, t("Time")), h("th", { scope: "col", class: "number" }, title))), body))));
  let marked;

  const clock = (time) => new Date(time * 1000).toLocaleTimeString();
  const fillTable = () => {
    if (element.querySelector("details").open) {
      body.replaceChildren(...readings.toReversed().map((r) =>
        h("tr", {}, h("td", {}, clock(r.time)), h("td", { class: "number" }, short(r.value)))));
    }
  };

  const draw = () => {
    const width = Math.max(240, plot.parentElement.clientWidth);
    waiting.hidden = readings.length > 1;
    plot.parentElement.hidden = readings.length < 2;
    if (readings.length < 2) return;
    const last = readings.at(-1);
    const levels = ticks(Math.max(...readings.map((r) => r.value)));
    const x = (time) => MARGIN.left + (width - MARGIN.left - MARGIN.right) * (1 - (last.time - time) / SPAN);
    const y = (value) => HEIGHT - MARGIN.bottom - (HEIGHT - MARGIN.top - MARGIN.bottom) * (value / levels.at(-1));
    const right = width - MARGIN.right;
    const line = readings.map((r, i) => `${i ? "L" : "M"}${x(r.time).toFixed(1)},${y(r.value).toFixed(1)}`).join("");
    const minutes = [5, 4, 3, 2, 1, 0];
    plot.setAttribute("width", width);
    plot.setAttribute("aria-label", `${title}: ${short(last.value)}`);
    plot.replaceChildren(
      ...levels.map((v) => svg("line", { class: "grid", x1: MARGIN.left, x2: right, y1: y(v), y2: y(v) })),
      ...levels.map((v) => svg("text", { x: MARGIN.left - 8, y: y(v) + 4, "text-anchor": "end" }, short(v))),
      ...minutes.map((m) => svg("text", { x: x(last.time - m * 60), y: HEIGHT - 6, "text-anchor": "middle" }, m ? t("−{0} min", m) : t("now"))),
      svg("path", { class: "wash", d: `${line}L${right},${y(0)}L${x(readings[0].time)},${y(0)}Z` }),
      svg("path", { class: "line", d: line }),
      svg("circle", { class: "dot", cx: x(last.time), cy: y(last.value), r: 4 }),
      svg("text", { class: "value", x: x(last.time) + 10, y: y(last.value) + 4 }, short(last.value)),
    );
    tip.hidden = marked === undefined;
    if (marked === undefined) return;
    const r = readings[Math.min(marked, readings.length - 1)];
    plot.append(
      svg("line", { class: "cross", x1: x(r.time), x2: x(r.time), y1: MARGIN.top, y2: HEIGHT - MARGIN.bottom }),
      svg("circle", { class: "dot", cx: x(r.time), cy: y(r.value), r: 4 }));
    setText(tip.firstChild, short(r.value));
    setText(tip.lastChild, clock(r.time));
    tip.style.left = `${Math.min(x(r.time) + 12, width - 110)}px`;
    tip.style.top = `${MARGIN.top}px`;
    element.nearest = (px) => {
      const time = last.time - SPAN * (1 - (px - MARGIN.left) / (width - MARGIN.left - MARGIN.right));
      return readings.reduce((best, q, i) => (Math.abs(q.time - time) < Math.abs(readings[best].time - time) ? i : best), 0);
    };
  };

  const mark = (index) => { marked = index; draw(); };
  plot.addEventListener("pointermove", (event) => {
    if (marked === undefined) mark(readings.length - 1);
    mark(element.nearest(event.clientX - plot.getBoundingClientRect().left));
  });
  plot.addEventListener("pointerleave", () => mark(undefined));
  plot.addEventListener("blur", () => mark(undefined));
  plot.addEventListener("focus", () => mark(readings.length - 1));
  plot.addEventListener("keydown", (event) => {
    const step = { ArrowLeft: -1, ArrowRight: 1 }[event.key];
    if (!step || marked === undefined) return;
    event.preventDefault();
    mark(Math.min(readings.length - 1, Math.max(0, marked + step)));
  });
  const watcher = new ResizeObserver(draw);
  watcher.observe(element);

  element.push = (time, value) => {
    readings.push({ time, value });
    while (readings[0].time < time - SPAN) {
      readings.shift();
      if (marked) marked -= 1;
    }
    draw();
    fillTable();
  };
  element.close = () => watcher.disconnect();
  return element;
}
