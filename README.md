# Open Sniper — Robinhood Chain Uniswap V4

Tài liệu tiếng Việt: [docs/HUONG_DAN_VI.md](docs/HUONG_DAN_VI.md)

Triển khai AWS: [docs/AWS_DEPLOY_VI.md](docs/AWS_DEPLOY_VI.md)

A focused Rust CLI for one strict path: react to a newly sequenced, standard Uniswap V4
PositionManager launch and submit one guarded native/WETH exact-input buy directly to Robinhood
Chain's sequencer.

```bash
./target/release/open-sniper 0xTOKEN_ADDRESS
```

The operating rule is **fast when known, reject when unknown**. V1 accepts a standard atomic
`PositionManager.multicall(initializePool, modifyLiquidities)` and the common split flow where a
direct `PoolManager.initialize`/`PositionManager.initializePool` is observed before a later direct
`PositionManager.modifyLiquidities`. Split calls are joined by exact PoolId in memory. Liquidity
actions must be explicit `MINT_POSITION` plus `SETTLE_PAIR` (and optional validated `SWEEP`
refunds), the quote must be native/WETH, and target runtime bytecode must be allowlisted. Zero
hooks work directly. A nonzero hook additionally requires a preloaded codehash; BUY/SELL hook data
defaults to empty and is configured only when the hook requires it. Dynamic fees and return-delta
hooks are rejected. Unknown actions, creator swaps, proxies, missing state, inactive/thin
liquidity, excessive tick traversal, or an uncertain post-launch state are rejected before
signing.

## Important timing fact

The Nitro sequencer feed is not a public mempool. Its message contains the hash of a block the
sequencer has already ordered and executed. The sniper therefore cannot insert into or race ahead
of the atomic launch transaction. It reacts immediately for a subsequent transaction and uses the
launch calldata to reconstruct the state expected after that transaction. A feed reorg, invalid
signature, or sequence gap stops useful processing and reconnects from the last verified sequence.

This is transaction software, not a guarantee of profit or token safety. Test on a non-production
deployment first. Public endpoints are rate-limited; use a production Robinhood-compatible node
close to the sequencer for real use.

## Install

Requirements: Rust 1.85+ and Foundry for building/deploying the executor.

```bash
cp .env.example .env
$EDITOR .env

make build
./target/release/open-sniper setup
./target/release/open-sniper 0xTOKEN_ADDRESS
```

The Makefile contains development-only targets: `make build`, `make check`, `make test`, and
`make fmt`. None of them runs the sniper or broadcasts a transaction.

Only the token address is passed at run time. The minimal `.env` contains the private key, buy
amount, one-time deployed executor address, and approved token codehash. Robinhood endpoints,
V4/WETH deployments, gas ceiling and strict risk limits have verified defaults; advanced overrides
are documented in `.env.advanced.example`.

Strict mode deliberately requires `KNOWN_TOKEN_CODEHASHES`. Compute a target's runtime bytecode
hash before waiting for its launch:

```bash
cast code 0xTOKEN --rpc-url "$RPC_URL" | cast keccak
```

Add the result to the comma-separated allowlist. A codehash identifies bytecode, not governance or
future behavior; proxy/delegatecall bytecode is rejected even if its hash is listed.

## Setup output

`open-sniper setup` validates the private key, wallet address, chain ID, RPC, feed handshake, direct
sequencer RPC, balance, executor bytecode/owner/PoolManager, and configured V4/WETH bytecode.

```text
[OK] Wallet 0x...
[OK] RPC (chain ID 4663)
[OK] Sequencer Feed
[OK] Sequencer RPC
[OK] Executor
[OK] Balance 0.10 ETH
[OK] V4 contracts
[OK] Telemetry logs/open-sniper.jsonl

READY
```

The feed signer is configurable because sequencer keys can rotate. The example value was observed
and checked as an L1 batch poster on 2026-07-27; re-verify it against the chain's L1
`SequencerInbox` before production use and update `FEED_SIGNERS` after an authorized rotation.

## Deploy the executor

Do this on a test deployment first. No external Solidity dependency is required. The guarded
mainnet script supplies the verified PoolManager/WETH defaults even when the minimal `.env` omits
them, pins both runtime codehashes, checks chain ID 4663, and runs formatting/tests/build before it
opens Foundry's interactive private-key prompt:

```bash
bash contracts/deploy-mainnet.sh
```

Use `CHECK_ONLY=1 bash contracts/deploy-mainnet.sh` for a no-prompt, no-broadcast preflight.

Enter the private key at Foundry's prompt, then put the deployed address in `EXECUTOR_ADDRESS`.
`open-sniper setup` refuses an executor whose immutable owner is not the configured wallet or whose
immutable PoolManager differs from `V4_POOL_MANAGER`.

Production defaults pinned by the script and Rust config:

```text
V4_POOL_MANAGER=0x8366a39cc670b4001a1121b8f6a443a643e40951
WRAPPED_NATIVE_TOKEN=0x0Bd7D308f8E1639FAb988df18A8011f41EAcAD73
```

The contract is compiled with Solidity 0.8.26, optimizer runs 10,000, Cancun EVM and via-IR. The
constructor also refuses dependencies with no runtime bytecode.

The contract enforces, atomically:

- owner-only calls and callback authentication;
- exact PoolKey/PoolId, hook `extcodehash`, direction, amount, max spend, and block deadline;
- exact-input full consumption and a hard `sqrtPriceLimitX96`;
- optional probe buy → real token receipt → probe sell → real settlement;
- output measured as the owner's actual ERC-20 balance increase;
- `actualReceived >= minAmountOut`, where Rust chose the stricter absolute-price and simulation
  minimum.

A successful sell probe proves only that the transfers and sell worked in that execution state. It
cannot prevent a mutable owner from later pausing, blacklisting, changing tax, upgrading code, or
changing permissions. Strict V1 therefore rejects proxy/delegatecall tokens.

## Dry run

```bash
./target/release/open-sniper 0xTOKEN_ADDRESS --dry-run
```

Dry-run mode performs verified feed decoding, detection, post-launch state construction, the sell
probe simulation, full tick-by-tick swap simulation, risk checks, executor calldata construction,
nonce reservation, and local signing. It prints pool/price/output/guard details and never submits.

## Feed capture replay

Save each raw WebSocket text frame as one JSON line, then run:

```bash
./target/release/open-sniper replay fixtures/feed/capture.json
```

Replay never broadcasts. Captured messages with `signatureV2` are verified exactly as live
messages. Synthetic fixtures may omit the signature only in replay mode. The included fixture uses
placeholder PositionManager `0x0000000000000000000000000000000000000010`; the automated replay
test supplies that address.

```bash
cargo test --test replay
```

## Latency and safety model

After detection there are no balance, nonce, code, metadata, quote, estimation, storage, or other
RPC calls before submission. Nonce, gas, token bytecode/decimals, wallet balance, executor state,
and contract configuration are loaded before waiting. The hot task measures real feed decode,
detection, simulation/risk, encoding/signing, and signal-to-send durations. The identical signed raw
transaction can be sent concurrently to `SEQUENCER_RPC` and `FALLBACK_SUBMIT_RPC`.

Live status/file I/O never runs between signing and submission. The direct sequencer request is
spawned first; structured events are then offered with non-blocking `try_send` to a bounded queue,
and console reporting waits for a submission response. A dedicated OS thread writes JSONL in
64 KiB batches to `logs/open-sniper.jsonl`, flushes every 250 ms, uses mode `0600`, and rotates at
64 MiB to `.jsonl.1`. If the queue is full or the writer has failed, telemetry is dropped and
counted instead of delaying the trade. No private key or signed raw transaction is logged.

Useful production checks:

```bash
tail -f logs/open-sniper.jsonl
jq 'select(.event == "opportunity" or .event == "submission")' logs/open-sniper.jsonl
```

The JSONL records launch/pool/hook/transaction hashes, reject reasons, predicted output,
`signal_to_send_us`, per-endpoint request/response latency, receipt status, gas, spend/received, and
the cumulative dropped-event count. `--verbose` enables synchronous diagnostic tracing and should
not be used for latency-sensitive production runs.

V4 math covers sqrt-price math, TickMath, exact-input swap steps, fees, initialized tick traversal,
and liquidity crossing. Hard maximum-price calculations use integer rational arithmetic; they do not
derive safety from a manipulable current quote or an HTTP price API.

The current implementation intentionally does **not** claim support for Universal Router launches,
creator swaps in the launch transaction, dynamic/return-delta hooks, pre-existing pools, mutable
proxies, arbitrary launchpads, multi-pool routing, multiple wallets, or multiple simultaneous
trades. Those paths fail closed rather than making an unsafe approximation.

For a codehash-trusted static-fee hook, configure `HOOK_CODEHASH`; BUY/SELL hook data default to
empty bytes and only need configuration when that hook requires nonempty data. `HOOK_ADDRESS` is
an optional extra pin. Hook data is decoded and hashed during
startup, so no hook RPC occurs after detection. The executor atomically checks both data hashes and
the hook codehash. Generic hook-data inference is intentionally absent: arbitrary bytes may contain
sender-bound signatures, proofs, deadlines, or referrers, and liquidity hook data need not be valid
swap hook data. The detector accepts ABI-valid liquidity hook data from the observed launch but
never reuses it for BUY or SELL.

## Reproducible hot-path benchmark

Run the benchmark in release mode; its fixture and signing key are synthetic and it never connects
to a network or broadcasts:

```bash
cargo run --release --bin open-sniper-bench -- 20000
```

The report contains min/p50/p95/p99/mean for in-memory feed decoding, raw transaction decoding,
launch detection, real YARD replay/rejection, V4 math, sell-probe risk paths, hook-data sizes,
non-blocking telemetry enqueue, encoding/signing, and combined pipelines. A second read-only benchmark measures signed live-feed
decode and warm public/sequencer endpoint RTT:

```bash
cargo run --release --bin open-sniper-feed-bench -- 20
```

It submits only deliberately invalid empty bytes for the endpoint health/RTT probe; no transaction
can be broadcast. Full results and limitations are in
[docs/BENCHMARK_2026-08-12.md](docs/BENCHMARK_2026-08-12.md).

## Verification

```bash
cargo fmt --check
cargo clippy --all-targets --all-features
cargo test
cargo build --release

cd contracts
forge fmt --check
forge test
forge build
```
