---
name: open-sniper
description: Operate the open-sniper Rust CLI for low-latency Robinhood Chain Uniswap V4 launch buys and fully on-chain OpenSea SeaDrop public mints on Robinhood, Base, or Shape. Use when an operator asks an agent to configure, validate, dry-run, start, monitor, or diagnose open-sniper while keeping the private key out of prompts, command arguments, process listings, and logs.
---

# Open Sniper

Operate the existing `open-sniper` binary. Do not implement trading logic, invent pool/hook data, use
OpenSea APIs, or expose signing secrets.

## Non-negotiable safety rules

- Never ask the user to paste a private key into chat.
- Never pass a raw key as an argument, print it, inspect it, or include it in logs. Do not run `cat`,
  `sed`, `head`, `tail`, `xxd`, `wc`, or shell tracing against the key file.
- Prefer `--private-key-file`. Pass only a provisioned secret-file path. The CLI requires a regular,
  non-symlink file no larger than 1 KiB and mode `0600` on Unix.
- If no key file is provisioned, allow the CLI to consume an already-injected `PRIVATE_KEY`. Never
  construct `PRIVATE_KEY=... command` from conversation text.
- Treat live sniping/minting as a value-transferring action. Broadcast only when the user explicitly
  requested a live transaction and supplied or approved the chain, target, quantity/amount, and hard
  price/spend limit. Otherwise use dry-run or setup.
- Never weaken a rejection, retry a submitted transaction automatically, or start two processes for
  the same wallet/target. Report the reason and stop.
- Never claim success from `DETECTED`, `ANALYZING`, or `SUBMITTED`. Report `CONFIRMED` as confirmed;
  report a hash as submitted/pending until a receipt arrives.

## Resolve the binary and key source

Resolve the executable in this order:

1. Use the non-secret `OPEN_SNIPER_BIN` path when configured.
2. Use `open-sniper` from `PATH`.
3. Use `./target/release/open-sniper` when operating from the repository root.
4. If none exists, stop and ask the operator to run `make build`; do not compile during a live launch
   window.

Resolve signing credentials in this order:

1. Use `--private-key-file "$OPEN_SNIPER_KEY_FILE"` when the non-secret path variable is configured.
2. Use an operator-provided secret-file path when one was explicitly supplied.
3. Otherwise omit the option and let the CLI use its existing `PRIVATE_KEY` environment/.env source.
4. If neither exists, stop and tell the operator to provision one out of band. Do not request its
   contents.

The secret file prevents accidental disclosure through argv and logs. It does not isolate the key
from a malicious agent running as the same OS user. Use a dedicated service account, systemd
credentials, or a restricted service wrapper when that stronger boundary is required.

## Choose the operation

- For an ERC-20 launch pool buy, use the V4 workflow.
- For an NFT collection public mint through canonical SeaDrop, use the OpenSea workflow.
- For configuration or connectivity checks, use V4 `setup` only. The mint command performs its own
  chain/collection/SeaDrop preload checks.
- For an offline V4 feed fixture, use `replay`; it never broadcasts.

## Run a Robinhood V4 snipe

Require:

- target token contract address;
- buy amount in ETH, from `--buy-amount` or `BUY_AMOUNT_ETH`;
- deployed owner-compatible executor, from `--executor` or `EXECUTOR_ADDRESS`;
- signing key source.

Run setup before a live session. With a secret file and explicit public parameters:

```bash
open-sniper \
  --private-key-file /run/secrets/open-sniper.key \
  --buy-amount 0.10 \
  --executor 0xEXECUTOR \
  setup
```

Require `READY`. Then use one of:

```bash
# Dry-run: wait, detect, simulate and sign, but never broadcast.
open-sniper --private-key-file /run/secrets/open-sniper.key \
  --buy-amount 0.10 --executor 0xEXECUTOR 0xTOKEN --dry-run

# Live: only after explicit user authorization.
open-sniper --private-key-file /run/secrets/open-sniper.key \
  --buy-amount 0.10 --executor 0xEXECUTOR 0xTOKEN
```

Do not ask the user for pool address, hook address, hookData, fee, tick spacing, or direction. The
binary derives these from launch/add-liquidity calldata. If the binary rejects an unknown swap-enabled
hook or unsupported launch path, report that exact reason; do not guess hookData or bypass policy.
`KNOWN_TOKEN_CODEHASHES` is not required and should not be configured.

## Run an OpenSea SeaDrop mint

Require:

- collection contract address;
- chain: `robinhood`, `base`, or `shape`;
- quantity;
- hard maximum unit price in ETH;
- signing key source.

The V4 executor is not used for minting. Run:

```bash
# Dry-run.
open-sniper --private-key-file /run/secrets/open-sniper.key \
  mint 0xCOLLECTION --chain robinhood --quantity 1 --max-price 0.01 --dry-run

# Live: only after explicit user authorization.
open-sniper --private-key-file /run/secrets/open-sniper.key \
  mint 0xCOLLECTION --chain robinhood --quantity 1 --max-price 0.01
```

Use `--max-price` as a hard per-NFT ceiling. Never substitute the detected on-chain price for the
operator's ceiling. Do not call OpenSea or external price APIs. The CLI reads canonical SeaDrop and
collection state on-chain and sends an exact-value transaction.

## Replay and diagnose

Replay saved V4 feed data without broadcasting:

```bash
open-sniper --private-key-file /run/secrets/open-sniper.key \
  --buy-amount 0.10 --executor 0xEXECUTOR \
  replay fixtures/feed/normal_launch.json
```

When monitoring a long-running process:

- Keep the existing process/session alive; do not launch duplicates.
- Report transitions: `WAITING`, `DETECTED`, `ANALYZING`, `REJECTED`, `SUBMITTING`, `SUBMITTED`,
  `CONFIRMED`, or `REVERTED`.
- On `REJECT`, quote the concise reason and leave policy unchanged.
- On `ERROR`, report the command with all secret values omitted, the error, and whether anything was
  submitted.
- Use `logs/open-sniper.jsonl` only for diagnosis/latency evidence. Never infer a fill from telemetry
  without a confirmed receipt.

## Report before live execution

Present this non-secret summary and obtain authorization when it was not already explicit:

```text
Action: V4 SNIPE | OPENSEA MINT
Chain: robinhood | base | shape
Target: 0x...
Maximum spend: ... ETH
Quantity: ...                 # mint only
Executor: 0x...               # V4 only
Mode: LIVE
Key source: secret file | pre-injected environment
```

Never include the private key, signed raw transaction, environment dump, or secret-file contents in
the summary.
