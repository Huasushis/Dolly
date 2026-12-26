// Adds up received numbers. The sum is the state of the module, so it survives
// restarts, and every message counts exactly once.
//
// Shows: consuming messages, an optional service on the network, and an output
// that may stay unconnected.
import net from "node:net";
import { Module } from "./dolly-module.mjs";

const module = new Module({ inputs: { x: ["json"] }, outputs: { sum: ["json"] } });

module.onMessage("x", { sends: "sum" }, async (step) => {
  const { scale } = module.services;
  // If the service does not answer, this throws and the process ends. The
  // message stays where it is and is tried again after the restart.
  const factor = scale ? await lookUp(scale) : module.values.factor;
  if (module.values.enabled) step.state = (step.state ?? 0) + step.message.data.v * factor;
  step.send("sum", { sum: step.state ?? 0 });
});

await module.run();

/** Protocol "scale-1": send `SCALE/1`, receive `SCALE/1 3`, one line each. */
function lookUp({ host, port, path, timeout_ms }) {
  return new Promise((resolve, reject) => {
    const socket = net.connect(path ? { path } : { host, port });
    // One deadline for resolving the name, connecting and the answer.
    const signal = AbortSignal.timeout(timeout_ms);
    signal.addEventListener("abort", () => socket.destroy(new Error("scale: no answer in time")));
    let line = "";
    socket.setEncoding("latin1");
    socket.on("connect", () => socket.write("SCALE/1\n"));
    socket.on("data", (text) => {
      line += text;
      if (!line.includes("\n") && line.length < 64) return;
      const match = /^SCALE\/1 ([1-9][0-9]{0,2}|1000)\n$/.exec(line);
      if (match) resolve(Number(match[1]));
      socket.destroy(match ? undefined : new Error("scale: unexpected answer"));
    });
    socket.on("error", reject);
    socket.on("close", () => reject(new Error("scale: connection closed")));
  });
}
