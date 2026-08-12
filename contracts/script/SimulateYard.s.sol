// SPDX-License-Identifier: MIT
pragma solidity 0.8.26;

import { OpenSnipeExecutor, IPoolManager, IERC20Minimal, IArbSys } from "../OpenSnipeExecutor.sol";

interface VmFork {
    function deal(address account, uint256 newBalance) external;
    function envOr(string calldata name, address defaultValue) external returns (address value);
    function mockCall(address callee, bytes calldata data, bytes calldata returnData) external;
    function startPrank(address sender) external;
    function stopPrank() external;
}

interface IStateView {
    function getSlot0(bytes32 poolId)
        external
        view
        returns (uint160 sqrtPriceX96, int24 tick, uint24 protocolFee, uint24 lpFee);
}

/// @notice Read-only fork simulation for the YARD native pool observed on 2026-08-12.
/// Run without --broadcast. A stale/changed pool intentionally makes the script revert.
contract SimulateYard {
    VmFork private constant vm = VmFork(address(uint160(uint256(keccak256("hevm cheat code")))));

    IPoolManager private constant POOL_MANAGER =
        IPoolManager(0x8366a39CC670B4001A1121B8F6A443A643e40951);
    IStateView private constant STATE_VIEW = IStateView(0xF3334192D15450CdD385c8B70e03f9A6bD9E673b);
    address private constant WETH = 0x0Bd7D308f8E1639FAb988df18A8011f41EAcAD73;
    address private constant YARD = 0xE3FA12dA7fa026B21817f16622E8AE48fA785166;
    address private constant FORK_OWNER = address(0xBEEF);

    event ForkSimulation(bytes32 indexed poolId, uint256 spent, uint256 received);

    function run() external {
        address deployedExecutor = vm.envOr("FORK_EXECUTOR_ADDRESS", address(0));
        address forkOwner = FORK_OWNER;
        OpenSnipeExecutor executor;
        if (deployedExecutor != address(0)) {
            executor = OpenSnipeExecutor(payable(deployedExecutor));
            forkOwner = executor.owner();
            require(address(executor.poolManager()) == address(POOL_MANAGER), "wrong pool manager");
            require(executor.wrappedNative() == WETH, "wrong wrapped native");
        }

        vm.deal(forkOwner, 1 ether);
        vm.startPrank(forkOwner);
        uint256 ethBefore = forkOwner.balance;
        if (deployedExecutor == address(0)) {
            executor = new OpenSnipeExecutor(POOL_MANAGER, WETH);
        }
        IPoolManager.PoolKey memory key = IPoolManager.PoolKey({
            currency0: address(0),
            currency1: YARD,
            fee: 20_000,
            tickSpacing: 200,
            hooks: address(0)
        });
        bytes32 poolId = keccak256(abi.encode(key));
        (uint160 currentSqrtPriceX96,,,) = STATE_VIEW.getSlot0(poolId);
        // Approximately sqrt(1 / 1.30): a 30% hard token-price ceiling.
        uint160 limit = uint160(uint256(currentSqrtPriceX96) * 877 / 1000);
        uint128 amountIn = 0.1 ether;
        uint128 minAmountOut = 40_000 ether;
        // Foundry's local EVM does not execute Arbitrum precompiles from the RPC
        // fork, so mirror the fork's L2 header number for this one call.
        uint256 l2Block = block.number;
        vm.mockCall(address(100), abi.encodeCall(IArbSys.arbBlockNumber, ()), abi.encode(l2Block));
        uint256 beforeBalance = IERC20Minimal(YARD).balanceOf(forkOwner);

        OpenSnipeExecutor.SnipeParams memory params = OpenSnipeExecutor.SnipeParams({
            poolKey: key,
            zeroForOne: true,
            amountIn: amountIn,
            minAmountOut: minAmountOut,
            sqrtPriceLimitX96: limit,
            maxBlockNumber: l2Block + 1,
            maxSpend: amountIn,
            expectedPoolId: poolId,
            expectedHookCodeHash: bytes32(0),
            expectedBuyHookDataHash: keccak256(""),
            expectedSellHookDataHash: keccak256(""),
            enableSellProbe: true,
            sellProbeBps: 50,
            minProbeReturnBps: 9000,
            buyHookData: "",
            sellHookData: ""
        });
        executor.snipe{ value: amountIn }(params);
        uint256 received = IERC20Minimal(YARD).balanceOf(forkOwner) - beforeBalance;
        uint256 netSpent = ethBefore - forkOwner.balance;
        vm.stopPrank();
        require(received >= minAmountOut, "fork output below floor");
        emit ForkSimulation(poolId, netSpent, received);
    }
}
