// What answering a question sends: the one intent that names the question and
// the answer the human chose. Pure, so it is tested without a document.

import type { Gate, GateOption, WireIntent, WireLinkAnswer, WireToolAnswer, WireWebAnswer } from "./wire.ts";

/**
 * The intent for `option` on `gate`, or null when it is not this session's to
 * send: a granting answer the server marked as not allowed here (a saved one in
 * a session that may not save, SPEC R-GUI.9). The server refuses those anyway;
 * the page does not ask.
 *
 * An answer is whatever the server lists and allows, for every kind of
 * question. Saving has no intent of its own: the step's button sends the same
 * answer a second time (R-GUI.16).
 */
export function intentFor(gate: Gate, option: GateOption): WireIntent | null {
  if (option.granting && !option.allowed) return null;
  switch (gate.kind) {
    case "scope":
      return { type: "answer_scope_grant", decision_id: gate.decision_id, option: option.value };
    case "web":
      return { type: "answer_web_approval", decision_id: gate.decision_id, answer: option.value as WireWebAnswer };
    case "link":
      return { type: "answer_link_ask", decision_id: gate.decision_id, answer: option.value as WireLinkAnswer };
    case "tool":
      return { type: "answer_tool_approval", op_id: gate.op_id, answer: option.value as WireToolAnswer };
  }
}
