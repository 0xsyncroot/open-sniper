# Changelog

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
