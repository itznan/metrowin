# Metrolist to MetroWin: Rust Backend Migration Plan

## Goal and scope

Build a Rust backend for MetroWin by progressively replacing Metrolist's reusable Kotlin business, data, provider, and playback-resolution logic. The migration is backend-only: it does not port Compose screens, navigation, view models whose only role is presentation, or any other frontend.

The recommended first architecture is an **in-process Rust library with an explicit async API and event stream**. Keep the core independent of the eventual UI framework or host transport. Add a narrow FFI/IPC adapter only after the backend API is stable and the host integration is selected. Do not introduce a public network server just to communicate with a local frontend.

The current Metrolist source is in the sibling `metrolist/` directory. `metrowin/` is the destination. This plan is based on the Kotlin sources and repository developer documentation, not on assumed undocumented product requirements.

## Source-system findings

- Metrolist is a Kotlin Multiplatform YouTube Music client. Reusable behavior is mainly in `shared/src/commonMain`; JVM-only behavior is in `jvmSharedMain` and `desktopMain`; Windows host and native lifecycle code is outside the shared core.
- The main provider facade is [`YouTubeRepository.kt`](../metrolist/shared/src/commonMain/kotlin/com/metrolist/shared/api/YouTubeRepository.kt), with parsing, paging, playlist operations and history split into neighboring API modules. YouTube protocol/extraction behavior also relies on the separately versioned InnerTubeX dependency; it is not all implemented in this repository.
- Stream lookup is a subsystem, not a single URL fetch: [`StreamResolver.kt`](../metrolist/shared/src/commonMain/kotlin/com/metrolist/shared/youtube/playback/StreamResolver.kt) and [`DefaultStreamResolver.kt`](../metrolist/shared/src/commonMain/kotlin/com/metrolist/shared/youtube/playback/DefaultStreamResolver.kt) cover stream selection, retry/cache behavior, client health, network changes, and token/attestation recovery. The audio player itself is platform-specific.
- The shared domain has typed media variants and rich metadata, including songs, albums, artists, playlists, podcasts and episodes, in [`Models.kt`](../metrolist/shared/src/commonMain/kotlin/com/metrolist/shared/model/Models.kt).
- Local persistence is Room/SQLite. [`MusicDatabase.kt`](../metrolist/shared/src/commonMain/kotlin/com/metrolist/shared/db/MusicDatabase.kt) currently declares schema version 68, with a long explicit migration chain and a broad local library/history/cache schema. Its behavior includes more than simple CRUD.
- Settings include platform-specific secure credential persistence. Other backend areas include lyrics and translation, playlist imports, scrobbling, history, downloads/cache metadata, backups, recognition, device connection, casting and Listen Together. These are separate integrations and should not be collapsed into the YouTube playback provider.
- Metrolist's developer guide says reusable logic belongs in `shared`, while native platform lifecycle and playback belong in platform source sets. The Rust port should preserve this separation rather than attempting to translate screen/view-model code.

Useful source references:

- [Backend code map](../metrolist/docs/development.md#find-the-code-for-a-change)
- [Persistence and data-recovery requirements](../metrolist/docs/development.md#persistence)
- [InnerTube, paging, auth, stream tokens and playback behavior](../metrolist/docs/innertube.md)
- [Listen Together protocol requirements](../metrolist/docs/listen-together.md)
- [Device Connect behavior](../metrolist/docs/device-connect.md)

## Migration principles

1. **Port observable behavior, not Kotlin class structure.** Define Rust domain/application contracts first; use Kotlin as a behavioral reference.
2. **Replace in vertical slices.** Keep Metrolist runnable until each Rust slice passes its parity gate. Avoid a flag-day rewrite.
3. **Keep the provider boundary explicit.** YouTube Music is the playback/catalog provider. Lyrics, playlist import, scrobbling and recognition are integrations, not alternative playback backends.
4. **Do not port UI or the platform audio engine.** Rust resolves metadata and playback resources and reports state/events; the eventual host owns device output, media sessions and UI lifecycle.
5. **Treat existing user data as irreplaceable.** Never modify the source database during import. Back it up, validate, import transactionally, and leave the original intact until the new library is verified.
6. **Preserve error meaning and cancellation.** Do not turn auth expiry, unavailable media, rate limits, malformed responses, cancellation and transient network failures into one generic fallback.
7. **Keep credentials and diagnostics safe.** Use OS-protected storage, redact tokens/cookies and avoid logging response bodies or user media identifiers by default.
8. **Respect licenses and service terms.** Before reusing code or protocol assets, verify their licenses and attribution requirements. Do not assume unofficial endpoints are stable or endorsed; document the user's responsibility and compliance constraints.

## Target backend shape

Start with a Cargo workspace under `metrowin/` and keep crates small enough to test independently:

```text
metrowin/
  Cargo.toml
  crates/
    metro-domain/       # IDs, media models, errors, invariants
    metro-application/  # use cases, ports, orchestration, events
    metro-storage/      # SQLite, migrations, cache, import/export
    metro-youtube/      # auth/session, API parsing, paging, stream resolution
    metro-integrations/ # lyrics, scrobbling, playlist import, recognition
    metro-platform/     # Windows secret store, filesystem and OS adapters
    metro-contracts/    # stable serialization/IPC DTOs if needed by the host
```

The list is a target boundary, not a requirement to create every crate on day one. Begin with fewer crates if splitting early would add indirection.

### Dependency direction

`metro-domain` has no network, database, UI, or Windows dependencies. `metro-application` depends on domain types and defines ports for storage/providers. Infrastructure crates implement those ports. A host/IPC adapter may depend on application contracts, but the application layer must not depend on frontend types.

### Backend API surface

Expose typed operations and event streams for:

- account/session status and credential lifecycle;
- search, suggestions, browse, home feed and paginated collection retrieval;
- library, playlist, album, artist, podcast and episode operations;
- stream-resource resolution/refresh and playback reports;
- local library, queue checkpoint, history and download/cache metadata;
- lyrics lookup/editing and supported integrations;
- backup validation, export and restore/import.

Define transport-neutral request, response and event types. Specify paging cursors, cancellation, progress, typed errors and event ordering before wiring a host. Do not expose Kotlin data classes or provider JSON as the Rust public API.

## Step-by-step plan

### Phase 0 — Scope, inventory and baseline

1. Confirm which existing Metrolist desktop behaviors MetroWin must retain: required features, supported account modes, expected backup formats, and whether Listen Together/device integrations are in the first release.
2. Inventory backend behavior from `shared/`, `jvmSharedMain/`, `desktopMain/`, and the desktop host. For each feature, classify it as **must-have parity**, **later**, or **out of scope**. Record behavior and source paths, not just class names.
3. Capture a baseline using deterministic fixtures and current tests: representative search/browse/API responses, paging continuation behavior, database snapshots, settings/credential cases, and stream-resolution decision cases. Never place live credentials or unsanitized user traces in fixtures.
4. Record non-functional targets with real measurements: cold startup, search latency, stream resolution time, memory/cache bounds, large-library query behavior, and acceptable migration duration. Do not invent targets before measuring the current app and agreeing thresholds.
5. Establish feature parity and data-integrity checklists; identify the precise existing database and backup formats to support.

**Exit gate:** agreed scope and baseline evidence exist; all intended first-release backend capabilities have an owner and test strategy.

### Phase 1 — Rust workspace and engineering foundations

1. Create a Cargo workspace and a minimal library crate; keep all new backend code under `metrowin/`.
2. Set up formatting, linting and tests (`cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`) and CI on the intended Windows target. Add Linux CI only if it is useful for portable core crates.
3. Select async runtime, HTTP client, SQLite layer and serialization stack after checking current Windows support, cancellation semantics, streaming support and licensing. Pin dependencies through Cargo's lockfile.
4. Add structured tracing with redaction from the beginning. Define a typed error taxonomy and correlation IDs; prove secret redaction with tests.
5. Define crate-level dependency rules and a backend API versioning policy. Keep host/UI transport undecided behind a clean interface.

**Exit gate:** empty backend builds and tests on Windows, formatting/linting are automated, and a test confirms credentials are not emitted in logs.

### Phase 2 — Domain models and compatibility contracts

1. Port the media concepts from `Models.kt` into Rust enums/structs: song, album, artist, playlist, podcast, episode and mixed search/browse results. Preserve optionality and distinguish unknown values from false/empty values.
2. Add validated ID/newtype wrappers where they prevent accidental mixing of video IDs, browse IDs, playlist occurrence IDs, account IDs and local database keys.
3. Model metadata updates, local overrides, unavailable/private media, uploaded/local items, duplicate playlist occurrences and podcast resume data explicitly.
4. Define typed paging results with continuation ownership, completion state and retryability. Preserve source order and duplicate occurrences where the existing behavior depends on them.
5. Define typed domain errors for invalid input, auth/session expiry, unavailable/deleted media, rate limiting, transport, decoding, persistence, cancellation and unsupported operations.
6. Write serialization round-trip and fixture tests for every public DTO. Keep API-response parsing types private to the provider crate.

**Exit gate:** core types compile without platform dependencies and can represent the existing fixture set without lossy conversions.

### Phase 3 — Persistence, settings and safe data migration

1. Document the current SQLite schema and its invariants, starting from Room schema 68, entities, DAOs and `DatabaseMigrations.kt`. Include foreign keys, indices, transaction boundaries, ordering, nullable fields and user-generated data.
2. Choose the destination storage strategy. Recommended: create a versioned Rust-owned schema and a one-time importer that reads the old DB read-only. Do not let Rust and Room concurrently mutate the same live database.
3. Define import compatibility explicitly: support the current Room schema and each officially supported backup format; for older schema versions either run a tested migration on a disposable copy or require a current-format export. Detect unknown/newer schemas and fail with a recoverable, actionable error.
4. Implement a staged importer:
   - make a verified backup/copy, including SQLite WAL/SHM handling;
   - inspect schema/version and run integrity and foreign-key checks;
   - map songs, artists, albums, playlists and ordered playlist membership;
   - preserve play history, timestamps/provenance, likes, custom metadata/lyrics, queue/checkpoint state, podcast progress, pending scrobbles and supported settings;
   - preserve IDs and duplicate occurrences; report skipped/repaired records;
   - write to a temporary destination in one transaction (or resumable table batches);
   - validate counts, relationships and sample records before atomically promoting it.
5. Keep the source DB and source backup untouched. Make import repeatable and idempotent, retain a migration report, and provide rollback by reopening the original app/database.
6. Add SQLite repositories for library, playlist, lyrics, history, settings metadata and cache indexes. Add indices based on measured query patterns. Use bounded transactions and explicit foreign-key rules.
7. Move secrets out of ordinary settings tables into Windows Credential Manager/DPAPI-backed storage via a small platform port. Define behavior for missing, corrupt, inaccessible or migrated credentials; never silently replace them with empty credentials.
8. Port backup/export validation and restore staging only after the importer is proven. Preserve current safeguards around live DB destinations, sidecars, archive-size limits, invalid archives and interrupted restores.

**Exit gate:** migration fixtures from supported schema/backup versions import without data loss; forced failures leave the original and destination usable; repeat imports do not duplicate data.

### Phase 4 — HTTP, sessions and YouTube catalog operations

1. Implement a reusable HTTP layer with explicit timeouts, redirect policy, bounded response bodies, retry classification, cancellation and redacted diagnostics.
2. Port session state and account identity as a concurrency-safe provider service. Separate anonymous visitor state from signed-in credentials; serialize account changes and reject stale responses from an old session.
3. Decide how authentication is entered and persisted with the host, without implementing a login screen in this backend task. Provide typed begin/complete/refresh/clear operations for the host to call.
4. Implement response parsing from captured, sanitized fixtures. Ignore additive unknown fields where safe, but validate required fields and surface malformed/incomplete responses.
5. Port search/suggestions, home/browse, artist, album, playlist, podcast and episode retrieval as distinct use cases over provider operations.
6. Port paging semantics deliberately: lazy first-page behavior, resumable cursors, failed-cursor retry, account/session checks, order preservation, deduplication rules by domain, and complete-vs-partial results. Do not fetch all pages for interactive requests unless the caller asks for a full snapshot.
7. Port library sync, likes, playlist edits and history as separate commands. Require explicit user intent for mutations; avoid automatic retries of non-idempotent operations unless idempotency is established.
8. Port response parsing and query-matching tests before attempting live provider tests. Keep live tests opt-in, isolated and read-only unless separately authorized.

**Exit gate:** offline fixtures match the baseline for representative signed-out and signed-in flows, pagination and account transitions; no credentials appear in logs or persisted diagnostics.

### Phase 5 — Playback resource resolution (not audio UI/engine)

1. Define a `StreamResolver`-equivalent Rust trait that returns a typed playback resource: URL/resource kind, expiry, MIME/codec/quality, duration/live classification, required headers/tokens, and cache eligibility. Keep secrets out of serialized diagnostics.
2. Port client/profile selection and content hints as data-driven policy. Keep provider-specific profiles in the YouTube adapter, not in generic playback/domain code.
3. Port the resolver in layers: direct/progressive resolution, fallback ordering, refresh, request-local caching, expiring-resource handling, bounded retries, client health/cooldown and network-scope invalidation.
4. Treat token/attestation handling as a dedicated security-sensitive subproject. Preserve page-/video-/visitor-bound token rules, capability declarations, expiry, deadlines, cancellation and stale-result rejection. Do not substitute generic or unbound tokens.
5. Port HLS/SABR or other segmented-stream handling only after the supported host/player consumption contract is defined. Validate byte ranges, sequence/progress, discontinuities, EOF and bounded buffering against fixtures.
6. Keep playback feedback/reporting separate from playback mechanics. Port playability failure categories and report success/failure only when the host confirms playback outcomes.
7. Define how the host consumes refreshed URLs and receives resolution events; the Rust service must not own WASAPI/device output, media keys, audio sessions, video surfaces or player UI.
8. Run live tests only as opt-in diagnostics on authorized accounts. Never upload raw cookies, tokens, HAR files or account-specific media data.

**Exit gate:** deterministic resolver tests cover cache expiry, cancellation, fallback, token failure, network changes and live-vs-recorded classification; the host contract can consume the resource without exposing credentials.

### Phase 6 — Local library, queue metadata and history services

1. Port library CRUD, playlist ordering/membership, search history, play history, statistics and metadata overrides on top of the Rust repositories.
2. Preserve transaction and ordering invariants from the current app: repeated playlist items are occurrences, queue checkpoints bind to a specific queue revision, and interrupted writes must not combine queue state with a different position.
3. Port offline snapshots and cached metadata with explicit complete/partial state. Never replace a complete local collection with an incomplete remote page.
4. Port history/library synchronization with cancellation, conflict rules and provenance. Do not overwrite locally measured timestamps with remote display labels or estimates.
5. Implement cache policy and storage accounting as backend services. Keep actual audio decoding and output in the host/player layer.

**Exit gate:** database integration tests cover transactions, duplicate occurrences, queue checkpoint recovery, interrupted writes, sync conflicts and offline fallback.

### Phase 7 — Backend integrations, in a controlled order

Port integrations only after the core contracts are stable. Give each integration its own feature flag, credential model, provider adapter and test fixtures.

1. **Lyrics:** provider ordering, cache, user-selected/custom lyrics, translations, romanization and offsets; preserve user-authored content during refresh.
2. **Scrobbling:** Last.fm/ListenBrainz account/session operations, durable pending queue, retry/backoff and permanent/auth failure classification.
3. **Playlist imports:** parse supported playlist URLs/files and provider exports; separate source-provider login from YouTube catalog matching; keep matching confidence and unresolved items visible to the caller.
4. **Downloads/cache metadata:** queue persistence, cancellation, safe partial-file handling, integrity checks and metadata enrichment. Actual transcoding/player-specific file access remains a host integration.
5. **Recognition:** isolate third-party client/API usage, explicit user initiation, privacy constraints and retention policy.
6. **Device Connect, Cast and Listen Together:** defer until the app-level transport, threat model, protocol compatibility and Windows lifecycle are specified. If included, preserve pairing/authentication, ordering, reconnect, approval and protocol-version behavior; do not casually rewrite wire formats.

**Exit gate:** each shipped integration has contract tests, credential lifecycle coverage, retry/error tests and a clear opt-in/disable path.

### Phase 8 — Host adapter and incremental replacement

1. Finalize the host boundary after phases 2–5: in-process FFI, local IPC or another transport. Compare call overhead, async streaming, cancellation, crash isolation, packaging and secure credential access before deciding.
2. Implement only a thin adapter: convert host requests to application use cases, relay typed events, map errors, and manage shutdown. No business rules belong in the adapter.
3. Use a parity/feature flag so one backend owns each operation at a time. Never allow Kotlin and Rust to race-write the same state or send duplicate provider mutations.
4. Replace one vertical slice at a time: local read-only metadata → search and browse → library writes → session-aware features → stream resolution → remaining integrations.
5. Add a temporary, developer-only comparison harness for fixture-backed responses and normalized state. Do not shadow-send real account mutations or duplicate playback reports.
6. Keep a rollback switch until imports, startup recovery and core workflows pass release criteria. Remove the old implementation only after parity and rollback windows close.

**Exit gate:** each switched slice can be disabled or rolled back without corrupting data; no Rust business logic leaks into frontend code.

### Phase 9 — Hardening and release readiness

1. Run automated unit, parser/fixture, SQLite migration, integration, property/fuzz and Windows end-to-end tests. Fuzz untrusted JSON, archive/import parsing and continuation handling.
2. Validate real Windows behavior: credential-store recovery, Unicode/long paths, file locks, app shutdown/cancellation, network changes, proxy behavior where supported, and clean upgrade/rollback.
3. Measure agreed latency, resource and memory targets against Phase 0. Tune only measured bottlenecks.
4. Test failure recovery: offline startup, expired session, corrupt cache, partial download, database-full/permission failure, interrupted import/restore, malformed provider payload and app termination during a write.
5. Audit logs, crash reports, temporary files, backups and exports for cookies, tokens, user identifiers and private media metadata.
6. Complete license/provenance review for ported code and dependencies; document protocol instability and user-facing service-term limitations.
7. Ship only after a staged migration has been exercised on copies of representative databases and an uninstall/rollback path is documented.

**Exit gate:** all agreed parity and safety checks pass, migration/rollback is demonstrated, and release diagnostics contain no secrets.

## Test strategy

- **Unit:** domain invariants, identifier validation, paging state, retry policy, resolver selection, secret redaction and error classification.
- **Fixture/parser:** sanitized provider payloads for all media types, signed-in/out responses, partial/malformed payloads, paging continuations, edits and history.
- **Storage:** current schema/backup fixtures, foreign keys, migrations, idempotency, transactional rollback, WAL snapshots, interrupted recovery and large-library queries.
- **Contract/parity:** normalize results and compare Rust outputs against approved Kotlin fixtures; compare ordering, nullability, duplicate occurrences, completion flags and error categories.
- **Integration:** mock HTTP servers and temporary SQLite databases; no tests should need a real account by default.
- **Live:** separately opted in, non-mutating by default, account-authorized, rate-limited and sanitized. Uploads or other account mutations need explicit authorization.
- **Windows:** credential store, filesystem, shutdown/cancellation and host adapter tests on Windows CI.

## Key risks and mitigations

| Risk | Mitigation |
|---|---|
| YouTube/InnerTube behavior changes independently of MetroWin | Keep provider parsing isolated, build sanitized fixtures, make live checks opt-in, and surface unsupported response changes explicitly. |
| Stream resolution is coupled to tokens and segmented delivery | Port it after contracts are defined; maintain protocol fixtures and isolate attestation; do not promise a full player engine in the backend milestone. |
| Room migrations and backup formats contain legacy edge cases | Inventory all supported schema/export variants; import from read-only copies; preserve original DB; test each fixture and failure rollback. |
| Rust and Kotlin both mutate the same account or database during transition | Assign one owner per operation and per datastore; no dual-writes or shadow mutations. |
| Credential loss or accidental disclosure | Use OS-protected storage, explicit migration UX/API, redaction tests and secure temporary-file handling. |
| “Backend” scope expands into a frontend/player rewrite | Keep host adapter thin and document UI, audio output, media session and native lifecycle as separate projects. |
| Reusing code violates an upstream license or attribution obligation | Verify each source/dependency license before copying; prefer clean-room behavior ports when required; preserve notices and provenance. |

## Decisions to settle before implementation

1. Must-have features for the first MetroWin backend release versus later parity.
2. Which current Metrolist desktop database and backup versions must import, and whether old schema versions are supported directly.
3. Whether the Rust backend is an in-process library or isolated local service, and the host language/FFI/IPC choice.
4. Which account-authentication flow the future host will provide; this plan defines backend operations, not a login UI.
5. Whether download/transcoding, Cast, Device Connect and Listen Together are in the initial scope.
6. Whether to retain an existing database layout temporarily or convert to a Rust-owned schema; the recommendation is a staged, read-only importer into a Rust-owned schema.

## Completion definition

The migration is complete when the agreed backend feature matrix is implemented in Rust; supported Metrolist data imports safely and verifiably; the Rust backend owns all selected operations without Kotlin dual-writes; behavior parity and Windows integration gates pass; rollback is documented; and no frontend has been included in this backend migration.
