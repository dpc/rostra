// First-party storage/network glue. Identity derivation, wrapping, and signing
// stay in the import-free Rust/WASM module. No credential-upload fallback.
(() => {
  "use strict";
  const storageKey = "rostra.browser-identity.v1";
  const encoder = new TextEncoder();
  const decoder = new TextDecoder();
  let runtime;
  let loading;
  let socket;
  let generation;
  let ready = false;
  let stopped = false;
  let retry;
  let epoch = 0;
  let controller;
  let loggingIn = false;
  let failures = 0;
  const protocol = 1;
  const assetVersion = new URL(document.currentScript?.src || location.href).searchParams.get("v") || "dev";
  let connectionNotice;

  function status(message, canRetry = false) {
    if (connectionNotice) {
      const { text, button } = connectionNotice;
      if (text.textContent !== message) text.textContent = message;
      button.hidden = !canRetry;
    } else {
      document.getElementById("identity-status").textContent = message;
    }
  }

  function createConnectionNotice() {
    const notice = document.createElement("div");
    notice.className = "m-signingNotice";
    const text = document.createElement("span");
    text.className = "m-signingNotice__message";
    text.setAttribute("role", "status");
    const button = document.createElement("button");
    button.className = "m-signingNotice__retry";
    button.type = "button";
    button.textContent = "Retry";
    button.setAttribute("aria-label", "Retry signing connection");
    button.hidden = true;
    button.addEventListener("click", () => { failures = 0; restore(); });
    notice.append(text, button);
    document.body.prepend(notice);
    if (typeof ResizeObserver === "function") {
      new ResizeObserver(() => {
        document.body.style.setProperty("--signing-notice-height", `${notice.offsetHeight}px`);
      }).observe(notice, { box: "border-box" });
    }
    return { text, button };
  }

  function terminal(message) {
    return Object.assign(new Error(message), { terminal: true });
  }

  function check(operation) {
    if (operation !== epoch || stopped) throw new DOMException("Stale identity operation", "AbortError");
  }

  function begin() {
    lock();
    stopped = false;
    controller = new AbortController();
    return epoch;
  }

  async function load(operation) {
    if (!loading) loading = (async () => {
      if (!window.isSecureContext) throw terminal("Browser signing requires HTTPS or loopback access.");
      const response = await fetch(`/assets/browser-identity.wasm?v=${encodeURIComponent(assetVersion)}`, { credentials: "same-origin", cache: "no-cache" });
      if (!response.ok) {
        if (response.status === 404) throw terminal("Browser signing module is missing. Build it with just build-browser-identity and restart the web UI.");
        if (response.status < 500 && response.status !== 429) throw terminal("Browser signing module access was refused. Check the server configuration.");
        throw new Error("Browser signing module is temporarily unavailable.");
      }
      const bytes = await response.arrayBuffer();
      let module;
      try { module = await WebAssembly.compile(bytes); }
      catch { throw terminal("Browser signing module is invalid. Rebuild the web UI and retry."); }
      if (WebAssembly.Module.imports(module).length) throw terminal("Unexpected signing module imports. Rebuild the web UI.");
      const exports = (await WebAssembly.instantiate(module, {})).exports;
      if (exports.identity_version?.() !== protocol) throw terminal("Browser signing module version mismatch. Rebuild the web UI and reload this page.");
      return exports;
    })();
    try {
      const exports = await loading;
      check(operation);
      runtime = exports;
    } catch (error) {
      // A failed fetch/compile must not poison every later attempt.
      loading = undefined;
      throw error;
    }
  }

  function command(value) {
    const input = encoder.encode(JSON.stringify(value));
    const pointer = runtime.identity_input(input.length);
    if (!pointer) throw new Error("Signing request is too large.");
    new Uint8Array(runtime.memory.buffer, pointer, input.length).set(input);
    input.fill(0);
    return result(runtime.identity_command());
  }

  function result(length) {
    const bytes = new Uint8Array(runtime.memory.buffer, runtime.identity_output(), length);
    const result = JSON.parse(decoder.decode(bytes));
    bytes.fill(0);
    if (result.error) throw new Error(result.error);
    return result.ok;
  }

  function random(length) {
    return Array.from(crypto.getRandomValues(new Uint8Array(length)));
  }

  async function post(path, body, operation) {
    check(operation);
    const response = await fetch(path, {
      method: "POST", credentials: "same-origin", cache: "no-store",
      headers: { "Content-Type": "application/json" },
      body: body === undefined ? undefined : JSON.stringify(body),
      signal: controller.signal,
    });
    check(operation);
    if (!response.ok) {
      const error = new Error("Browser session unavailable. Import your recovery phrase to sign in again.");
      error.expired = response.status === 403;
      error.terminal = response.status < 500 && response.status !== 429;
      throw error;
    }
    const value = await response.json();
    if (operation !== epoch || stopped) value.key?.fill(0);
    check(operation);
    return value;
  }

  function lock() {
    epoch++;
    controller?.abort();
    stopped = true;
    ready = false;
    clearTimeout(retry);
    if (socket) { socket.onclose = null; socket.close(); socket = null; }
    if (runtime) command({ command: "lock" });
    const recovery = document.querySelector("[data-browser-recovery]");
    if (recovery) recovery.value = "";
  }

  // Never delete a new account's ciphertext from an old document.
  function forget(expectedGeneration) {
    try {
      const stored = JSON.parse(localStorage.getItem(storageKey));
      if (stored && (!expectedGeneration || stored.generation === expectedGeneration)) {
        localStorage.removeItem(storageKey);
      }
    } catch { /* Unavailable storage already fails restoration closed. */ }
  }

  function recovery() {
    const field = document.querySelector("[data-browser-recovery]");
    if (field && ready) field.value = command({ command: "recover" }).phrase;
  }

  function connect(operation) {
    check(operation);
    const url = new URL("/identity/socket", location.href);
    url.protocol = location.protocol === "https:" ? "wss:" : "ws:";
    url.searchParams.set("v", protocol);
    const connection = new WebSocket(url);
    socket = connection;
    connection.binaryType = "arraybuffer";
    let pending;
    let lastNumber = 0;
    connection.onmessage = (event) => {
      if (operation !== epoch || stopped || socket !== connection) return;
      try {
        if (typeof event.data !== "string") {
          if (!pending || !(event.data instanceof ArrayBuffer) ||
              event.data.byteLength !== pending.content_len) throw new Error("Unexpected event content.");
          command({ command: "prepare_event", event: pending.request.event, now: pending.now });
          const pointer = runtime.identity_event_input(event.data.byteLength);
          if (!pointer) throw new Error("Invalid event content size.");
          new Uint8Array(runtime.memory.buffer, pointer, event.data.byteLength).set(new Uint8Array(event.data));
          const signed = result(runtime.identity_sign_event());
          connection.send(JSON.stringify({ number: pending.number, signature: signed.signature }));
          pending = undefined;
          return;
        }
        if (pending) throw new Error("Event content frame is missing.");
        const message = JSON.parse(event.data);
        if (message.ready === true) {
          if (message.version !== protocol) throw terminal("Signing protocol version mismatch. Reload this page.");
          if (ready) throw new Error("Repeated signing handshake.");
          ready = true;
          failures = 0;
          status("");
          recovery();
          return;
        }
        if (!ready || !Number.isSafeInteger(message.number) || message.number <= lastNumber) throw new Error("Invalid signing request.");
        lastNumber = message.number;
        const now = Math.floor(Date.now() / 1000);
        if (message.request?.type === "event") {
          if (!Number.isSafeInteger(message.content_len) || message.content_len < 0 ||
              message.content_len > 400 * 1024 * 1024 + 1024 ||
              message.request.event.content_len !== message.content_len) throw new Error("Invalid event content size.");
          pending = { ...message, now };
          return;
        }
        const signed = command({ command: "sign", request: message.request, now });
        connection.send(JSON.stringify({ number: message.number, signature: signed.signature }));
      } catch (error) {
        // Reject rather than returning a signature for an unsupported proposal.
        lock();
        status(error.terminal ? error.message : "A signing request was rejected. Sign in again or retry the connection.", true);
      }
    };
    connection.onclose = (event) => {
      if (operation !== epoch || socket !== connection) return;
      ready = false;
      lock();
      if (event.code === 4008) {
        status("Other tabs provide signing for this session. Close one before retrying this tab's signing connection.", true);
      } else if (event.code === 4009) {
        status("Browser signing protocol changed. Reload this page.");
      } else {
        schedule();
      }
    };
  }

  function schedule() {
    if (failures >= 2) status("Signing is offline. Reconnecting…", true);
    const delay = Math.min(30000, 1500 * 2 ** Math.min(failures++, 5));
    retry = setTimeout(restore, delay + Math.random() * delay / 4);
  }

  async function restore() {
    if (loggingIn) return;
    const operation = begin();
    let expectedGeneration;
    let validating = false;
    let readingStorage = true;
    try {
      const text = localStorage.getItem(storageKey);
      if (!text) return;
      const wrapped = JSON.parse(text);
      expectedGeneration = wrapped.generation;
      generation = wrapped.generation;
      readingStorage = false;
      const session = await post("/identity/session", undefined, operation);
      try {
        await load(operation);
        check(operation);
        validating = true;
        command({ command: "unwrap", ...session, wrapped });
      } finally { session.key.fill(0); }
      check(operation);
      connect(operation);
    } catch (error) {
      if (operation !== epoch || error.name === "AbortError") return;
      lock();
      // A transient network failure is not evidence of expiry.
      if (error.expired && typeof expectedGeneration === "string") forget(expectedGeneration);
      if (error.terminal || error.expired || readingStorage || validating) {
        status(`${error.message} Import your recovery phrase to sign in again. No identity secret has been sent to the server.`, true);
      } else schedule();
    }
  }

  const form = document.querySelector(".o-unlockScreen__form");
  if (form) {
    const phrase = form.querySelector(".o-unlockScreen__mnemonic");
    const id = form.querySelector(".o-unlockScreen__id");
    const trust = form.querySelector("#trust-server");
    const trusted = () => form.dataset.serverTrusted === "true" || trust?.checked === true;
    const updateTrust = () => {
      if (trusted()) phrase.name = "password";
      else phrase.removeAttribute("name");
    };
    updateTrust();
    trust?.addEventListener("change", updateTrust);
    form.querySelector(".o-unlockScreen__generateButton")?.addEventListener("click", async () => {
      if (loggingIn) return;
      const operation = begin();
      try {
        await load(operation);
        check(operation);
        id.value = command({ command: "generate", entropy: random(32) }).id;
        phrase.value = command({ command: "recover" }).phrase;
        status("Save the recovery phrase in your password manager before signing in.");
      } catch (error) { if (operation === epoch) status(error.message); }
    });
    form.addEventListener("submit", async (event) => {
      if (loggingIn) {
        event.preventDefault();
        event.stopImmediatePropagation();
        return;
      }
      updateTrust();
      if (trusted() || !phrase.value.trim()) {
        lock();
        forget();
        return; // Explicit server-trusted or ordinary read-only HTTP login.
      }
      event.preventDefault();
      event.stopImmediatePropagation();
      loggingIn = true;
      const operation = begin();
      try {
        await load(operation);
        check(operation);
        const imported = command({ command: "import", phrase: phrase.value.trim() });
        if (id.value.trim() && id.value.trim() !== imported.id) throw new Error("Identity does not match the recovery phrase.");
        // Check storage before authenticating, without ever writing plaintext.
        const probe = `${storageKey}.probe`;
        localStorage.setItem(probe, "1");
        localStorage.removeItem(probe);
        const challenge = await post("/identity/challenge", { id: imported.id }, operation);
        const proof = command({ command: "authenticate", ...challenge });
        await post("/identity/prove", proof, operation);
        const session = await post("/identity/session", undefined, operation);
        try {
          if (session.id !== imported.id) throw new Error("The signed-in account changed. Sign in again.");
          const wrapped = command({ command: "wrap", key: session.key, generation: session.generation, nonce: random(24) }).wrapped;
          check(operation);
          localStorage.setItem(storageKey, JSON.stringify(wrapped));
        } finally { session.key.fill(0); }
        phrase.value = "";
        lock();
        const target = new URL(form.querySelector("[name=redirect]")?.value || "/", location.origin);
        location.assign(target.origin === location.origin ? target.href : "/");
      } catch (error) {
        if (operation !== epoch || error.name === "AbortError") return;
        lock();
        status(`${error.message} No identity secret has been sent to the server.`);
      } finally { loggingIn = false; }
    }, true);
  } else {
    connectionNotice = createConnectionNotice();
    restore();
  }

  document.addEventListener("submit", (event) => {
    if (new URL(event.target.action, location.href).pathname === "/unlock/logout") {
      lock();
      forget(generation);
    }
  }, true);
  window.addEventListener("storage", (event) => {
    if (event.key === storageKey || event.key === null) {
      lock();
      // The cookie is shared too; render the new session instead of signing
      // from an old account's page.
      if (!form) location.reload();
    }
  });
  window.addEventListener("pagehide", lock);
  window.addEventListener("pageshow", (event) => {
    // Re-render the cookie's current account rather than restore into stale HTML.
    if (event.persisted) location.reload();
  });
  // Settings fragments may arrive through Alpine AJAX after signing is ready.
  new MutationObserver(recovery).observe(document.body, { childList: true, subtree: true });
})();
