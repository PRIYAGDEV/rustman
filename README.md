# tongs

Native Rust HTTP client. No Electron. No account. No telemetry.

## Features
- HTTP (GET/POST/PUT/PATCH/DELETE) + WebSocket + GraphQL
- Collections, environments, `{{var}}` interpolation
- cURL import/export + Postman v2.1 import
- Auth: Bearer, Basic, API Key, OAuth 2.0
- Pre-request & post-response scripts (QuickJS)
- Collection Runner with data-driven runs (CSV/JSON)
- OpenAPI import
- Local mock server
- Monitors with desktop notifications
- BYO Cloud sync, Server proxy, and WebView options

## Build
```bash
cargo build --release
```

## License
MIT — see [LICENSE](LICENSE).
