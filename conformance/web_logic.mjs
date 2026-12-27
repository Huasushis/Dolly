// Checks the parts of the web console that need no browser.
// Usage: node web_logic.mjs DIRECTORY_OF_THE_CONSOLE < {"packages": …, "template": …, "operations": …, "codes": …}
import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";

const directory = process.argv[2];
const given = JSON.parse(readFileSync(0, "utf8"));
const { Draft, arrange, boxHeight, BOX, health, instanceHealth, modulesOf } = await import(`${directory}/draft.js`);
const { isTranslated, setLanguage, t } = await import(`${directory}/text.js`);

// ----- editing -----

const draft = new Draft({ format: 1, label: "x", modules: {}, hubs: {} }, given.packages);
const meter = draft.addModule("meter");
const tally = draft.addModule("tally");
const second = draft.addModule("tally");
assert.deepEqual([meter, tally, second], ["Meter", "Tally", "Tally2"]);
const out = { side: "out", address: "Meter.v" };
const input = (name) => ({ side: "in", address: `${name}.x` });

const initial = arrange(draft);
assert.ok(initial.Meter[0] + BOX.width < initial.Tally[0], "ports face each other before connecting");
const hub = draft.connect(input(tally), out);
assert.deepEqual(draft.template.hubs[hub], { from: ["Meter.v"], to: ["Tally.x"], capacity: 16 });
assert.equal(draft.connect(out, input(tally)), hub, "connecting twice changes nothing");
assert.equal(draft.connect({ hub }, input(second)), hub);
assert.equal(draft.connect(input(tally), input(second)), undefined);
assert.equal(draft.connect(out, { side: "out", address: "Tally.sum" }), undefined);
assert.deepEqual(draft.template.hubs[hub].to, ["Tally.x", "Tally2.x"]);
draft.setValue(meter, "step", 5);
assert.equal(draft.template.modules.Meter.set.step, 5);
draft.setValue(meter, "step", undefined);
assert.equal(draft.template.modules.Meter.set, undefined, "a default is not written down");

draft.connect({ side: "out", address: "Tally.sum" }, input(tally));
draft.setLoop(["Tally"], { budget: 100 });
assert.deepEqual(draft.compareLoops([["Tally"], ["B", "A"]]), { open: [["B", "A"]], stale: [] });
const pace = { burst: 4, period_ms: 75 };
draft.setLoop(["Tally"], { pace });
assert.deepEqual(draft.template.feedback, [{ members: ["Tally"], pace }]);
assert.deepEqual(draft.compareLoops([]).stale, draft.template.feedback);
draft.setLoop(["Tally"], { budget: 13 });
assert.deepEqual(draft.template.feedback, [{ members: ["Tally"], budget: 13 }]);
draft.undo();
assert.deepEqual(draft.template.feedback, [{ members: ["Tally"], pace }]);
draft.redo();
assert.deepEqual(draft.template.feedback, [{ members: ["Tally"], budget: 13 }]);
draft.undo();
draft.undo();
draft.dropLoop(["Tally"]);
assert.equal(draft.future.length, 0, "a new change invalidates redo");
draft.undo();
const size = draft.past.length;
draft.remove(tally);
assert.deepEqual(draft.template.feedback, []);
assert.deepEqual(draft.template.hubs, { [hub]: { from: ["Meter.v"], to: ["Tally2.x"], capacity: 16 } });
draft.undo();
assert.equal(draft.past.length, size);
assert.equal(draft.template.feedback[0].budget, 100);
draft.disconnect(hub, "from", "Meter.v");
assert.equal(draft.template.hubs[hub], undefined, "a hub without a sender goes away");
const before = JSON.stringify(draft.template);
assert.throws(() => draft.change((d) => { d.label = "half"; throw new Error("no"); }));
assert.equal(JSON.stringify(draft.template), before);

// Removing A must not delete the budget of a different module named A-B.
const separate = new Draft({ modules: { A: { package: "meter" }, "A-B": { package: "tally" } },
  feedback: [{ members: ["A-B"], budget: 7 }] }, given.packages);
separate.remove("A");
assert.deepEqual(separate.template.feedback, [{ members: ["A-B"], budget: 7 }]);

// ----- releases -----

const two = [{ ...given.packages.find((p) => p.name === "meter"), release: "1.10.0" },
  { ...given.packages.find((p) => p.name === "meter"), release: "1.9.0" }];
const releases = new Draft({ modules: { M: { package: "meter", label: "M" } } }, two);
assert.equal(releases.pinned().modules.M.release, "1.10.0");
assert.equal(new Draft(releases.template, two, { M: { package: "meter", release: "1.9.0" } }).pinned().modules.M.release, "1.9.0");
assert.equal(releases.isChanged, false);

// ----- components and places -----

const copies = new Draft(given.template, given.packages);
const versions = new Draft(given.template, two, {
  "A-Meter": { package: "meter", release: "1.9.0" },
  "B-Meter": { package: "meter", release: "1.9.0" },
});
assert.equal(versions.pinned().components.counter.modules.Meter.release, "1.9.0");
versions.kept["B-Meter"].release = "1.10.0";
assert.equal(versions.pinned().components.counter.modules.Meter.release, undefined);
const boxes = Object.fromEntries(copies.boxes().map((b) => [b.name, b]));
assert.deepEqual(boxes.A.members, ["A-Meter", "A-Sum"]);
assert.deepEqual([boxes.A.in, boxes.A.out], [[], ["values"]]);
copies.setValue("A", "step", 7, "Meter");
assert.equal(copies.template.copies.A.set.Meter.step, 7);
copies.setValue("A", "step", undefined, "Meter");
assert.equal(copies.template.copies.A.set, undefined);

// A component's limit applies once per copy. An unrelated validation error
// must not offer to add a second, top-level limit for these same loops.
const local = new Draft(given.template, given.packages);
local.setLoop(["Sum", "Meter"], { pace }, "counter");
assert.deepEqual(local.compareLoops([["A-Sum", "A-Meter"], ["B-Meter", "B-Sum"], ["All"]]),
  { open: [["All"]], stale: [] });
local.setLoop(["Meter", "Sum"], { budget: 17 }, "counter");
assert.deepEqual(local.template.components.counter.feedback, [{ members: ["Meter", "Sum"], budget: 17 }]);
local.undo();
assert.deepEqual(local.template.components.counter.feedback, [{ members: ["Meter", "Sum"], pace }]);

const places = arrange(copies);
assert.deepEqual(Object.keys(places).sort(), ["A", "All", "B", "hub:all"]);
assert.ok(places.A[0] < places["hub:all"][0] && places["hub:all"][0] < places.All[0], "from left to right");
assert.ok(Math.abs(places.A[1] - places.B[1]) >= boxHeight(boxes.A) && places.A[0] === places.B[0]);
assert.deepEqual(arrange(copies, { All: [800, 8], B: ["x", 1], gone: [1, 1] }).All, [800, 8]);
assert.notDeepEqual(arrange(copies, { B: ["x", 1] }).B, ["x", 1]);
const beside = arrange(copies, { B: places.A });
assert.deepEqual(beside.B, places.A);
assert.ok(beside.A[1] >= beside.B[1] + boxHeight(boxes.B), "nothing new is drawn on top of what was placed");
assert.ok(BOX.width > 0);
draft.undo();
arrange(draft); // a loop does not run forever

// ----- states -----

assert.deepEqual(health([{ phase: "ready", doing: "idle" }, { phase: "quarantined" }]), ["critical", "quarantined"]);
assert.deepEqual(health([{ phase: "ready", doing: "blocked" }, { phase: "asleep" }]), ["warning", "blocked"]);
assert.deepEqual(health([]), ["quiet", "stopped"]);
const { A: held } = modulesOf({ worker: { paused: ["A"], modules: { A: { phase: "ready", doing: "idle" } } } });
assert.deepEqual(health([held]), ["quiet", "paused"]);
const worker = { modules: { M: { phase: "ready", doing: "blocked" } },
  waiting: [{ module: "M", obstacles: [{ because: "pace" }] }] };
assert.deepEqual(health([modulesOf({ worker }).M]), ["busy", "rate limited"]);
worker.waiting[0].obstacles.push({ because: "hub" });
assert.deepEqual(health([modulesOf({ worker }).M]), ["warning", "blocked"]);
const running = { state: "running", ready: true, attention: [] };
assert.deepEqual(instanceHealth({ wanted: "running", observed: running }), ["good", "running"]);
assert.deepEqual(instanceHealth({ wanted: "running", observed: { ...running, attention: ["A"] } }), ["warning", "attention"]);
assert.deepEqual(instanceHealth({ wanted: "running", blocked: "failed", observed: { state: "stopped" } }), ["critical", "blocked"]);

// ----- languages -----

const texts = new Set(Object.values(given.codes));
for (const file of readdirSync(directory).filter((f) => f.endsWith(".js") && f !== "text.js")) {
  const source = readFileSync(`${directory}/${file}`, "utf8");
  for (const found of source.matchAll(/\bt\(\s*("(?:[^"\\]|\\.)*")/g)) texts.add(JSON.parse(found[1]));
  assert.ok(!/innerHTML|outerHTML|insertAdjacentHTML|document\.write|\beval\(/.test(source), `${file} inserts markup`);
}
for (const o of given.operations.filter((o) => o.isChange && o.command === "instance")) {
  texts.add(o.name);
  if (o.subject !== "one") continue;
  texts.add(o.summary);
  for (const f of o.fields) if (f.summary) texts.add(f.summary);
}
assert.deepEqual([...texts].filter((x) => !isTranslated(x)), [], "texts without a translation");
setLanguage("zh");
assert.equal(t("Version {0}", 3), "版本 3");
assert.equal(t("{0} of {1}", "{1}", "b"), "{1} / b", "a value is not a pattern");
console.log(`${texts.size} texts in two languages; editing, places and states`);
