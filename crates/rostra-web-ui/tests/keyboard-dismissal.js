import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

const source = readFileSync(
  process.env.ROSTRA_APP_JS ?? new URL("../assets/app.js", import.meta.url),
  "utf8",
);

function loadApp() {
  const listeners = new Map();
  const components = new Map();
  const document = {
    addEventListener(name, listener) {
      if (!listeners.has(name)) listeners.set(name, []);
      listeners.get(name).push(listener);
    },
  };
  const app = vm.createContext({
    document,
    history: {},
    Alpine: { data: (name, factory) => components.set(name, factory) },
    addEventListener() {},
  });
  app.window = app;
  vm.runInContext(source, app);
  const dispatch = (name, fields = {}) => {
    const event = {
      preventDefault() { this.defaultPrevented = true; },
      ...fields,
    };
    for (const listener of listeners.get(name) ?? []) listener(event);
    return event;
  };
  dispatch("alpine:init");
  return { app, document, dispatch, autocomplete: components.get("textAutocomplete")() };
}

test("Escape does not activate the shared Cancel control for edits and replies", () => {
  for (const value of ["an edited post", "an unsent reply"]) {
    const { document, dispatch, autocomplete } = loadApp();
    let canceled = false;
    const editor = {
      tagName: "TEXTAREA",
      value,
      classList: { contains: name => name === "m-inlineReply__content" },
      matches: selector => selector === "textarea.m-inlineReply__content",
      closest: () => ({ querySelector: () => ({ click() { canceled = true; } }) }),
    };
    document.activeElement = editor;
    autocomplete.showDropdown = true;
    for (let i = 0; i < 2; i++) {
      const fields = { key: "Escape", target: editor };
      autocomplete.handleKeydown({ ...fields, preventDefault() { fields.defaultPrevented = true; } });
      dispatch("keydown", fields);
      assert.equal(canceled, false);
      assert.equal(editor.value, value);
    }
    assert.equal(autocomplete.showDropdown, false);
  }
});

test("Escape dismisses suggestions before unfocusing the main composer", () => {
  const { document, dispatch, autocomplete } = loadApp();
  let blurred = false;
  const editor = {
    tagName: "TEXTAREA",
    classList: { contains: name => name === "m-newPostForm__content" },
    matches: selector => selector === "textarea.m-newPostForm__content",
    blur() { blurred = true; },
  };
  document.activeElement = editor;
  const fields = { key: "Escape", target: editor, isComposing: true };
  autocomplete.showDropdown = true;
  autocomplete.handleKeydown({ ...fields, preventDefault() { fields.defaultPrevented = true; } });
  dispatch("keydown", fields);
  assert.equal(autocomplete.showDropdown, true);
  assert.equal(blurred, false);
  fields.isComposing = false;
  autocomplete.handleKeydown({ ...fields, preventDefault() { fields.defaultPrevented = true; } });
  dispatch("keydown", fields);
  assert.equal(autocomplete.showDropdown, false);
  assert.equal(blurred, false);
  dispatch("keydown", { key: "Escape", target: editor });
  assert.equal(blurred, true);
});

test("native close requests preserve dialog input and explicit dismissal restores focus", () => {
  for (const [dialogClass, explicitDismiss, pendingUpload] of [
    [".o-previewDialog", true, false],
    [".o-followDialog", true, false],
    [".o-mediaList", false, true],
    [".o-mediaList", false, false],
  ]) {
    const { app, document, dispatch } = loadApp();
    const classes = new Set(["-active"]);
    document.body = {};
    const trigger = { isConnected: true, focus() { document.activeElement = this; } };
    const title = { focus() { document.activeElement = this; } };
    const dialog = {
      classList: { contains: name => classes.has(name), remove: name => classes.delete(name) },
      close() { this.open = false; document.activeElement = document.body; },
      contains: target => target === title,
      hasAttribute: name => name === "data-explicit-dismiss" && explicitDismiss,
      isConnected: true,
      matches: selector => selector.includes(dialogClass),
      open: false,
      querySelector(selector) {
        if (selector === "[tabindex='-1']") return title;
        if (selector === "#media-upload-preview.-active" && pendingUpload) return {};
        return null;
      },
      showModal() { this.open = true; },
    };
    document.querySelector = selector => selector.includes(dialogClass) ? dialog : null;
    trigger.focus();
    app.syncRostraDialogs();
    assert.equal(dialog.open, true);
    assert.equal(document.activeElement, title);
    const event = dispatch("cancel", { target: dialog });
    assert.equal(event.defaultPrevented, true);
    assert.equal(dialog.open, explicitDismiss || pendingUpload);
    if (dialog.open) app.closeRostraDialog(dialog);
    assert.equal(dialog.open, false);
    assert.equal(classes.has("-active"), false);
    assert.equal(document.activeElement, trigger);
  }
});
