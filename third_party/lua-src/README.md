# lua-src for rustora

A copy of [lua-src](https://github.com/mlua-rs/lua-src-rs) 551.0.2 (MIT, see LICENSE) with only the Lua 5.1.5
sources. The workspace uses it through `[patch.crates-io]`, so mlua builds Lua for the browser client (rustora-web).

Changes against the original:

- `src/lib.rs` builds Lua for `wasm32-unknown-unknown` with the clang and wasi-libc of
  [wasi-sdk](https://github.com/WebAssembly/wasi-sdk). Set `WASI_SDK` to the wasi-sdk directory. setjmp and longjmp
  use WebAssembly exception handling (exnref), so the module needs a browser that supports it.
- `wasm/shim.h`, force-included into the Lua sources, and `wasm/shim.c` replace the file, environment, clock and
  process functions of the C library with stubs. `wasm/wasi.c` defines the WASI functions that wasi-libc still
  reaches. With both, the module imports nothing from WASI. rustora removes `io`, `os` and the other affected
  globals from its Lua sandbox anyway.
- The other Lua versions and the tests are removed.
