#!/bin/sh
# Builds the browser version of rustora into a directory (default target/web) that a static web server can serve:
# index.html, loader.js, the WebAssembly module with its bindings, and data.zip with the engine data.
# Needs wasm-bindgen (the version of the wasm-bindgen crate in Cargo.lock), wasm-opt of binaryen and python3. Set
# WASM_BINDGEN and WASM_OPT if they are not on the PATH. PROFILE=release builds faster than the default dist profile.
set -eu
cd "$(dirname "$0")/.."
out=${1:-target/web}
wasm_bindgen=${WASM_BINDGEN:-wasm-bindgen}
wasm_opt=${WASM_OPT:-wasm-opt}
profile=${PROFILE:-dist}

cargo build --profile "$profile" --target wasm32-unknown-unknown -p rustora-web
rm -rf "$out"
mkdir -p "$out"
"$wasm_bindgen" --target web --no-typescript --out-dir "$out" target/wasm32-unknown-unknown/"$profile"/rustora_web.wasm
"$wasm_opt" -Oz -o "$out/rustora_web_bg.wasm" "$out/rustora_web_bg.wasm"
cp web/index.html web/loader.js "$out/"
python3 - "$out/data.zip" <<'PY'
import os, sys, zipfile
with zipfile.ZipFile(sys.argv[1], "w", zipfile.ZIP_DEFLATED, compresslevel=9) as z:
    for top, _, files in os.walk("data/mods"):
        for name in sorted(files):
            path = os.path.join(top, name)
            z.write(path, os.path.relpath(path, "data"))
PY
ls -l "$out"
