// SPDX-License-Identifier: MIT
pragma solidity 0.8.26;

import { OpenSnipeV3Executor } from "../OpenSnipeV3Executor.sol";

interface VmDeploy {
    function startBroadcast() external;
    function stopBroadcast() external;
    function envOr(string calldata name, address defaultValue) external view returns (address);
}

/// @notice Deploys OpenSnipeV3Executor(factory, native Base USDC); owner = msg.sender.
/// Base defaults: Factory 0x3312…FDfD, USDC 0x8335…2913
///
/// forge script script/DeployV3Executor.s.sol:DeployV3Executor --rpc-url $RPC --broadcast
contract DeployV3Executor {
    VmDeploy private constant vm = VmDeploy(address(uint160(uint256(keccak256("hevm cheat code")))));

    function run() external returns (OpenSnipeV3Executor executor) {
        address factory =
            vm.envOr("V3_FACTORY", address(0x33128a8fC17869897dcE68Ed026d694621f6FDfD));
        address usdc = vm.envOr("V3_USDC", address(0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913));
        vm.startBroadcast();
        executor = new OpenSnipeV3Executor(factory, usdc);
        vm.stopBroadcast();
    }
}
