import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

// The page is styled by one hand-written sheet. These rules are what keep a
// button at least as wide as its label: `body` sets `overflow-wrap: anywhere`
// so long paths break, and a flex item inherits it, which lets the browser
// squeeze "Send" to one letter per line beside a full-width textarea.
const css = readFileSync(new URL("../app.css", import.meta.url), "utf8").replace(
  /\/\*[\s\S]*?\*\//g,
  "",
);

/** The declarations of the first rule whose selector list is exactly `selector`. */
function declarations(selector: string): Map<string, string> {
  const escaped = selector.replace(/[.*+?^${}()|[\]\\>]/g, "\\$&");
  const match = new RegExp(`(?:^|\\n)${escaped}\\s*\\{([^}]*)\\}`).exec(css);
  assert.ok(match, `no rule for ${selector}`);
  const out = new Map<string, string>();
  for (const decl of (match[1] ?? "").split(";")) {
    const at = decl.indexOf(":");
    if (at > 0) out.set(decl.slice(0, at).trim(), decl.slice(at + 1).trim());
  }
  return out;
}

test("a button never shrinks below its label", () => {
  const btn = declarations(".btn");
  assert.equal(btn.get("flex-shrink"), "0");
  // `break-word`, unlike the inherited `anywhere`, does not lower the
  // min-content width, so a label breaks only at spaces and only when it
  // would otherwise overflow its container.
  assert.equal(btn.get("overflow-wrap"), "break-word");
  assert.equal(btn.get("max-width"), "100%");
});

// A table cell inherits `overflow-wrap: anywhere` from `body` too, and a table
// sizes its columns from min-content: without this a wide table is drawn one
// letter per line. With it the columns keep their words and the box scrolls.
test("a wide table scrolls in its own box and keeps its words whole", () => {
  assert.equal(declarations(".md-table-box").get("overflow-x"), "auto");
  assert.equal(declarations(".md-table th, .md-table td").get("overflow-wrap"), "break-word");
});

// Struck-out text is text the writer took back. The page has no reset that
// would remove an <s>'s line today; this keeps it there if one is added.
test("struck-out text is drawn with a line through it", () => {
  assert.equal(declarations(".md-strike").get("text-decoration"), "line-through");
});

test("the composer's textarea takes the space the button leaves", () => {
  const input = declarations(".composer > .input");
  assert.equal(input.get("flex"), "1 1 auto");
  assert.equal(input.get("min-width"), "0");
  assert.equal(input.get("width"), "auto");
});

// The `@` file list names its keys on its bottom edge. Its rows scroll inside
// it, so that line, and what the list says, stay in view however many files
// are listed.
test("the file list's rows scroll, and its keys stay on its bottom edge", () => {
  const box = declarations(".mention-menu");
  assert.equal(box.get("display"), "flex");
  assert.equal(box.get("flex-direction"), "column");
  assert.equal(box.get("overflow-y"), "hidden");
  const list = declarations(".mention-list");
  assert.equal(list.get("overflow-y"), "auto");
  assert.equal(list.get("min-height"), "0");
  assert.equal(declarations(".mention-keys").get("flex"), "0 0 auto");
});

// SPEC R-GUI.16: what a saved answer writes is sent as lines (a settings table,
// then its row). Without this the browser folds them into one run of text, and
// the row can no longer be told from the table it goes in.
test("the step of a saved answer keeps the server's line breaks", () => {
  assert.equal(declarations(".gate-confirm-text").get("white-space"), "pre-wrap");
  assert.equal(declarations(".gate-confirm-warning").get("white-space"), "pre-wrap");
});
