// Editing a draft, and carrying out a change in two steps: first everybody
// sees what it means, then it happens.
import { button, change, confirm, fieldControl, h, icon, labelled, look, note, parseDocument, run, state, when } from "./page.js";
import { t } from "./text.js";
import { BUDGET, PACE, Draft, arrange, splitAddress } from "./draft.js";
import { graphView } from "./graph.js";

/**
 * `on.change()` is told that the draft was changed, `on.place(places)` that
 * something was moved. `draft` can be replaced with `load`.
 */
export function editor({ draft, places = {}, editable, on = {} }) {
  const side = h("aside", { class: "side", "aria-label": t("Properties") });
  // Has its place from the beginning. Otherwise the buttons below would move
  // when the answer comes, perhaps just when somebody clicks.
  const verdict = h("div", { class: "verdict", role: "status" }, state("busy", t("The draft is being checked.")));
  const limits = h("form", { class: "loop-limits", "aria-label": t("Loop limits"), on: { submit: (event) => event.preventDefault() } });
  const json = h("textarea", { class: "json", rows: 24, spellcheck: "false", "aria-label": t("Template as JSON") });
  let chosen;
  let checking;
  let round = 0;

  const refresh = (keepFields = false) => {
    view.show(draft, places);
    undo.disabled = !draft.past.length;
    redo.disabled = !draft.future.length;
    showSide();
    if (!keepFields) showLimits();
    showJson();
    clearTimeout(checking);
    if (editable) {
      const asked = ++round;
      verdict.replaceChildren(state("busy", t("The draft is being checked.")));
      checking = setTimeout(() => check(asked), 250);
    }
  };
  const changed = (keepFields = false) => {
    refresh(keepFields);
    on.change?.();
  };
  const view = graphView({
    editable,
    on: {
      select: (kind, name) => { chosen = kind && { kind, name }; showSide(); },
      change: () => changed(),
      place: (p) => { places = p; on.place?.(p); },
    },
  });

  // ----- is it right? -----

  const check = async (asked) => {
    if (!draft.boxes().length) {
      verdict.replaceChildren(state("quiet", t("Add a module to start drawing.")));
      return;
    }
    let answer;
    try {
      answer = await look("validate", { args: { template: draft.pinned() } });
    } catch (error) {
      answer = { valid: false, problem: error.message };
    }
    if (asked !== round) return;
    // The manager names the loops only if something is wrong.
    const { open, stale } = answer.loops ? draft.compareLoops(answer.loops) : { open: [], stale: [] };
    verdict.replaceChildren(
      answer.valid ? state("good", t("The draft is valid.")) : state("warning", answer.problem),
      ...open.map((members) => h("div", { class: "row loop-choice" },
        h("strong", {}, t("Loop detected · {0}", members.join(", "))),
        button(t("Set a budget of {0}", BUDGET), () => addLimit(members, { budget: BUDGET })),
        button(t("Run continuously"), () => addLimit(members, { pace: PACE }), { class: "positive" }))),
      ...stale.map(({ members }) => h("p", {}, t("{0} no longer form a loop.", members.join(", ")), " ",
        button(t("Remove limit"), () => { draft.dropLoop(members); changed(); }))));
  };

  // Limits stay visible when a hub is selected after drawing a connection.
  const addLimit = (members, limit) => {
    draft.setLoop(members, limit);
    changed();
    limits.querySelectorAll("select")[draft.template.feedback.length - 1].focus();
  };
  const loopFields = ({ members, budget, pace }, component) => {
    const name = members.join(", ");
    const mode = h("select", { name: "mode", disabled: !editable },
      h("option", { value: "budget", selected: !pace }, t("Fixed budget")),
      h("option", { value: "pace", selected: !!pace }, t("Continuous")));
    mode.addEventListener("change", () => {
      const index = [...limits.querySelectorAll("select")].indexOf(mode);
      draft.setLoop(members, mode.value === "pace" ? { pace: PACE } : { budget: BUDGET }, component);
      changed();
      limits.querySelectorAll("select")[index].focus();
    });
    const number = (name, value, max = 1_000_000) =>
      h("input", { name, type: "number", min: 1, max, required: true, value, disabled: !editable });
    const burst = pace && number("burst", pace.burst);
    const period = pace && number("period_ms", pace.period_ms, 86_400_000);
    const total = !pace && number("budget", budget);
    const fields = h("fieldset", { class: "loop-limit" },
      h("legend", {}, component == null ? name : t("{0} in every copy of {1}", name, component)),
      h("div", { class: "limit-fields" },
        labelled(t("Mode"), mode),
        pace ? [labelled(t("Burst limit"), burst), labelled(t("Period (ms)"), period)] : labelled(t("Messages"), total),
        editable && button(t("Remove limit"), () => { draft.dropLoop(members, component); changed(); }, { symbol: "remove" })),
      h("small", {}, pace
        ? t("The loop gains one publication per period, up to the burst limit. All members share it.")
        : t("All members share this budget. When it runs out, publication waits for a manual refill.")));
    for (const control of pace ? [burst, period] : [total]) {
      // Invalidate a previous preview even if a partially typed number is invalid.
      control.addEventListener("input", () => {
        clearTimeout(checking);
        round += 1;
        verdict.replaceChildren(state("quiet", t("Finish editing the loop limits.")));
        on.change?.();
      });
      control.addEventListener("change", () => {
        if (!control.reportValidity()) return;
        if (pace && !(burst.validity.valid && period.validity.valid)) return;
        const limit = pace ? { pace: { burst: burst.valueAsNumber, period_ms: period.valueAsNumber } }
          : { budget: total.valueAsNumber };
        draft.setLoop(members, limit, component);
        changed(true);
      });
    }
    return fields;
  };
  const showLimits = () => {
    const fields = [
      ...(draft.template.feedback ?? []).map((f) => loopFields(f)),
      ...Object.entries(draft.section("components")).flatMap(([name, c]) =>
        (c.feedback ?? []).map((f) => loopFields(f, name))),
    ];
    limits.hidden = !fields.length;
    limits.replaceChildren(h("h3", {}, t("Loop limits")), ...fields);
  };

  // ----- properties of what was chosen -----

  const removal = (question, f) => editable && button(t("Remove"), async () => {
    if (question && !(await confirm(question, t("Remove")))) return;
    f();
    view.choose();
    changed();
  }, { class: "danger", symbol: "remove" });

  const labelControl = (name, label) => {
    const control = h("input", { type: "text", maxlength: 80, required: true, value: label, disabled: !editable });
    control.addEventListener("change", () => {
      if (control.reportValidity()) { draft.setLabel(name, control.value); changed(); }
    });
    return labelled(t("Label"), control);
  };

  const values = (name, manifest, set, inside, given) =>
    Object.entries(manifest?.fields ?? {}).map(([field, about]) => {
      const shared = given?.[field] ?? draft.sharedValue(manifest.name, field) ?? about.default;
      const { element } = fieldControl(field, { ...about, default: shared }, set?.[field],
        (value) => { draft.setValue(name, field, value, inside); changed(); });
      if (!editable) for (const c of element.querySelectorAll("input, select")) c.disabled = true;
      return element;
    });

  const moduleSide = (name) => {
    const entry = draft.section("modules")[name];
    const manifest = draft.manifest(entry, name);
    const releases = draft.packages.filter((p) => p.name === entry.package).map((p) => p.release);
    const release = h("select", { disabled: !editable },
      h("option", { value: "" }, t("automatic ({0})", manifest?.release ?? "?")),
      releases.map((r) => h("option", { value: r, selected: r === entry.release }, r)));
    release.addEventListener("change", () => { draft.setRelease(name, release.value); changed(); });
    return [
      h("h3", {}, t("Module {0}", name)),
      h("p", { class: "quiet" }, manifest?.summary ?? t("The package {0} is not installed.", entry.package)),
      labelControl(name, entry.label),
      labelled(t("Release of {0}", entry.package), release),
      ...values(name, manifest, entry.set),
      removal(draft.kept[name] && t("Without the module {0}, its state is lost when the change is applied. Remove it from the draft?", name),
        () => draft.remove(name)),
    ];
  };

  const copySide = (name) => {
    const copy = draft.section("copies")[name];
    const component = draft.section("components")[copy.component];
    return [
      h("h3", {}, t("Copy {0} of the component {1}", name, copy.component)),
      labelControl(name, copy.label),
      ...Object.entries(component?.modules ?? {}).map(([inner, entry]) =>
        h("fieldset", {}, h("legend", {}, entry.label),
          values(name, draft.manifest(entry, `${name}-${inner}`), copy.set?.[inner], inner, entry.set))),
      removal(t("Without the copy {0}, the state of its modules is lost when the change is applied. Remove it from the draft?", name),
        () => draft.remove(name)),
    ];
  };

  const modulesOn = (addresses) => [...new Set(addresses.map((a) => splitAddress(a)[0]))].join(", ");
  const hubSide = (name) => {
    const hub = draft.section("hubs")[name];
    const capacity = h("input", { type: "number", min: 1, max: 65_536, required: true, value: hub.capacity, disabled: !editable });
    capacity.addEventListener("change", () => {
      if (capacity.reportValidity()) { draft.setCapacity(name, capacity.valueAsNumber); changed(); }
    });
    const ends = (title, key) => [h("h4", {}, title), h("ul", { class: "ends" }, hub[key].map((address) =>
      h("li", {}, h("code", {}, address), editable && button("×", () => {
        draft.disconnect(name, key, address);
        if (!draft.section("hubs")[name]) view.choose();
        changed();
      }, { "aria-label": t("Remove {0}", address) }))))];
    return [
      h("h3", {}, t("Hub {0}", name)),
      h("p", { class: "quiet" }, t("Every message from the outputs goes to all inputs. The capacity is how many may wait for the slowest reader.")),
      h("p", { class: "quiet" }, t("If one of {0} is slow, all of {1} have to wait.", modulesOn(hub.to), modulesOn(hub.from))),
      labelled(t("Capacity"), capacity),
      ...ends(t("From"), "from"), ...ends(t("To"), "to"),
      removal(undefined, () => draft.removeHub(name)),
    ];
  };

  const templateSide = () => {
    const label = h("input", { type: "text", maxlength: 80, required: true, value: draft.template.label, disabled: !editable });
    label.addEventListener("change", () => {
      if (label.reportValidity()) { draft.change((d) => { d.label = label.value; }); changed(); }
    });
    return [
      h("h3", {}, t("Configuration")),
      labelled(t("Label"), label),
      h("p", { class: "quiet" }, editable
        ? t("Choose a module or hub to change it.")
        : t("Choose a module or hub to see its settings.")),
    ];
  };

  const showSide = () => {
    const sections = { module: ["modules", moduleSide], copy: ["copies", copySide], hub: ["hubs", hubSide] };
    const [section, make] = sections[chosen?.kind] ?? [];
    if (section && !draft.section(section)[chosen.name]) chosen = undefined;
    // Whoever is typing must not lose the control under the cursor.
    const index = [...side.querySelectorAll("input, select, button")].indexOf(document.activeElement);
    side.replaceChildren(...(chosen ? make(chosen.name) : templateSide()).filter(Boolean));
    if (index >= 0) side.querySelectorAll("input, select, button")[index]?.focus();
  };

  // ----- as text -----

  const showJson = () => { json.value = JSON.stringify(draft.template, null, 2); };
  json.disabled = !editable;
  const useJson = (event) => run(event, async () => {
    try {
      const source = json.value;
      const asked = round;
      const template = parseDocument(source);
      if (template === null || typeof template !== "object" || Array.isArray(template)) throw new Error(t("A template is a JSON object."));
      const next = new Draft(template, draft.packages, draft.kept);
      const answer = await look("validate", { args: { template } });
      if (asked !== round || source !== json.value) return;
      if (answer.malformed) throw new Error(answer.problem);
      arrange(next);
      draft.change(() => { draft.template = template; });
      view.choose();
      changed();
    } catch (error) {
      note(t("This is not a template: {0}", error.message), "critical");
    }
  });

  // ----- tools -----

  const adder = (title, options, add) => {
    const select = h("select", { "aria-label": title });
    const fill = () => select.replaceChildren(h("option", { value: "" }, title), ...options().map(([value, text]) => h("option", { value }, text)));
    fill();
    select.addEventListener("focus", fill);
    select.addEventListener("change", () => {
      if (!select.value) return;
      const name = add(select.value);
      select.value = "";
      changed();
      view.choose(draft.section("modules")[name] ? "module" : "copy", name);
    });
    return h("label", { class: "add" }, icon("add"), select);
  };
  const packages = () => [...new Map(draft.packages.map((p) => [p.name, `${p.name}: ${p.summary}`])).entries()];
  const components = () => Object.keys(draft.section("components")).map((c) => [c, c]);
  const undo = button(t("Undo"), () => { draft.undo(); changed(); }, { symbol: "undo" });
  const redo = button(t("Redo"), () => { draft.redo(); changed(); }, { symbol: "redo" });
  const tools = h("div", { class: "row tools" },
    editable && adder(t("Add a module…"), packages, (p) => draft.addModule(p)),
    editable && components().length > 0 && adder(t("Add a copy of a component…"), components, (c) => draft.addCopy(c)),
    editable && undo, editable && redo,
    button(t("Arrange"), () => view.rearrange(), { symbol: "arrange" }),
    h("div", { class: "row zoom" },
      button("−", () => view.zoomOut(), { "aria-label": t("Smaller") }), view.scale,
      button("+", () => view.zoomIn(), { "aria-label": t("Larger") }),
      button(t("Fit"), view.fit, { symbol: "fit" })));

  const guide = h("div", { class: "guide" },
    h("span", { class: "legend in" }, t("Input")), h("span", { class: "legend out" }, t("Output")), view.hint);
  const element = h("div", { class: "editor" },
    h("div", { class: "workspace" }, tools,
      h("div", { class: "split" }, h("div", { class: "drawing" }, view.element, guide), side), limits),
    editable && verdict,
    h("details", { class: "source" }, h("summary", {}, t("Template as JSON")), json,
      editable && button(t("Use this text"), useJson)));
  refresh();
  return {
    element,
    reportValidity: () => limits.reportValidity(),
    showStatus: view.showStatus,
    get draft() { return draft; },
    load: (next, layout = places) => { draft = next; places = layout; view.choose(); refresh(); },
  };
}

// ----- planning and applying -----

/** What a change means, one line for each effect. */
function effects(proposal) {
  const lines = [];
  const add = (key, kind, text, all = proposal[key]) => {
    if (all?.length) lines.push(h("li", {}, state(kind, text), h("strong", {}, all.join(", "))));
  };
  const versions = (names) => names.map((name) => {
    const info = proposal.packages?.[name];
    return info ? name + " · " + info.package + " " + info.release : name;
  });
  if (proposal.label) {
    const { before, after } = proposal.label;
    lines.push(h("li", {}, state("good", t("Label")), h("strong", {}, before + " → " + after)));
  }
  if (proposal.limits) {
    const { before, after } = proposal.limits;
    const differences = Object.keys(after).filter((key) => before[key] !== after[key])
      .map((key) => h("li", {}, key + " " + before[key] + " → " + after[key]));
    lines.push(h("li", {}, state("warning", t("Limits")), h("ul", { class: "diff" }, differences)));
  }
  add("added", "good", t("New modules:"), versions(proposal.added));
  add("removed", "critical", t("Removed modules, which lose their state:"));
  add("releases", "warning", t("Modules that change to another release:"), versions(proposal.releases));
  add("modules", "good", t("Modules with other settings or labels:"));
  add("replaced", "warning", t("Modules that get a new process:"));
  add("closed", "warning", t("Outputs that accept nothing until their messages are consumed:"));
  add("obstacles", "warning", t("Messages that have to be consumed first:"));
  const wires = proposal.connections;
  if (wires) {
    const list = (sign, title, all) => (all ?? []).map(([from, to]) => h("li", {}, h("span", { class: "sr" }, title), `${sign} ${from} → ${to}`));
    if (wires.removed.length || wires.added.length) {
      lines.push(h("li", {}, t("Connections:"), h("ul", { class: "diff" }, list("−", t("removed"), wires.removed), list("+", t("added"), wires.added))));
    }
    add("rerouted", "good", t("Connections that use another hub:"), wires.rerouted.map((path) => path.join(" → ")));
    add("changed", "good", t("New, removed or changed hubs:"), wires.changed_hubs);
    const describe = (f) => f?.pace
      ? t("Continuous · 1 every {0} ms · burst {1}", f.pace.period_ms, f.pace.burst)
      : f ? t("Fixed budget · {0}", f.budget) : t("none");
    const byMembers = (list) => new Map(list.map((f) => [f.members.join(", "), f]));
    const [before, after] = [byMembers(wires.old_feedback), byMembers(wires.new_feedback)];
    for (const name of new Set([...before.keys(), ...after.keys()])) {
      const old = describe(before.get(name));
      const next = describe(after.get(name));
      if (old !== next) lines.push(h("li", {}, state("warning", t("Loop · {0}", name)), h("strong", {}, `${old} → ${next}`)));
    }
  }
  for (const [module, { before, after }] of Object.entries(proposal.grants ?? {})) {
    lines.push(h("li", {}, state("warning", t("May use something else outside its own directories:")), h("strong", {}, module),
      h("pre", {}, `− ${JSON.stringify(before)}\n+ ${JSON.stringify(after)}`)));
  }
  return lines.length ? h("ul", { class: "effects" }, lines) : h("p", {}, t("Nothing changes."));
}

/**
 * Shows what a change means and carries it out. `args()` are the arguments of
 * `plan`. `base()` is the version that the change was made for, if any: if
 * somebody else was faster, their change would be undone unnoticed.
 */
export function changePanel({ instance, title, args, base, done, tools, reportValidity }) {
  const place = h("div", { class: "plan" });
  let revision = 0;
  const clear = () => { revision += 1; place.replaceChildren(); };
  const plan = async () => {
    clear();
    if (reportValidity && !reportValidity()) return;
    const request = revision;
    const planned = await look("plan", { instance, args: args() });
    if (request !== revision) return;
    const { proposal } = planned;
    if (base && base() !== proposal.base) {
      place.replaceChildren(state("critical", t("Somebody else has changed this instance: it is at version {0}, the draft was made for version {1}. Start again from the current configuration.", proposal.base, base())));
      return;
    }
    const agree = h("input", { type: "checkbox" });
    const discard = h("input", { type: "checkbox" });
    const within = h("input", { type: "number", min: 0, max: 600, value: 10, required: true });
    const apply = button(t("Apply the change"), (event) => run(event, async () => {
      if (!within.reportValidity()) return;
      if (discard.checked && !(await confirm(t("Waiting messages on removed connections will be lost for good."), t("Apply the change")))) return;
      const receipt = await change("apply", {
        instance, seq: planned.seq,
        args: { plan: planned.plan, connections: agree.checked, discard: discard.checked, within: within.valueAsNumber },
      });
      const lost = receipt.result.discarded;
      note(t("The configuration is now at version {0}.", receipt.result.cfg) + (lost ? ` ${t("{0} messages were discarded.", lost)}` : ""));
      clear();
      await done?.(receipt);
    }), { class: "primary", disabled: planned.needsConfirmation });
    agree.addEventListener("change", () => { apply.disabled = !agree.checked; });
    place.replaceChildren(h("section", { class: "card" }, h("h3", {}, t("What this changes")), effects(proposal),
      planned.needsConfirmation && labelled(t("I have reviewed the changes to modules, connections and loop limits."), agree),
      planned.needsConfirmation && h("details", {}, h("summary", {}, t("If messages are still waiting")),
        labelled(t("Wait at most this many seconds"), within, t("If they are not consumed by then, nothing changes.")),
        labelled(t("Discard such messages"), discard)),
      h("div", { class: "row" }, apply, button(t("Cancel"), clear),
        h("span", { class: "quiet" }, t("Valid until {0}", when(planned.expiresAt))))));
    apply.scrollIntoView({ block: "nearest" });
  };
  const element = h("div", {}, h("div", { class: "row" }, title && button(title, (event) => run(event, plan), { class: "primary", symbol: "compare" }), tools), place);
  return { element, plan, clear };
}
