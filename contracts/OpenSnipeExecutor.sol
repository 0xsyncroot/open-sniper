// SPDX-License-Identifier: MIT
pragma solidity 0.8.26;

/// @notice The minimal subset of Uniswap V4 PoolManager used by the executor.
interface IPoolManager {
    struct PoolKey {
        address currency0;
        address currency1;
        uint24 fee;
        int24 tickSpacing;
        address hooks;
    }

    struct SwapParams {
        bool zeroForOne;
        int256 amountSpecified;
        uint160 sqrtPriceLimitX96;
    }

    function unlock(bytes calldata data) external returns (bytes memory);
    function swap(PoolKey memory key, SwapParams memory params, bytes calldata hookData)
        external
        returns (int256 balanceDelta);
    function take(address currency, address to, uint256 amount) external;
    function sync(address currency) external;
    function settle() external payable returns (uint256 paid);
}

interface IUnlockCallback {
    function unlockCallback(bytes calldata data) external returns (bytes memory);
}

interface IERC20Minimal {
    function balanceOf(address account) external view returns (uint256);
    function transfer(address to, uint256 amount) external returns (bool);
}

interface IWETHMinimal is IERC20Minimal {
    function deposit() external payable;
}

/// @notice Robinhood Chain is an Arbitrum Nitro chain. Solidity `block.number`
/// reports an L1 estimate there; ArbSys returns the L2 block/sequence number.
interface IArbSys {
    function arbBlockNumber() external view returns (uint256);
}

/// @title OpenSnipeExecutor
/// @notice Owner-only, fail-closed V4 exact-input executor with atomic price/output guards.
contract OpenSnipeExecutor is IUnlockCallback {
    uint160 private constant MAX_SQRT_PRICE_MINUS_ONE =
        1_461_446_703_485_210_103_287_273_052_203_988_822_378_723_970_341;
    uint160 private constant SWAP_HOOK_MASK = (1 << 7) | (1 << 6) | (1 << 3) | (1 << 2);

    error Unauthorized();
    error InvalidDependency();
    error Reentered();
    error DeadlineExpired();
    error InvalidPoolKey();
    error InvalidPoolId();
    error HookCodeHashMismatch();
    error HookDataHashMismatch();
    error InvalidAmount();
    error InvalidQuote();
    error InvalidProbe();
    error PartialSwap();
    error ProbeFailed();
    error TransferFailed();
    error SettlementFailed();
    error InsufficientOutput();
    error RefundFailed();
    error ArbSysUnavailable();

    struct SnipeParams {
        IPoolManager.PoolKey poolKey;
        bool zeroForOne;
        uint128 amountIn;
        uint128 minAmountOut;
        uint160 sqrtPriceLimitX96;
        uint256 maxBlockNumber;
        uint256 maxSpend;
        bytes32 expectedPoolId;
        bytes32 expectedHookCodeHash;
        bytes32 expectedBuyHookDataHash;
        bytes32 expectedSellHookDataHash;
        bool enableSellProbe;
        uint16 sellProbeBps;
        uint16 minProbeReturnBps;
        bytes buyHookData;
        bytes sellHookData;
    }

    address public immutable owner;
    IPoolManager public immutable poolManager;
    address public immutable wrappedNative;
    bool private entered;

    event Bought(bytes32 indexed poolId, uint256 spent, uint256 received);

    constructor(IPoolManager manager, address weth) {
        if (address(manager).code.length == 0 || weth.code.length == 0) revert InvalidDependency();
        owner = msg.sender;
        poolManager = manager;
        wrappedNative = weth;
    }

    modifier onlyOwner() {
        if (msg.sender != owner) revert Unauthorized();
        _;
    }

    function snipe(SnipeParams calldata params) external payable onlyOwner {
        if (entered) revert Reentered();
        if (_currentL2BlockNumber() > params.maxBlockNumber) revert DeadlineExpired();
        if (
            params.amountIn == 0 || params.maxSpend != params.amountIn
                || msg.value != params.maxSpend
        ) {
            revert InvalidAmount();
        }
        _validate(params);

        entered = true;
        uint256 balanceBefore = address(this).balance - msg.value;
        bytes memory result = poolManager.unlock(abi.encode(params));
        entered = false;
        (uint256 spent, uint256 received) = abi.decode(result, (uint256, uint256));
        if (received < params.minAmountOut || spent > params.maxSpend) revert InsufficientOutput();

        uint256 refund = address(this).balance - balanceBefore;
        if (refund != 0) {
            (bool ok,) = payable(owner).call{ value: refund }("");
            if (!ok) revert RefundFailed();
        }
        emit Bought(params.expectedPoolId, spent, received);
    }

    function unlockCallback(bytes calldata data) external returns (bytes memory) {
        if (msg.sender != address(poolManager)) revert Unauthorized();
        if (!entered) revert Unauthorized();
        SnipeParams memory params = abi.decode(data, (SnipeParams));
        _validate(params);

        address input = params.zeroForOne ? params.poolKey.currency0 : params.poolKey.currency1;
        address target = params.zeroForOne ? params.poolKey.currency1 : params.poolKey.currency0;
        if ((input != address(0) && input != wrappedNative) || target == address(0)) {
            revert InvalidQuote();
        }

        uint256 probeIn;
        uint256 probeQuoteOut;
        if (params.enableSellProbe) {
            if (
                params.sellProbeBps == 0 || params.sellProbeBps >= 10_000
                    || params.minProbeReturnBps > 10_000
            ) {
                revert InvalidProbe();
            }
            probeIn = uint256(params.amountIn) * params.sellProbeBps / 10_000;
            if (probeIn == 0 || probeIn >= params.amountIn) revert InvalidProbe();

            (uint256 used, uint256 nominalTokenOut) = _swap(
                params.poolKey,
                params.zeroForOne,
                probeIn,
                params.sqrtPriceLimitX96,
                params.buyHookData
            );
            if (used != probeIn || nominalTokenOut == 0) revert PartialSwap();

            uint256 tokenBefore = IERC20Minimal(target).balanceOf(address(this));
            poolManager.take(target, address(this), nominalTokenOut);
            uint256 actualToken = IERC20Minimal(target).balanceOf(address(this)) - tokenBefore;
            if (actualToken != nominalTokenOut) revert ProbeFailed();

            (uint256 tokenUsed, uint256 quoteOut) = _swap(
                params.poolKey,
                !params.zeroForOne,
                actualToken,
                params.zeroForOne ? MAX_SQRT_PRICE_MINUS_ONE : 4_295_128_740,
                params.sellHookData
            );
            if (tokenUsed != actualToken) revert PartialSwap();
            if (quoteOut * 10_000 < probeIn * params.minProbeReturnBps) revert ProbeFailed();
            _payToken(target, actualToken);
            probeQuoteOut = quoteOut;
        }

        uint256 mainIn = uint256(params.amountIn) - probeIn;
        (uint256 mainUsed, uint256 nominalMainOut) = _swap(
            params.poolKey, params.zeroForOne, mainIn, params.sqrtPriceLimitX96, params.buyHookData
        );
        if (mainUsed != mainIn || nominalMainOut == 0) revert PartialSwap();

        uint256 ownerBefore = IERC20Minimal(target).balanceOf(owner);
        poolManager.take(target, owner, nominalMainOut);
        uint256 actualReceived = IERC20Minimal(target).balanceOf(owner) - ownerBefore;
        if (actualReceived < params.minAmountOut) revert InsufficientOutput();

        uint256 grossInput = uint256(params.amountIn);
        if (probeQuoteOut > grossInput) revert InvalidProbe();
        uint256 netSpend = grossInput - probeQuoteOut;
        _payQuote(input, netSpend);
        return abi.encode(netSpend, actualReceived);
    }

    function _swap(
        IPoolManager.PoolKey memory key,
        bool zeroForOne,
        uint256 amountIn,
        uint160 limit,
        bytes memory hookData
    ) private returns (uint256 used, uint256 amountOut) {
        int256 delta = poolManager.swap(
            key,
            IPoolManager.SwapParams({
                zeroForOne: zeroForOne,
                amountSpecified: -int256(amountIn),
                sqrtPriceLimitX96: limit
            }),
            hookData
        );
        int128 amount0 = int128(delta >> 128);
        int128 amount1 = int128(delta);
        int128 inputDelta = zeroForOne ? amount0 : amount1;
        int128 outputDelta = zeroForOne ? amount1 : amount0;
        if (inputDelta >= 0 || outputDelta <= 0) revert PartialSwap();
        used = uint128(-inputDelta);
        amountOut = uint128(outputDelta);
    }

    function _payQuote(address quote, uint256 amount) private {
        if (quote == address(0)) {
            uint256 paid = poolManager.settle{ value: amount }();
            if (paid != amount) revert SettlementFailed();
        } else {
            IWETHMinimal(wrappedNative).deposit{ value: amount }();
            _payToken(wrappedNative, amount);
        }
    }

    function _payToken(address token, uint256 amount) private {
        poolManager.sync(token);
        _safeTransfer(token, address(poolManager), amount);
        uint256 paid = poolManager.settle();
        if (paid != amount) revert SettlementFailed();
    }

    function _safeTransfer(address token, address to, uint256 amount) private {
        (bool ok, bytes memory result) =
            token.call(abi.encodeCall(IERC20Minimal.transfer, (to, amount)));
        if (!ok || (result.length != 0 && !abi.decode(result, (bool)))) revert TransferFailed();
    }

    function _validate(SnipeParams memory params) private view {
        if (params.poolKey.currency0 >= params.poolKey.currency1 || params.poolKey.tickSpacing <= 0)
        {
            revert InvalidPoolKey();
        }
        bytes32 poolId = keccak256(abi.encode(params.poolKey));
        if (poolId != params.expectedPoolId) revert InvalidPoolId();
        bytes32 hookHash;
        address hook = params.poolKey.hooks;
        // address(0) may have a balance and therefore EXTCODEHASH can report
        // keccak256(empty code), not zero. The zero hook has canonical hash zero.
        if (hook != address(0)) {
            assembly ("memory-safe") {
                hookHash := extcodehash(hook)
            }
        }
        if (hookHash != params.expectedHookCodeHash) {
            // Codehash pinning is unnecessary when the PoolKey address has no
            // swap or swap-return-delta permissions: v4 will never call it for
            // this trade. Swap-enabled hooks remain fail-closed.
            if (
                params.expectedHookCodeHash != bytes32(0) || hook == address(0)
                    || uint160(hook) & SWAP_HOOK_MASK != 0
            ) revert HookCodeHashMismatch();
        }
        if (
            keccak256(params.buyHookData) != params.expectedBuyHookDataHash
                || keccak256(params.sellHookData) != params.expectedSellHookDataHash
        ) {
            revert HookDataHashMismatch();
        }
    }

    function _currentL2BlockNumber() private view returns (uint256) {
        // ArbSys is the Nitro precompile at address(100). Local Foundry tests use
        // block.number, while deployment on the only supported chain fails closed
        // if the precompile cannot be queried.
        if (block.chainid != 4663) return block.number;
        (bool ok, bytes memory result) =
            address(100).staticcall(abi.encodeCall(IArbSys.arbBlockNumber, ()));
        if (!ok || result.length != 32) revert ArbSysUnavailable();
        return abi.decode(result, (uint256));
    }

    receive() external payable {
        if (msg.sender != address(poolManager)) revert Unauthorized();
    }
}
