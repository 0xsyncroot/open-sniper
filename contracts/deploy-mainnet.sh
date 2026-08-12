#!/usr/bin/env bash
set -euo pipefail

RPC_DEPLOY_URL="${RPC_URL:-https://rpc.mainnet.chain.robinhood.com}"
POOL_DEPLOY_ADDRESS="${V4_POOL_MANAGER:-0x8366a39cc670b4001a1121b8f6a443a643e40951}"
WETH_DEPLOY_ADDRESS="${WRAPPED_NATIVE_TOKEN:-0x0Bd7D308f8E1639FAb988df18A8011f41EAcAD73}"

EXPECTED_POOL_CODEHASH="0xbd3881180b547f5fe817545743cfb4343e96b1bc6640dcd70c106b0066e95626"
EXPECTED_WETH_CODEHASH="0x5706be52f64875fee65a2cec0d80e47a23d8793cbe85d214b48445e2d05f5353"

require_codehash() {
    local label="$1"
    local address="$2"
    local expected="$3"
    local code
    local actual
    code="$(cast code "$address" --rpc-url "$RPC_DEPLOY_URL")"
    if [[ "$code" == "0x" ]]; then
        echo "[FAIL] $label has no runtime code at $address" >&2
        exit 1
    fi
    actual="$(printf '%s' "$code" | cast keccak)"
    if [[ "${actual,,}" != "${expected,,}" ]]; then
        echo "[FAIL] $label codehash mismatch: expected $expected, got $actual" >&2
        exit 1
    fi
    echo "[OK] $label $address ($actual)"
}

if [[ "$(cast chain-id --rpc-url "$RPC_DEPLOY_URL")" != "4663" ]]; then
    echo "[FAIL] RPC is not Robinhood Chain Mainnet (chain ID 4663)" >&2
    exit 1
fi
echo "[OK] Robinhood Chain Mainnet (4663)"
require_codehash "V4 PoolManager" "$POOL_DEPLOY_ADDRESS" "$EXPECTED_POOL_CODEHASH"
require_codehash "Wrapped native token" "$WETH_DEPLOY_ADDRESS" "$EXPECTED_WETH_CODEHASH"

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"
forge fmt --check
forge test
forge build --sizes

if [[ "${CHECK_ONLY:-0}" == "1" ]]; then
    echo "READY TO DEPLOY (CHECK_ONLY=1, no transaction sent)"
    exit 0
fi

echo "Deploying OpenSnipeExecutor; enter the owner wallet private key at the Foundry prompt."
forge create OpenSnipeExecutor.sol:OpenSnipeExecutor \
    --rpc-url "$RPC_DEPLOY_URL" \
    --interactive \
    --broadcast \
    --constructor-args "$POOL_DEPLOY_ADDRESS" "$WETH_DEPLOY_ADDRESS"
