# Rustman v2 — feature specification

Handoff spec for the next build phase. Written from the user's brief of
2026-12-06. Implement in the order given; each numbered section is independently
verifiable.

## Inherited constraints (locked, do not break)

- Native Rust only: **no Tauri, no Electron, no webview, no Node**.
- `eframe = "=0.29.1"` stays pinned; do not upgrade eframe/egui to 0.30+.
- Single binary, state as JSON under `~/.rustman/`, background work on tokio.
- Targets Linux, macOS and Windows.
- Original binary-size budget was **15 MB**. That budget is now in tension with
  this list (see Conflicts) — confirm with the user before treating it as a hard gate.

## Toolchain (this machine)

- Host: `x86_64-pc-windows-gnu`, rustc 1.100.1, MinGW-w64 GCC 16.2 at `E:/dev/mingw64`.
- **Every cargo command needs** `export PATH="/e/dev/mingw64/bin:/e/dev/cargo/bin:$PATH"`.
  Without it the build dies with `dlltool ... Invalid bfd target` because a
  32-bit `C:\MinGW\bin` sits on the machine PATH.
- Verify with `cargo test`, `cargo build --release`, `./target/release/rustman.exe --selftest`.

## Current state (commit 823433b)

| Module | Contents |
|---|---|
| `src/model.rs` | `Method`, `SavedRequest`, `Collection`, `EnvVar`, `Environment`, `HistoryEntry`, `Job`, `Reply`, `ResponseData`, `Auth`, `ApiKeyLocation`, `new_id` |
| `src/http.rs` | background tokio thread, reqwest client, auth injection, `Job -> Reply` |
| `src/store.rs` | `Workspace` load/save, atomic writes, `record()` history cap |
| `src/interp.rs` | `{{var}}` interpolation (`interpolate`, `vars_from`) |
| `src/postman.rs` | Postman v2.1 import (`parse_collection`) |
| `src/highlight.rs` | syntect JSON → `egui::LayoutJob`, cached, size-capped |
| `src/main.rs` | egui app: top bar, sidebar (Collections/History/Env), request tabs, response pane, `--selftest` |

Tests: 50 passing (43 lib + 7 bin). Release binary: 5.88 MB.

## 1. Postman import (exists — extend)

Already parses v2.1 `item` arrays into `Collection` / `SavedRequest`, flattening
nested folders as `Parent / Child`. Keep it, and add regression tests for the
mapping the user restated: `item` → collections, `request` objects → requests.

## 2. cURL import and export

**Import:** an "Import cURL" button next to "Import". Opens a popup with a
multiline field; "Parse" turns the command into a request, loads it into the main
pane, then asks which collection to save it to (or "Don't save").

Parse: method, URL, `-H`, `-d`/`--data`/`--data-raw`/`--json`, `-u` (→ Basic
auth), `--max-time`, `-k`. Hand-written flag parser is fine; no new crate
required. Must handle single/double quotes and line continuations.

**Export:** an "Export as cURL" button in the response pane, top-right next to
"Copy". Format `curl -X METHOD 'URL' -H 'Key: Value' -d 'body'`, copied with
`arboard = "3"` (new dependency).

## 3. Auth tab (partially exists)

Current `Auth` enum supports `None`/`Bearer`/`Basic`/`ApiKey` with header/query
placement, and `http.rs` injects them. Still to add:

- **OAuth 2.0** variant: `grant_type`, `client_id`, `client_secret`, `auth_url`,
  `token_url`, `scope`, `redirect_uri`, plus a "Get Token" button that performs
  the flow through `oauth2 = "4"` and stores the access token as a variable.
- Only `authorization_code` and `client_credentials`. No PKCE, no implicit.
- Injection: Bearer → `Authorization: Bearer …`; Basic → base64 `user:pass`;
  API key header → `{{key_name}}: {{key_value}}`; API key query → append
  `?{{key_name}}={{key_value}}`; OAuth → `Authorization: Bearer {{access_token}}`.
- Persist per request (already stored as `SavedRequest.auth`; extend the enum).

## 4. JavaScript scripting (pre-request and post-response)

- `rquickjs = { version = "0.10", features = ["classes", "async"] }` (pure Rust).
- Two multiline editors with JS highlighting via syntect: "Pre-request Script"
  above Send, "Post-response Script" below the response pane.
- Pre-request `pm`: `pm.variables.set/get`, `pm.request.url`, `.method`,
  `.headers` (read-only), `pm.request.setHeader(key, value)`.
- Post-response `pm`: `pm.response.code`, `.headers`, `.json()`, `.text()`,
  `pm.test(name, fn)`, `pm.expect()` with `.to.equal/.to.be.above/.to.contain`,
  `pm.execution.responseTime`.
- Flow: pre-script (5 s timeout) → send → post-script (5 s timeout) → results.
- Script errors render in a red label under the editor; never crash the app.

## 5. Collection Runner

- `▶` per collection in the sidebar → modal with collection name, iterations
  (default 1), delay ms (default 0), optional data file, Start.
- Depth-first over the collection's requests; sequential, awaiting each.
- Results panel replaces the response pane while running: `# | Request |
  Status | Time | Tests passed/failed`, green row = all pass or no tests, red =
  any failure. Footer: `Total: X requests, Y passed, Z failed, W ms`.
- "Stop" aborts mid-run. Persist last run to `~/.rustman/last-run.json`.
- Run the loop in a tokio task; stream progress through the existing mpsc channel
  (`RunProgress` variant). Uses `tokio::time::sleep` for delays.
- No parallel execution, no stop-on-first-failure.

## 6. Data-driven runs (CSV + JSON)

- Data-file picker via `rfd`, accepting `.csv` and `.json`; show the file name
  with a "Remove" button.
- CSV (`csv = "1"`): first row = variable names, one iteration per row, cells
  are strings.
- JSON: an array of objects, one iteration each, keys → variables, values
  stringified.
- Per iteration, load that row into the environment before each request; data
  variables override the current environment but not Globals; clear them after
  the iteration.
- No XLSX.

## 7. GraphQL mode

- "GraphQL" tab next to "Body". Method forced to POST (dropdown disabled),
  `Content-Type: application/json` auto-set.
- Query editor (GraphQL highlighting via syntect) + Variables editor (JSON).
- Send body: `{ "query": "<text>", "variables": <parsed JSON or null> }`.
- Persist as `SavedRequest.graphql: Option<GraphqlConfig>`.
- "Introspect" button sends the standard introspection query and shows the
  pretty-printed result in a collapsible panel. No schema browser, no completion.

## 8. WebSocket tab

- "WS" tab; expects `ws://`/`wss://`; Send becomes Connect; method dropdown hidden.
- `tokio-tungstenite = { version = "0.24", features = ["rustls-tls-webpki-roots"] }`
  — **not currently in Cargo.toml despite the brief saying it is.**
- Connect in a background tokio task, report "Connected" over mpsc.
- Response pane becomes a live log: `[timestamp] ← received / → sent`, payload
  pretty-printed when JSON, auto-scroll to bottom, cap 5000 messages (drop oldest).
- Input + Send at the bottom (text frames only), Disconnect button, status dot
  (green connected / yellow connecting / red disconnected).
- Ping/pong handled by the library. No binary frames, subprotocols or origins.

## 9. OpenAPI/Swagger import

- "Import OpenAPI" button; file picker via `rfd` for `.json`/`.yaml`;
  `openapi3 = "2"`.
- One request per path+method: name `METHOD /path`, URL = `servers[0].url` + path
  with path params as `{{param}}`, headers from `in: header` parameters,
  body from `application/json` `requestBody` (`{}` placeholder is acceptable),
  Bearer auth when `security` names `bearerAuth`.
- Group by `tags` → collections; untagged → "Misc".
- Report "Imported N operations into M collections". No export, no sync.

## 10. Local mock server

- "Mocks" tab: routes of method + path → status, headers, body, delay.
  Path wildcards `/users/:id`.
- "Start Server" spins up axum on `localhost:4010` (port configurable), green
  dot + target URL, "Stop" shuts it down.
- Match method + path; sleep the delay; unmatched → 404 "No mock matched".
- Log panel of incoming requests in real time.
- `axum = "0.8"`, `tower = "0.5"`; persist to `~/.rustman/mocks.json`.
- Graceful shutdown via `CancellationToken`. No TLS, no auth, no chaining.

## 11. Monitors

- "Monitors" tab: name, collection, interval (minutes), enabled toggle,
  add/edit/delete.
- `tokio::time::interval` per enabled monitor; fires a headless collection run
  and stores pass/fail, timestamp, duration.
- Notifications via `notify-rust = "4"` on Linux; on macOS/Windows write to a log
  file with a TODO. Notify on failure always; success only behind an opt-in
  toggle (default off).
- Row shows name, interval, last run, status dot. Click → last run results.
- Persist to `~/.rustman/monitors.json`; reschedule enabled monitors on startup.
- No email/SMS/Slack.

## Conflicts to resolve with the user before coding them

1. **axum vs the original "no server, no axum" rule** (§10 adds an axum server to
   the same binary). Screaming contradiction — ask which wins.
2. **15 MB budget vs `rquickjs` + `axum` + `tower` + `oauth2` + `openapi3` + `csv`**
   (§4, §9, §10). The current 5.88 MB will grow substantially; measure and report
   rather than silently blowing the limit.
3. **Section order contradicts itself**: §3 says the Auth tab sits next to "WS",
   which §8 adds later. Build tabs in this order: Headers, Body, GraphQL, WS, Auth.
4. **`tokio-tungstenite` is claimed to already exist** — it does not. Add it.
5. **`rfd` is required by §6 and §9 but never listed** in the dependency adds.
6. **`notify-rust` is Linux-only**; the brief's own fallback for macOS/Windows is
   a log file, which conflicts with "desktop notification" wording.
7. `oauth2 = "4"` needs a browser and a redirect listener. Confirm that is
   acceptable given the no-webview rule (it opens the system browser, which is not
   a webview — but say so explicitly).

## Engineering rules that still apply

- Read a file before editing it; keep public signatures stable.
- Minimal diffs; no unrelated refactors; match existing style.
- Every feature lands with tests; `cargo test` must stay green.
- Verify on this machine with the PATH prefix above; report exact numbers.
- Never claim a feature works without the command output that shows it.
