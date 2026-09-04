# Spec: Base Uniswap V3 launch sniper

Status: implemented and Base-fork tested; production deploy/provider/canary gate remains.

## Scope and priorities

| Decision | Ratified behavior |
|---|---|
| Priority | Speed first, fund safety second, fee efficiency third |
| Chain/protocol | Base mainnet 8453, Uniswap V3 only |
| Signal | Atomic `newFlashblockTransactions(true)` with full status/logs; `pendingLogs` is filtered health signal |
| Pair | Dynamic target from CLI, paired only with canonical native Base USDC |
| Launch | First observed `Mint` leaving non-zero active liquidity |
| Buy | Owner-only custom executor calling `IUniswapV3Pool.swap` directly |
| Fee | Adaptive by default with hard caps; fixed priority override supported |
| Compatibility | No executor V1/V2 compatibility because no Base executor was deployed |

Robinhood V4 and SeaDrop flows stay independent.

## Pipeline

```text
startup RPC preload
  ├─ verify chain/executor/target/nonce/ETH+USDC balances
  ├─ exact USDC approval to executor and receipt before watch
  ├─ Factory feeAmountTickSpacing + CREATE2/getPool + slot0/liquidity
  ├─ background head/nonce/balance/fee/L1/operator snapshots
  └─ persistent submit workers + keepalive

newFlashblockTransactions(true) result
  → strict status/identity/cursor checks
  → atomically apply all Initialize/Mint/Burn/Swap logs on cloned state
  → V3 exact-input risk simulation
  → leader/top-5 competitive fee decision under hard ETH caps
  → local EIP-1559 sign
  → persistent primary/fallback submit fan-out
  → receipt watcher
```

No synchronous RPC is allowed from receipt of an acceptable `Mint` through submission enqueue.

## Feed and state rules

1. Precompute each candidate pool from `factory`, sorted USDC/target, fee and init-code hash.
2. Query `feeAmountTickSpacing(fee)` at startup. Skip disabled fees; support enabled custom fees.
3. Subscribe filtered `pendingLogs` for provider health and atomic
   `newFlashblockTransactions(true)` for decisions.
4. Require successful transaction status plus matching `blockNumber`, `transactionHash`,
   `transactionIndex`, strictly increasing `logIndex` on all atomic logs.
5. Decode canonical ABI widths/sign extension. Malformed logs are rejected without stopping the
   daemon or mutating state.
6. Use exact `Mint.amount` (`uint128`), never NPM desired amounts.
7. Apply checked liquidity accounting. A candidate is emitted only when active liquidity is nonzero.
8. Ignore duplicate/out-of-order cursors. Reject logs lagging canonical head beyond
   `V3_MAX_FEED_LAG_BLOCKS`.
9. Atomic-feed disconnect pauses decisions. Reconnect preloads canonical state and aborts if liquidity
   became active while disconnected.
10. Risk-rejected mints may be followed by another candidate only inside
    `V3_LAUNCH_WINDOW_BLOCKS`.

Legacy calldata detector remains available for fixture/replay coverage but is not the runtime signal.

## Risk simulation

- V3 swap fee is pool fee in pips, with no V4 protocol-nibble packing.
- Exact-input math follows V3 rounding semantics across initialized ticks.
- `sqrtPriceLimitX96` derives from launch price and max premium.
- Enforce depth probe, max ticks crossed, average premium, final impact and simulation tolerance.
- Optional sell-probe simulates probe buy, full probe sell and main buy atomically.
- `minAmountOut` is max of absolute launch-price guard and tolerant simulated output.

## Fee and nonce policy

Adaptive snapshot refreshes every second:

```text
marketPriority = max(eth_maxPriorityFeePerGas, max p95 reward over 20 blocks, floor)
priorityFee     = marketPriority * 1.10
maxFee          = 2 * nextBaseFee + priorityFee
worstCaseFee    = gasLimit * maxFee + L1FeeUpperBound(512) + operatorFee(gasLimit)
```

- Adaptive bid over `V3_PRIORITY_FEE_CAP_WEI` rejects; it is not silently clamped.
- Optional `V3_MAX_FEE_PER_GAS_WEI` must be at least the computed max fee.
- Live mode requires `V3_MAX_TX_FEE_WEI`; adaptive live mode also requires priority cap.
- Wallet balance must cover buy amount plus worst-case fee.
- Read, primary submit and fallback pending nonces must match; latest must equal pending at startup.
- Background nonce drift or a chain/fee snapshot older than three seconds aborts submission.
- Keep the last 512 observed effective priority fees. Try leader +10%; if that exceeds the hard
  priority/maxFee/total-ETH caps, bid the cap only when estimated rank remains top 5. Rank 6+
  rejects. This cannot reorder a transaction already preconfirmed by Base.

Fixed mode uses `V3_PRIORITY_FEE_PER_GAS_WEI`, while keeping max-fee and total-fee guards.

## Executor interface and invariants

```solidity
function snipe(
    address pool,
    address expectedTokenOut,
    uint256 amountIn,
    uint256 minAmountOut,
    uint160 sqrtPriceLimitX96,
    uint64 maxBlockNumber,
    uint32 probeConfig
) external onlyOwner;
```

- Native USDC exact approval is completed before watch; snipe has `msg.value=0`, calldata 228 bytes.
- Pool must have code, pair exactly native USDC/expected target, and match Factory.
- Direction/token output/fee are derived on-chain.
- Current `slot0` must place price limit on the correct side and within V3 bounds.
- Transient slots hold expected pool and expected input token during callback.
- Callback requires exactly one positive delta and transfers only the expected input token.
- Main exact-input partial fill and zero output revert.
- Optional packed probe config: high 16 bits sell-probe bps, low 16 bits minimum return bps.
- Probe requires exact token delta and minimum USDC return; transfer-tax/sell block reverts.
- Owner token balance delta must meet non-zero `minAmountOut`.
- USDC probe remainder refunds to owner; `block.number` enforces deadline.
- Build target is Cancun because executor uses EIP-1153.

## Required configuration

| Variable | Rule/default |
|---|---|
| `V3_EXECUTOR` | Required |
| `V3_FEED` | Optional filtered-health WSS with `pendingLogs`; defaults to atomic feed |
| `V3_SHADOW_FEED` | Atomic WSS with `newFlashblockTransactions(true)`; may fall back to `V3_FEED` |
| `V3_RPC_URL` | Default Base preconf endpoint |
| `V3_SUBMIT_RPC` | Default Base preconf endpoint |
| `V3_FALLBACK_RPC` | Optional |
| `V3_BUY_AMOUNT_USDC` | USDC decimal amount; CLI `--buy-amount` overrides |
| `V3_USDC` | Canonical native Base USDC only |
| `V3_ALLOWED_FEES` | `100,500,3000,10000`; custom values allowed if Factory enables them |
| `V3_FEE_MODE` | `adaptive` default or `fixed` |
| `V3_PRIORITY_FEE_FLOOR_WEI` | Adaptive floor, default 1,000,000 wei |
| `V3_PRIORITY_FEE_CAP_WEI` | Required for adaptive live mode |
| `V3_PRIORITY_FEE_PER_GAS_WEI` | Required for fixed mode |
| `V3_MAX_TX_FEE_WEI` | Required for all live modes |
| `V3_MAX_BLOCK_DELAY` | Default 1 block |
| `V3_MAX_FEED_LAG_BLOCKS` | Default 1 block |
| `V3_LAUNCH_WINDOW_BLOCKS` | Default 2 blocks |

## Verification requirements

- Rust: strict feed fixtures, event transitions, custom fee, CREATE2, risk/fee, ABI/signing.
- Differential: at least 256 deterministic cases in each direction against independent BigUint
  one-range formulas, exact match for sqrt price/output/fee.
- Foundry mock-token: buy, exact approval, target binding, probe, FoT, sell-block, partial fill,
  callback, Factory, owner, deadline, min-out and price-limit.
- Fork: native USDC→WETH through canonical Base Factory/V3 core pool.
- Benchmark: release-mode simulated full atomic transaction → detect → risk → sign, reporting
  min/p50/p95/p99/mean and exact-match count.
- Quality gates: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`,
  `cargo test --all-targets`, `forge fmt --check`, `forge test -vv`.

## Non-goals and remaining production gate

- No Base Uniswap V4 or multi-hop/Universal Router.
- No same-transaction target deployment; target bytecode must exist at startup.
- No promise that atomic sell-probe detects every conditional honeypot.
- No automatic replacement/tip ladder.
- Local mock gas is not canonical V3 core gas.
- Before real funds: deploy/verify executor, require provider ACK for the atomic subscription
  (`pendingLogs` is recommended health coverage), measure production-region RTT, dry-run and small
  canary. Public WSS and the tested dRPC key did not expose the required subscription extensions
  on 2026-08-28.
