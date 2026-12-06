# Rustman

A native Rust HTTP client — a small Postman alternative with no webview, no
server and no cloud. Single binary, JSON state in `~/.rustman/`.

## Stack

| Piece | Version | Role |
|---|---|---|
| `eframe` / `egui` | 0.29 (pinned) | window, widgets, immediate-mode UI |
| `reqwest` | 0.12 (`json`, `rustls-tls`) | HTTP client, pure-Rust TLS |
| `tokio` | 1 (`rt`, `sync`) | background runtime + channels |
| `serde` / `serde_json` | 1 | persistence and body pretty-printing |
| `syntect` | 5 (`default-fancy`) | JSON syntax highlighting |

`eframe` is pinned with `=` so a `cargo update` cannot drift it off 0.29.
`syntect` uses the pure-Rust regex engine, so no oniguruma C build is needed.

## Architecture

```
main thread (egui)                    background thread
┌───────────────────────┐  Job       ┌──────────────────────────┐
│ Rustman app           │ ─────────► │ current-thread tokio rt  │
│  sidebar / request /  │  unbounded │ reqwest::Client          │
│  response panels      │  channel   │  └─ one request at a time│
│                       │ ◄───────── │                          │
└───────────────────────┘  std mpsc  └──────────────────────────┘
        │ Replies
        ▼
  ~/.rustman/{collections,environment,history}.json  (atomic tmp+rename)
```

The UI never blocks: it sends a `Job` on a tokio unbounded channel and drains
`Reply` values with `try_recv()` each frame. One long-lived client keeps the
TLS session pool warm.

## Features (v1)

1. Top bar: method dropdown (GET/POST/PUT/PATCH/DELETE), URL field, Send.
2. Collections tree: create, rename (edit in place), delete, add requests.
   Selecting a request loads it into the main pane; the `Save` button writes
   the editor back to it. Renames and new requests persist immediately.
3. Request pane: headers as `Key: Value` lines, raw body, auth tab
   (Bearer / Basic / API key in header or query).
4. Response pane: colour-coded status, elapsed time, headers, JSON
   pretty-print with syntect highlighting.
5. Environment variables: key-value editor, `{{var}}` interpolation in URL,
   headers, body and auth fields.
6. History: last 100 requests, click an entry to reload it.
7. Postman import: reads a v2.1 export `.json`, flattening nested folders into
   `Parent / Child` collections.

## Build

Rust 1.80+ is required. On a normal machine:

```bash
cargo run --release
```

### Windows / GNU toolchain note

This checkout was set up with the `x86_64-pc-windows-gnu` host and a 64-bit
MinGW-w64 (GCC 16.2, UCRT) at `E:/dev/mingw64`. The machine-wide `PATH` also
contains a 32-bit MinGW.org toolchain at `C:\MinGW\bin`, and rustc resolves
`dlltool` from `PATH`, so the 64-bit tools must come first or imports fail with
`Invalid bfd target`:

```bash
export PATH="/e/dev/mingw64/bin:/e/dev/cargo/bin:$PATH"
cargo build --release
```

The linker is already configured in `%CARGO_HOME%/config.toml`:

```toml
[target.x86_64-pc-windows-gnu]
linker = "E:/dev/mingw64/bin/gcc.exe"
ar = "E:/dev/mingw64/bin/ar.exe"
```

Cargo's `[env]` table cannot fix this: rustc reads the process `PATH` for
`dlltool`, not cargo's environment overrides.

## Smoke test

A display-free check of the whole request path:

```bash
./target/release/rustman.exe --selftest
# selftest ok: status=200 elapsed=…ms bytes=…
```

## Cross-compiling

Nothing in the crate is platform-specific (no Tauri, no Node, no system webview).
`cargo build --target x86_64-unknown-linux-gnu` / `aarch64-apple-darwin` work
from any host with the matching target and linker installed.

## State

Everything lives in `~/.rustman/`:

- `collections.json` — collections and saved requests
- `environment.json` — the active environment's variables
- `history.json` — newest-first, capped at 100 entries

Writes are atomic (`<name>.json.tmp` then rename). Corrupt or missing files fall
back to defaults instead of panicking.
