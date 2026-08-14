# Mint replay fixtures

`robinhood_multiconfigure_activation.json` is a historical Robinhood Mainnet transaction captured
from the official RPC on 2026-08-14. It configures a real canonical SeaDrop public stage and restricted
OpenSea fee recipient. Tests and benchmarks decode the stored calldata only; replay never broadcasts.
