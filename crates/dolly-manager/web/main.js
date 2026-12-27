// The frame of the console: sessions, addresses, the list of instances.
import {
  Refused, button, change, explain, h, icon, labelled, logIn, logOut, look, mayOperate, note, noteArea, repeat, run,
  parseDocument, session, setCodes, setLocale, state, table, when,
} from "./page.js";
import { language, setLanguage, t } from "./text.js";
import { Draft, instanceHealth } from "./draft.js";
import { editor } from "./editor.js";
import { eventTable, instancePage } from "./instance.js";

const app = { operations: [], packages: [] };
const LANGUAGE = "dolly-language";
/** Where the draft of a new instance is kept until it is created. */
const NEW = "dolly-draft-new";

// ----- instances -----

function listPage() {
  const all = new Map();
  const cleanup = [];
  const act = (operation, i) => (event) => run(event, async () => {
    await change(operation, { instance: i.iid, seq: i.seq });
    note(t("Accepted. The instance is working on it."));
  });
  const list = table([
    { title: t("Name"), make: (i) => h("a", { href: `#/instance/${i.name}` }, i.name) },
    { title: t("State"), make: (i) => {
      const element = state("busy", "…");
      element.update = (now) => { const [kind, word] = instanceHealth(now); element.show(kind, t(word)); };
      element.update(i);
      return element;
    } },
    { title: t("Should be"), text: (i) => t(i.wanted) },
    { title: t("Version"), class: "number", text: (i) => i.observed?.cfg ?? "" },
    { title: t("Since"), text: (i) => when(i.since) },
    { title: t("Look at"), text: (i) => i.blocked ?? i.observed?.reason ?? (i.observed?.attention ?? []).join(", ") },
    { title: t("Directory"), class: "wrap path", text: (i) => i.root },
    ...(mayOperate() ? [{ title: t("Controls"), class: "controls", make: (i) => {
      const start = button(t("Start"), act("start", i), { symbol: "start", class: "positive" });
      const stop = button(t("Stop"), act("stop", i), { symbol: "stop", class: "danger" });
      const element = h("div", { class: "row" }, start, stop);
      element.update = (now) => {
        start.hidden = now.wanted === "running" && !now.blocked;
        stop.hidden = now.wanted === "stopped";
      };
      element.update(i);
      return element;
    } }] : []),
  ], { empty: t("There are no instances yet.") });
  const show = () => list.update([...all.values()].sort((a, b) => a.name.localeCompare(b.name)), (i) => JSON.stringify([i.iid, i.name, i.seq]));
  let cursor;
  cleanup.push(repeat(0.1, async (signal) => {
    try {
      if (cursor === undefined) {
        const answer = await look("list", {}, signal);
        all.clear();
        for (const i of answer.instances) all.set(i.iid, i);
        cursor = answer.cursor;
      } else {
        const news = await look("watch", { args: { after: cursor } }, signal);
        for (const i of news.changed) all.set(i.iid, i);
        for (const iid of news.removed) all.delete(iid);
        cursor = news.cursor;
      }
      show();
    } catch (error) {
      if (signal.aborted) return;
      cursor = undefined;
      if (!(error instanceof Refused && error.code === "STALE_CURSOR")) await new Promise((done) => setTimeout(done, 3000));
    }
  }));
  const element = h("div", {},
    h("header", { class: "title" }, h("h1", {}, t("Instances")), mayOperate() && h("a", { class: "button primary", href: "#/new" }, icon("add"), t("New instance"))),
    list, h("h2", {}, t("Latest events")), eventTable(undefined, cleanup));
  return { element, close: () => cleanup.forEach((f) => f()) };
}

// ----- a new instance -----

function newPage() {
  const name = h("input", { type: "text", required: true, pattern: "[A-Za-z0-9][A-Za-z0-9_\\-]{0,62}" });
  const deploy = h("textarea", { class: "json", rows: 8, spellcheck: "false", placeholder: "{ }" });
  const empty = { format: 1, label: t("New instance"), modules: {}, hubs: {} };
  const kept = JSON.parse(sessionStorage.getItem(NEW) ?? "null");
  // Older sessions saved just the template. Keep deployment details out of storage.
  const draft = new Draft(kept?.template ?? kept ?? empty, app.packages);
  name.value = kept?.name ?? "";
  let places = kept?.places ?? {};
  const save = () => sessionStorage.setItem(NEW, JSON.stringify({ name: name.value, places, template: e.draft.template }));
  name.addEventListener("input", save);
  const e = editor({ draft, editable: true, places, on: {
    change: save,
    place: (p) => { places = p; save(); },
  } });
  const create = (event) => run(event, async () => {
    if (!name.reportValidity() || !e.reportValidity()) return;
    const args = { template: e.draft.template };
    if (deploy.value.trim()) args.deploy = parseDocument(deploy.value);
    const instance = name.value;
    await change("create", { instance, args });
    if (Object.keys(places).length) {
      await change("arrange", { instance, args: { places } }).catch((error) => note(explain(error), "critical"));
    }
    sessionStorage.removeItem(NEW);
    note(t("{0} was created. It is not running yet.", instance));
    location.hash = `#/instance/${instance}`;
  });
  return {
    element: h("div", {},
      h("header", { class: "title" }, h("h1", {}, t("New instance"))),
      labelled(t("Name"), name, t("Letters, digits, '-' and '_'. It cannot be changed later.")), e.element,
      h("details", {}, h("summary", {}, t("Permissions")), labelled(t("Deployment file as JSON"), deploy)),
      h("div", { class: "row" }, button(t("Create"), create, { class: "primary", symbol: "add" }),
        button(t("Discard the draft"), () => {
          sessionStorage.removeItem(NEW);
          name.value = deploy.value = "";
          places = {};
          e.load(new Draft(empty, app.packages), places);
        }))),
    close: () => {},
  };
}

// ----- packages -----

function packagesPage() {
  const ports = (list) => list.join(", ") || "–";
  const list = table([
    { title: t("Name"), text: (p) => p.name },
    { title: t("Release"), text: (p) => p.release },
    { title: t("Summary"), class: "wrap", text: (p) => p.summary },
    { title: t("Inputs"), text: (p) => ports(p.ports.in) },
    { title: t("Outputs"), text: (p) => ports(p.ports.out) },
    { title: t("Settings"), text: (p) => ports(Object.keys(p.fields ?? {})) },
    { title: t("Actions"), text: (p) => ports(Object.keys(p.actions ?? {})) },
    { title: t("Runs"), text: (p) => t(p.run.start) },
  ], { empty: t("No packages are installed.") });
  list.update(app.packages, (p) => `${p.name} ${p.release}`);
  return {
    element: h("div", {}, h("header", { class: "title" }, h("h1", {}, t("Packages"))),
      h("p", { class: "quiet" }, t("Packages contain programs. They are installed with the command {0}, not from a browser.", "dolly package install")), list),
    close: () => {},
  };
}

// ----- the frame -----

const main = h("main", { id: "main", tabindex: -1 });
let page;
let navigation = 0;

async function route() {
  const requested = ++navigation;
  if (location.hash.startsWith("#code=")) { await enter(); return; }
  if (!session()) { showDoor(); return; }
  const [path] = location.hash.slice(1).split("?");
  const [, first = "", name, tab] = path.split("/").map(decodeURIComponent);
  page?.close();
  page = undefined;
  if (["new", "packages", "instance"].includes(first)) {
    // A package may have been installed in the meantime.
    const answer = await look("packages").catch(() => app);
    if (requested !== navigation || !session()) return;
    app.packages = answer.packages;
  }
  const made = first === "instance" && name ? instancePage(name, tab ?? "overview", app)
    : first === "new" && mayOperate() ? newPage()
      : first === "packages" ? packagesPage() : listPage();
  page = made;
  main.replaceChildren(made.element);
  document.title = first === "instance" ? `${name} – Dolly` : "Dolly";
  for (const a of document.querySelectorAll("header.top nav a")) {
    const is = a.hash === "#/packages" ? first === "packages" : first !== "packages";
    if (is) a.setAttribute("aria-current", "page");
    else a.removeAttribute("aria-current");
  }
}

function showFrame() {
  // Opening another login link in this tab can reuse the same document.
  noteArea.replaceChildren();
  const choice = h("select", { "aria-label": "Language / 语言" },
    [["en", "English"], ["zh", "中文"]].map(([l, text]) => h("option", { value: l, selected: l === language() }, text)));
  choice.addEventListener("change", () => { localStorage.setItem(LANGUAGE, choice.value); location.reload(); });
  document.body.replaceChildren(
    h("header", { class: "top" }, h("a", { class: "brand", href: "#/" }, "Dolly"),
      h("nav", { "aria-label": t("Pages") }, h("a", { href: "#/" }, t("Instances")), h("a", { href: "#/packages" }, t("Packages"))),
      h("div", { class: "row" }, !mayOperate() && h("span", { class: "quiet" }, t("This session can look, but change nothing.")), choice,
        button(t("End session"), async () => { await logOut(); showDoor(); }, { symbol: "exit" }))),
    main, noteArea);
}

/** For somebody without a session. */
function showDoor(problem) {
  navigation += 1;
  page?.close();
  page = undefined;
  document.body.replaceChildren(h("main", { class: "door" }, h("h1", {}, "Dolly"),
    problem && h("p", { class: "card trouble" }, problem),
    h("p", {}, t("There is no session, or it has ended. This command prints an address that opens a new one:")),
    h("pre", {}, "dolly web open")));
}

async function enter() {
  page?.close();
  page = undefined;
  main.replaceChildren();
  const code = location.hash.slice("#code=".length);
  // Not into the history of the browser.
  history.replaceState(null, "", "#/");
  try {
    await logIn(code);
  } catch (error) {
    showDoor(explain(error));
    return;
  }
  await begin();
}

async function begin() {
  if (location.hash.startsWith("#code=")) { await enter(); return; }
  if (!session()) { showDoor(); return; }
  try {
    const answer = await look("operations");
    app.operations = answer.operations;
    setCodes(answer.codes);
  } catch (error) {
    if (session()) showDoor(explain(error));
    return;
  }
  showFrame();
  await route();
}

setLanguage(localStorage.getItem(LANGUAGE) ?? (navigator.language.startsWith("zh") ? "zh" : "en"));
setLocale(language());
document.documentElement.lang = language();
window.addEventListener("dolly-session-ended", () => showDoor());
window.addEventListener("hashchange", () => route());
begin();
