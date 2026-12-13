// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

// Loads rustora in the browser: the WebAssembly module, the engine data bundle, and the support directory from the
// origin private file system (OPFS), which keeps the settings, the downloaded content, the maps and the replays.

const SUPPORT = "/support/";
// The module, imported once the audio contexts are watched, since its bindings keep the constructor they find.
let wasm = null;
// The servers with an asset proxy (`host:port`) that download the game content for the page, tried in order. The
// `assets` parameters of the page address go first.
const ASSET_SERVERS = ["91.99.233.204:443"];
const ASSET_STATUS = ["ok", "denied", "busy", "the upstream server failed", "not found"];
const status = document.getElementById("status");
const statusText = document.getElementById("text");
const bar = document.getElementById("bar");

function megabytes(bytes) {
  return (bytes / 1048576).toFixed(1) + " MB";
}

// Shows `text` with the progress `done` of `total`; without a total the bar shows that something runs.
function showProgress(text, done, total) {
  statusText.textContent = total ? text + ": " + megabytes(done) + " of " + megabytes(total) : text + ": " + megabytes(done);
  bar.classList.toggle("unknown", !total);
  bar.firstElementChild.style.width = total ? Math.min(100, (100 * done) / total) + "%" : "";
}

// Downloads `url` with progress. A compressed response announces the compressed length, which the decompressed bytes
// exceed, so its progress has no total.
async function download(url, text) {
  const response = await fetch(url);
  if (!response.ok) {
    throw new Error(url + ": status " + response.status);
  }
  const length = Number(response.headers.get("content-length")) || 0;
  const total = response.headers.get("content-encoding") ? 0 : length;
  const reader = response.body.getReader();
  const parts = [];
  let received = 0;
  showProgress(text, 0, total);
  for (;;) {
    const { value, done } = await reader.read();
    if (done) {
      break;
    }
    parts.push(value);
    received += value.length;
    showProgress(text, received, total);
  }
  const bytes = new Uint8Array(received);
  let offset = 0;
  for (const part of parts) {
    bytes.set(part, offset);
    offset += part.length;
  }
  return bytes;
}

async function opfsRoot() {
  try {
    return await navigator.storage.getDirectory();
  } catch (e) {
    console.warn("No browser storage, files stay until the page closes:", e);
    return null;
  }
}

// The files below `dir` as [path, file] with the path below `prefix`.
async function storedFiles(dir, prefix, files) {
  for await (const [name, handle] of dir.entries()) {
    if (handle.kind === "directory") {
      await storedFiles(handle, prefix + name + "/", files);
    } else {
      files.push([prefix + name, await handle.getFile()]);
    }
  }
  return files;
}

async function loadStoredFiles(root) {
  const files = await storedFiles(root, SUPPORT, []);
  const total = files.reduce((sum, [, file]) => sum + file.size, 0);
  let done = 0;
  for (const [path, file] of files) {
    showProgress("Loading the stored files", done, total);
    wasm.add_file(path, new Uint8Array(await file.arrayBuffer()));
    done += file.size;
  }
}

async function fileHandle(root, path, create) {
  const parts = path.split("/").filter((p) => p.length > 0);
  let dir = root;
  for (const part of parts.slice(0, -1)) {
    dir = await dir.getDirectoryHandle(part, { create });
  }
  return [dir, parts[parts.length - 1]];
}

// The writes of one file run in order; the last state wins.
function persister(root) {
  let queue = Promise.resolve();
  return (path, data) => {
    if (!root || !path.startsWith(SUPPORT)) {
      return;
    }
    const relative = path.slice(SUPPORT.length);
    queue = queue
      .then(async () => {
        const [dir, name] = await fileHandle(root, relative, data !== undefined);
        if (data === undefined) {
          await dir.removeEntry(name);
          return;
        }
        const writable = await (await dir.getFileHandle(name, { create: true })).createWritable();
        await writable.write(data);
        await writable.close();
      })
      .catch((e) => console.warn("Cannot store", path, e));
  };
}

function assetServers() {
  return [...new URLSearchParams(location.search).getAll("assets"), ...ASSET_SERVERS];
}

// Reads the response of an asset download: status (u8), length (u64, little endian) and for status 0 the file.
async function readAsset(readable, progress) {
  const reader = readable.getReader();
  const head = new Uint8Array(9);
  let headFilled = 0;
  let file = null;
  let filled = 0;
  for (;;) {
    const { value, done } = await reader.read();
    if (done) {
      break;
    }
    let chunk = value;
    if (headFilled < head.length) {
      const take = Math.min(head.length - headFilled, chunk.length);
      head.set(chunk.subarray(0, take), headFilled);
      headFilled += take;
      chunk = chunk.subarray(take);
      if (headFilled < head.length) {
        continue;
      }
      if (head[0] !== 0) {
        throw new Error(ASSET_STATUS[head[0]] || "status " + head[0]);
      }
      file = new Uint8Array(Number(new DataView(head.buffer).getBigUint64(1, true)));
    }
    if (filled + chunk.length > file.length) {
      throw new Error("the server sent more than announced");
    }
    file.set(chunk, filled);
    filled += chunk.length;
    progress(filled, file.length);
  }
  if (file === null || filled < file.length) {
    throw new Error("the download broke off");
  }
  return file;
}

async function fetchAssetFrom(server, url, progress) {
  const transport = new WebTransport("https://" + server + "/assets");
  await transport.ready;
  try {
    const stream = await transport.createBidirectionalStream();
    const writer = stream.writable.getWriter();
    await writer.write(new TextEncoder().encode(url));
    await writer.close();
    return await readAsset(stream.readable, progress);
  } finally {
    transport.close();
  }
}

// Downloads a file through the asset session of the given server, or else of the first asset server that delivers
// it: the whitelisted files of the content installer, and maps.
async function fetchAsset(url, progress, only) {
  const failures = [];
  for (const server of only ? [only] : assetServers()) {
    try {
      return await fetchAssetFrom(server, url, progress);
    } catch (e) {
      console.warn("Asset download from", server, "failed:", e);
      failures.push(server + ": " + e.message);
    }
  }
  throw failures.length > 0 ? failures.join("; ") : "no asset server is configured";
}

function hexBytes(hex) {
  return new Uint8Array(hex.match(/../g).map((h) => parseInt(h, 16)));
}

// The WebTransport sessions of the game. Each session has one bidirectional stream; the events go to the
// callback of the module as (0, bytes of the stream), (1, datagram) and (2, reason of the end).
const transport = {
  sessions: new Map(),
  nextId: 1,

  open(url, certificateHash, onEvent) {
    const id = this.nextId++;
    const options = certificateHash
      ? { serverCertificateHashes: [{ algorithm: "sha-256", value: hexBytes(certificateHash) }] }
      : {};
    const session = { transport: null, writing: Promise.resolve(), writer: null, datagrams: null, ended: false };
    this.sessions.set(id, session);
    const end = (reason) => {
      if (!session.ended) {
        session.ended = true;
        this.sessions.delete(id);
        onEvent(2, String(reason));
      }
    };
    const read = async (readable, kind) => {
      const reader = readable.getReader();
      for (;;) {
        const { value, done } = await reader.read();
        if (done) {
          return;
        }
        onEvent(kind, value);
      }
    };
    session.writing = (async () => {
      const wt = new WebTransport(url, options);
      session.transport = wt;
      wt.closed.then(() => end("closed"), (e) => end(e));
      await wt.ready;
      session.datagrams = wt.datagrams.writable.getWriter();
      const stream = await wt.createBidirectionalStream();
      session.writer = stream.writable.getWriter();
      read(stream.readable, 0).then(() => end("the server closed the stream"), (e) => end(e));
      read(wt.datagrams.readable, 1).catch(() => {});
    })().catch((e) => {
      end(e);
      throw e;
    });
    return id;
  },

  send(id, data) {
    const session = this.sessions.get(id);
    if (session) {
      const bytes = data.slice();
      session.writing = session.writing.then(() => session.writer.write(bytes)).catch(() => {});
    }
  },

  sendDatagram(id, data) {
    const session = this.sessions.get(id);
    if (!session || !session.datagrams) {
      return false;
    }
    session.datagrams.write(data.slice()).catch(() => {});
    return true;
  },

  maxDatagramSize(id) {
    const session = this.sessions.get(id);
    return session && session.transport && session.datagrams ? session.transport.datagrams.maxDatagramSize : 0;
  },

  close(id) {
    const session = this.sessions.get(id);
    if (session && session.transport) {
      session.transport.close();
    }
  },
};

// The HTTP requests of the client: the server list, maps and player profiles. Resolves to the body of a response
// with status 200; rejects with a text.
async function rustoraFetch(url) {
  let response;
  try {
    response = await fetch(url);
  } catch (e) {
    throw String(e);
  }
  if (response.status !== 200) {
    throw "status " + response.status;
  }
  return new Uint8Array(await response.arrayBuffer());
}

// Browsers start an audio context suspended until the user interacts with the page; the first click or key press
// resumes the contexts of the game.
function resumeAudioOnInput() {
  const contexts = [];
  const Original = globalThis.AudioContext;
  if (!Original) {
    return;
  }
  globalThis.AudioContext = class extends Original {
    constructor(...args) {
      super(...args);
      contexts.push(this);
    }
  };
  const resume = () => {
    for (const context of contexts) {
      context.resume().catch(() => {});
    }
  };
  for (const event of ["pointerdown", "keydown"]) {
    window.addEventListener(event, resume, { capture: true });
  }
}

// The audio thread side of the game audio: plays the queued chunks of interleaved stereo samples, and silence when
// the queue runs dry, and reports the played frames back.
const AUDIO_WORKLET = `
class RustoraOutput extends AudioWorkletProcessor {
  constructor() {
    super();
    this.chunks = [];
    this.offset = 0;
    this.port.onmessage = (event) => this.chunks.push(event.data);
  }
  process(inputs, outputs) {
    const out = outputs[0];
    const frames = out[0].length;
    let played = 0;
    while (played < frames && this.chunks.length > 0) {
      const chunk = this.chunks[0];
      for (let c = 0; c < out.length; c++) {
        out[c][played] = chunk[2 * this.offset + Math.min(c, 1)];
      }
      played++;
      this.offset++;
      if (2 * this.offset >= chunk.length) {
        this.chunks.shift();
        this.offset = 0;
      }
    }
    if (played > 0) {
      this.port.postMessage(played);
    }
    return true;
  }
}
registerProcessor("rustora-output", RustoraOutput);
`;

// The audio output of the game: the main thread mixes ahead into the queue of an AudioWorklet, 0.2 s while the page
// is visible and 1.5 s while it is hidden, when browsers slow down its timers. A main thread that is busy for less
// than that leaves the sound intact. Without AudioWorklet the game uses its own WebAudio output.
async function startAudio() {
  if (!globalThis.AudioContext || !globalThis.AudioWorkletNode) {
    return;
  }
  try {
    const context = new AudioContext();
    const url = URL.createObjectURL(new Blob([AUDIO_WORKLET], { type: "text/javascript" }));
    await context.audioWorklet.addModule(url);
    const node = new AudioWorkletNode(context, "rustora-output", { numberOfInputs: 0, outputChannelCount: [2] });
    node.connect(context.destination);
    let queued = 0;
    node.port.onmessage = (event) => {
      queued = Math.max(0, queued - event.data);
    };
    const chunk = 1024;
    const pump = () => {
      if (context.state !== "running") {
        return;
      }
      const ahead = document.hidden ? 1.5 : 0.2;
      while (queued < context.sampleRate * ahead) {
        const samples = new Float32Array(2 * chunk);
        wasm.mix_audio(samples, 2);
        node.port.postMessage(samples, [samples.buffer]);
        queued += chunk;
      }
    };
    setInterval(pump, 20);
    wasm.set_audio_output(context.sampleRate);
  } catch (e) {
    console.warn("No AudioWorklet output, using WebAudio buffers: " + e);
  }
}

// Whether the page itself is leaving fullscreen, not the browser on Esc.
let leavingFullscreen = false;

// Whether a switch between fullscreen and a window is still in progress.
let fullscreenSwitching = false;

// Switches the page between fullscreen and a window. In fullscreen, browsers with the Keyboard Lock API (Chrome)
// hand Esc to the game; holding Esc leaves fullscreen there. A toggle during a switch is ignored, since overlapping
// switches can stall the browser and the desktop compositor.
function toggleFullscreen() {
  if (fullscreenSwitching) {
    return;
  }
  fullscreenSwitching = true;
  const switched = () => {
    fullscreenSwitching = false;
  };
  if (document.fullscreenElement) {
    leavingFullscreen = true;
    document.exitFullscreen().then(switched, (e) => {
      leavingFullscreen = false;
      switched();
      console.warn("No window: " + e);
    });
  } else {
    document.documentElement
      .requestFullscreen()
      .then(() => {
        switched();
        return navigator.keyboard && navigator.keyboard.lock(["Escape"]);
      })
      .catch((e) => {
        switched();
        console.warn("No fullscreen: " + e);
      });
  }
}

// Sends a key press and release to the game canvas, as if typed.
function sendKey(key, code, modifiers) {
  const canvas = document.querySelector("canvas");
  if (!canvas) {
    return;
  }
  for (const type of ["keydown", "keyup"]) {
    canvas.dispatchEvent(new KeyboardEvent(type, { key, code, bubbles: true, cancelable: true, ...modifiers }));
  }
}

// Browsers without the Keyboard Lock API (Firefox) take Esc to leave fullscreen and keep it from the page. When the
// page leaves fullscreen without asking for it, the game gets the Esc.
function passEscapeOnFullscreenExit() {
  document.addEventListener("fullscreenchange", () => {
    if (document.fullscreenElement) {
      return;
    }
    const asked = leavingFullscreen;
    leavingFullscreen = false;
    if (!asked && !(navigator.keyboard && navigator.keyboard.lock)) {
      sendKey("Escape", "Escape", {});
    }
  });
}

// The clipboard of the game: the text of the last paste into the page, or the last text the game copied, which also
// goes to the system clipboard where the browser allows.
const rustoraClipboard = {
  text: "",
  get() {
    return this.text;
  },
  set(text) {
    this.text = text;
    if (navigator.clipboard) {
      navigator.clipboard.writeText(text).catch(() => {});
    }
  },
};

// Ctrl+V (Cmd+V) reaches the game through the paste event of the browser: the key press is kept from the game, whose
// canvas would prevent the paste, and the pasted text goes to the game clipboard before the game gets the key press.
function handlePaste() {
  window.addEventListener(
    "paste",
    (event) => {
      event.preventDefault();
      rustoraClipboard.text = event.clipboardData ? event.clipboardData.getData("text/plain") : "";
      sendKey("v", "KeyV", { ctrlKey: true });
    },
    { capture: true },
  );
}

// Keeps the keys of the page and the browser from the game, which takes all key events of its canvas and prevents
// their default actions: Alt+Enter toggles fullscreen, Ctrl+L (Cmd+L) focuses the address bar as usual, and Ctrl+V
// (Cmd+V) pastes, see handlePaste. The key releases of these keys stay from the game too.
function handlePageKeys() {
  const held = new Set();
  const pageKey = (event) => {
    const key = event.key.toLowerCase();
    const command = event.ctrlKey || event.metaKey;
    if (event.altKey && !command && key === "enter") {
      return "fullscreen";
    }
    if (command && !event.altKey && !event.shiftKey && key === "l") {
      return "browser";
    }
    if (command && !event.altKey && key === "v") {
      return "paste";
    }
    return null;
  };
  window.addEventListener(
    "keydown",
    (event) => {
      const action = event.isTrusted ? pageKey(event) : null;
      if (!action) {
        return;
      }
      held.add(event.code);
      event.stopPropagation();
      if (action === "fullscreen") {
        event.preventDefault();
        if (!event.repeat) {
          toggleFullscreen();
        }
      }
    },
    { capture: true },
  );
  window.addEventListener(
    "keyup",
    (event) => {
      if (event.isTrusted && held.delete(event.code)) {
        event.stopPropagation();
      }
    },
    { capture: true },
  );
}

// Writes uncaught errors and rejections to the console, which Firefox can copy to its standard output. A JavaScript
// exception that passes through the game code leaves it in a broken state, and later errors only show the follow-up.
function logUncaughtErrors() {
  window.addEventListener("error", (e) => {
    const where = e.filename ? " at " + e.filename + ":" + e.lineno + ":" + e.colno : "";
    console.error("Uncaught error: " + e.message + where + (e.error && e.error.stack ? "\n" + e.error.stack : ""));
  });
  window.addEventListener("unhandledrejection", (e) => {
    const reason = e.reason;
    console.error("Unhandled rejection: " + reason + (reason && reason.stack ? "\n" + reason.stack : ""));
  });
}

// Logs with the UTC time when the browser loses or restores the game's WebGL context, and when two animation frames
// of a visible page are more than 500 ms apart. The times match freezes to GPU faults in the kernel log.
function logGpuStalls() {
  const utc = () => new Date().toISOString();
  window.addEventListener("webglcontextlost", () => console.warn(`[${utc()}] WebGL context lost`), { capture: true });
  window.addEventListener("webglcontextrestored", () => console.warn(`[${utc()}] WebGL context restored`), {
    capture: true,
  });
  let last = null;
  document.addEventListener("visibilitychange", () => {
    last = null;
  });
  const frame = (now) => {
    if (last !== null && now - last > 500) {
      console.warn(`[${utc()}] No frame for ${Math.round(now - last)} ms`);
    }
    last = document.visibilityState === "visible" ? now : null;
    requestAnimationFrame(frame);
  };
  requestAnimationFrame(frame);
}

async function main() {
  logUncaughtErrors();
  logGpuStalls();
  resumeAudioOnInput();
  handlePageKeys();
  handlePaste();
  passEscapeOnFullscreenExit();
  wasm = await import("./rustora_web.js");
  await wasm.default({ module_or_path: await download("rustora_web_bg.wasm", "Downloading the game") });
  const root = await opfsRoot();
  if (navigator.storage && navigator.storage.persist) {
    navigator.storage.persist();
  }
  const params = new URLSearchParams(location.search);
  const mod = params.get("mod") === "cnc" ? "cnc" : "ra";
  wasm.add_archive("/engine", await download("data-" + mod + ".zip", "Downloading the game data"));
  if (root) {
    await loadStoredFiles(root);
  }
  globalThis.rustoraPersist = persister(root);
  globalThis.rustoraFetch = rustoraFetch;
  globalThis.rustoraFetchAsset = fetchAsset;
  globalThis.rustoraTransport = transport;
  globalThis.rustoraClipboard = rustoraClipboard;
  await startAudio();
  status.remove();
  const gpu = params.get("gpu");
  wasm.run([
    ...(mod === "ra" ? [] : ["Game.Mod=" + mod]),
    ...(gpu ? ["Launch.Gpu=" + (gpu === "webgl" ? "gl" : gpu)] : []),
    ...params.getAll("arg"),
  ]);
}

main().catch((e) => {
  statusText.textContent = "rustora could not start: " + e;
  bar.remove();
  console.error(e);
});
