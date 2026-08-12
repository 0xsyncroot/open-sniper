# Replay fixtures

`standard_position_manager_launch.json` is an intentionally unsigned offline fixture. It contains a
Nitro `L2Message` batch with one EIP-1559 transaction calling PositionManager at
`0x0000000000000000000000000000000000000010`. The launch initializes native/token
`0x0000000000000000000000000000000000000020` at tick 0 and mints an active range.

Live feed messages are always signature-verified. Unsigned messages are accepted only by the
offline `replay` command so deterministic synthetic fixtures do not require a production sequencer
key.

`yard_native_pool_launch.json` wraps the exact signed EIP-1559 bytes reconstructed from Robinhood
Chain transaction
`0x8d4339a1e89b11afeddc0f41b78cd49ae334f83c5faab6669975cae270817df3`.
Its transaction hash is asserted during testing. Only the surrounding feed envelope is synthetic
and unsigned. The fixture exercises the real `MINT_POSITION + SETTLE_PAIR + SWEEP` action sequence
and must fail closed because the minted range is not active at the initialized price.
