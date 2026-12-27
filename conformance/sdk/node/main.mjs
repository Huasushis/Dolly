// Uses every feature of the Node.js SDK. See ../README.md.
import fs from "node:fs";
import net from "node:net";
import { setTimeout as sleep } from "node:timers/promises";
import { BYTES, Module } from "./dolly-module.mjs";

const json = ["text", "json"];
const module = new Module({
  inputs: { echo: json, echoed: json, hold: json, release: json, slow: json, later: json, kinds: json,
    store: [...json, BYTES] },
  outputs: {
    echoed: json, held: json, done: json, rung: json, seen: [...json, "image/png"], extra: json,
    stored: [...json, BYTES],
  },
});

module.onStart((step) => {
  step.state ??= {
    starts: 0, stops: 0, echoes: 0, extras: 0, ticks: 0,
    released: 0, accepted: 0, jobs: {}, finished: [], album: {}, shown: 0,
  };
  step.state.starts++;
  if (module.values.reading) {
    step.setCurrent("echoed", module.values.reading);
    if (step.state.starts === 1) step.send("echoed", { v: module.values.reading });
  }
  for (const [ref, ms] of Object.entries(step.state.jobs)) work(ref, ms);
});

module.onStop((step) => {
  step.state.stops++;
});

module.onChange("echo", async (step) => {
  const rows = await step.current("echo");
  if (JSON.stringify(rows) !== JSON.stringify(await step.current("echo"))) throw new Error("different reads");
  step.state.readings = rows.map(x => x.value).sort((a, b) => a - b);
  step.state.updates = (step.state.updates ?? 0) + 1;
});

async function echo(step) {
  if (module.values.checkSource && !(await step.current("echo")).some(x =>
    x.source.module === step.source.module && x.source.output === step.source.output && x.value === step.message.data.v)) {
    throw new Error("source does not match");
  }
  console.log("a line that must not damage the protocol");
  process.stdout.write("neither must this\n");
  step.state.echoes++;
  step.send("echoed", { v: step.message.data.v, n: step.state.echoes });
}
module.onMessage("echo", { sends: "echoed" }, echo);
module.onMessage("echoed", { sends: "echoed" }, echo);

module.onMessage("hold", { sends: "held" }, (step) => {
  if (step.state.released === 0) return step.keep();
  step.state.released--;
  step.send("held", step.message.data);
});

module.onMessage("release", (step) => {
  step.state.released++;
});

function work(ref, ms) {
  module.inBackground(() => sleep(ms), (step, { error }) => {
    if (error) throw error;
    step.state.finished.push(step.state.jobs[ref]);
    delete step.state.jobs[ref];
  });
}

module.onMessage("slow", (step) => {
  const { ref, data } = step.message;
  step.state.accepted++;
  step.state.jobs[ref] = data.ms;
  work(ref, data.ms);
});

module.onWritable("done", (step) => {
  if (step.state.finished.length > 0) step.send("done", { ms: step.state.finished.shift() });
});

module.onMessage("later", (step) => {
  const { ms } = step.message.data;
  module.callLater(ms / 1000, (step) => step.send("rung", { ms }));
});

if (module.values.ticks > 0) {
  module.every(0.05, (step) => {
    if (step.state.ticks < module.values.ticks) step.send("rung", { tick: ++step.state.ticks });
  });
}

module.onMessage("kinds", { sends: "seen" }, (step) => {
  const { data, type, alt, missing } = step.message;
  if (data.send === "typed") {
    step.send("seen", { x: "AAEC" }, { type: { x: "image/png" }, alt: { x: "three bytes" } });
  } else {
    step.send("seen", { data, type, alt, missing });
  }
});

module.onWritable("extra", (step) => {
  if (step.state.extras < module.values.extras) {
    step.send("extra", { number: ++step.state.extras });
  }
});

module.onMessage("store", { sends: "stored" }, async (step) => {
  const { name, photo } = step.message.data;
  step.state.album[name] = photo;
  step.hold(photo);
  const contents = await photo.read();
  const loud = await module.storeAttachment(Buffer.from(contents.toString().toUpperCase()));
  step.send("stored", { name, size: contents.length, photo: loud });
});

module.onAction("show", { sends: "stored" }, async (step) => {
  const { name } = step.action.values;
  const photo = module.attachment(step.state.album[name]);
  delete step.state.album[name];
  step.release(photo);
  step.state.shown++;
  step.send("stored", { name, size: (await photo.read()).length, photo });
});

if (module.folders.shared) {
  // The text arrives in one file and leaves, with the secret, in another.
  const folder = module.folders.shared;
  const text = fs.readFileSync(`${folder}/in.txt`, "utf8");
  fs.writeFileSync(`${folder}/out.txt`, `${text} ${module.secrets.key}`);
}

const server = net.createServer((socket) => {
  socket.on("data", (data) => socket.end(`heard ${data}`));
  socket.on("error", () => {});
});
server.listen(module.listeners.talk);
server.unref();

await module.run();
