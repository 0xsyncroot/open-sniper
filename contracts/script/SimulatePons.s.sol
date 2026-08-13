// SPDX-License-Identifier: MIT
pragma solidity 0.8.26;

import { OpenSnipeExecutor, IPoolManager, IERC20Minimal, IArbSys } from "../OpenSnipeExecutor.sol";

interface VmPonsFork {
    function deal(address account, uint256 newBalance) external;
    function mockCall(address callee, bytes calldata data, bytes calldata returnData) external;
    function startPrank(address sender) external;
    function stopPrank() external;
}

interface IPonsStateView {
    function getSlot0(bytes32 poolId)
        external
        view
        returns (uint160 sqrtPriceX96, int24 tick, uint24 protocolFee, uint24 lpFee);
}

/// @notice Exercises the v0.2 executor against a real graduated Pons V2 pool.
/// It deploys only inside the fork and must never be run with --broadcast.
contract SimulatePons {
    VmPonsFork private constant vm =
        VmPonsFork(address(uint160(uint256(keccak256("hevm cheat code")))));

    IPoolManager private constant POOL_MANAGER =
        IPoolManager(0x8366a39CC670B4001A1121B8F6A443A643e40951);
    IPonsStateView private constant STATE_VIEW =
        IPonsStateView(0xF3334192D15450CdD385c8B70e03f9A6bD9E673b);
    address private constant WETH = 0x0Bd7D308f8E1639FAb988df18A8011f41EAcAD73;
    address private constant FACTORY = 0x7eD598BcEf8bd9Edd8C97A195C6d13f40801EC7e;
    address private constant HOOK = 0xE5e702641Ea86F4ae6cC3cDaeD2B886f976Be044;
    address private constant TOKEN = 0xc8af2cC77bAe2274Ff7f8949e01E6C58f7a9c00d;
    bytes32 private constant FACTORY_CODEHASH =
        0x89a27da6f703e0a7cdd4f233e7cb57604ff75b164530962d3ff7cf8483a67d84;
    bytes32 private constant HOOK_CODEHASH =
        0xc21b1e6c1b45403e81a581f22ed6d9c747997af1cfdac1b1dc9f4b1d346a10db;
    address private constant FORK_OWNER = address(0xBEEF);

    event PonsForkSimulation(bytes32 indexed poolId, uint256 spent, uint256 received);

    function run() external {
        require(FACTORY.codehash == FACTORY_CODEHASH, "factory codehash changed");
        require(HOOK.codehash == HOOK_CODEHASH, "hook codehash changed");

        bytes memory recordCall = abi.encodeWithSignature("getLaunchedToken(address)", TOKEN);
        (bool ok, bytes memory factoryRecord) = FACTORY.staticcall(recordCall);
        require(ok && factoryRecord.length == 15 * 32, "bad Pons record");
        uint256 phase;
        assembly ("memory-safe") {
            phase := mload(add(factoryRecord, 0x160))
        }
        require(phase == 2, "token is not PoolCreated");

        IPoolManager.PoolKey memory key = IPoolManager.PoolKey({
            currency0: address(0),
            currency1: TOKEN,
            fee: 0,
            tickSpacing: 200,
            hooks: HOOK
        });
        bytes32 poolId = keccak256(abi.encode(key));
        (uint160 currentSqrtPriceX96,,,) = STATE_VIEW.getSlot0(poolId);
        require(currentSqrtPriceX96 != 0, "pool does not exist");
        // Paying currency0 to buy currency1 is zeroForOne and moves sqrt down.
        // This is an intentionally broad 30% circuit breaker for integration only.
        uint160 limit = uint160(uint256(currentSqrtPriceX96) * 877 / 1_000);
        uint128 amountIn = 0.01 ether;
        uint256 l2Block = block.number;
        vm.mockCall(address(100), abi.encodeCall(IArbSys.arbBlockNumber, ()), abi.encode(l2Block));

        vm.deal(FORK_OWNER, 1 ether);
        vm.startPrank(FORK_OWNER);
        OpenSnipeExecutor executor = new OpenSnipeExecutor(POOL_MANAGER, WETH);
        uint256 ethBefore = FORK_OWNER.balance;
        uint256 tokenBefore = IERC20Minimal(TOKEN).balanceOf(FORK_OWNER);
        OpenSnipeExecutor.SnipeParams memory params = OpenSnipeExecutor.SnipeParams({
            poolKey: key,
            zeroForOne: true,
            amountIn: amountIn,
            minAmountOut: 1,
            sqrtPriceLimitX96: limit,
            maxBlockNumber: l2Block + 1,
            maxSpend: amountIn,
            expectedPoolId: poolId,
            expectedHookCodeHash: HOOK_CODEHASH,
            expectedBuyHookDataHash: keccak256(""),
            expectedSellHookDataHash: keccak256(""),
            enableSellProbe: true,
            sellProbeBps: 50,
            minProbeReturnBps: 9_000,
            buyHookData: "",
            sellHookData: ""
        });
        executor.snipe{ value: amountIn }(params);
        uint256 received = IERC20Minimal(TOKEN).balanceOf(FORK_OWNER) - tokenBefore;
        uint256 spent = ethBefore - FORK_OWNER.balance;
        vm.stopPrank();

        require(received != 0, "no token received");
        emit PonsForkSimulation(poolId, spent, received);
    }
}
