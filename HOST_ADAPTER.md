# MetroWin Phase 8 Host Boundary & Incremental Replacement Decision

> **Platform support:** MetroWin targets Windows only. macOS, Linux, and Android builds are unsupported and are rejected at compile time.

## 1. Host Boundary Evaluation

| Criterion | C-ABI / JNI (`cdylib`) | Local HTTP/WebSocket Port | Transport-Neutral `HostAdapter` + Stdio NDJSON-RPC (`metro-host`) |
|---|---|---|---|
| **Call overhead** | ~nanoseconds | ~0.2–0.5 ms loopback | **~0.1–0.3 ms** over anonymous OS pipes (or direct Rust call in-process) |
| **Async & streaming** | Requires manual callback trampolines across GC heap | Native async streams | Native `tokio` futures + ordered monotonic `HostEventEnvelope` lines |
| **Cancellation** | Manual pointer/token table | HTTP close / WS cancel | Per-request `CancellationToken` (`system.cancel`) + graceful `system.shutdown` |
| **Crash isolation** | **None** — Rust panic/fault kills JVM host | Process-isolated | **Process-isolated** (`metro-host.exe` restart recovers SQLite WAL & blobs cleanly) |
| **Windows packaging** | Needs extra native `.dll` lookup & JNI loader | Port binding conflicts + Windows Firewall risk | Single static `.exe` (`metro-host.exe`) spawned over `ProcessBuilder`, zero open ports |
| **Credential security** | Shared process memory | Risk of other local processes probing port | Child inherits current Windows user logon for Win32 DPAPI (`secrets.properties`); zero network sockets |

**Decision:** Implement `crates/metro-host` as a **thin transport-neutral `HostAdapter`** usable directly in-process by future native Windows callers **and** runnable out-of-process over **local stdin/stdout NDJSON-RPC** (`metro-host.exe`) for JVM/Compose Desktop incremental replacement without opening any network port or introducing `unsafe_code`.

## 2. Single-Owner Parity Flags & Ordered Cutover

`HostAdapter` owns **zero business logic**: every method maps cleanly to a `MigrationSlice` and delegates to `metro-core`, `metro-yt`, or `metro-services`. Dual-write or shadow mutation races between Kotlin and Rust are prevented mechanically by persisting slice ownership in `SettingsStore`:

1. `local_read_only` (`rustSlice.localReadOnly`)
2. `search_and_browse` (`rustSlice.searchAndBrowse`)
3. `library_writes` (`rustSlice.libraryWrites`)
4. `session_auth` (`rustSlice.sessionAuth`)
5. `stream_resolution` (`rustSlice.streamResolution`)
6. `integrations` (`rustSlice.integrations`)

- All slices default to `Kotlin`.
- Enabling a slice for `Rust` requires its prerequisite slice to already be owned by `Rust`.
- Any RPC method targeting a slice currently owned by `Kotlin` fails immediately with `ErrorCategory::Unsupported` (`refuse dual-execution`).

## 3. Rollback & Temporary Comparison Harness Rules

- **Rollback:** Calling `system.ownership.set` with `owner = "kotlin"` disables the target slice (and automatically cascades any dependent downstream slices back to `Kotlin`) cleanly inside `SettingsStore` without touching library/history tables.
- **Comparison Harness:** `system.comparison.run` is disabled (`dev_enabled = false`) by default and **unconditionally refuses mutating or playback-reporting methods** (`library.*`, `session.replace/clear`, `stream.report*`, `integration.scrobble.*`, `integration.downloads.*`, `integration.recognition.*`) so fixture parity checks can never issue real account writes or duplicate playback pings. Remove `comparison.rs` once Phase 9 release criteria close.
