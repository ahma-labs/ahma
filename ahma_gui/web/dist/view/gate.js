// The pinned permission question. The server decides what is asked and which
// answers are offered, in what order, and which are allowed; this draws exactly
// that and sends back the one the human chose.
//
// What binds this file (the human is being asked to widen a sandbox):
//  - No granting answer is ever the default. Nothing here calls focus(), so no
//    granting button is focused until the human moves to it; one answers only a
//    trusted activation (a click, or Space/Enter on the button they chose), never
//    a script's, and not in the moment after the question (re)draws. Keyboard and
//    assistive-technology users can grant as well as deny.
//  - Deny answers are always enabled, visually primary, and Enter/Escape inside
//    the panel (not on a granting button) choose the first of them.
//  - A scope, web or link question tells the server whether it is being
//    *read*: visible, focused document. Hidden is reported the moment that stops being true.
//  - The question stays until the server's view no longer has it.
//  - An answer that is saved is never taken on one press (SPEC R-GUI.16). The
//    first press sends the answer and saves nothing. The server then sends a
//    step: what the answer writes and where, in its own words, drawn below the
//    answers with a button of its own. That button is another element in another
//    place, the answer's own button is disabled while its step is open, and the
//    step redraws the panel, so the wait after a redraw starts again. The server
//    is told when all of the step is on screen in a document that is being read,
//    and takes the second press only a moment after that. Every word of the step
//    is the server's.
import { send } from "../act.js";
import { intentFor } from "../answer.js";
import { postReport } from "../api.js";
import { saveLineReport, stepOf, whollyVisible } from "../confirm.js";
import { el, setHidden, setText } from "../dom.js";
/** A click this soon after the question (re)drew is not a considered one. */
const SETTLE_MS = 500;
const BASE_TITLE = "ahma";
const TITLE_PREFIX = "● Question — ";
function idOf(gate) {
    return gate.kind === "tool" ? gate.op_id : gate.decision_id;
}
/** Everything that decides how the panel is built; allowed/hint are patched in place. */
function structureOf(gate) {
    return JSON.stringify({
        ...gate,
        options: gate.options.map((o) => ({ value: o.value, label: o.label, granting: o.granting })),
    });
}
function section(heading, body, mono = false) {
    return el("div", { class: "gate-section" }, heading !== null && el("div", { class: "gate-heading" }, heading), el("div", { class: mono ? "gate-body mono" : "gate-body" }, body));
}
const advice = (text) => text === null ? null : el("p", { class: "gate-advice quiet" }, text);
/** The body parts each kind of question has, a null for one it leaves out. */
function partsFor(g) {
    switch (g.kind) {
        case "scope":
            return [...g.sections.map((s) => section(s.heading, s.body)), advice(g.advice)];
        case "web":
            return [section("URL", g.url, true), g.tool === null ? null : section("Requested by", g.tool, true)];
        case "link":
            return [section("Refused in", g.workspace, true), section(null, g.text), advice(g.note)];
        case "tool":
            return [section(null, g.description), advice(g.note)];
    }
}
/** What the question says, apart from its title and its buttons. */
function bodyFor(g) {
    return partsFor(g).filter((p) => p !== null);
}
function kickerFor(g) {
    return { scope: "Sandbox access", web: "Network request", link: "Open a web link", tool: "Tool approval" }[g.kind];
}
function titleFor(g) {
    switch (g.kind) {
        case "scope":
            return g.title;
        case "web":
            return g.domain;
        case "link":
            return g.site;
        case "tool":
            return g.tool;
    }
}
function makeOption(option, onClick) {
    const button = el("button", {
        type: "button",
        class: option.granting ? "btn btn-grant" : "btn btn-primary",
        "data-granting": String(option.granting),
    }, option.label);
    button.addEventListener("click", (event) => onClick(event, option));
    return { option, button, hint: el("span", { class: "opt-hint quiet" }) };
}
/**
 * Bring one drawn option up to date with the server's: whether it can be pressed,
 * and its hint. A deny is never disabled. An answer whose step is open is saved
 * by the step's own button, not by pressing this one again.
 */
function patchOption(o, option, stepOpen) {
    o.option = option;
    const disabled = option.granting && (!option.allowed || stepOpen);
    if (o.button.disabled !== disabled)
        o.button.disabled = disabled;
    setText(o.hint, option.hint ?? "");
    setHidden(o.hint, option.hint === null);
}
function patchOptions(options, g, step) {
    g.options.forEach((option, i) => {
        const o = options[i];
        if (o)
            patchOption(o, option, step !== null && step.option.value === option.value);
    });
}
/**
 * The step of a saving answer: what it writes and where, and the button that
 * saves. Heading, warning, text and label are the server's, put in as text.
 */
function makeStep(step, onSave) {
    const { confirm } = step;
    const save = el("button", { type: "button", class: "btn btn-grant", "data-granting": "true" }, confirm.save_label);
    save.addEventListener("click", onSave);
    return el("div", { class: "gate-confirm", role: "group", "aria-labelledby": "gate-confirm-heading" }, el("div", { id: "gate-confirm-heading", class: "gate-heading" }, confirm.heading), confirm.warning !== null && el("p", { class: "gate-confirm-warning" }, confirm.warning), el("div", { class: "gate-confirm-text mono" }, confirm.text), el("div", { class: "opt" }, save));
}
function report(s, r) {
    s.queue = s.queue.then(() => postReport(r)).catch(() => { });
}
/** The question on screen when the human can be reading it (visible, focused document), else null. */
function readId(s) {
    if (s.reportId === null)
        return null;
    return document.visibilityState === "visible" && document.hasFocus() ? s.reportId : null;
}
/** Tell the server what changed: hidden for one no longer read, then visible for the one now read. */
function evaluate(s) {
    const read = readId(s);
    if (s.reported !== null && s.reported !== read) {
        report(s, { type: "gate_hidden", decision_id: s.reported });
        s.reported = null;
    }
    if (read !== null && s.reported === null) {
        s.reported = read;
        report(s, { type: "gate_visible", decision_id: read });
    }
    evaluateLine(s);
}
/**
 * Tell the server what changed about the step of a saving answer (SPEC
 * R-GUI.16): at most a taking back, then a saying. The step counts as read only
 * while its own question was reported read, and its reports go out in the same
 * queue, after that one: the server counts a step only from a tab that shows
 * its question.
 */
function evaluateLine(s) {
    const read = s.step !== null && s.reported === s.step.id;
    for (let i = 0; i < 2; i += 1) {
        const next = saveLineReport(s.step, s.whole, read, s.told);
        if (next === null)
            return;
        s.told = next.told;
        report(s, next.report);
    }
}
function createReadReporter() {
    const s = {
        reportId: null,
        reported: null,
        queue: Promise.resolve(),
        step: null,
        whole: false,
        told: null,
    };
    const onChange = () => evaluate(s);
    const show = (id) => {
        s.reportId = id;
        evaluate(s);
    };
    const onPageHide = () => show(null);
    const triggers = [
        [document, "visibilitychange"],
        [window, "focus"],
        [window, "blur"],
    ];
    for (const [target, type] of triggers)
        target.addEventListener(type, onChange);
    window.addEventListener("pagehide", onPageHide);
    return {
        show,
        line(step, whole) {
            s.step = step;
            s.whole = whole;
            evaluateLine(s);
        },
        lineAgain() {
            s.told = null;
            evaluateLine(s);
        },
        resync() {
            // The server knows nothing of what this tab showed of a step either.
            s.told = null;
            if (s.reported !== null)
                report(s, { type: "gate_visible", decision_id: s.reported });
            else
                evaluate(s);
            evaluateLine(s);
        },
        destroy() {
            for (const [target, type] of triggers)
                target.removeEventListener(type, onChange);
            window.removeEventListener("pagehide", onPageHide);
            show(null);
        },
    };
}
function createPanel(root) {
    const kicker = el("span", { class: "gate-kicker" });
    const count = el("span", { class: "gate-count quiet" });
    const content = el("div", { class: "gate-content" });
    const panel = el("section", { class: "gate", role: "alertdialog", tabindex: 0, "aria-labelledby": "gate-title" }, el("div", { class: "gate-head" }, kicker, count), content);
    panel.hidden = true;
    root.appendChild(panel);
    const reporter = createReadReporter();
    return {
        panel,
        kicker,
        count,
        content,
        reporter,
        gate: null,
        structure: "",
        options: [],
        step: null,
        shownAt: 0,
        answering: false,
    };
}
// ── the step of a saving answer ──
/** Whether all of `block` is on screen: inside the viewport, and inside the panel, which scrolls. */
function isWhole(p, block) {
    const viewport = { top: 0, left: 0, bottom: window.innerHeight, right: window.innerWidth };
    return whollyVisible(block.getBoundingClientRect(), [viewport, p.panel.getBoundingClientRect()]);
}
/** Measure the drawn step and tell the server what changed (SPEC R-GUI.16). */
function measure(p) {
    const step = p.step;
    if (step === null)
        p.reporter.line(null, false);
    else
        p.reporter.line(step.key, isWhole(p, step.block));
}
// ── answering ──
/** Resolves true when the server did not refuse the answer. */
async function answer(p, g, option) {
    if (p.answering)
        return false; // one request at a time; the server's view decides what happens next
    const intent = intentFor(g, option);
    if (intent === null)
        return false; // not this surface's to send; the button says where it is
    p.answering = true;
    try {
        return await send(intent);
    }
    finally {
        p.answering = false;
    }
}
function deny(p) {
    const g = p.gate;
    const option = g?.options.find((o) => !o.granting);
    if (g && option)
        void answer(p, g, option);
}
/** A script cannot make a trusted event; a human at the keyboard or a pointer can. */
function isConsidered(p, event) {
    return event.isTrusted && performance.now() - p.shownAt >= SETTLE_MS;
}
function onOptionClick(p, event, g, option) {
    if (option.granting && !isConsidered(p, event))
        return;
    void answer(p, g, option);
}
/**
 * The step's button: the same answer a second time, which is what saves (SPEC
 * R-GUI.16). It is a granting button like any other (trusted, and not in the
 * moment after the step drew). While the step is not wholly on screen it sends
 * nothing and brings the step on screen instead. The server holds the same rule
 * and a delay besides. When it refuses, it may have forgotten what this tab
 * showed, so that is said again.
 */
async function onSaveClick(p, event, g, step) {
    if (!isConsidered(p, event))
        return;
    const drawn = p.step;
    if (drawn === null)
        return;
    if (!isWhole(p, drawn.block)) {
        drawn.block.scrollIntoView({ block: "nearest" });
        measure(p);
        return;
    }
    const taken = await answer(p, g, step.option);
    if (!taken && p.step === drawn)
        p.reporter.lineAgain();
}
/** Escape denies, and so does Enter when focus is in the panel but on no button. */
function isDenyKey(event) {
    if (event.key === "Escape")
        return true;
    if (event.key !== "Enter")
        return false;
    // Enter on a button activates that button, as a keyboard user expects.
    return !(event.target instanceof Element && event.target.closest("button") !== null);
}
function onKeydown(p, event) {
    if (!isDenyKey(event))
        return;
    event.preventDefault();
    if (!event.repeat)
        deny(p);
}
// ── drawing ──
function build(p, g, step) {
    p.shownAt = performance.now();
    p.options = g.options.map((option) => makeOption(option, (event, o) => onOptionClick(p, event, g, o)));
    setText(p.kicker, kickerFor(g));
    const parts = [
        el("h2", { id: "gate-title", class: g.kind === "scope" ? "gate-title" : "gate-title mono" }, titleFor(g)),
        ...bodyFor(g),
        el("div", { class: "gate-options" }, ...p.options.map((o) => el("div", { class: "opt" }, o.button, o.hint))),
    ];
    p.step = null;
    if (step !== null) {
        const block = makeStep(step, (event) => void onSaveClick(p, event, g, step));
        p.step = { key: { id: idOf(g), value: step.confirm.value }, block };
        parts.push(block);
    }
    p.content.replaceChildren(...parts);
}
function clear(p) {
    setHidden(p.panel, true);
    p.structure = "";
    p.options = [];
    p.step = null;
    p.content.replaceChildren();
    document.title = BASE_TITLE;
    p.reporter.line(null, false);
    p.reporter.show(null);
}
/** Draw `top`, rebuilding only when it is a new question or its structure changed. */
function present(p, top, previous, waiting) {
    const next = structureOf(top);
    const step = stepOf(top);
    const rebuilt = previous === null || next !== p.structure;
    if (rebuilt) {
        p.structure = next;
        build(p, top, step);
    }
    patchOptions(p.options, top, step);
    setText(p.count, waiting > 1 ? `1 of ${waiting} waiting` : "");
    setHidden(p.panel, false);
    document.title = TITLE_PREFIX + BASE_TITLE;
    // A step that just opened is brought on screen once. After that it is the
    // human's to scroll, and the server is told where it ends up.
    if (rebuilt)
        p.step?.block.scrollIntoView({ block: "nearest" });
    p.reporter.show(idOf(top));
    measure(p);
}
function updatePanel(p, gates) {
    const top = gates?.top ?? null;
    const previous = p.gate;
    p.gate = top;
    if (top === null)
        return clear(p);
    present(p, top, previous, gates?.waiting ?? 1);
}
export function mount(root) {
    const p = createPanel(root);
    p.panel.addEventListener("keydown", (event) => onKeydown(p, event));
    // Whether the step is wholly on screen changes when the panel or the page
    // scrolls and when the window changes size (SPEC R-GUI.16). Focus and
    // visibility are the reporter's.
    const onMoved = () => measure(p);
    p.panel.addEventListener("scroll", onMoved, { passive: true });
    window.addEventListener("scroll", onMoved, { passive: true, capture: true });
    window.addEventListener("resize", onMoved);
    return {
        update: (gates) => updatePanel(p, gates),
        resync: p.reporter.resync,
        destroy() {
            window.removeEventListener("scroll", onMoved, { capture: true });
            window.removeEventListener("resize", onMoved);
            p.reporter.destroy();
            document.title = BASE_TITLE;
            p.panel.remove();
        },
    };
}
