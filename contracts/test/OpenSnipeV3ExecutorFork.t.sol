// SPDX-License-Identifier: MIT
pragma solidity 0.8.26;

import { OpenSnipeV3Executor, IUniswapV3Factory, IUniswapV3Pool } from "../OpenSnipeV3Executor.sol";

interface VmFork {
    function createSelectFork(string calldata urlOrAlias) external returns (uint256 forkId);
    function envOr(string calldata name, string calldata defaultValue)
        external
        view
        returns (string memory value);
    function prank(address sender) external;
}

interface IUniswapV3FactoryFork is IUniswapV3Factory {
    function createPool(address tokenA, address tokenB, uint24 fee)
        external
        returns (address pool);
}

interface IUniswapV3PoolFork is IUniswapV3Pool {
    function initialize(uint160 sqrtPriceX96) external;
    function liquidity() external view returns (uint128);
    function mint(
        address recipient,
        int24 tickLower,
        int24 tickUpper,
        uint128 amount,
        bytes calldata data
    ) external returns (uint256 amount0, uint256 amount1);
}

interface IERC20Fork {
    function balanceOf(address account) external view returns (uint256);
    function allowance(address owner, address spender) external view returns (uint256);
    function approve(address spender, uint256 amount) external returns (bool);
    function transfer(address to, uint256 amount) external returns (bool);
}

contract ForkLaunchToken is IERC20Fork {
    mapping(address => uint256) public balanceOf;
    mapping(address => mapping(address => uint256)) public allowance;

    function mint(address to, uint256 amount) external {
        balanceOf[to] += amount;
    }

    function approve(address spender, uint256 amount) external returns (bool) {
        allowance[msg.sender][spender] = amount;
        return true;
    }

    function transfer(address to, uint256 amount) external returns (bool) {
        _transfer(msg.sender, to, amount);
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
        require(balanceOf[from] >= amount, "BALANCE");
        balanceOf[from] -= amount;
        balanceOf[to] += amount;
    }
}

/// @dev Opt-in Base mainnet fork test. Run with:
/// BASE_RPC_URL=https://mainnet.base.org forge test --match-contract OpenSnipeV3ExecutorForkTest -vv
contract OpenSnipeV3ExecutorForkTest {
    VmFork private constant vm = VmFork(address(uint160(uint256(keccak256("hevm cheat code")))));

    address private constant FACTORY = 0x33128a8fC17869897dcE68Ed026d694621f6FDfD;
    address private constant USDC = 0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913;
    address private constant WETH = 0x4200000000000000000000000000000000000006;
    address private constant WETH_USDC_500 = 0xd0b53D9277642d899DF5C87A3966A349A798F224;
    uint160 private constant MAX_SQRT_RATIO_MINUS_ONE =
        1_461_446_703_485_210_103_287_273_052_203_988_822_378_723_970_341;
    uint160 private constant MIN_SQRT_RATIO_PLUS_ONE = 4_295_128_740;
    uint160 private constant SQRT_PRICE_X96_ONE_TO_ONE = 79_228_162_514_264_337_593_543_950_336;

    address private mintPool;
    address private launchToken;

    function testForkSnipesWethWithNativeUsdcThroughCanonicalV3Pool() public {
        string memory rpcUrl = vm.envOr("BASE_RPC_URL", string(""));
        if (bytes(rpcUrl).length == 0) return;
        vm.createSelectFork(rpcUrl);

        assert(IUniswapV3Factory(FACTORY).getPool(WETH, USDC, 500) == WETH_USDC_500);
        assert(IUniswapV3Pool(WETH_USDC_500).token0() == WETH);
        assert(IUniswapV3Pool(WETH_USDC_500).token1() == USDC);

        // Fork-only funding: move a tiny amount from the pool account. The fork
        // is ephemeral and the pool callback still checks the exact USDC delta.
        vm.prank(WETH_USDC_500);
        assert(IERC20Fork(USDC).transfer(address(this), 100_000_000));

        OpenSnipeV3Executor executor = new OpenSnipeV3Executor(FACTORY, USDC);
        uint256 amountIn = 10_000_000;
        assert(IERC20Fork(USDC).approve(address(executor), amountIn));

        uint256 quoteBefore = IERC20Fork(USDC).balanceOf(address(this));
        uint256 targetBefore = IERC20Fork(WETH).balanceOf(address(this));
        executor.snipe(
            WETH_USDC_500,
            WETH,
            amountIn,
            1,
            MAX_SQRT_RATIO_MINUS_ONE,
            uint64(block.number + 1),
            (uint32(50) << 16) | uint32(9000)
        );

        uint256 quoteSpent = quoteBefore - IERC20Fork(USDC).balanceOf(address(this));
        assert(quoteSpent > 0 && quoteSpent <= amountIn);
        assert(IERC20Fork(WETH).balanceOf(address(this)) > targetBefore);
        assert(IERC20Fork(USDC).allowance(address(this), address(executor)) == 0);
        assert(IERC20Fork(USDC).balanceOf(address(executor)) == 0);
    }

    function testForkCreatesFreshUsdcTokenPoolAddsLiquidityAndSnipes() public {
        string memory rpcUrl = vm.envOr("BASE_RPC_URL", string(""));
        if (bytes(rpcUrl).length == 0) return;
        vm.createSelectFork(rpcUrl);

        ForkLaunchToken token = new ForkLaunchToken();
        token.mint(address(this), type(uint128).max);
        launchToken = address(token);

        // Fork-only funding. This state is discarded after the test.
        vm.prank(WETH_USDC_500);
        assert(IERC20Fork(USDC).transfer(address(this), 100_000_000));

        address pool = IUniswapV3FactoryFork(FACTORY).createPool(USDC, address(token), 3000);
        mintPool = pool;
        IUniswapV3PoolFork(pool).initialize(SQRT_PRICE_X96_ONE_TO_ONE);
        (uint256 amount0, uint256 amount1) =
            IUniswapV3PoolFork(pool).mint(address(this), -600, 600, 1_000_000_000, "");

        assert(amount0 > 0 && amount1 > 0);
        assert(IUniswapV3PoolFork(pool).liquidity() == 1_000_000_000);
        assert(IUniswapV3Factory(FACTORY).getPool(USDC, address(token), 3000) == pool);

        OpenSnipeV3Executor executor = new OpenSnipeV3Executor(FACTORY, USDC);
        uint256 amountIn = 1_000_000;
        assert(IERC20Fork(USDC).approve(address(executor), amountIn));

        uint256 quoteBefore = IERC20Fork(USDC).balanceOf(address(this));
        uint256 targetBefore = token.balanceOf(address(this));
        bool quoteIsToken0 = USDC < address(token);
        executor.snipe(
            pool,
            address(token),
            amountIn,
            1,
            quoteIsToken0 ? MIN_SQRT_RATIO_PLUS_ONE : MAX_SQRT_RATIO_MINUS_ONE,
            uint64(block.number + 1),
            (uint32(50) << 16) | uint32(9000)
        );

        uint256 quoteSpent = quoteBefore - IERC20Fork(USDC).balanceOf(address(this));
        assert(quoteSpent > 0 && quoteSpent <= amountIn);
        assert(token.balanceOf(address(this)) > targetBefore);
        assert(IERC20Fork(USDC).allowance(address(this), address(executor)) == 0);
        assert(IERC20Fork(USDC).balanceOf(address(executor)) == 0);
        assert(token.balanceOf(address(executor)) == 0);
    }

    function testForkSnipesOneSidedLaunchAcrossInitialZeroLiquidityGap() public {
        string memory rpcUrl = vm.envOr("BASE_RPC_URL", string(""));
        if (bytes(rpcUrl).length == 0) return;
        vm.createSelectFork(rpcUrl);

        ForkLaunchToken token = new ForkLaunchToken();
        token.mint(address(this), type(uint128).max);
        launchToken = address(token);

        vm.prank(WETH_USDC_500);
        assert(IERC20Fork(USDC).transfer(address(this), 2_000_000_000));

        address pool = IUniswapV3FactoryFork(FACTORY).createPool(USDC, address(token), 3000);
        mintPool = pool;
        IUniswapV3PoolFork(pool).initialize(SQRT_PRICE_X96_ONE_TO_ONE);
        bool targetIsToken0 = address(token) < USDC;
        int24 lower = targetIsToken0 ? int24(60) : int24(-600);
        int24 upper = targetIsToken0 ? int24(600) : int24(-60);
        (uint256 amount0, uint256 amount1) = IUniswapV3PoolFork(pool).mint(
            address(this), lower, upper, 1_000_000_000_000_000_000, ""
        );

        assert(IUniswapV3PoolFork(pool).liquidity() == 0);
        assert(targetIsToken0 ? amount0 > 0 && amount1 == 0 : amount0 == 0 && amount1 > 0);

        OpenSnipeV3Executor executor = new OpenSnipeV3Executor(FACTORY, USDC);
        uint256 amountIn = 1_500_000_000;
        assert(IERC20Fork(USDC).approve(address(executor), amountIn));

        uint256 quoteBefore = IERC20Fork(USDC).balanceOf(address(this));
        uint256 targetBefore = token.balanceOf(address(this));
        executor.snipe(
            pool,
            address(token),
            amountIn,
            1,
            targetIsToken0 ? MAX_SQRT_RATIO_MINUS_ONE : MIN_SQRT_RATIO_PLUS_ONE,
            uint64(block.number + 1),
            0
        );

        uint256 quoteSpent = quoteBefore - IERC20Fork(USDC).balanceOf(address(this));
        assert(quoteSpent == amountIn);
        assert(token.balanceOf(address(this)) > targetBefore);
        assert(IUniswapV3PoolFork(pool).liquidity() > 0);
        assert(IERC20Fork(USDC).allowance(address(this), address(executor)) == 0);
        assert(IERC20Fork(USDC).balanceOf(address(executor)) == 0);
        assert(token.balanceOf(address(executor)) == 0);
    }

    function uniswapV3MintCallback(uint256 amount0Owed, uint256 amount1Owed, bytes calldata)
        external
    {
        require(msg.sender == mintPool, "POOL");
        address token0 = IUniswapV3Pool(mintPool).token0();
        address token1 = IUniswapV3Pool(mintPool).token1();
        if (amount0Owed != 0) {
            assert(IERC20Fork(token0).transfer(msg.sender, amount0Owed));
        }
        if (amount1Owed != 0) {
            assert(IERC20Fork(token1).transfer(msg.sender, amount1Owed));
        }
        assert(token0 == USDC || token1 == USDC);
        assert(token0 == launchToken || token1 == launchToken);
    }
}
