// A request that cannot be encoded must reject its own promise, even when
// queued behind other requests. The connection must remain usable.
import assert from "node:assert/strict";
import { PassThrough } from "node:stream";
import { Connection } from "../../sdk/node/dolly-module.mjs";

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
