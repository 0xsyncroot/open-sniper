// SPDX-License-Identifier: MIT
pragma solidity 0.8.26;

import {
    OpenSnipeV3Executor,
    IUniswapV3Pool,
    IUniswapV3Factory,
    IUniswapV3SwapCallback,
    IERC20Minimal
} from "../OpenSnipeV3Executor.sol";

interface Vm {
    function deal(address account, uint256 newBalance) external;
    function prank(address sender) external;
}

contract MockToken is IERC20Minimal {
    mapping(address => uint256) public balanceOf;
    mapping(address => mapping(address => uint256)) public allowance;
    uint16 public taxBps;
    address public blockedRecipient;

    function setTax(uint16 value) external {
        taxBps = value;
    }

    function setBlockedRecipient(address value) external {
        blockedRecipient = value;
    }

    function mint(address to, uint256 amount) external {
        balanceOf[to] += amount;
    }

    function transfer(address to, uint256 amount) external returns (bool) {
        _transfer(msg.sender, to, amount);
        return true;
    }

    function approve(address spender, uint256 amount) external returns (bool) {
        allowance[msg.sender][spender] = amount;
        return true;
    }

    function transferFrom(address from, address to, uint256 amount) external returns (bool) {
        uint256 allowed = allowance[from][msg.sender];
        require(allowed >= amount, "ALLOWANCE");
        allowance[from][msg.sender] = allowed - amount;
        _transfer(from, to, amount);
        return true;
    }

    function _transfer(address from, address to, uint256 amount) private {
        require(to != blockedRecipient, "SELL_BLOCKED");
        require(balanceOf[from] >= amount, "BALANCE");
        balanceOf[from] -= amount;
        balanceOf[to] += amount * (10_000 - taxBps) / 10_000;
    }
}

contract MockFactory is IUniswapV3Factory {
    mapping(bytes32 => address) public pools;

    function setPool(address tokenA, address tokenB, uint24 fee, address pool) external {
        (address token0, address token1) = tokenA < tokenB ? (tokenA, tokenB) : (tokenB, tokenA);
        pools[keccak256(abi.encodePacked(token0, token1, fee))] = pool;
    }

    function getPool(address tokenA, address tokenB, uint24 fee)
        external
        view
        returns (address pool)
    {
        (address token0, address token1) = tokenA < tokenB ? (tokenA, tokenB) : (tokenB, tokenA);
        return pools[keccak256(abi.encodePacked(token0, token1, fee))];
    }
}

/// @dev Minimal V3 pool: exact-input swap with callback pay; optional partial fill.
contract MockV3Pool is IUniswapV3Pool {
    address public immutable token0;
    address public immutable token1;
    uint24 public immutable fee;
    bool public partialSwap;

    constructor(address token0_, address token1_, uint24 fee_) {
        require(token0_ < token1_, "ORDER");
        token0 = token0_;
        token1 = token1_;
        fee = fee_;
    }

    function setPartial(bool value) external {
        partialSwap = value;
    }

    function slot0() external pure returns (uint160, int24, uint16, uint16, uint16, uint8, bool) {
        return (79_228_162_514_264_337_593_543_950_336, 0, 0, 1, 1, 0, true);
    }

    function swap(
        address recipient,
        bool zeroForOne,
        int256 amountSpecified,
        uint160,
        bytes calldata data
    ) external returns (int256 amount0, int256 amount1) {
        require(amountSpecified > 0, "EXACT_IN");
        uint256 amountIn = uint256(amountSpecified);
        if (partialSwap) amountIn /= 2;

        uint256 amountOut;
        if (zeroForOne) {
            amountOut = amountIn * 2;
            amount0 = int256(amountIn);
            amount1 = -int256(amountOut);
            MockToken(token1).transfer(recipient, amountOut);
            IUniswapV3SwapCallback(msg.sender).uniswapV3SwapCallback(amount0, amount1, data);
        } else {
            amountOut = amountIn * 49 / 100;
            amount0 = -int256(amountOut);
            amount1 = int256(amountIn);
            MockToken(token0).transfer(recipient, amountOut);
            IUniswapV3SwapCallback(msg.sender).uniswapV3SwapCallback(amount0, amount1, data);
        }
    }
}

contract OpenSnipeV3ExecutorTest {
    Vm private constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    MockToken private token;
    MockToken private usdc;
    MockFactory private factory;
    MockV3Pool private pool;
    OpenSnipeV3Executor private executor;

    uint256 private constant BUY_AMOUNT = 1_000_000;

    struct Params {
        uint256 minAmountOut;
        uint160 sqrtPriceLimitX96;
        uint64 maxBlockNumber;
        uint32 probeConfig;
    }

    function setUp() public {
        token = new MockToken();
        usdc = new MockToken();
        factory = new MockFactory();
        if (address(usdc) < address(token)) {
            pool = new MockV3Pool(address(usdc), address(token), 3000);
        } else {
            while (address(token) <= address(usdc)) {
                token = new MockToken();
            }
            pool = new MockV3Pool(address(usdc), address(token), 3000);
        }
        factory.setPool(address(usdc), address(token), 3000, address(pool));
        executor = new OpenSnipeV3Executor(address(factory), address(usdc));
        token.mint(address(pool), 1_000_000 ether);
        usdc.mint(address(pool), 1_000_000 ether);
        usdc.mint(address(this), 100_000_000);
        usdc.approve(address(executor), type(uint256).max);
    }

    function testBuyHappyPath() public {
        Params memory params = _params(false);
        uint256 beforeBalance = token.balanceOf(address(this));
        executor.snipe(
            address(pool),
            address(token),
            BUY_AMOUNT,
            params.minAmountOut,
            params.sqrtPriceLimitX96,
            params.maxBlockNumber,
            params.probeConfig
        );
        assert(token.balanceOf(address(this)) - beforeBalance == 2_000_000);
    }

    function testExactPreApprovalIsConsumedBySwapOnly() public {
        usdc.approve(address(executor), BUY_AMOUNT);
        Params memory params = _params(false);
        executor.snipe(
            address(pool),
            address(token),
            BUY_AMOUNT,
            params.minAmountOut,
            params.sqrtPriceLimitX96,
            params.maxBlockNumber,
            params.probeConfig
        );
        assert(usdc.allowance(address(this), address(executor)) == 0);
    }

    function testExpectedTargetMismatchReverts() public {
        Params memory params = _params(false);
        bool reverted;
        try executor.snipe(
            address(pool),
            address(0xBEEF),
            BUY_AMOUNT,
            params.minAmountOut,
            params.sqrtPriceLimitX96,
            params.maxBlockNumber,
            params.probeConfig
        ) { } catch {
            reverted = true;
        }
        assert(reverted);
    }

    function testBuyWhenTargetIsToken0() public {
        MockToken lowerToken = new MockToken();
        while (address(lowerToken) >= address(usdc)) {
            lowerToken = new MockToken();
        }
        MockV3Pool reversePool = new MockV3Pool(address(lowerToken), address(usdc), 500);
        factory.setPool(address(usdc), address(lowerToken), 500, address(reversePool));
        lowerToken.mint(address(reversePool), 1_000_000 ether);
        usdc.mint(address(reversePool), 1_000_000 ether);

        uint256 beforeBalance = lowerToken.balanceOf(address(this));
        executor.snipe(
            address(reversePool),
            address(lowerToken),
            BUY_AMOUNT,
            480_000,
            uint160((1 << 96) + 1),
            uint64(block.number + 1),
            0
        );
        assert(lowerToken.balanceOf(address(this)) - beforeBalance == 490_000);
    }

    function testAtomicSellProbeAndMainBuy() public {
        Params memory params = _params(true);
        uint256 beforeBalance = token.balanceOf(address(this));
        uint256 quoteBefore = usdc.balanceOf(address(this));
        executor.snipe(
            address(pool),
            address(token),
            BUY_AMOUNT,
            params.minAmountOut,
            params.sqrtPriceLimitX96,
            params.maxBlockNumber,
            params.probeConfig
        );
        assert(token.balanceOf(address(this)) - beforeBalance == 1_990_000);
        assert(quoteBefore - usdc.balanceOf(address(this)) == 995_100);
    }

    function testFotTaxFailsMinOut() public {
        token.setTax(1000);
        Params memory params = _params(false);
        bool reverted;
        try executor.snipe(
            address(pool),
            address(token),
            BUY_AMOUNT,
            params.minAmountOut,
            params.sqrtPriceLimitX96,
            params.maxBlockNumber,
            params.probeConfig
        ) { } catch {
            reverted = true;
        }
        assert(reverted);
    }

    function testHoneypotSellBlockedFailsProbe() public {
        token.setBlockedRecipient(address(pool));
        Params memory params = _params(true);
        bool reverted;
        try executor.snipe(
            address(pool),
            address(token),
            BUY_AMOUNT,
            params.minAmountOut,
            params.sqrtPriceLimitX96,
            params.maxBlockNumber,
            params.probeConfig
        ) { } catch {
            reverted = true;
        }
        assert(reverted);
    }

    function testWrongCallbackSenderReverts() public {
        bool reverted;
        try executor.uniswapV3SwapCallback(1, -1, "") { }
        catch {
            reverted = true;
        }
        assert(reverted);
    }

    function testExpiredBlockReverts() public {
        Params memory params = _params(false);
        params.maxBlockNumber = uint64(block.number - 1);
        bool reverted;
        try executor.snipe(
            address(pool),
            address(token),
            BUY_AMOUNT,
            params.minAmountOut,
            params.sqrtPriceLimitX96,
            params.maxBlockNumber,
            params.probeConfig
        ) { } catch {
            reverted = true;
        }
        assert(reverted);
    }

    function testPartialSwapReverts() public {
        pool.setPartial(true);
        Params memory params = _params(false);
        bool reverted;
        try executor.snipe(
            address(pool),
            address(token),
            BUY_AMOUNT,
            params.minAmountOut,
            params.sqrtPriceLimitX96,
            params.maxBlockNumber,
            params.probeConfig
        ) { } catch {
            reverted = true;
        }
        assert(reverted);
    }

    function testZeroMinOutReverts() public {
        Params memory params = _params(false);
        params.minAmountOut = 0;
        bool reverted;
        try executor.snipe(
            address(pool),
            address(token),
            BUY_AMOUNT,
            params.minAmountOut,
            params.sqrtPriceLimitX96,
            params.maxBlockNumber,
            params.probeConfig
        ) { } catch {
            reverted = true;
        }
        assert(reverted);
    }

    function testInvalidPriceLimitReverts() public {
        Params memory params = _params(false);
        params.sqrtPriceLimitX96 = uint160(1 << 96);
        bool reverted;
        try executor.snipe(
            address(pool),
            address(token),
            BUY_AMOUNT,
            params.minAmountOut,
            params.sqrtPriceLimitX96,
            params.maxBlockNumber,
            params.probeConfig
        ) { } catch {
            reverted = true;
        }
        assert(reverted);
    }

    function testOnlyOwnerCanSnipe() public {
        Params memory params = _params(false);
        vm.prank(address(0xBEEF));
        bool reverted;
        try executor.snipe(
            address(pool),
            address(token),
            BUY_AMOUNT,
            params.minAmountOut,
            params.sqrtPriceLimitX96,
            params.maxBlockNumber,
            params.probeConfig
        ) { } catch {
            reverted = true;
        }
        assert(reverted);
    }

    function testProbeRejectsTransferTax() public {
        token.setTax(100);
        Params memory params = _params(true);
        bool reverted;
        try executor.snipe(
            address(pool),
            address(token),
            BUY_AMOUNT,
            params.minAmountOut,
            params.sqrtPriceLimitX96,
            params.maxBlockNumber,
            params.probeConfig
        ) { } catch {
            reverted = true;
        }
        assert(reverted);
    }

    function testFactoryMismatchReverts() public {
        Params memory params = _params(false);
        factory.setPool(address(usdc), address(token), 3000, address(0));
        bool reverted;
        try executor.snipe(
            address(pool),
            address(token),
            BUY_AMOUNT,
            params.minAmountOut,
            params.sqrtPriceLimitX96,
            params.maxBlockNumber,
            params.probeConfig
        ) { } catch {
            reverted = true;
        }
        assert(reverted);
    }

    function testConstructorRejectsMissingCode() public {
        bool reverted;
        try new OpenSnipeV3Executor(address(factory), address(1)) returns (OpenSnipeV3Executor) { }
        catch {
            reverted = true;
        }
        assert(reverted);
        reverted = false;
        try new OpenSnipeV3Executor(address(1), address(usdc)) returns (OpenSnipeV3Executor) { }
        catch {
            reverted = true;
        }
        assert(reverted);
    }

    function _params(bool probe) private view returns (Params memory params) {
        params = Params({
            minAmountOut: 1_900_000,
            sqrtPriceLimitX96: MIN_SQRT(),
            maxBlockNumber: uint64(block.number + 1),
            probeConfig: probe ? (uint32(50) << 16) | uint32(9000) : 0
        });
    }

    function MIN_SQRT() private pure returns (uint160) {
        return 4_295_128_740;
    }
}
