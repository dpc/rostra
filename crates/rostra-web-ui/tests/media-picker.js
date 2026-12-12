// Run with `node --test crates/rostra-web-ui/tests/media-picker.js`.
// Exercise media insertion with an inert synthetic DOM and no network access.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

const source = readFileSync(
  process.env.ROSTRA_APP_JS ?? new URL("../assets/app.js", import.meta.url),
  "utf8",
);

const resizeSource = source.match(/function resizeXPost\(event\) \{[\s\S]*?\n\}/)[0];

const expandSource = source.match(/function expandExternalMedia\(event\) \{[\s\S]*?\n\}/)[0];

function externalMediaHarness({
  youtube = false,
  width = 500,
  src = "https://platform.twitter.com/embed/Tweet.html?id=123",
} = {}) {
  const classes = new Set();
  const loads = [];
  const media = {
    hidden: true, dataset: { src },
    classList: { contains: name => youtube && name === "m-youtubeFrame" },
    hasAttribute: name => !youtube && name === "data-x-post",
    set src(value) { loads.push(value); },
  };
  const card = {
    classList: { contains: value => classes.has(value), add: value => classes.add(value) },
    getBoundingClientRect: () => ({ width }),
    querySelector: () => media,
  };
  const activate = (options = {}) => {
    const event = {
      button: 0, currentTarget: { closest: () => card },
      preventDefault() { this.prevented = true; },
      stopPropagation() { this.stopped = true; },
      ...options,
    };
    vm.runInNewContext(`${expandSource}; expandExternalMedia(event)`, {
      event, window: { matchMedia: () => ({ matches: true }) },
    });
    return event;
  };
  return { activate, loads, media };
}

test("external media enhances only primary activation and loads each occurrence once", () => {
  const { activate, loads, media } = externalMediaHarness();
  for (const options of [
    { button: 1 }, { button: 2 }, { ctrlKey: true }, { metaKey: true },
    { shiftKey: true }, { altKey: true }, { defaultPrevented: true },
  ]) {
    assert.equal(activate(options).prevented, undefined);
    assert.equal(loads.length, 0);
  }
  assert.equal(activate({ detail: 0 }).prevented, true); // Native Enter click.
  assert.equal(media.hidden, false);
  assert.deepEqual(loads, ["https://platform.twitter.com/embed/Tweet.html?id=123&theme=dark"]);
  activate();
  assert.equal(loads.length, 1);
  assert.equal(activate({ ctrlKey: true }).prevented, undefined);
});

test("YouTube follows the original link when the card cannot fit a player", () => {
  const src = "https://www.youtube.com/embed/op51SyyPJmw";
  const narrow = externalMediaHarness({ youtube: true, width: 199.5, src });
  assert.equal(narrow.activate().prevented, undefined);
  assert.equal(narrow.media.hidden, true);
  assert.deepEqual(narrow.loads, []);

  const usable = externalMediaHarness({ youtube: true, width: 200, src });
  assert.equal(usable.activate().prevented, true);
  assert.equal(usable.media.hidden, false);
  assert.deepEqual(usable.loads, [src]);
});

test("X resize messages only change their own visible marked frame's bounded height", () => {
  const sender = {};
  const other = { hidden: false, contentWindow: {}, style: {} };
  const frame = { hidden: false, contentWindow: sender, style: {} };
  const resize = (data, origin = "https://platform.twitter.com", eventSource = sender) =>
    vm.runInNewContext(`${resizeSource}; resizeXPost(event)`, {
      document: { querySelectorAll(selector) {
        assert.equal(selector, "iframe[data-x-post]");
        return [other, frame];
      } },
      event: { origin, source: eventSource, data },
    });
  const payload = height => ({ "twttr.embed": {
    method: "twttr.private.resize", params: [{ height, width: 999999 }], id: "untrusted",
  } });
  resize(payload(552.2));
  assert.equal(frame.style.height, "553px");
  assert.deepEqual(other.style, {});
  resize(JSON.stringify(payload(300)));
  assert.equal(frame.style.height, "300px");
  resize(payload("300"));
  assert.equal(frame.style.height, "300px");
  resize({ "twttr.embed": { method: "twttr.private.resize", params: { height: 300 } } });
  assert.equal(frame.style.height, "300px");
  for (const height of [null, "900px", "Infinity", "100000", -1, 0, 63, 4097, Infinity, NaN]) resize(payload(height));
  for (const data of [null, {}, "bad JSON", "x".repeat(4097),
    { "twttr.embed": { method: "navigate", params: [{ height: 900 }] } },
    { "twttr.embed": { method: "twttr.private.resize", params: [] } }]) resize(data);
  resize(payload(900), "https://evil.test");
  resize(payload(900), "https://platform.twitter.com", {});
  frame.hidden = true;
  resize(payload(900));
  assert.equal(frame.style.height, "300px");
});

function harness(targetSelector, initialValue = "") {
  const picker = {
    matches() { return false; },
    classList: {
      removed: [],
      remove(name) {
        this.removed.push(name);
      },
    },
    dataset: { target: targetSelector },
    style: {},
    open: true,
    close() {
      this.open = false;
    },
  };
  const textarea = {
    value: initialValue,
    selectionStart: initialValue.length,
    selectionEnd: initialValue.length,
    focused: false,
    inputEvents: 0,
    setSelectionRange(start, end) {
      this.selectionStart = start;
      this.selectionEnd = end;
    },
    focus() {
      assert.equal(picker.open, false, "modal closes before composer regains focus");
      this.focused = true;
    },
    dispatchEvent() {
      this.inputEvents++;
    },
    setRangeText(text, start, end) {
      this.value = this.value.slice(0, start) + text + this.value.slice(end);
      this.selectionStart = this.selectionEnd = start + text.length;
    },
  };
  const document = {
    addEventListener() {},
    getElementById(id) {
      if (id === "new-post-content") return textarea;
      return id === "media-list" || id === "post-preview-dialog" ? picker : null;
    },
    querySelector(selector) {
      if (selector === targetSelector) return textarea;
      if (selector === ".o-mediaList") return picker;
      return null;
    },
  };
  const context = vm.createContext({
    document,
    Event: class Event {},
    history: { state: null },
    navigator: {},
    setTimeout,
    clearTimeout,
    URLSearchParams,
    console,
    executionSentinel: 0,
  });
  context.window = context;
  context.addEventListener = () => {};
  vm.runInContext(source, context);

  return { context, picker, textarea, window: context };
}

function clipboardHarness(target) {
  const app = harness(target);
  const timers = [];
  const notifications = [];
  const previews = [];
  let dialog = null;
  let submissions = 0;
  app.textarea.focus = () => assert.equal(dialog.open, false);
  const attachForm = {
    querySelector: () => ({ value: target }),
    requestSubmit() { submissions++; },
  };
  const getElementById = app.context.document.getElementById;
  app.context.document.getElementById = id => {
    if (id === "attach-form") return attachForm;
    if (id === "media-list") return dialog;
    if (id === "media-upload-preview") return dialog?.preview;
    return getElementById(id);
  };
  app.context.document.createElement = tagName => ({ tagName });
  app.context.URL = {
    createObjectURL(file) { previews.push(file); return `blob:${file.name}`; },
    revokeObjectURL() {},
  };
  app.context.setTimeout = callback => timers.push(callback);
  app.context.CustomEvent = class {
    constructor(type, options) { this.type = type; this.detail = options.detail; }
  };
  app.context.dispatchEvent = event => notifications.push(event);
  return {
    ...app, previews, notifications,
    get submissions() { return submissions; },
    respond(responseTarget = target) {
      const classes = new Set();
      const media = { innerHTML: "", appendChild(child) { this.child = child; } };
      const name = { textContent: "" };
      const title = { textContent: "Select media to attach" };
      const items = { style: {} };
      const upload = { onclick() {} };
      const close = { onclick() {}, lastChild: { textContent: "Close" } };
      dialog = {
        ...app.picker, dataset: { target: responseTarget },
        preview: {
          classList: { add: value => classes.add(value), remove: value => classes.delete(value) },
          querySelector: selector => selector.endsWith("previewMedia") ? media : name,
        },
        querySelector: selector => ({
          ".o-mediaList__title": title, ".o-mediaList__items": items,
          ".o-mediaList__uploadButton": upload, ".o-mediaList__closeButton": close,
        })[selector],
        classes, media, name, title, items, upload, closeButton: close,
      };
      return dialog;
    },
    paste(file) {
      const event = {
        clipboardData: { items: [{ kind: "file", getAsFile: () => file }] },
        preventDefault() { this.prevented = true; },
      };
      app.window.handleMediaPaste(event, "attach-form");
      return event;
    },
    tick() { assert.ok(timers.length); timers.shift()(); },
  };
}

test("successive image pastes preview the fresh response, not the retained picker", () => {
  for (const target of [
    "#new-post-content", "#news-post-content", "#inline-reply-content-42", "#shoutbox-input",
  ]) {
    const app = clipboardHarness(target);
    for (const [index, finish] of ["attach", "cancel", "attach"].entries()) {
      const file = { name: `image-${index}.png`, type: "image/png" };
      assert.equal(app.paste(file).prevented, true);
      assert.equal(app.submissions, index + 1);
      app.tick(); // The old same-target dialog is still present while GET is pending.
      assert.equal(app.previews.length, index);
      const dialog = app.respond();
      app.tick();
      assert.equal(app.previews[index], file);
      assert.equal(dialog.name.textContent, file.name);
      assert.equal(dialog.media.child.src, `blob:${file.name}`);
      assert.equal(dialog.classes.has("-active"), true);
      assert.equal(dialog.items.style.display, "none");
      if (finish === "attach") {
        app.window.insertMediaSyntax(`EVENT-${index}`);
        assert.equal(dialog.open, false);
        assert.ok(app.textarea.value.includes(`rostra-media:EVENT-${index}`));
      } else {
        dialog.closeButton.onclick();
        assert.equal(dialog.classes.has("-active"), false);
        assert.equal(dialog.items.style.display, "");
      }
    }
  }
});

test("clipboard preview waits for its target and reports a missing response", () => {
  const app = clipboardHarness("#new-post-content");
  const retained = app.respond();
  app.paste({ name: "new.png", type: "image/png" });
  app.tick();
  assert.equal(retained.classes.has("-active"), false);
  const other = app.respond("#shoutbox-input");
  for (let attempt = 0; attempt < 49; attempt++) app.tick();
  assert.equal(other.classes.has("-active"), false);
  assert.equal(app.previews.length, 0);
  assert.equal(app.notifications.length, 1);
  assert.equal(app.notifications[0].detail.type, "error");
});

test("non-image clipboard content keeps ordinary paste behavior", () => {
  const app = clipboardHarness("#new-post-content");
  for (const file of [null, { name: "text.txt", type: "text/plain" }]) {
    assert.equal(app.paste(file).prevented, undefined);
  }
  assert.equal(app.submissions, 0);
});

test("external link insertion replaces selected text and updates draft listeners", () => {
  const app = harness("#new-post-content", "before replace after");
  app.textarea.selectionStart = 7;
  app.textarea.selectionEnd = 14;
  const syntax = "[title](https://example.com/)";
  app.window.insertExternalLink(syntax);
  assert.equal(app.textarea.value, "before " + syntax + " after");
  assert.equal(app.textarea.inputEvents, 1);
  assert.equal(app.picker.open, false);
  assert.equal(app.textarea.focused, true);
});

test("external link spacing depends on text before the insertion, not the draft suffix", () => {
  const syntax = "[title](https://example.com/)";
  for (const [value, start, end, expected] of [
    ["", 0, 0, syntax],
    ["text", 4, 4, "text " + syntax],
    ["text ", 5, 5, "text " + syntax],
    ["text\n", 5, 5, "text\n" + syntax],
    ["text\t", 5, 5, "text\t" + syntax],
    ["text\u00a0", 5, 5, "text\u00a0" + syntax],
    ["text\u0085", 5, 5, "text\u0085" + syntax],
    ["text\ufeff", 5, 5, "text\ufeff " + syntax],
    ["textSUFFIX ", 4, 10, "text " + syntax + " "],
    ["text SUFFIX", 5, 11, "text " + syntax],
    ["replace", 0, 7, syntax],
    ["suffix", 0, 0, syntax + "suffix"],
  ]) {
    const app = harness("#new-post-content", value);
    app.textarea.selectionStart = start;
    app.textarea.selectionEnd = end;
    app.window.insertExternalLink(syntax);
    assert.equal(app.textarea.value, expected);
    assert.equal(app.textarea.selectionStart, expected.indexOf(syntax) + syntax.length);
    assert.equal(app.textarea.inputEvents, 1);
    assert.equal(app.picker.open, false);
    assert.equal(app.textarea.focused, true);
  }
});

test("hostile target data never becomes click handler program text", () => {
  const hostile =
    "');globalThis.executionSentinel++;function insertMediaSyntax(){}//";
  const app = harness(hostile);
  const handler = "insertMediaSyntax('EVENT')";

  vm.runInContext(handler, app.context);

  assert.equal(app.context.executionSentinel, 0);
  assert.equal(app.textarea.value, "![media](rostra-media:EVENT)");
  assert.deepEqual(app.picker.classList.removed, ["-active"]);
  assert.equal(app.picker.open, false);
});

test("omitted targets preserve composer and upload insertion behavior", () => {
  for (const target of [
    "#new-post-content",
    "#inline-reply-content-42",
    "#shoutbox-input",
  ]) {
    const app = harness(target, "before ");

    app.window.insertMediaSyntax("EVENT");

    assert.equal(
      app.textarea.value,
      "before ![media](rostra-media:EVENT)",
      target,
    );
    assert.equal(app.textarea.focused, true, target);
    assert.equal(app.textarea.inputEvents, 1, target);
    assert.equal(app.picker.open, false, target);
    assert.deepEqual(app.picker.classList.removed, ["-active"], target);
  }
});

const enlargeSource = source.match(/function enlargePostImage\(event\) \{[\s\S]*?\n\}/)[0];
const fitSource = source.match(/function fitPostImageClose\(dialog\) \{[\s\S]*?\n\}/)[0];

test("image Close uses actual full-height letterbox space, independent of current mode", () => {
  let side;
  const image = { naturalWidth: 1000, naturalHeight: 1600 };
  const close = { getBoundingClientRect: () => ({ width: 80 }) };
  const dialog = {
    open: true, clientWidth: 1262, clientHeight: 782,
    querySelector: selector => selector === "img" ? image : close,
    classList: { toggle(name, value) { assert.equal(name, "-sideClose"); side = value; } },
  };
  const fit = () => vm.runInNewContext(`${fitSource}; fitPostImageClose(dialog)`, {
    dialog, getComputedStyle: () => ({
      paddingLeft: "8px", paddingRight: "8px", paddingTop: "8px", paddingBottom: "8px", gap: "8px",
    }),
  });
  fit();
  assert.equal(side, true, "wide viewport portrait");
  fit();
  assert.equal(side, true, "no oscillation after removing top row");
  image.naturalWidth = 1600;
  image.naturalHeight = 1000;
  fit();
  assert.equal(side, false, "wide landscape must not lose width to a side column");
  dialog.clientWidth = 357;
  dialog.clientHeight = 649;
  image.naturalWidth = 1000;
  image.naturalHeight = 1600;
  fit();
  assert.equal(side, false, "narrow portrait fallback");
  dialog.clientWidth = 1000;
  dialog.clientHeight = 400;
  fit();
  assert.equal(side, true, "short viewport also has real side space");
  image.naturalHeight = 0;
  fit();
  assert.equal(side, false, "unloaded image keeps safe top row");
  side = undefined;
  dialog.open = false;
  fit();
  assert.equal(side, undefined, "closed dialog is untouched");
});

test("hosted image enlargement preserves native fallback and copies only image data", () => {
  const enlarged = {};
  let focused = 0;
  let opened = 0;
  const link = {
    href: "http://[::1]/media/author/event",
    focus() { focused++; },
    querySelector() { return { alt: 'Untrusted "<text>"' }; },
  };
  const dialog = {
    showModal() {},
    querySelector() { return enlarged; },
    classList: { add(value) { assert.equal(value, "-active"); } },
  };
  const activate = (options = {}, targetLink = link, targetDialog = dialog) => {
    const event = {
      button: 0,
      target: { closest(selector) {
        assert.equal(selector, "a.m-rostraMedia__image");
        return targetLink;
      } },
      preventDefault() { this.prevented = true; },
      ...options,
    };
    vm.runInNewContext(`${enlargeSource}; enlargePostImage(event)`, {
      event,
      document: {
        getElementById() { return targetDialog; },
        querySelector() { return options.modalOpen ? dialog : null; },
      },
      syncRostraDialogs() { opened++; },
    });
    return event;
  };
  for (const options of [
    { button: 1 }, { button: 2 }, { ctrlKey: true }, { metaKey: true },
    { shiftKey: true }, { altKey: true }, { defaultPrevented: true },
  ]) assert.equal(activate(options).prevented, undefined);
  assert.equal(activate({}, null).prevented, undefined, "remote images are not eligible");
  assert.equal(activate({}, link, null).prevented, undefined);
  assert.equal(activate({}, link, { showModal: undefined }).prevented, undefined);
  assert.equal(activate({ modalOpen: true }).prevented, undefined, "avoid stacking preview modals");
  assert.equal(opened, 0);
  assert.equal(activate({ detail: 0 }).prevented, true, "native Enter activation");
  assert.equal(focused, 1);
  assert.equal(opened, 1);
  assert.equal(enlarged.src, link.href);
  assert.equal(enlarged.alt, 'Untrusted "<text>"');
  assert.equal(activate().prevented, true, "delegation also handles newly inserted links");
});
