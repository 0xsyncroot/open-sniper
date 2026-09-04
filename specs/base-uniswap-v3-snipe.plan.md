# Implementation record: Base Uniswap V3 sniper

Spec: `specs/base-uniswap-v3-snipe.md`.

| Workstream | Status | Result |
|---|---|---|
| Event feed | Complete | Full transaction atomic authority; filtered pendingLogs health; ACK/cursors/reconnect |
| Detector/state | Complete | Exact V3 events, custom tick spacing, checked Mint/Burn/Swap transitions |
| Risk/simulator | Complete | Exact-input multi-range sim and atomic probe analysis |
| Fee/nonce | Complete | Leader/top-5 adaptive bid, live ETH caps, Base L1/operator components, nonce checks |
| Submit path | Complete | Persistent fan-out workers, warm connections, one JSON serialization per tx |
| Executor | Complete | Native USDC transferFrom, target/factory/slot0 guards, EIP-1153 callback context |
| Tests | Complete locally | Rust differential/atomic/fee fixtures and 16 V3 Foundry mock tests |
| Benchmark | Complete locally | `open-sniper-v3-bench`, deterministic exact-match and percentile report |
| Docs/config | Complete | Vietnamese audit/runbook, spec and example env |
| Base fork | Complete | Canonical Base USDC/WETH 0.05% V3 core swap passes on mainnet fork |
| Provider/live | Blocked externally | Tested public/dRPC WSS lack required extensions; needs production Flashblocks WSS |

Production handoff remains gated on a provider that ACKs the atomic Flashblocks subscription
(`pendingLogs` is recommended health coverage), production-region probe, deploy/verify, dry-run
and a low-value canary. Passing the Base fork does not remove those gates.
