// The second step of an answer that is saved (SPEC R-GUI.16): which step to
// draw, whether it is wholly on screen, and what to tell the server about that.
// Pure, so it is tested without a document. Nothing here is a word a human
// reads: the step's heading, text, warning and button label are the server's.
/**
 * The step to draw, with the answer it belongs to. Null when the server sent
 * none, and when the one it sent is for an answer the question does not list
 * or this session may not give: its button would have nothing to send.
 */
export function stepOf(gate) {
    const confirm = gate.confirm;
    if (confirm === null)
        return null;
    const option = gate.options.find((o) => o.value === confirm.value);
    if (option === undefined || !option.granting || !option.allowed)
        return null;
    return { confirm, option };
}
/** A layout rounds to fractions of a pixel; a box flush with its frame is inside it. */
const SLACK = 0.5;
/**
 * Whether `box` is drawn and wholly inside every one of `frames`: the viewport,
 * and each box that clips it. A box with no area is not drawn.
 */
export function whollyVisible(box, frames) {
    if (!(box.bottom > box.top && box.right > box.left))
        return false;
    return frames.every((f) => box.top >= f.top - SLACK &&
        box.left >= f.left - SLACK &&
        box.bottom <= f.bottom + SLACK &&
        box.right <= f.right + SLACK);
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
export function saveLineReport(step, whole, read, told) {
    const same = step !== null && told !== null && told.id === step.id && told.value === step.value;
    if (told !== null && told.visible && !same) {
        return {
            report: { type: "gate_save_line", decision_id: told.id, visible: false },
            told: { ...told, visible: false },
        };
    }
    if (step === null)
        return null;
    const visible = whole && read;
    const said = same && told !== null && told.visible;
    if (visible === said)
        return null;
    return {
        report: { type: "gate_save_line", decision_id: step.id, visible },
        told: { id: step.id, value: step.value, visible },
    };
}
