# Open Sniper

Low-latency Rust CLI for Uniswap V4 launch buys and fully on-chain OpenSea SeaDrop public mints.

```bash
./target/release/open-sniper 0xTOKEN_ADDRESS
```

Vietnamese usage and algorithm guide: [docs/HUONG_DAN_VI.md](docs/HUONG_DAN_VI.md).
AWS notes: [docs/AWS_DEPLOY_VI.md](docs/AWS_DEPLOY_VI.md).
OpenSea mint guide: [docs/MINT_OPENSEA_VI.md](docs/MINT_OPENSEA_VI.md).
OpenClaw/agent skill guide: [docs/AGENT_SKILL_VI.md](docs/AGENT_SKILL_VI.md).

## OpenSea public mint

The mint path calls canonical SeaDrop directly from the configured wallet. It does not use an API,
browser, V4 executor or remote signer.

```bash
# Robinhood Chain (default)
./target/release/open-sniper mint 0xCOLLECTION --max-price 0.01

# Base or Shape scheduled public drop
./target/release/open-sniper mint 0xCOLLECTION --chain base --max-price 0.01
./target/release/open-sniper mint 0xCOLLECTION --chain shape --max-price 0.01

# Never broadcast
./target/release/open-sniper mint 0xCOLLECTION --max-price 0.01 --dry-run
```

`--max-price` is the hard unit-price ceiling in ETH; it can instead be set once as
`MINT_MAX_UNIT_PRICE_ETH`. If a public drop is already configured, the tool reads its price, schedule,
wallet limit, supply and fee-recipient policy on startup, then prebuilds the exact-value transaction.
An on-chain price change makes SeaDrop revert because `msg.value` must equal `quantity × mintPrice`.

Robinhood activation transactions are detected from the signed Nitro feed and submitted directly to
the sequencer. Base uses its preconfirmation submission endpoint; sniping a not-yet-configured Base
activation requires `MINT_FEED` from a Flashblocks-aware WSS provider. Shape currently uses the
already-configured on-chain `startTime` path because there is no equivalent default public low-latency
feed. The three chains share ABI/guards/signing but keep separate transport and fee policy.

## What the default path supports

- canonical V4 `PositionManager` initialize + add-liquidity, in one or two transactions;
- the same PositionManager calldata nested inside a generic `execute(...)`/smart-account wrapper;
- Pons V2 native/WETH graduation through its dedicated local-state adapter;
- native/WETH ↔ target, one pool, exact-input buy, one wallet and one trade;
- zero hook and nonzero hooks without swap permissions automatically;
- preconfigured static swap hooks, plus the built-in Pons return-delta hook adapter.

The engine derives the complete `PoolKey` from launch calldata. Pool, fee, tick spacing, hook address,
direction and liquidity ranges are not user inputs. Launchers that construct PositionManager calls
entirely inside contract bytecode still require a small dedicated adapter; arbitrary Universal Router,
dynamic-fee and unknown return-delta behavior are not guessed.

## Install and run

Requirements: Rust stable, Foundry for contract build/deployment, and a funded Robinhood Chain wallet.

```bash
cp .env.example .env
# Fill PRIVATE_KEY, BUY_AMOUNT_ETH and EXECUTOR_ADDRESS

make build
./target/release/open-sniper setup
./target/release/open-sniper 0xTOKEN_ADDRESS
```

For automation/agents, keep the key out of arguments, process listings and logs. Put it in a
mode-`0600` secret file (preferably under `/run/secrets`) and pass only its path; public V4 values may
be passed directly:

```bash
./target/release/open-sniper \
  --private-key-file /run/secrets/open-sniper.key \
  --buy-amount 0.10 \
  --executor 0xEXECUTOR \
  0xTOKEN_ADDRESS
```

Arguments override `.env`; omitted arguments continue to use `PRIVATE_KEY`, `BUY_AMOUNT_ETH` and
`EXECUTOR_ADDRESS`. A raw `--private-key 0x...` option is intentionally not available because it
would expose the secret through shell history and the OS process list. OpenSea uses the same safe key
source:

```bash
./target/release/open-sniper --private-key-file /run/secrets/open-sniper.key \
  mint 0xCOLLECTION --max-price 0.01
```

Useful commands:

```bash
./target/release/open-sniper 0xTOKEN_ADDRESS --dry-run
./target/release/open-sniper 0xTOKEN_ADDRESS --verbose
./target/release/open-sniper replay fixtures/feed/normal_launch.json
make check
make test
```

`--dry-run` follows detection, local simulation, risk calculation, transaction encoding and signing,
but never broadcasts. Normal mode sends a signed transaction, so run `setup` first.

## Minimal configuration

```env
PRIVATE_KEY=
BUY_AMOUNT_ETH=0.10
EXECUTOR_ADDRESS=
```

Robinhood endpoints, chain ID, official V4 addresses, WETH, gas ceiling and balanced risk defaults are
compiled in. Startup verifies the live chain and deployed code before waiting. Advanced overrides are
in [.env.advanced.example](.env.advanced.example); they are not needed for the common path.

If an old `.env` overrides `RPC_URL` and `setup` reports that `eth_getCode` is unavailable, remove that
override or set `RPC_URL=https://rpc.mainnet.chain.robinhood.com`.

The private key is parsed and used only in process memory, zeroized on drop, never sent to RPC and
never written to telemetry. Signed raw transactions are not logged.

## Executor deployment

The deployed executor address must be owned by the same wallet as `PRIVATE_KEY`.

```bash
cd contracts
CHECK_ONLY=1 bash deploy-mainnet.sh
bash deploy-mainnet.sh
```

Copy Foundry's `Deployed to:` value into `EXECUTOR_ADDRESS`. The script validates chain ID and pinned
PoolManager/WETH runtime code before deployment. The current `snipe` ABI remains compatible with the
previous deployed executor; redeploying the current source additionally enables unpinned hooks whose
address has no V4 swap permission bits.

## Safety policy

The default policy deliberately does not require `KNOWN_TOKEN_CODEHASHES`, a known launch factory or LP-lock
proof. Acceptance is based on the trade state that can be calculated and enforced:

1. Reconstruct the post-launch pool locally from initialize and liquidity calldata.
2. Require active liquidity and simulate a depth probe of `2 × BUY_AMOUNT_ETH` inside the hard price
   boundary.
3. Simulate the optional atomic 0.5% buy/sell probe and the main buy.
4. Reject if average price premium or final price impact exceeds 10%, or more than 8 initialized ticks
   are crossed.
5. Set `minAmountOut = max(absolute-price minimum, 98% of simulated output)` and calculate the matching
   `sqrtPriceLimitX96`.
6. The executor checks owner, PoolKey/PoolId, hook policy, amount, max spend, L2 deadline, full input
   consumption, hard sqrt-price limit and the owner's real token balance increase. Any failed check
   reverts the whole transaction.

This protects against thin liquidity, a price move before execution, partial fill, many transfer-tax
behaviors and a sell failure in the current execution state. It cannot prove that the launch seed price
itself is economically fair for an arbitrary direct pool, nor prevent an administrator from changing a
mutable token later. Pons has a stronger independent curve reference; a generic direct launch does not.

Unknown swap-enabled hooks remain fail-closed unless their codehash and required BUY/SELL `hookData`
were loaded before waiting. Discovering arbitrary hookData after detection is neither reliable nor a
latency-safe operation; known bytes are decoded and hashed at startup and add only calldata-copy cost.

## Latency design and telemetry

After launch detection the hot path performs no balance, nonce, code, metadata, quoter, estimate-gas or
database request. It decodes, simulates, patches a prebuilt EIP-1559 template, signs locally and launches
submission on a warm sequencer HTTP client. Receipt work runs separately.

Structured JSONL telemetry is enabled by default at `logs/open-sniper.jsonl`. The hot task uses bounded
`try_send`; if the queue is full, telemetry is dropped rather than delaying the trade. Records include
decode/detect/risk/encode-sign/signal-to-send timings, decision details, submission RTT and receipt data.

Run reproducible local and network benchmarks with:

```bash
cargo run --release --bin open-sniper-bench
cargo run --release --bin open-sniper-feed-bench
cargo run --release --bin open-sniper-mint-bench
# Requires BASE_FLASHBLOCKS_WSS from a working Flashblocks-aware provider:
cargo run --release --bin open-sniper-mint-feed-bench
```

Latest measured results and machine details are in
[docs/BENCHMARK_2026-08-12.md](docs/BENCHMARK_2026-08-12.md). Numbers are runtime measurements, not
hard-coded claims.

## Validation

```bash
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
cargo build --release

cd contracts
forge fmt --check
forge test
forge build --sizes
```

This software can spend real funds. Review configuration, use `--dry-run`, and start with a small amount.
