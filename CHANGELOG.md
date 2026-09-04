# Changelog

## 0.4.0 — 2026-09-04

- Add Base Uniswap V3 launch sniper (`open-sniper snipe`) with `pendingLogs` + Flashblocks atomic
  feed, local exact-input simulation, adaptive target-rank fees and `OpenSnipeV3Executor`.
- Deploy and document Base executor `0x3218081b3010a1F89DEdF81BCe002A539cA5a148` and Vietnamese
  V3 ops/audit guide in `docs/BASE_V3_SNIPE_VI.md`.
- Add portable release binaries for Linux x86_64/ARM64, macOS Intel/Apple Silicon and Windows x64.
- Link Linux releases statically with musl and the Windows MSVC C runtime statically.
- Add `open-sniper upgrade`, including check-only, checksum verification, downloaded-binary validation,
  downgrade protection and atomic replacement.
- Add idempotent `install.sh` and `install.ps1` workflows for install, upgrade and uninstall while
  preserving configuration, secrets and telemetry.
- Add a tagged GitHub release workflow that builds on native macOS/Windows runners, checks Linux
  static linkage and publishes per-asset SHA-256 files.
- Rewrite README around installation from GitHub Releases, Base V3 and the normal operator workflow.

## 0.3.1 — 2026-08-14

- Keep scheduled-mint HTTP/TLS connections alive instead of letting the pool expire while waiting.
- Move the exact endpoint warm-up to T−5 seconds and make it strictly non-blocking at deadline.
- Measure scheduled-deadline lateness, deadline-to-request start and request/response time separately.
- Add scheduler regression tests proving a slow warm-up cannot delay transaction submission.
- Document the two Robinhood live mints and the production `us-east-2` deployment recommendation.
- Document verified Robinhood Mainnet executor `0x723065f4303afE81eb8Ae9F5A87EF262a2fd7585`
  with its owner, PoolManager and wrapped-native binding.

## 0.3.0 — 2026-08-14

- Add direct fully on-chain OpenSea SeaDrop public mint command.
- Add Robinhood Nitro activation detection and Base Flashblocks adapter.
- Add scheduled `startTime` mint flow for Robinhood, Base and Shape.
- Pin canonical SeaDrop runtime bytecode independently on all three chains.
- Decode direct `updatePublicDrop` and real `multiConfigure` transactions locally.
- Resolve restricted fee recipients from the same activation transaction.
- Add exact-price, max-price, wallet-limit and max-supply guards.
- Add non-blocking mint telemetry, historical Robinhood replay and release benchmarks.
- Add CLI overrides for V4 buy amount/executor and a restricted secret-file key source shared by
  V4 and OpenSea, while retaining environment/.env fallback.
- Add an AgentSkills/OpenClaw operator skill and Vietnamese integration guide with explicit live
  authorization and secret-handling rules.

## 0.1.1 — 2026-08-12

- Spawn direct sequencer submission before all live console/file output.
- Add bounded non-blocking structured telemetry with drop accounting.
- Add background JSONL batching, `0600` permissions and 64 MiB rotation.
- Record opportunity, rejection, endpoint response and receipt evidence.
- Add exact request-start/request-complete latency timestamps.
- Add telemetry unit tests and caller-overhead benchmark.

## 0.1.0 — 2026-08-12

- Initial Robinhood Chain Uniswap V4 strict sniper release.
