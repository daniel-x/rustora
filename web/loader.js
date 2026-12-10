// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

// Loads rustora in the browser: the WebAssembly module, the engine data bundle, and the support directory from the
// origin private file system (OPFS), which keeps the settings, the downloaded content, the maps and the replays.

import init, { add_archive, add_file, run } from "./rustora_web.js";

const SUPPORT = "/support/";
const status = document.getElementById("status");

async function opfsRoot() {
  try {
    return await navigator.storage.getDirectory();
  } catch (e) {
    console.warn("No browser storage, files stay until the page closes:", e);
    return null;
  }
}

async function loadDirectory(dir, prefix) {
  for await (const [name, handle] of dir.entries()) {
    if (handle.kind === "directory") {
      await loadDirectory(handle, prefix + name + "/");
    } else {
      const file = await handle.getFile();
      add_file(prefix + name, new Uint8Array(await file.arrayBuffer()));
    }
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

async function main() {
  await init();
  const root = await opfsRoot();
  if (navigator.storage && navigator.storage.persist) {
    navigator.storage.persist();
  }
  status.textContent = "Loading the game data...";
  const bundle = await fetch("data.zip");
  add_archive("/engine", new Uint8Array(await bundle.arrayBuffer()));
  if (root) {
    status.textContent = "Loading the stored files...";
    await loadDirectory(root, SUPPORT);
  }
  globalThis.rustoraPersist = persister(root);
  status.remove();
  run(new URLSearchParams(location.search).getAll("arg"));
}

main().catch((e) => {
  status.textContent = "rustora could not start: " + e;
  console.error(e);
});
