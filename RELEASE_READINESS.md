# MetroWin Release Readiness, Provenance & Rollback Guide

## 1. License & Dependency Provenance Audit

All workspace crates in `metrowin/` (`metro-core`, `metro-yt`, `metro-services`, `metro-host`) are licensed under **`GPL-3.0-or-later`**, matching upstream Metrolist (`GPL-3.0`), implementing clean-room Rust ports of non-UI domain/storage/provider behavior without bundling proprietary binaries.

Resolved external Rust dependencies verified via `cargo metadata --format-version 1` all carry GPL-3.0-compatible permissive or weak-copyleft licenses:
- **Permissive (`MIT`, `Apache-2.0`, `BSD-3-Clause`, `ISC`, `Unlicense`, `Zlib`, `0BSD`, `CDLA-Permissive-2.0`)**: `tokio`, `tokio-util`, `reqwest`, `rusqlite` (bundled SQLite — public domain), `serde`, `serde_json`, `quick-xml`, `zip`, `url`, `regex`, `base64`, `bytes`, `sha1`, `rquickjs`, `thiserror`, `tracing`, `tracing-subscriber`, `windows-sys`, `directories`, `rustls`, `ring`/`aws-lc-rs`, `webpki-root-certs`, ICU unicode data crates.
- **Weak Copyleft (`MPL-2.0`, `LGPL-2.1-or-later`)**: `option-ext` (`MPL-2.0`), `r-efi` (optional dual-licensed target crate, permissive `MIT OR Apache-2.0 OR LGPL-2.1-or-later`).
- **Workspace Lints**: `unsafe_code = "deny"` and `clippy::all` under `-D warnings`.

## 2. Protocol Instability & User Service-Term Limitations

- **YouTube / InnerTube (`metro-yt`)**: Uses unofficial YouTube / YouTube Music InnerTube web/client endpoints, cipher extraction via bounded `rquickjs`, PO token/attestation hooks, and SABR streaming frames. Upstream endpoint schemas, obfuscated player scripts, or client requirements can change without notice; live tests remain strictly opt-in (`#[ignore]`). Users are responsible for complying with platform terms of service and applicable copyright laws.
- **Third-Party Integrations (`metro-services`)**:
  - **Lyrics / Translation**: `LrcLib`, custom lyrics providers, AI OpenAI-compatible providers, and `DeepL` depend on external availability, rate limits, and user-supplied API keys/tiers.
  - **Scrobbling**: `Last.fm` and `ListenBrainz` require user-owned accounts/tokens; sessions can expire (`error 9`) or hit rate limits (`HTTP 429`).
  - **Playlist Imports**: Third-party web embeds (`Spotify`, `Apple Music`, `Deezer`, `Tidal`, `Amazon Music`) depend on upstream HTML/JSON structures; source credentials remain isolated from YouTube catalog requests.
  - **Music Recognition**: Uses external Shazam discovery APIs strictly behind explicit `user_initiated` guards and stores no audio recordings on disk.
  - **Deferred**: Device Connect, Cast, and Listen Together remain explicitly deferred outside initial release scope (`backend-migration-plan.md` Phase 7 item 6).

## 3. Staged Migration, Security Audit & Failure Recovery Summary

- **Read-Only Importer (`metro-core`)**: `import_metrolist_db_readonly` snapshots/reads legacy Room (`android-v1.sql`, schema `<= 68`) databases read-only without mutating the source file, validates foreign keys and `PRAGMA integrity_check`, preserves duplicate playlist occurrences, timestamps/provenance, and user-edited lyrics, and refuses newer unknown schemas (`> 68`). Prism archives (`prism.sql` / `databases/prism.db`) are imported read-only via `read_prism_backup_zip`.
- **Secrets & Windows DPAPI**: Credentials listed in `SECRET_SETTING_KEYS` are encrypted via Win32 `CryptProtectData` (`MetrolistDesktopSecretsV1`) into `secrets.properties`; corrupt secret files are preserved alongside `secrets.properties.corrupt-<timestamp>` recovery backups rather than silently erased; tracing, `HostResponse`/`HostError`, and backup manifests redact cookies, `SAPISID`, Bearer/DeepL tokens, and API secrets.
- **Verification Coverage & Measured Debug Latency (`phase9_hardening`)**: Automated offline unit, parser/fixture, property/fuzz (`proptest`), Windows subprocess E2E (`metro-host.exe`), Unicode + `\\?\` long-path storage, crash/recovery, and security canary audit checks execute via `cargo test --workspace`. Measured unoptimized debug-build timings on the 1,000-song / 500-event staged snapshot: read-only import `129ms`, cold SQLite reopen `6ms`, 1,000-song library query `63ms`, 5,000-track M3U parse `44ms`, and 2s Shazam FFT signature `114ms`.

## 4. Install, Upgrade & Uninstall / Rollback Path

1. **Pre-Upgrade Backup**: Export a backup archive (`metrolist-backup-*.zip`) from existing Metrolist Desktop or copy `%LOCALAPPDATA%` / `%APPDATA%` XDG config/data/state directories (`settings.properties`, `secrets.properties`, `metrolist.db`).
2. **Staged Activation**: Run `metro-host.exe` with default flags (all `rustSlice.*` flags default to Kotlin owner). Promote vertical slices sequentially (`local_read_only` -> `search_and_browse` -> `library_writes` -> `session_auth` -> `stream_resolution` -> `integrations`) via `system.ownership.set`.
3. **Instant Slice Rollback**: To revert any subsystem without data loss or dual-write corruption, issue `system.ownership.set` with `owner = "kotlin"` for that slice (dependent downstream slices cascade to Kotlin cleanly) or set `rustSlice.* = false` in `settings.properties`.
4. **Full Uninstall / Revert to Legacy Kotlin Backend**: Stop `metro-host.exe` (`system.shutdown`), remove the `metro-host.exe` sidecar binary, keep `metrolist.db` (or restore the untouched pre-migration copy if desired), and launch the Kotlin backend with all `rustSlice.*` keys disabled/absent.
