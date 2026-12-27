// A request that cannot be encoded must reject its own promise, even when
// queued behind other requests. The connection must remain usable.
import assert from "node:assert/strict";
import { PassThrough } from "node:stream";
import { readFileSync } from "node:fs";
import { Connection, Module, Refused } from "../../sdk/node/dolly-module.mjs";

const reader = new PassThrough();
const sent = [];
const statuses = ["queued", "published", "expired", "unknown"];
const connection = new Connection(reader, {
  write(frame) {
    const request = JSON.parse(frame.subarray(4));
    sent.push(request);
    const ok = { clock: sent.length };
    if (request.op === "status") ok.status = statuses[Number(request.p.ref)];
    const body = Buffer.from(JSON.stringify({ id: request.id, ok }));
    const header = Buffer.alloc(4);
    header.writeUInt32BE(body.length);
    reader.write(Buffer.concat([header, body]));
  },
});
const batch = Array.from({ length: 8 }, () => connection.request("get"));
const invalid = assert.rejects(connection.request("apply", { state: 1n }), TypeError);
const next = connection.request("get");
assert.equal(sent.length, 8);
await Promise.all([...batch, invalid]);
assert.deepEqual(await next, { clock: 9 });
assert.deepEqual(await connection.request("get"), { clock: 10 });
for (const [index, status] of statuses.entries()) {
  const reply = await connection.request("status", { ref: String(index) });
  assert.equal(reply.status, status);
}
reader.end();
console.log("Node.js continued after a queued encoding error");

// The same host transcript is checked by all three clients.
async function checkReplies() {
  const frames = JSON.parse(readFileSync(new URL("./reply.json", import.meta.url), "utf8"));
  const connection = {
    async request(op, p) {
      const frame = frames.shift();
      assert.equal(op, frame.op);
      if (frame.p) assert.deepEqual(p, frame.p);
      if (op === "wait") assert.equal(p.seen, frame.seen);
      if (frame.error) throw new Refused(op, frame.error);
      return frame.ok;
    },
  };
  const module = new Module({
    config: { connected: { in: ["x", "y"], out: ["o", "q", "finish"] }, actions: ["act"] },
    inputs: { x: ["json"], y: ["json"] },
    outputs: { o: ["json"], q: ["json"], finish: ["json"] },
    connection,
  });
  const blocked = () => assert.fail("a reply cannot enable this handler");
  module.onWritable("o", blocked);
  module.onAction("act", { sends: "o" }, blocked);
  module.onMessage("y", { sends: "o" }, blocked);
  module.onMessage("x", { sends: "q" }, blocked);
  let calls = 0;
  module.onMessage("x", { sends: "o" }, (step) => {
    if (++calls === 2) step.keep();
    step.send("o", { n: calls });
  });
  module.onWritable("q", (step) => step.send("q", { n: 3 }));
  module.onWritable("finish", () => module.stop());
  await module.run();
  assert.equal(calls, 2);
  assert.equal(frames.length, 0);
}
await checkReplies();
console.log("Node.js waited for the matching reply ports");
