# Tongs

A native Rust HTTP client — a Postman replacement with no webview, no server,
no cloud and no Electron. Single binary, JSON state in `~/.tongs/`.

It speaks HTTP, GraphQL and WebSocket, imports cURL commands, Postman
collections and OpenAPI documents, runs collections (with CSV/JSON data files),
serves mock routes on localhost and monitors collections on a timer.

## Stack

| Piece | Version | Role |
|---|---|---|
| `eframe` / `egui` | 0.29 (pinned) | window, widgets, immediate-mode UI |
| `reqwest` | 0.12 (`json`, `rustls-tls`) | HTTP client, pure-Rust TLS |
| `tokio` | 1 (`rt`, `sync`, `time`, `macros`) | background runtime + channels |
| `serde` / `serde_json` | 1 | persistence and body pretty-printing |
| `syntect` | 5 (`default-fancy`) | JSON and GraphQL highlighting |
| `arboard` | 3 | clipboard for "Export as cURL" |
| `rfd` | 0.15 | file pickers |
| `oauth2` | 4 | authorize URL and PKCE for the OAuth 2.0 grant |
| `rquickjs` | 0.10 (`classes`) | JavaScript scripts |
| `csv` | 1 | data-driven runs |
| `tokio-tungstenite` | 0.24 (`rustls-tls-webpki-roots`) | WebSocket tab |
| `openapiv3` / `serde_yaml` | 2 / 0.9 | OpenAPI import (JSON and YAML) |
| `axum` / `tower` / `tokio-util` | 0.8 / 0.5 / 0.7 | mock server and cancellation |
| `notify-rust` | 4 | desktop notifications on Linux |

`eframe` is pinned with `=` so a `cargo update` cannot drift it off 0.29.
`syntect` uses the pure-Rust regex engine, so no oniguruma C build is needed.

## Architecture

```
main thread (egui)                    background thread
┌──────────────────────┐  Job       ┌──────────────────────────┐
│ Tongs app            │ ─────────► │ current-thread tokio rt  │
│  sidebar / request / │  unbounded │ reqwest::Client          │
│  response panels     │  channel   │  ├─ HTTP requests         │
│  runner / mocks /    │ ◄───────── │  ├─ runner tasks          │
│  monitors / ws /     │  std mpsc  │  ├─ websocket tasks       │
└──────────────────────┘  Replies   │  ├─ mock server (axum)    │
        │                            │  └─ monitor intervals     │
        ▼                            └──────────────────────────┘
  ~/.tongs/{collections,environment,history,last-run,mocks,monitors}.json
```

The UI never blocks: requests go out on a channel and replies are drained with
`try_recv()` each frame. Runner, WebSocket, mock-server and monitor work is
spawned on the same runtime through a cloneable `Engine` handle, so every
feature shares one connection pool. Writes are atomic (`<name>.json.tmp` then
rename) and corrupt documents fall back to defaults instead of panicking.

## Features

1. Top bar: method dropdown (GET/POST/PUT/PATCH/DELETE), URL field, Send.
2. Collections tree: create, rename in place, delete, add requests, run a
   collection. Selecting a request loads it; `Save` writes the editor back.
3. Request pane: headers as `Key: Value` lines, raw body, Auth tab, GraphQL
   tab, WS tab, per-request timeout and `Skip TLS verification`.
4. Response pane: colour-coded status, elapsed time, headers, JSON
   pretty-print with syntect highlighting.
5. Environment variables: key-value editor, `{{var}}` interpolation in URL,
   headers, body, GraphQL documents and auth fields.
6. History: last 100 requests, click an entry to reload it.
7. Postman import: v2.1 export `.json`, nested folders flattened to
   `Parent / Child` collections.
8. cURL import/export: `-X`, `-H`, `-d`/`--data`/`--data-raw`, `--json`,
   `-u`, `--max-time`, `-k`; export copies the request to the clipboard.
9. Auth: none, bearer, basic, API key (header or query) and OAuth 2.0
   (authorization code with PKCE, or client credentials). "Get token" stores
   the access token in an environment variable of your choosing.
10. Scripts: pre-request and post-response JavaScript with a `pm` surface
    (`pm.variables`, `pm.request`, `pm.response`, `pm.test`, `pm.expect`,
    `pm.execution.responseTime`). Five second limit per script; failures show
    in red and never crash the app. Test results are listed under the response.
11. Collection runner: iterations, delay, Stop, live results table
    (`# | Name | Status | Time | Tests`) and a persisted `last-run.json`.
12. Data-driven runs: a CSV (first row = variable names) or JSON array of
    objects supplies one row per iteration; row values override the
    environment only.
13. GraphQL: query and variables editors with GraphQL/JSON highlighting,
    locked POST + `application/json`, and an Introspect button.
14. WebSocket: status dot, live log (newest at the bottom, capped at 5000
    lines), message input, ping/pong handled transparently.
15. OpenAPI import: one request per path+method named `METHOD /path`,
    `{param}` → `{{param}}`, grouped into one collection per tag
    (`Misc` when untagged).
16. Mock server: `:param` wildcard routes on `127.0.0.1` (default port 4010),
    per-route status/headers/body/delay, graceful stop, live request log.
17. Monitors: per-monitor name, collection, interval and enabled toggle; runs
    happen headless and a desktop notification is raised when a run fails.

## Build

Rust 1.80+ is required. On a normal machine:

```bash
cargo build --release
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

## Tests

```bash
cargo test --lib
```

The suite covers storage round-trips, interpolation, Postman/cURL/OpenAPI
parsing, the script engine (including the five second interrupt), runner
flattening and data parsing, mock path matching plus a real serve/shutdown
round-trip, and monitor scheduling rules.

## Smoke test

A display-free check of the HTTP path (needs internet access):

```bash
./target/release/tongs --selftest
# selftest ok: status=200 elapsed=…ms bytes=…
```

## State

Everything lives in `~/.tongs/`:

- `collections.json` — collections and saved requests
- `environment.json` — the active environment's variables
- `history.json` — newest-first, capped at 100 entries
- `last-run.json` — the most recent collection run
- `mocks.json` — mock routes and port
- `monitors.json` — monitors

## Notes and limits

- The mock server binds `127.0.0.1` only; it is never reachable off the machine.
- OAuth 2.0 authorization-code flows use
  `http://localhost:8787/callback` as the redirect URI, but Tongs does not run a
  loopback listener: open the copied authorize URL, then paste the `code` from
  the redirect back into the Auth tab.
- Monitors snapshot their collection when the monitor is enabled or edited;
  re-save the monitor (toggle it off and on) to pick up later collection edits.
- Scripts run on the UI thread, so a script that keeps the engine busy is
  stopped by the interrupt handler after five seconds.
- Cross-compiling works as before: nothing in the crate is platform-specific
  apart from the notification backend, which is `notify-rust` on Linux,
  `osascript` on macOS and a no-op elsewhere.

## License

MIT — see [LICENSE](LICENSE).
