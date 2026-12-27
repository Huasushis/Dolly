// Elements, requests, tables and forms. Nothing here knows what Dolly does.
//
// Texts from the manager are only ever inserted as text, never as markup. The
// policy of the page forbids the latter as well.
import { t } from "./text.js";

// ----- elements -----

const SVG = "http://www.w3.org/2000/svg";

function build(element, attributes, children) {
  for (const [name, value] of Object.entries(attributes ?? {})) {
    if (name === "on") {
      for (const [event, f] of Object.entries(value)) element.addEventListener(event, f);
    } else if (["value", "checked", "disabled", "open", "selected"].includes(name)) {
      element[name] = value;
    } else if (value === true) {
      element.setAttribute(name, "");
    } else if (value !== false && value != null) {
      element.setAttribute(name, value);
    }
  }
  element.append(...children.flat(Infinity).filter((c) => c != null && c !== false));
  return element;
}

export const h = (tag, attributes, ...children) =>
  build(document.createElement(tag), attributes, children);
export const svg = (tag, attributes, ...children) =>
  build(document.createElementNS(SVG, tag), attributes, children);

const icons = {
  add: "M12 4v16M4 12h16",
  start: "M6 4v16l13-8z",
  pause: "M8 5v14M16 5v14",
  restart: "M3 5v6h6M3 11a9 9 0 1 1 3 8",
  stop: "M5 5h14v14H5z",
  exit: "M10 4H4v16h6M9 12h12m-5-5 5 5-5 5",
  undo: "M9 4 3 10l6 6M3 10h11a6 6 0 0 1 6 6v3",
  redo: "M15 4 21 10l-6 6M21 10H10a6 6 0 0 0-6 6v3",
  arrange: "M3 8h6v8H3zM15 3h6v6h-6zM15 15h6v6h-6zM9 12h3m3-6h-3v12h3",
  fit: "M4 9V4h5m6 0h5v5m0 6v5h-5m-6 0H4v-5",
  remove: "M3 6h18M9 6V3h6v3M6 6l1 15h10l1-15M10 10v7m4-7v7",
  compare: "M3 7h17l-4-4m5 14H4l4 4",
};
export const icon = (name) => svg("svg", {
  class: "icon", "aria-hidden": "true", width: 16, height: 16, viewBox: "0 0 24 24",
  fill: "none", stroke: "currentColor", "stroke-width": 2, "stroke-linecap": "round", "stroke-linejoin": "round",
}, svg("path", { d: icons[name] }));

export const button = (label, action, { symbol, ...attributes } = {}) =>
  h("button", { type: "button", on: { click: action }, ...attributes }, symbol && icon(symbol), label);

/** Changes a text only if it differs, so that a selection survives. */
export function setText(element, text) {
  if (element.textContent !== String(text)) element.textContent = text;
}

/** A state never relies on its colour: there is a sign and a word as well. */
const SIGNS = { good: "✓", warning: "!", critical: "✕", quiet: "○", busy: "…" };
export function state(kind, label) {
  const element = h("span", { class: "state" }, h("span", { class: "sign", "aria-hidden": "true" }), h("span"));
  element.show = (kind, label) => {
    if (element.dataset.kind !== kind) element.dataset.kind = kind;
    setText(element.firstChild, SIGNS[kind]);
    setText(element.lastChild, label);
  };
  element.show(kind, label);
  return element;
}

// ----- requests -----

// JSON.parse keeps only the last occurrence of a field. Once a form is
// submitted the manager cannot see the other values, so check the source.
export function parseDocument(source) {
  const value = JSON.parse(source);
  const objects = [];
  for (const [token] of source.matchAll(/"(?:[^"\\]|\\.)*"\s*:?|[{}]|-?\d+(?:\.\d+)?(?:[Ee][+-]?\d+)?/g)) {
    if (token === "{") objects.push(new Set());
    else if (token === "}") objects.pop();
    else if (token.endsWith(":")) {
      const key = JSON.parse(token.slice(0, -1));
      const fields = objects.at(-1);
      if (fields.has(key)) throw new Error(t("Duplicate field {0}.", key));
      fields.add(key);
    } else if (!token.startsWith('"')) {
      const number = Number(token);
      if (!Number.isFinite(number) || (Number.isInteger(number) && !Number.isSafeInteger(number))) {
        throw new Error(t("Number out of range."));
      }
    }
  }
  return value;
}

export class Refused extends Error {
  constructor({ code, message }) {
    super(message);
    this.code = code;
  }
}

// The cookie alone does not suffice: browsers send it to every port of this
// machine. What is stored here is only given to pages of this address.
const SESSION = "dolly-session";
export const session = () => JSON.parse(localStorage.getItem(SESSION) ?? "null");
export const forgetSession = () => localStorage.removeItem(SESSION);
export const mayOperate = () => session()?.right === "operate";

async function post(path, body, signal) {
  const response = await fetch(path, {
    method: "POST",
    headers: { "content-type": "application/json", "x-dolly-token": session()?.token ?? "" },
    body: JSON.stringify(body),
    signal,
  });
  const answer = await response.json();
  if (answer.error) {
    if (answer.error.code === "NO_SESSION" && path !== "/login") {
      forgetSession();
      window.dispatchEvent(new Event("dolly-session-ended"));
    }
    throw new Refused(answer.error);
  }
  return answer.ok;
}

export async function logIn(code) {
  localStorage.setItem(SESSION, JSON.stringify(await post("/login", { code })));
}

export async function logOut() {
  await post("/logout", {}).catch(() => {});
  forgetSession();
}

/** Asks for something. `about` has `instance` and `args`. */
export const look = (operation, about = {}, signal) => post(`/api/${operation}`, about, signal);

/** Changes something. If the answer is lost, its result is looked up: nobody
 *  learns "failed" about something that happened. */
export async function change(operation, about = {}) {
  const op = `web-${crypto.randomUUID()}`;
  let receipt;
  try {
    receipt = await post(`/api/${operation}`, { ...about, op });
  } catch (error) {
    if (error instanceof Refused && error.code !== "UNKNOWN") throw error;
    await new Promise((done) => setTimeout(done, 1000));
    receipt = await look("operation", { args: { id: op } });
  }
  if (receipt.state === "applied" || receipt.state === "applying") return receipt;
  if (receipt.state === "blocked") {
    throw new Error(t("Operation {0} is blocked. {1}", op, receipt.result?.reason ?? ""));
  }
  if (receipt.state === "superseded") throw new Error(t("A later command replaced operation {0}.", op));
  if (receipt.state === "rejected" && receipt.result?.message) throw new Refused(receipt.result);
  throw new Refused({ code: "UNKNOWN", message: t("Nobody knows whether this happened. Operation: {0}", op) });
}

let codes = {};
export const setCodes = (c) => { codes = c; };
/** For people: what was refused, and why. The details are in English. */
export function explain(error) {
  if (error instanceof Refused) {
    const meaning = codes[error.code];
    return meaning && t(meaning) !== meaning ? `${t(meaning)} (${error.message})` : error.message;
  }
  if (error instanceof TypeError) return t("The manager does not answer.");
  return String(error);
}

/** Runs `f` now and then every `seconds`, never twice at once, and not while
 *  nobody can see the page. Returns a function that ends this. */
export function repeat(seconds, f) {
  const stop = new AbortController();
  (async () => {
    while (!stop.signal.aborted) {
      if (!document.hidden) {
        try { await f(stop.signal); } catch (error) { if (!stop.signal.aborted) console.warn(error); }
      }
      await new Promise((done) => setTimeout(done, seconds * 1000));
    }
  })();
  return () => stop.abort();
}

// ----- notes and questions -----

const notes = h("div", { class: "notes", role: "status", "aria-live": "polite" });
export const noteArea = notes;

export function note(text, kind = "good") {
  const entry = h("div", { class: "note" }, state(kind, text), button("×", () => entry.remove(), { "aria-label": t("Close") }));
  notes.append(entry);
  if (kind === "good") setTimeout(() => entry.remove(), 6000);
}

/** Runs `f` with the button switched off, and tells about a refusal. */
export async function run(event, f) {
  const source = event?.currentTarget;
  if (source) source.disabled = true;
  try {
    return await f();
  } catch (error) {
    note(explain(error), "critical");
    return undefined;
  } finally {
    if (source) source.disabled = false;
  }
}

/** Asks before something that cannot be undone. */
export function confirm(question, action) {
  return new Promise((answer) => {
    const dialog = h("dialog", { on: { close: () => { dialog.remove(); answer(dialog.returnValue === "yes"); } } },
      h("p", {}, question),
      h("div", { class: "row" },
        button(action, () => dialog.close("yes"), { class: "danger" }),
        button(t("Cancel"), () => dialog.close("no"), { autofocus: true })));
    document.body.append(dialog);
    dialog.showModal();
  });
}

// ----- numbers and times -----

let locale = "en";
export const setLocale = (l) => { locale = l; };
export const count = (n) => new Intl.NumberFormat(locale).format(n);
export const short = (n) =>
  new Intl.NumberFormat("en", { notation: n >= 10_000 ? "compact" : "standard", maximumFractionDigits: n < 10 ? 1 : 0 }).format(n);
export function bytes(n) {
  const units = ["B", "KiB", "MiB", "GiB"];
  let unit = 0;
  while (n >= 1024 && unit < 3) { n /= 1024; unit += 1; }
  return `${short(n)} ${units[unit]}`;
}
/** Seconds since 1970. */
export const when = (seconds) =>
  seconds ? new Intl.DateTimeFormat(locale, { dateStyle: "short", timeStyle: "medium" }).format(seconds * 1000) : "";

// ----- tables -----

/** A table whose cells are changed in place, so that focus and selection
 *  survive. A column has `title` and either `text(row)` or `make(row)`, which
 *  returns an element that may have a function `update(row)`. */
export function table(columns, { caption, empty } = {}) {
  const body = h("tbody");
  const rows = new Map();
  const nothing = h("p", { class: "quiet", hidden: true }, empty ?? t("Nothing here."));
  const element = h("div", { class: "scroll" },
    h("table", {},
      caption && h("caption", {}, caption),
      h("thead", {}, h("tr", {}, columns.map((c) => h("th", { scope: "col", class: c.class }, c.title)))),
      body),
    nothing);
  element.update = (list, key) => {
    const known = new Set();
    let place = body.firstChild;
    for (const row of list) {
      const id = String(key(row));
      known.add(id);
      let entry = rows.get(id);
      if (!entry) {
        const cells = columns.map((c) => {
          const made = c.make?.(row);
          return { made, td: h("td", { class: c.class }, made) };
        });
        entry = { cells, tr: h("tr", {}, cells.map((c) => c.td)) };
        rows.set(id, entry);
      }
      entry.cells.forEach(({ made, td }, i) => {
        if (columns[i].text) {
          const text = columns[i].text(row);
          setText(td, text == null || text === "" ? "–" : text);
        }
        else made?.update?.(row);
      });
      if (entry.tr === place) place = place.nextSibling;
      else body.insertBefore(entry.tr, place);
    }
    for (const [id, entry] of rows) {
      if (!known.has(id)) { entry.tr.remove(); rows.delete(id); }
    }
    nothing.hidden = list.length > 0;
    element.firstChild.hidden = list.length === 0;
  };
  return element;
}

/** A name, a bar and a figure per row: how much of a limit is used. */
export function meters(caption) {
  const bar = (row) => {
    const width = 160;
    const fill = svg("rect", { height: 6, rx: 1, class: "fill" });
    const element = svg("svg", { class: "meter", width, height: 6, "aria-hidden": "true" },
      svg("rect", { width, height: 6, rx: 1, class: "track" }), fill);
    element.update = ({ used, limit }) => {
      const share = Math.min(1, used / limit);
      fill.setAttribute("width", used === 0 ? 0 : Math.max(8, share * width));
      element.dataset.kind = share >= 1 ? "full" : "some";
    };
    element.update(row);
    return element;
  };
  return table([
    { title: t("Queue"), text: (r) => r.name },
    { title: t("Used"), make: bar },
    { title: t("Messages"), class: "number", text: (r) => t("{0} of {1}", count(r.used), count(r.limit)) },
    { title: t("Size"), class: "number", text: (r) => bytes(r.bytes) },
  ], { caption, empty: t("There are no queues.") });
}

// ----- forms -----

let ids = 0;
/** A labelled control. `hint` explains it. */
export function labelled(label, control, hint) {
  const id = control.id || `c${(ids += 1)}`;
  control.id = id;
  const explanation = hint && h("small", { id: `${id}-hint` }, hint);
  if (hint) control.setAttribute("aria-describedby", `${id}-hint`);
  return h("div", { class: control.type === "checkbox" ? "field check" : "field" }, h("label", { for: id }, label), control, explanation);
}

/** A control for one field of a package manifest. Returns the element, and
 *  `read()` with the value, or undefined where the default applies. */
export function fieldControl(name, field, value, onChange) {
  const set = value !== undefined;
  const shown = set ? value : field.default;
  let control;
  let read;
  if (field.kind === "bool") {
    control = h("select", {}, [true, false].map((v) => h("option", { value: String(v), selected: v === shown }, v ? t("yes") : t("no"))));
    read = () => control.value === "true";
  } else if (field.kind === "choice") {
    control = h("select", {}, field.options.map((o) => h("option", { value: o, selected: o === shown }, o)));
    read = () => control.value;
  } else if (field.kind === "int") {
    control = h("input", { type: "number", min: field.min, max: field.max, step: 1, value: shown, required: true });
    read = () => control.valueAsNumber;
  } else {
    control = h("input", { type: "text", maxlength: field.maxLength, value: shown });
    read = () => control.value;
  }
  control.addEventListener("change", () => {
    if (control.reportValidity()) onChange(read() === field.default ? undefined : read());
  });
  return { element: labelled(name, control, field.description), read };
}

/** A control for one field of the table of operations. `read()` returns
 *  undefined if nothing was entered, and throws for a wrong entry. */
export function operationControl(field) {
  const name = field.name;
  const text = (attributes) => h("input", { type: "text", required: field.required, ...attributes });
  const json = (value) => {
    if (value.trim() === "") return undefined;
    try {
      return parseDocument(value);
    } catch (error) {
      throw new Refused({ code: "BAD_FIELDS", message: `${name}: ${error.message}` });
    }
  };
  let control;
  let read;
  switch (field.kind) {
    case "flag":
      control = h("input", { type: "checkbox" });
      read = () => control.checked || undefined;
      break;
    case "number":
      control = h("input", { type: "number", min: field.min, step: 1, required: field.required,
        max: Number.isSafeInteger(field.max) ? field.max : undefined });
      read = () => (Number.isNaN(control.valueAsNumber) ? undefined : control.valueAsNumber);
      break;
    case "modules":
      control = text({ placeholder: "A, B" });
      read = () => {
        const names = control.value.split(",").map((n) => n.trim()).filter(Boolean);
        return names.length ? names : undefined;
      };
      break;
    case "template":
    case "deployment":
    case "values":
      control = h("textarea", { rows: 6, spellcheck: "false", required: field.required, placeholder: "{ }" });
      read = () => json(control.value);
      break;
    default:
      control = text();
      read = () => control.value || undefined;
  }
  return { name, read, element: labelled(name, control, field.summary) };
}
