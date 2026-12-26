// The second step of an answer that is saved (SPEC R-GUI.16): which step to
// draw, whether it is wholly on screen, and what to tell the server about that.
// Pure, so it is tested without a document. Nothing here is a word a human
// reads: the step's heading, text, warning and button label are the server's.

import type { Gate, GateConfirm, GateOption, WireReport } from "./wire.ts";

export interface Step {
  confirm: GateConfirm;
  /** The answer the step is for: what its button sends a second time. */
  option: GateOption;
}

/**
 * The step to draw, with the answer it belongs to. Null when the server sent
 * none, and when the one it sent is for an answer the question does not list
 * or this session may not give: its button would have nothing to send.
 */
export function stepOf(gate: Gate): Step | null {
  const confirm = gate.confirm;
  if (confirm === null) return null;
  const option = gate.options.find((o) => o.value === confirm.value);
  if (option === undefined || !option.granting || !option.allowed) return null;
  return { confirm, option };
}

/** A rectangle in viewport coordinates, as `getBoundingClientRect` gives one. */
export interface Box {
  top: number;
  left: number;
  bottom: number;
  right: number;
}

/** A layout rounds to fractions of a pixel; a box flush with its frame is inside it. */
const SLACK = 0.5;

/**
 * Whether `box` is drawn and wholly inside every one of `frames`: the viewport,
 * and each box that clips it. A box with no area is not drawn.
 */
export function whollyVisible(box: Box, frames: readonly Box[]): boolean {
  if (!(box.bottom > box.top && box.right > box.left)) return false;
  return frames.every(
    (f) =>
      box.top >= f.top - SLACK &&
      box.left >= f.left - SLACK &&
      box.bottom <= f.bottom + SLACK &&
      box.right <= f.right + SLACK,
  );
}

/** A step by the question it is on and the answer it is for. */
export interface StepKey {
  id: string;
  value: string;
}

/** What the server was last told about a step. */
export interface Told extends StepKey {
  visible: boolean;
}

export interface LineReport {
  report: WireReport;
  /** What the server will have been told once `report` is sent. */
  told: Told;
}

/**
 * What to tell the server about the step now drawn, given what it was last
 * told; null for nothing. `step` is the step drawn (null when there is none),
 * `whole` whether all of it is on screen, `read` whether the question is in a
 * visible, focused document.
 *
 * The server forgets what it was told when a step opens, so a report about a
 * step that went, or that became another answer's, is taken back first and the
 * new step is reported afresh: call again with the returned `told` until the
 * answer is null (at most twice).
 */
export function saveLineReport(
  step: StepKey | null,
  whole: boolean,
  read: boolean,
  told: Told | null,
): LineReport | null {
  const same = step !== null && told !== null && told.id === step.id && told.value === step.value;
  if (told !== null && told.visible && !same) {
    return {
      report: { type: "gate_save_line", decision_id: told.id, visible: false },
      told: { ...told, visible: false },
    };
  }
  if (step === null) return null;
  const visible = whole && read;
  const said = same && told !== null && told.visible;
  if (visible === said) return null;
  return {
    report: { type: "gate_save_line", decision_id: step.id, visible },
    told: { id: step.id, value: step.value, visible },
  };
}
