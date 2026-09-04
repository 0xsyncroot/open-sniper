// SPDX-License-Identifier: MIT
pragma solidity 0.8.26;

interface IUniswapV3Pool {
    function token0() external view returns (address);
    function token1() external view returns (address);
    function fee() external view returns (uint24);
    function slot0()
        external
        view
        returns (
            uint160 sqrtPriceX96,
            int24 tick,
            uint16 observationIndex,
            uint16 observationCardinality,
            uint16 observationCardinalityNext,
            uint8 feeProtocol,
            bool unlocked
        );
    function swap(
        address recipient,
        bool zeroForOne,
        int256 amountSpecified,
        uint160 sqrtPriceLimitX96,
        bytes calldata data
    ) external returns (int256 amount0, int256 amount1);
}

interface IUniswapV3Factory {
    function getPool(address tokenA, address tokenB, uint24 fee)
        external
        view
        returns (address pool);
}

interface IUniswapV3SwapCallback {
    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data)
        external;
}

interface IERC20Minimal {
    function balanceOf(address account) external view returns (uint256);
    function transfer(address to, uint256 amount) external returns (bool);
    function transferFrom(address from, address to, uint256 amount) external returns (bool);
}

/// @title OpenSnipeV3Executor
/// @notice Owner-only Base/Uniswap V3 exact-input executor with atomic guards.
/// @dev Requires Cancun EVM for EIP-1153 transient storage.
contract OpenSnipeV3Executor is IUniswapV3SwapCallback {
    uint160 private constant MIN_SQRT_RATIO_PLUS_ONE = 4_295_128_740;
    uint160 private constant MAX_SQRT_RATIO_MINUS_ONE =
        1_461_446_703_485_210_103_287_273_052_203_988_822_378_723_970_341;
    bytes32 private constant EXPECTED_POOL_SLOT = keccak256("open-sniper.v3.expected-pool");
    bytes32 private constant EXPECTED_TOKEN_SLOT = keccak256("open-sniper.v3.expected-token");

    error Unauthorized();
    error InvalidDependency();
    error Reentered();
    error DeadlineExpired();
    error InvalidAmount();
    error InvalidQuote();
    error InvalidPool();
    error InvalidPriceLimit();
    error InvalidProbe();
    error PartialSwap();
    error ProbeFailed();
    error TransferFailed();
    error InsufficientOutput();

    address public immutable owner;
    address public immutable factory;
    address public immutable quoteToken;

    event Bought(
        address indexed pool,
        address indexed tokenOut,
        uint256 grossInput,
        uint256 netSpend,
        uint256 received
    );

    constructor(address factory_, address quoteToken_) {
        if (factory_.code.length == 0 || quoteToken_.code.length == 0) {
            revert InvalidDependency();
        }
        owner = msg.sender;
        factory = factory_;
        quoteToken = quoteToken_;
    }

    modifier onlyOwner() {
        if (msg.sender != owner) revert Unauthorized();
        _;
    }

    /// @param probeConfig High 16 bits = sellProbeBps; low 16 bits = minProbeReturnBps.
    /// A zero value disables the sell probe.
    function snipe(
        address pool,
        address expectedTokenOut,
        uint256 amountIn,
        uint256 minAmountOut,
        uint160 sqrtPriceLimitX96,
        uint64 maxBlockNumber,
        uint32 probeConfig
    ) external onlyOwner {
        if (_expectedPool() != address(0)) revert Reentered();
        if (block.number > maxBlockNumber) revert DeadlineExpired();
        if (amountIn == 0 || amountIn > uint256(type(int256).max) || minAmountOut == 0) {
            revert InvalidAmount();
        }

        (address tokenOut, bool zeroForOne) =
            _validatePool(pool, expectedTokenOut, sqrtPriceLimitX96);
        _setExpectedPool(pool);
        uint256 quoteBefore = IERC20Minimal(quoteToken).balanceOf(address(this));

        uint256 probeIn;
        uint256 probeQuoteOut;
        if (probeConfig != 0) {
            uint16 sellProbeBps = uint16(probeConfig >> 16);
            uint16 minProbeReturnBps = uint16(probeConfig);
            (probeIn, probeQuoteOut) = _sellProbe(
                pool,
                tokenOut,
                zeroForOne,
                amountIn,
                sqrtPriceLimitX96,
                sellProbeBps,
                minProbeReturnBps
            );
        }

        uint256 mainIn = amountIn - probeIn;
        uint256 ownerBefore = IERC20Minimal(tokenOut).balanceOf(owner);
        (uint256 mainUsed, uint256 nominalMainOut) =
            _swap(pool, owner, zeroForOne, mainIn, sqrtPriceLimitX96, quoteToken);
        if (mainUsed != mainIn || nominalMainOut == 0) revert PartialSwap();

        uint256 actualReceived = IERC20Minimal(tokenOut).balanceOf(owner) - ownerBefore;
        if (actualReceived < minAmountOut) revert InsufficientOutput();
        if (probeQuoteOut > amountIn) revert InvalidProbe();
        uint256 netSpend = amountIn - probeQuoteOut;

        uint256 quoteRefund = IERC20Minimal(quoteToken).balanceOf(address(this)) - quoteBefore;
        if (quoteRefund != 0) _safeTransfer(quoteToken, owner, quoteRefund);
        _setExpectedToken(address(0));
        _setExpectedPool(address(0));
        emit Bought(pool, tokenOut, amountIn, netSpend, actualReceived);
    }

    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata)
        external
    {
        if (msg.sender != _expectedPool()) revert Unauthorized();
        bool owes0 = amount0Delta > 0;
        bool owes1 = amount1Delta > 0;
        if (owes0 == owes1) revert PartialSwap();
        address token = _expectedToken();
        if (token == address(0)) revert Unauthorized();
        uint256 amount = uint256(owes0 ? amount0Delta : amount1Delta);
        if (token == quoteToken) {
            _safeTransferFrom(token, owner, msg.sender, amount);
        } else {
            _safeTransfer(token, msg.sender, amount);
        }
    }

    function _sellProbe(
        address pool,
        address tokenOut,
        bool zeroForOne,
        uint256 amountIn,
        uint160 buyLimit,
        uint16 sellProbeBps,
        uint16 minProbeReturnBps
    ) private returns (uint256 probeIn, uint256 probeQuoteOut) {
        if (sellProbeBps == 0 || sellProbeBps >= 10_000 || minProbeReturnBps > 10_000) {
            revert InvalidProbe();
        }
        probeIn = amountIn * sellProbeBps / 10_000;
        if (probeIn == 0 || probeIn >= amountIn) revert InvalidProbe();

        uint256 tokenBefore = IERC20Minimal(tokenOut).balanceOf(address(this));
        (uint256 used, uint256 nominalTokenOut) =
            _swap(pool, address(this), zeroForOne, probeIn, buyLimit, quoteToken);
        if (used != probeIn || nominalTokenOut == 0) revert PartialSwap();

        uint256 actualToken = IERC20Minimal(tokenOut).balanceOf(address(this)) - tokenBefore;
        if (actualToken != nominalTokenOut || actualToken > uint256(type(int256).max)) {
            revert ProbeFailed();
        }

        uint256 quoteBefore = IERC20Minimal(quoteToken).balanceOf(address(this));
        uint160 sellLimit = zeroForOne ? MAX_SQRT_RATIO_MINUS_ONE : MIN_SQRT_RATIO_PLUS_ONE;
        (uint256 tokenUsed, uint256 quoteOut) =
            _swap(pool, address(this), !zeroForOne, actualToken, sellLimit, tokenOut);
        if (tokenUsed != actualToken) revert PartialSwap();

        uint256 actualQuote = IERC20Minimal(quoteToken).balanceOf(address(this)) - quoteBefore;
        if (actualQuote < quoteOut) quoteOut = actualQuote;
        if (quoteOut * 10_000 < probeIn * minProbeReturnBps) revert ProbeFailed();
        probeQuoteOut = quoteOut;
    }

    function _validatePool(address pool, address expectedTokenOut, uint160 limit)
        private
        view
        returns (address tokenOut, bool zeroForOne)
    {
        if (
            pool == address(0) || pool.code.length == 0 || expectedTokenOut == address(0)
                || expectedTokenOut == quoteToken
        ) revert InvalidDependency();
        address token0 = IUniswapV3Pool(pool).token0();
        address token1 = IUniswapV3Pool(pool).token1();
        uint24 poolFee = IUniswapV3Pool(pool).fee();
        if (token0 == quoteToken && token1 == expectedTokenOut) {
            tokenOut = token1;
            zeroForOne = true;
        } else if (token1 == quoteToken && token0 == expectedTokenOut) {
            tokenOut = token0;
            zeroForOne = false;
        } else {
            revert InvalidQuote();
        }
        if (IUniswapV3Factory(factory).getPool(token0, token1, poolFee) != pool) {
            revert InvalidPool();
        }
        (uint160 currentSqrtPriceX96,,,,,,) = IUniswapV3Pool(pool).slot0();
        if (
            zeroForOne
                ? limit < MIN_SQRT_RATIO_PLUS_ONE || limit >= currentSqrtPriceX96
                : limit > MAX_SQRT_RATIO_MINUS_ONE || limit <= currentSqrtPriceX96
        ) {
            revert InvalidPriceLimit();
        }
    }

    function _swap(
        address pool,
        address recipient,
        bool zeroForOne,
        uint256 amountIn,
        uint160 limit,
        address inputToken
    ) private returns (uint256 used, uint256 amountOut) {
        _setExpectedToken(inputToken);
        (int256 amount0, int256 amount1) =
            IUniswapV3Pool(pool).swap(recipient, zeroForOne, int256(amountIn), limit, "");
        _setExpectedToken(address(0));
        int256 inDelta = zeroForOne ? amount0 : amount1;
        int256 outDelta = zeroForOne ? amount1 : amount0;
        if (inDelta <= 0 || outDelta >= 0) revert PartialSwap();
        used = uint256(inDelta);
        amountOut = uint256(-outDelta);
    }

    function _safeTransfer(address token, address to, uint256 amount) private {
        (bool ok, bytes memory result) =
            token.call(abi.encodeCall(IERC20Minimal.transfer, (to, amount)));
        if (!ok || (result.length != 0 && !abi.decode(result, (bool)))) revert TransferFailed();
    }

    function _safeTransferFrom(address token, address from, address to, uint256 amount) private {
        (bool ok, bytes memory result) =
            token.call(abi.encodeCall(IERC20Minimal.transferFrom, (from, to, amount)));
        if (!ok || (result.length != 0 && !abi.decode(result, (bool)))) revert TransferFailed();
    }

    function _expectedPool() private view returns (address value) {
        bytes32 slot = EXPECTED_POOL_SLOT;
        assembly ("memory-safe") {
            value := tload(slot)
        }
    }

    function _setExpectedPool(address value) private {
        bytes32 slot = EXPECTED_POOL_SLOT;
        assembly ("memory-safe") {
            tstore(slot, value)
        }
    }

    function _expectedToken() private view returns (address value) {
        bytes32 slot = EXPECTED_TOKEN_SLOT;
        assembly ("memory-safe") {
            value := tload(slot)
        }
    }

    function _setExpectedToken(address value) private {
        bytes32 slot = EXPECTED_TOKEN_SLOT;
        assembly ("memory-safe") {
            tstore(slot, value)
        }
    }
}
