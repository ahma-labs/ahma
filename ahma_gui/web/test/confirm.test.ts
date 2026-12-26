import assert from "node:assert/strict";
import { test } from "node:test";
import { intentFor } from "../src/answer.ts";
import { saveLineReport, stepOf, whollyVisible } from "../src/confirm.ts";
import type { Box, LineReport, StepKey, Told } from "../src/confirm.ts";
import type { Gate, GateConfirm, GateOption } from "../src/wire.ts";

const opt = (value: string, granting: boolean, allowed = true): GateOption => ({
  value,
  label: value,
  granting,
  allowed,
  hint: null,
});

const web = (confirm: GateConfirm | null, options?: GateOption[]): Gate => ({
  kind: "web",
  decision_id: "w",
  domain: "example.com",
  url: "https://example.com/",
  tool: null,
  options: options ?? [opt("deny", false), opt("session", true), opt("always", true)],
  confirm,
});

const step: GateConfirm = {
  value: "always",
  heading: "The same answer again",
  text: 'writes "example.com" to [web].always_allow',
  warning: null,
  save_label: "Save: Always allow",
};

// SPEC R-GUI.16: the step is drawn only when the server sent one, for the
// answer it names, and only when that answer is this session's to give.
test("a step belongs to the answer the server names", () => {
  assert.equal(stepOf(web(null)), null);
  const drawn = stepOf(web(step));
  assert.equal(drawn?.option.value, "always");
  assert.equal(drawn?.confirm, step, "the server's words, as sent");
  assert.equal(stepOf(web({ ...step, value: "gone" })), null, "no such answer: draw nothing");
  assert.equal(stepOf(web({ ...step, value: "deny" })), null, "a refusal saves nothing");
  assert.equal(
    stepOf(web(step, [opt("deny", false), opt("always", true, false)])),
    null,
    "an answer this session may not give has no step",
  );
});

// Saving has no intent of its own: the page cannot say "confirmed".
test("the step's button sends the same answer a second time", () => {
  const gate = web(step);
  const drawn = stepOf(gate);
  assert.ok(drawn);
  assert.deepEqual(intentFor(gate, drawn.option), {
    type: "answer_web_approval",
    decision_id: "w",
    answer: "always",
  });
});

test("an answer the server did not allow is never sent, step or no step", () => {
  const always = opt("always", true, false);
  const gate = web(step, [opt("deny", false), always]);
  assert.equal(intentFor(gate, always), null);
});

// R-GUI.16: "on screen" is all of it, inside the window and inside the panel,
// which scrolls on its own.
test("a step is on screen only when all of it is inside every frame", () => {
  const viewport: Box = { top: 0, left: 0, bottom: 600, right: 800 };
  const panel: Box = { top: 40, left: 20, bottom: 400, right: 780 };
  const inside: Box = { top: 100, left: 40, bottom: 180, right: 400 };
  assert.equal(whollyVisible(inside, [viewport, panel]), true);
  assert.equal(whollyVisible({ ...inside, bottom: 640 }, [viewport]), false, "below the window");
  assert.equal(whollyVisible({ ...inside, top: -1 }, [viewport]), false, "above the window");
  assert.equal(whollyVisible({ ...inside, right: 801 }, [viewport]), false, "past the right edge");
  assert.equal(whollyVisible({ ...inside, bottom: 420 }, [viewport]), true);
  assert.equal(whollyVisible({ ...inside, bottom: 420 }, [viewport, panel]), false, "scrolled under the panel's edge");
  assert.equal(whollyVisible({ ...inside, bottom: 100 }, [viewport, panel]), false, "nothing drawn");
  assert.equal(whollyVisible({ top: 0, left: 0, bottom: 0, right: 0 }, [viewport]), false, "a hidden panel");
  assert.equal(whollyVisible({ ...panel, bottom: 400.4 }, [viewport, panel]), true, "flush with its frame");
});

const w: StepKey = { id: "w", value: "always" };
const said = (key: StepKey, visible: boolean): Told => ({ ...key, visible });
const line = (id: string, visible: boolean, told: Told): LineReport => ({
  report: { type: "gate_save_line", decision_id: id, visible },
  told,
});

test("the server is told when the step comes and goes, once each", () => {
  assert.deepEqual(saveLineReport(w, true, true, null), line("w", true, said(w, true)));
  assert.equal(saveLineReport(w, true, true, said(w, true)), null, "already said");
  assert.deepEqual(
    saveLineReport(w, true, false, said(w, true)),
    line("w", false, said(w, false)),
    "the window lost focus",
  );
  assert.deepEqual(
    saveLineReport(w, false, true, said(w, true)),
    line("w", false, said(w, false)),
    "scrolled out of sight",
  );
  assert.deepEqual(saveLineReport(w, true, true, said(w, false)), line("w", true, said(w, true)), "and back");
  assert.deepEqual(saveLineReport(null, false, true, said(w, true)), line("w", false, said(w, false)), "the step went");
  assert.equal(saveLineReport(null, false, true, said(w, false)), null);
  assert.equal(saveLineReport(null, false, true, null), null);
});

test("a step that is not on screen and was never said is not reported", () => {
  assert.equal(saveLineReport(w, false, true, null), null);
  assert.equal(saveLineReport(w, true, false, null), null, "not being read");
});

// The server forgets what a tab showed when a step opens, and a link question
// has a step for each lasting answer. What was said of one is not said of the
// next: it is taken back, and the new one is reported afresh.
test("another answer's step on the same question is reported afresh", () => {
  const first: StepKey = { id: "l", value: "always-site-this-repo" };
  const second: StepKey = { id: "l", value: "always-site-all-repos" };
  const back = saveLineReport(second, true, true, said(first, true));
  assert.deepEqual(back, line("l", false, said(first, false)), "the first is taken back");
  assert.ok(back);
  const again = saveLineReport(second, true, true, back.told);
  assert.deepEqual(again, line("l", true, said(second, true)), "then the second is said");
  assert.ok(again);
  assert.equal(saveLineReport(second, true, true, again.told), null, "and that is all");
});

test("a step on another question takes back the one said before", () => {
  const other: StepKey = { id: "op1", value: "always" };
  assert.deepEqual(saveLineReport(other, true, true, said(w, true)), line("w", false, said(w, false)));
  assert.deepEqual(saveLineReport(other, true, true, said(w, false)), line("op1", true, said(other, true)));
});
