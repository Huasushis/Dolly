import { Module } from "./dolly-module.mjs";

// Every port from dolly-package.json, with the formats read or sent there.
const module = new Module({ inputs: { x: ["json"] }, outputs: { y: ["json"] } });

module.onMessage("x", { sends: "y" }, (step) => {
  // Saved together when this function returns: the state, the removal of the
  // message, and the message sent.
  step.state = (step.state ?? 0) + 1;
  const result = step.message.data.value * module.values.factor;
  step.send("y", { value: result, number: step.state });
});

await module.run();
