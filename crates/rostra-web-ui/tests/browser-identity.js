// Run against the built, import-free WASM artifact, not a crypto mock.
import assert from "node:assert/strict";
import { createPrivateKey, createPublicKey, verify, webcrypto } from "node:crypto";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

const wasm = readFileSync(process.env.ROSTRA_BROWSER_IDENTITY_WASM ??
  new URL("../../../target/wasm32-unknown-unknown/release/rostra_browser_identity.wasm", import.meta.url));
const glue = readFileSync(process.env.ROSTRA_BROWSER_IDENTITY_JS ??
  new URL("../assets/browser-identity.js", import.meta.url), "utf8");
const module = await WebAssembly.compile(wasm);
assert.equal(WebAssembly.Module.imports(module).length, 0);
const endpoint = "A".repeat(52);

async function identity() {
  const { exports: runtime } = await WebAssembly.instantiate(module, {});
  function result(length) {
    const result = JSON.parse(new TextDecoder().decode(
      new Uint8Array(runtime.memory.buffer, runtime.identity_output(), length)));
    if (result.error) throw new Error(result.error);
    return result.ok;
  }
  function command(value) {
    const input = new TextEncoder().encode(JSON.stringify(value));
    const ptr = runtime.identity_input(input.length);
    assert.ok(ptr);
    new Uint8Array(runtime.memory.buffer, ptr, input.length).set(input);
    return result(runtime.identity_command());
  }
  command.binary = (event, content, now) => {
    command({ command: "prepare_event", event, now });
    const ptr = runtime.identity_event_input(content.length);
    if (!ptr) throw new Error("Incorrect content length");
    new Uint8Array(runtime.memory.buffer, ptr, content.length).set(content);
    return result(runtime.identity_sign_event());
  };
  command.memoryBytes = () => runtime.memory.buffer.byteLength;
  return command;
}

test("binary WASM signing preserves the full existing 200MiB media boundary", async () => {
  const fixture = JSON.parse(readFileSync(process.env.ROSTRA_BROWSER_MEDIA_VECTOR ??
    new URL("../../rostra-browser-identity/tests/fixtures/media-signature.json", import.meta.url)));
  const command = await identity();
  command({ command: "generate", entropy: Array(32).fill(7) });
  const prefix = Buffer.concat([
    Buffer.from([0xa2, 0x61, 0x6d, 0x78, 24]), Buffer.from("application/octet-stream"),
    Buffer.from([0x61, 0x64, 0x9a]), Buffer.alloc(4),
  ]);
  prefix.writeUInt32BE(fixture.data_len, prefix.length - 4);
  const content = Buffer.alloc(prefix.length + fixture.data_len * 2);
  prefix.copy(content);
  content.fill(Buffer.from([0x18, 0xff]), prefix.length);
  assert.equal(content.length, fixture.event.content_len);
  assert.throws(() => command.binary(fixture.event, new Uint8Array(0), 1_700_000_000), /length/);
  const signed = command.binary(fixture.event, content, 1_700_000_000);
  assert.equal(signed.signature, fixture.signature);
  // Linear-memory extent, not RSS: catch a second encoded-body allocation.
  assert.ok(command.memoryBytes() < content.length + 8 * 1024 * 1024,
    `WASM memory grew to ${command.memoryBytes()} bytes`);
  // One extra decoded byte, without allocating another full fixture.
  content.writeUInt32BE(fixture.data_len + 1, prefix.length - 4);
  content.fill(0, content.length - 2);
  assert.throws(() => command.binary(fixture.event, content, 1_700_000_000), /media intent/);
});

test("WASM preserves raw-entropy Ed25519 identity and restores only authenticated ciphertext", async () => {
  const command = await identity();
  const entropy = Array(32).fill(7); // Public deterministic test vector, not a credential.
  const { id } = command({ command: "generate", entropy });
  const { phrase } = command({ command: "recover" });
  const imported = await identity();
  assert.equal(imported({ command: "import", phrase }).id, id);
  const nonce = "01".repeat(32);
  const origin = "https://example.test";
  const { signature } = command({ command: "authenticate", origin, nonce, endpoint });
  const privateKey = createPrivateKey({
    key: Buffer.concat([Buffer.from("302e020100300506032b657004220420", "hex"), Buffer.from(entropy)]),
    format: "der", type: "pkcs8",
  });
  assert.ok(verify(null, Buffer.from(`rostra-browser-auth-v1\n${origin}\n${id}\n${nonce}\n`),
    createPublicKey(privateKey), Buffer.from(signature, "hex")));
  const key = Array(32).fill(9);
  const generation = "ab".repeat(32);
  const { wrapped } = command({ command: "wrap", key, generation, nonce: Array(24).fill(3) });
  assert.equal(wrapped.ciphertext.length, 48);
  command({ command: "lock" });
  assert.throws(() => command({ command: "recover" }), /locked/);
  const nextPage = await identity();
  nextPage({ command: "unwrap", key, generation, id, wrapped, endpoint });
  assert.ok(nextPage({ command: "recover" }).phrase === phrase);
  wrapped.ciphertext[0] ^= 1;
  assert.throws(() => nextPage({ command: "unwrap", key, generation, id, wrapped, endpoint }), /unwrap/);
  assert.throws(() => nextPage({ command: "recover" }), /locked/);
});

function harness({ phrase, id, moduleFails = false, storageFails = false, restore, storedText, intercept, wasmBytes = wasm }) {
  const requests = [];
  const values = new Map();
  if (restore) values.set("rostra.browser-identity.v1", storedText ?? JSON.stringify(restore));
  let connected;
  const connection = new Promise((resolve) => { connected = resolve; });
  let submit;
  let destination;
  const field = { value: phrase, removeAttribute() { delete this.name; } };
  const trust = { checked: false, addEventListener() {} };
  const formStatus = { textContent: "" };
  let notice;
  const listeners = {};
  const timers = new Map();
  const sockets = [];
  const recovery = { value: "" };
  const form = {
    dataset: {},
    querySelector(selector) {
      return {
        ".o-unlockScreen__mnemonic": field,
        ".o-unlockScreen__id": { value: id },
        "#trust-server": trust,
      }[selector] ?? null;
    },
    addEventListener(name, callback) { if (name === "submit") submit = callback; },
  };
  const document = {
    body: { prepend(node) { notice = node; } },
    querySelector: (selector) => selector === ".o-unlockScreen__form" && !restore ? form :
      selector === "[data-browser-recovery]" ? recovery : null,
    querySelectorAll: () => [],
    getElementById: () => restore ? null : formStatus,
    addEventListener(name, callback) { listeners[name] = callback; },
    createElement() {
      return {
        textContent: "",
        setAttribute(name, value) { this[name] = value; },
        append(text, button) { this.text = text; this.button = button; },
        addEventListener(name, callback) { this[name] = callback; },
      };
    },
  };
  const generation = "ab".repeat(32);
  const key = Array(32).fill(9);
  const fetch = async (path, options) => {
    requests.push({ path, options });
    const overridden = await intercept?.(path, options);
    if (overridden) return overridden;
    if (path.includes(".wasm")) {
      if (moduleFails) throw new Error("module unavailable");
      return { ok: true, arrayBuffer: async () => wasmBytes };
    }
    const result = path.endsWith("/challenge") ?
      { nonce: "01".repeat(32), origin: "https://example.test", endpoint } :
      path.endsWith("/session") ? { id, generation, key: [...key], endpoint } : { id };
    return { ok: true, json: async () => result };
  };
  vm.runInNewContext(glue, {
    document, window: { isSecureContext: true, addEventListener(name, callback) { listeners[name] = callback; } },
    location: { origin: "https://example.test", href: "https://example.test/following", protocol: "https:",
      assign: (url) => { destination = url; }, reload: () => { destination = "reload"; } },
    localStorage: {
      setItem(name, value) { if (storageFails) throw new Error("storage unavailable"); values.set(name, value); },
      getItem: (name) => values.get(name) ?? null,
      removeItem: (name) => values.delete(name),
    },
    MutationObserver: class { observe() {} },
    WebSocket: class {
      constructor() { this.sent = []; sockets.push(this); connected(this); }
      send(value) { this.sent.push(JSON.parse(value)); }
      close() { this.closed = true; }
    },
    TextEncoder, TextDecoder, Uint8Array, ArrayBuffer, WebAssembly, URL, crypto: webcrypto,
    AbortController, DOMException,
    fetch, clearTimeout(id) { timers.delete(id); },
    setTimeout(callback) { const id = Symbol(); timers.set(id, callback); return id; }, console,
  });
  return { requests, values, field, connection, sockets, timers, listeners, recovery,
    get status() {
      if (!restore) return formStatus;
      return notice?.text.textContent ? notice.text : null;
    },
    get retryButton() { return notice && !notice.button.hidden ? notice.button : null; },
    destination: () => destination,
    retry() { const [id, callback] = timers.entries().next().value; timers.delete(id); callback(); },
    submit: () => submit({ preventDefault() {}, stopImmediatePropagation() {} }) };
}

test("restored signing accepts one paired binary frame and rejects malformed framing", async () => {
  const command = await identity();
  const { id } = command({ command: "generate", entropy: Array(32).fill(7) });
  const { wrapped } = command({ command: "wrap", key: Array(32).fill(9),
    generation: "ab".repeat(32), nonce: Array(24).fill(3) });
  const event = {
    author: id, version: 0, flags: 0, kind: 0, timestamp: Math.floor(Date.now() / 1000),
    content_len: 0, content_hash: "A".repeat(52), key_aux: "A".repeat(22),
    parent_prev: null, parent_aux: null,
  };
  const header = JSON.stringify({ number: 1, request: { type: "event", event }, content_len: 0 });
  for (const mode of ["valid", "unexpected", "repeated", "truncated"]) {
    const ui = harness({ id, restore: wrapped });
    const socket = await ui.connection;
    socket.onmessage({ data: '{"ready":true,"version":1}' });
    assert.equal(ui.status, null);
    if (mode !== "unexpected") socket.onmessage({ data: header });
    if (mode === "repeated") socket.onmessage({ data: header });
    else socket.onmessage({ data: new ArrayBuffer(mode === "truncated" ? 1 : 0) });
    if (mode === "valid") {
      assert.equal(socket.sent.length, 1);
      assert.equal(socket.sent[0].number, 1);
      assert.match(socket.sent[0].signature, /^[0-9a-f]{128}$/);
      socket.onmessage({ data: new ArrayBuffer(0) });
      assert.equal(socket.sent.length, 1, "repeated binary cannot sign again");
    } else {
      assert.equal(socket.sent.length, 0);
    }
    assert.equal(socket.closed, true);
  }
});

test("default login sends proof only, stores ciphertext only, and navigates normally", async () => {
  const command = await identity();
  const { id } = command({ command: "generate", entropy: Array(32).fill(7) });
  const { phrase } = command({ command: "recover" });
  const ui = harness({ phrase, id });
  await ui.submit();
  assert.equal(ui.field.name, undefined);
  assert.equal(ui.field.value, "");
  assert.equal(ui.destination(), "https://example.test/");
  assert.deepEqual(ui.requests.map(({ path }) => path), [
    "/assets/browser-identity.wasm?v=dev", "/identity/challenge", "/identity/prove", "/identity/session",
  ]);
  assert.ok(!JSON.stringify(ui.requests).includes(phrase));
  assert.equal(ui.values.size, 1);
  const stored = JSON.parse([...ui.values.values()][0]);
  assert.equal(stored.ciphertext.length, 48);
  assert.equal(stored.key, undefined);
  assert.ok(!JSON.stringify(stored).includes(phrase));
});

test("module or storage failure cannot cause default secret upload", async () => {
  const command = await identity();
  const { id } = command({ command: "generate", entropy: Array(32).fill(7) });
  const { phrase } = command({ command: "recover" });
  for (const failure of [{ moduleFails: true }, { storageFails: true }]) {
    const ui = harness({ phrase, id, ...failure });
    await ui.submit();
    assert.equal(ui.field.name, undefined);
    assert.equal(ui.destination(), undefined);
    assert.equal(ui.values.size, 0);
    assert.ok(ui.requests.every(({ path }) => path.includes(".wasm")));
    assert.ok(!JSON.stringify(ui.requests).includes(phrase));
    assert.match(ui.status.textContent, /No identity secret/);
  }
});

async function wrappedFixture() {
  const command = await identity();
  const { id } = command({ command: "generate", entropy: Array(32).fill(7) });
  const { wrapped } = command({ command: "wrap", key: Array(32).fill(9),
    generation: "ab".repeat(32), nonce: Array(24).fill(3) });
  return { id, restore: wrapped };
}

async function settle() {
  for (let count = 0; count < 15; count++) await new Promise(setImmediate);
}

test("stale restore cannot undo logout, storage replacement or pagehide at either await", async () => {
  for (const phase of ["/identity/session", ".wasm"]) {
    for (const action of ["logout", "storage", "pagehide"]) {
      let release;
      let entered;
      const waiting = new Promise((resolve) => { entered = resolve; });
      const held = new Promise((resolve) => { release = resolve; });
      const ui = harness({ ...await wrappedFixture(), intercept: async (path) => {
        if (path.includes(phase)) { entered(); await held; }
      } });
      await waiting;
      if (action === "logout") ui.listeners.submit({ target: { action: "/unlock/logout" } });
      else if (action === "storage") {
        ui.values.set("rostra.browser-identity.v1", JSON.stringify({ generation: "new" }));
        ui.listeners.storage({ key: "rostra.browser-identity.v1" });
      } else ui.listeners.pagehide();
      release();
      await settle();
      assert.equal(ui.sockets.length, 0);
      assert.equal(ui.recovery.value, "");
      assert.equal(ui.timers.size, 0);
      if (action === "logout") assert.equal(ui.values.size, 0);
      if (action === "storage") assert.equal(JSON.parse([...ui.values.values()][0]).generation, "new");
    }
  }
});

test("transient session and module failures retry without reload or losing ciphertext", async () => {
  for (const phase of ["/identity/session", ".wasm"]) {
    let fails = true;
    const ui = harness({ ...await wrappedFixture(), intercept: (path) => {
      if (path.includes(phase) && fails) { fails = false; throw new TypeError("offline"); }
    } });
    await settle();
    assert.equal(ui.values.size, 1);
    assert.equal(ui.timers.size, 1);
    assert.equal(ui.status, null);
    ui.retry();
    const socket = await ui.connection;
    socket.onmessage({ data: '{"ready":true,"version":1}' });
    assert.equal(ui.status, null);
    // A later reconnect with a loaded runtime must also retry transient failure.
    fails = true;
    socket.onclose({ code: 1006 });
    ui.retry();
    await settle();
    if (phase === "/identity/session") assert.equal(ui.timers.size, 1);
  }
});

test("a sustained disconnect offers a manual retry while automatic reconnect is pending", async () => {
  let offline = false;
  const ui = harness({ ...await wrappedFixture(), intercept: (path) => {
    if (offline && path === "/identity/session") throw new TypeError("NetworkError when attempting to fetch resource");
  } });
  const socket = await ui.connection;
  socket.onmessage({ data: '{"ready":true,"version":1}' });
  offline = true;
  socket.onclose({ code: 1006 });
  ui.retry();
  await settle();
  assert.equal(ui.status, null);
  ui.retry();
  await settle();
  assert.match(ui.status.textContent, /reconnecting/i);
  assert.doesNotMatch(ui.status.textContent, /NetworkError/);
  assert.equal(ui.retryButton.textContent, "Retry");
  assert.equal(ui.timers.size, 1);

  offline = false;
  ui.retryButton.click();
  await settle();
  assert.equal(ui.timers.size, 0);
  assert.equal(ui.sockets.length, 2);
  assert.ok(ui.status, "the notice remains until signing is ready");
  ui.sockets[1].onmessage({ data: '{"ready":true,"version":1}' });
  assert.equal(ui.status, null);
  assert.equal(ui.retryButton, null);
  assert.equal(ui.values.size, 1);
});

test("capacity does not reconnect until explicit retry, and BFCache reloads cookie state", async () => {
  const ui = harness(await wrappedFixture());
  const socket = await ui.connection;
  socket.onclose({ code: 4008 });
  assert.equal(ui.timers.size, 0);
  assert.match(ui.status.textContent, /Other tabs/);
  ui.retryButton.click();
  await settle();
  assert.equal(ui.sockets.length, 2);
  ui.listeners.pagehide();
  ui.listeners.pageshow({ persisted: true });
  assert.equal(ui.destination(), "reload");
});

test("concurrent login submits are serialized and late login cannot persist after pagehide", async () => {
  const command = await identity();
  const { id } = command({ command: "generate", entropy: Array(32).fill(7) });
  const { phrase } = command({ command: "recover" });
  let release;
  let entered;
  const waiting = new Promise((resolve) => { entered = resolve; });
  const held = new Promise((resolve) => { release = resolve; });
  const ui = harness({ id, phrase, intercept: async (path) => {
    if (path === "/identity/prove") { entered(); await held; }
  } });
  const first = ui.submit();
  await waiting;
  await ui.submit();
  assert.equal(ui.requests.filter(({ path }) => path === "/identity/challenge").length, 1);
  ui.listeners.pagehide();
  release();
  await first;
  assert.equal(ui.values.size, 0);
  assert.equal(ui.destination(), undefined);
  assert.equal(ui.requests.filter(({ path }) => path === "/identity/session").length, 0);
});

test("expiry forgets only the captured generation; protocol errors stop automatic retries", async () => {
  let release;
  let entered;
  const waiting = new Promise((resolve) => { entered = resolve; });
  const held = new Promise((resolve) => { release = resolve; });
  const ui = harness({ ...await wrappedFixture(), intercept: async (path) => {
    if (path === "/identity/session") {
      entered(); await held;
      return { ok: false, status: 403 };
    }
  } });
  await waiting;
  ui.values.set("rostra.browser-identity.v1", JSON.stringify({ generation: "replacement" }));
  release();
  await settle();
  assert.equal(JSON.parse([...ui.values.values()][0]).generation, "replacement");
  assert.equal(ui.timers.size, 0);
  const skew = harness(await wrappedFixture());
  const socket = await skew.connection;
  socket.onmessage({ data: '{"ready":true,"version":999}' });
  assert.equal(skew.timers.size, 0);
  assert.equal(socket.closed, true);
  assert.match(skew.status.textContent, /version mismatch/);
});

test("missing, invalid and incompatible modules provide terminal diagnostics and explicit recovery", async () => {
  for (const mode of ["missing", "invalid", "version"]) {
    let broken = true;
    const ui = harness({ ...await wrappedFixture(), intercept: (path) => {
      if (!path.includes(".wasm") || !broken) return;
      if (mode === "missing") return { ok: false, status: 404 };
      return { ok: true, arrayBuffer: async () => mode === "invalid" ? new Uint8Array(0) :
        new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0]) };
    } });
    await settle();
    assert.equal(ui.sockets.length, 0);
    assert.equal(ui.timers.size, 0);
    assert.match(ui.status.textContent, /missing|invalid|version mismatch/);
    assert.equal(ui.values.size, 1);
    broken = false;
    ui.retryButton.click();
    const socket = await ui.connection;
    socket.onmessage({ data: '{"ready":true,"version":1}' });
    assert.equal(ui.status, null);
  }
});

test("null or malformed stored ciphertext is terminal rather than a reconnect loop", async () => {
  for (const storedText of ["null", "{"]) {
    const ui = harness({ ...await wrappedFixture(), storedText });
    await settle();
    assert.equal(ui.sockets.length, 0);
    assert.equal(ui.timers.size, 0);
    assert.equal(ui.requests.length, 0);
    assert.match(ui.status.textContent, /Import your recovery phrase/);
  }
});
