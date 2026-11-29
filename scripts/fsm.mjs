#!/usr/bin/env node
// Validator and Mermaid generator for docs/state-machines/*.machine.json (XState machine config).
// No dependencies. Usage:
//   node scripts/fsm.mjs check            validate every machine, fail on drift
//   node scripts/fsm.mjs mermaid          print Mermaid for every machine
//   node scripts/fsm.mjs mermaid --write  write <name>.mmd next to each machine
//
// The machine file is authoritative: edit it first, run `check`, then change the code.

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const dir = process.env.FSM_DIR ?? path.join(root, "docs", "state-machines");
const files = fs.readdirSync(dir).filter((f) => f.endsWith(".machine.json"));

const ALWAYS = "(always)";

function flatten(machine) {
  const out = [];
  for (const [state, node] of Object.entries(machine.states)) {
    for (const [event, list] of Object.entries(node.on ?? {})) {
      for (const t of [].concat(list)) out.push({ from: state, event, t });
    }
    for (const t of [].concat(node.always ?? [])) out.push({ from: state, event: ALWAYS, t });
  }
  return out.map(({ from, event, t }) => ({
    id: t.meta?.id,
    from,
    event,
    to: t.target,
    guard: t.guard,
    actions: t.actions ?? [],
    t,
  }));
}

function implTargets(impl) {
  if (!impl) return [];
  return typeof impl === "string" ? [impl] : Object.values(impl);
}

function checkImpl(impl, label, errors) {
  for (const ref of implTargets(impl)) {
    const [file, symbol] = ref.split("#");
    const full = path.join(root, file);
    if (!fs.existsSync(full)) {
      errors.push(`${label}: impl file not found: ${file}`);
    } else if (symbol && !fs.readFileSync(full, "utf8").includes(symbol)) {
      errors.push(`${label}: symbol '${symbol}' not found in ${file}`);
    }
  }
}

function check(machine) {
  const errors = [];
  const warnings = [];
  const states = Object.keys(machine.states);
  const m = machine.meta ?? {};
  const events = Object.keys(m.events ?? {});
  const guards = m.guards ?? {};
  const actions = m.actions ?? {};
  const transitions = flatten(machine);

  if (!states.includes(machine.initial)) errors.push(`initial state '${machine.initial}' does not exist`);

  // Stable, unique transition ids.
  const seen = new Set();
  for (const tr of transitions) {
    if (!tr.id) errors.push(`transition ${tr.from} --${tr.event}--> ${tr.to} has no meta.id`);
    else if (seen.has(tr.id)) errors.push(`duplicate transition id ${tr.id}`);
    else seen.add(tr.id);
    if (tr.id && !tr.id.startsWith("sc.")) errors.push(`transition id ${tr.id} should start with 'sc.'`);
    if (!states.includes(tr.to)) errors.push(`${tr.id}: unknown target '${tr.to}'`);
    if (tr.event !== ALWAYS && !events.includes(tr.event)) errors.push(`${tr.id}: undeclared event ${tr.event}`);
    if (tr.guard && !guards[tr.guard]) errors.push(`${tr.id}: undeclared guard ${tr.guard}`);
    for (const a of tr.actions) if (!actions[a]) errors.push(`${tr.id}: undeclared action ${a}`);
  }
  for (const [s, node] of Object.entries(machine.states)) {
    for (const a of node.entry ?? []) if (!actions[a]) errors.push(`state ${s}: undeclared entry action ${a}`);
  }

  // Reachability and dead ends.
  const reach = new Set([machine.initial]);
  for (let grew = true; grew; ) {
    grew = false;
    for (const tr of transitions) {
      if (reach.has(tr.from) && !reach.has(tr.to)) {
        reach.add(tr.to);
        grew = true;
      }
    }
  }
  for (const s of states) {
    if (!reach.has(s)) errors.push(`state ${s} is unreachable from '${machine.initial}'`);
    const out = transitions.filter((tr) => tr.from === s && tr.to !== s);
    if (out.length === 0 && !machine.states[s].type) errors.push(`state ${s} is a dead end (no way out)`);
  }

  // Every state handles or explicitly ignores every event.
  for (const [s, node] of Object.entries(machine.states)) {
    const handled = new Set(Object.keys(node.on ?? {}));
    const ignores = node.meta?.ignores ?? {};
    for (const e of events) {
      const ig = ignores[e];
      if (handled.has(e) && ig) errors.push(`state ${s}: event ${e} is both handled and ignored`);
      if (!handled.has(e) && !ig) errors.push(`state ${s}: event ${e} is neither handled nor ignored (give a reason)`);
    }
    for (const e of Object.keys(ignores)) if (!events.includes(e)) errors.push(`state ${s}: ignores unknown event ${e}`);
    if (node.meta?.transient) {
      if (!(node.always ?? []).length) errors.push(`state ${s} is transient but has no 'always'`);
      if (handled.size) errors.push(`state ${s} is transient but handles events`);
    } else if ((node.always ?? []).length) {
      errors.push(`state ${s} has 'always' but is not marked transient`);
    }
  }

  // Determinism: for each (state, event), guards must be mutually exclusive and cover every
  // reachable case. XState would resolve overlaps by order; we require there to be none.
  const groups = new Map();
  for (const tr of transitions) {
    const key = `${tr.from}/${tr.event}`;
    groups.set(key, [...(groups.get(key) ?? []), tr]);
  }
  for (const [key, group] of groups) {
    const [state] = key.split("/");
    const cases = machine.states[state].meta?.cases;
    const guarded = group.filter((g) => g.guard);
    if (group.length > 1 && guarded.length !== group.length) {
      errors.push(`${key}: several transitions and some have no guard (nondeterministic)`);
      continue;
    }
    if (!guarded.length) continue;
    if (!cases) {
      errors.push(`${key}: guarded transitions need meta.cases on state ${state}`);
      continue;
    }
    for (const c of cases) {
      const hits = guarded.filter((g) => (guards[g.guard].matches ?? []).some((x) => x[0] === c[0] && x[1] === c[1]));
      if (hits.length === 0) errors.push(`${key}: case (${c}) matches no guard (not exhaustive)`);
      if (hits.length > 1) errors.push(`${key}: case (${c}) matches several guards: ${hits.map((h) => h.guard)}`);
    }
  }

  // Declared things must be used.
  for (const g of Object.keys(guards)) {
    if (!transitions.some((tr) => tr.guard === g)) warnings.push(`guard ${g} is never used`);
  }
  for (const a of Object.keys(actions)) {
    const used =
      transitions.some((tr) => tr.actions.includes(a)) ||
      Object.values(machine.states).some((n) => (n.entry ?? []).includes(a));
    if (!used) warnings.push(`action ${a} is never used`);
  }
  for (const e of events) {
    if (!transitions.some((tr) => tr.event === e)) warnings.push(`event ${e} is never handled`);
  }

  // Links to code.
  for (const [n, a] of Object.entries(actions)) checkImpl(a.impl, `action ${n}`, errors);
  for (const [n, e] of Object.entries(m.events ?? {})) {
    checkImpl(e.impl, `event ${n}`, errors);
    for (const ep of e.entryPoints ?? []) checkImpl(ep.impl, `event ${n} entry point`, errors);
  }
  for (const [n, a] of Object.entries(actions)) {
    if (!a.status) errors.push(`action ${n}: missing status (implemented | partial | planned)`);
    if (a.status === "implemented" && !a.impl) errors.push(`action ${n}: implemented but has no impl`);
  }

  // Invariants.
  const stateOf = (id) => transitions.find((tr) => tr.id === id);
  for (const inv of m.invariants ?? []) {
    const c = inv.check;
    if (c === null) continue;
    if (!c) {
      errors.push(`${inv.id}: missing 'check' (use null for prose-only)`);
      continue;
    }
    const bad = [];
    if (c.type === "forbid") {
      for (const tr of transitions) {
        if (tr.from === c.from && c.to.includes(tr.to) && !(c.exceptIds ?? []).includes(tr.id)) bad.push(tr.id);
      }
    } else if (c.type === "onlyFrom") {
      for (const tr of transitions) if (tr.to === c.target && !c.from.includes(tr.from)) bad.push(tr.id);
    } else if (c.type === "requireAction") {
      for (const tr of transitions) {
        const hit = (!c.where.from || tr.from === c.where.from) && (!c.where.to || tr.to === c.where.to);
        if (hit && tr.from !== tr.to && !tr.actions.includes(c.action)) bad.push(tr.id);
      }
    } else if (c.type === "requireStateForAction") {
      for (const tr of transitions) {
        if (tr.actions.includes(c.action) && !c.fromStates.includes(tr.from)) bad.push(tr.id);
      }
    } else if (c.type === "noActions") {
      for (const id of c.ids) {
        const tr = stateOf(id);
        if (!tr) bad.push(`${id} (unknown)`);
        else if (tr.actions.length || tr.from !== tr.to) bad.push(id);
      }
    } else if (c.type === "ignores") {
      if (!machine.states[c.state]?.meta?.ignores?.[c.event]) bad.push(`${c.state} does not ignore ${c.event}`);
    } else {
      errors.push(`${inv.id}: unknown check type ${c.type}`);
    }
    if (bad.length) errors.push(`invariant ${inv.id} violated by: ${bad.join(", ")}`);
  }

  // Status summary for planned work.
  const planned = Object.entries(actions).filter(([, a]) => a.status === "planned").map(([n]) => n);
  return { errors, warnings, info: `${states.length} states, ${transitions.length} transitions, planned actions: ${planned.join(", ") || "none"}` };
}

function mermaid(machine) {
  const lines = ["%% Generated by scripts/fsm.mjs from the machine file. Do not edit.", "stateDiagram-v2", `  [*] --> ${machine.initial}`];
  for (const tr of flatten(machine)) {
    const label = [tr.event === ALWAYS ? "" : tr.event, tr.guard ? `[${tr.guard}]` : "", tr.actions.length ? `/ ${tr.actions.join(", ")}` : ""]
      .filter(Boolean)
      .join(" ");
    lines.push(`  ${tr.from} --> ${tr.to}${label ? ` : ${label}` : ""}`);
  }
  for (const [s, node] of Object.entries(machine.states)) {
    if (node.meta?.transient) lines.push(`  note right of ${s} : transient`);
  }
  return lines.join("\n") + "\n";
}

const [cmd, flag] = process.argv.slice(2);
let failed = false;
for (const f of files) {
  const machine = JSON.parse(fs.readFileSync(path.join(dir, f), "utf8"));
  const mmd = path.join(dir, f.replace(".machine.json", ".mmd"));
  if (cmd === "check") {
    const { errors, warnings, info } = check(machine);
    const generated = mermaid(machine);
    if (!fs.existsSync(mmd) || fs.readFileSync(mmd, "utf8") !== generated) {
      errors.push(`${path.basename(mmd)} is out of date: run 'node scripts/fsm.mjs mermaid --write'`);
    }
    console.log(`${f}: ${info}`);
    for (const w of warnings) console.log(`  warn: ${w}`);
    for (const e of errors) console.log(`  ERROR: ${e}`);
    if (errors.length) failed = true;
  } else if (cmd === "mermaid") {
    if (flag === "--write") fs.writeFileSync(mmd, mermaid(machine));
    else process.stdout.write(mermaid(machine));
  } else {
    console.error("usage: node scripts/fsm.mjs check | mermaid [--write]");
    process.exit(2);
  }
}
if (failed) process.exit(1);
