#!/bin/sh
# Builds the browser version of rustora into a directory (default target/web) that a static web server can serve:
# index.html, loader.js, the WebAssembly module with its bindings, and data-<mod>.zip with the engine data of each
# mod.
# Needs wasm-bindgen (the version of the wasm-bindgen crate in Cargo.lock), wasm-opt of binaryen, python3 and
# wasi-sdk for Lua (third_party/lua-src). Set WASI_SDK to the wasi-sdk directory, and WASM_BINDGEN and WASM_OPT if they
# are not on the PATH. PROFILE=release builds faster than the default dist profile.
set -eu
cd "$(dirname "$0")/.."
out=${1:-target/web}
wasm_bindgen=${WASM_BINDGEN:-wasm-bindgen}
wasm_opt=${WASM_OPT:-wasm-opt}
profile=${PROFILE:-dist}
: "${WASI_SDK:?set WASI_SDK to the wasi-sdk directory}"
export WASI_SDK

cargo build --profile "$profile" --target wasm32-unknown-unknown -p rustora-web
rm -rf "$out"
mkdir -p "$out"
"$wasm_bindgen" --target web --no-typescript --out-dir "$out" target/wasm32-unknown-unknown/"$profile"/rustora_web.wasm
"$wasm_opt" -Oz -o "$out/rustora_web_bg.wasm" "$out/rustora_web_bg.wasm"
cp web/index.html web/loader.js "$out/"
python3 - "$out" <<'PY'
import os, sys, zipfile
for mod in ("ra", "cnc"):
    with zipfile.ZipFile(os.path.join(sys.argv[1], f"data-{mod}.zip"), "w", zipfile.ZIP_DEFLATED, compresslevel=9) as z:
        for folder in ("common", "common-content", mod, f"{mod}-content"):
            for top, _, files in os.walk(os.path.join("data/mods", folder)):
                for name in sorted(files):
                    path = os.path.join(top, name)
                    z.write(path, os.path.relpath(path, "data"))
PY
ls -l "$out"
