// SPDX-License-Identifier: MIT
pragma solidity 0.8.26;

import {
    OpenSnipeExecutor,
    IPoolManager,
    IUnlockCallback,
    IERC20Minimal,
    IWETHMinimal
} from "../OpenSnipeExecutor.sol";

interface Vm {
    function deal(address account, uint256 newBalance) external;
    function etch(address target, bytes calldata code) external;
}

contract MockToken is IERC20Minimal {
    mapping(address => uint256) public balanceOf;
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
        require(to != blockedRecipient, "SELL_BLOCKED");
        require(balanceOf[msg.sender] >= amount, "BALANCE");
        balanceOf[msg.sender] -= amount;
        balanceOf[to] += amount * (10_000 - taxBps) / 10_000;
        return true;
    }
}

contract MockWETH is MockToken, IWETHMinimal {
    function deposit() external payable {
        balanceOf[msg.sender] += msg.value;
    }
}

contract MockHook { }

contract MockPoolManager is IPoolManager {
    address public locker;
    mapping(address => uint256) public synced;
    bool public partialSwap;
    bytes32[] public hookDataHashes;

    function setPartial(bool value) external {
        partialSwap = value;
    }

    function unlock(bytes calldata data) external returns (bytes memory) {
        locker = msg.sender;
        bytes memory result = IUnlockCallback(msg.sender).unlockCallback(data);
        locker = address(0);
        return result;
    }

    function swap(PoolKey memory, SwapParams memory params, bytes calldata hookData)
        external
        returns (int256 delta)
    {
        require(msg.sender == locker, "LOCKER");
        hookDataHashes.push(keccak256(hookData));
        uint256 amount = uint256(-params.amountSpecified);
        if (partialSwap) amount /= 2;
        int128 input = -int128(int256(amount));
        int128 output =
            params.zeroForOne ? int128(int256(amount * 2)) : int128(int256(amount * 49 / 100));
        int128 amount0 = params.zeroForOne ? input : output;
        int128 amount1 = params.zeroForOne ? output : input;
        delta = (int256(amount0) << 128) | int256(uint256(uint128(amount1)));
    }

    function take(address currency, address to, uint256 amount) external {
        require(msg.sender == locker, "LOCKER");
        require(IERC20Minimal(currency).transfer(to, amount), "TRANSFER");
    }

    function sync(address currency) external {
        synced[currency] = IERC20Minimal(currency).balanceOf(address(this));
    }

    function settle() external payable virtual returns (uint256 paid) {
        if (msg.value != 0) return msg.value;
        // The test only has one ERC-20 settlement currency at a time.
        return 0;
    }

    function settleToken(address token) external view returns (uint256) {
        return IERC20Minimal(token).balanceOf(address(this)) - synced[token];
    }
}

/// @dev PoolManager mock that reports ERC-20 settlement from balance checkpoints.
contract TokenAwarePoolManager is MockPoolManager {
    address public settlementToken;

    function setSettlementToken(address token) external {
        settlementToken = token;
    }

    function settle() external payable override returns (uint256 paid) {
        if (msg.value != 0) return msg.value;
        return IERC20Minimal(settlementToken).balanceOf(address(this)) - synced[settlementToken];
    }
}

contract OpenSnipeExecutorTest {
    Vm private constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    TokenAwarePoolManager private manager;
    MockToken private token;
    MockWETH private weth;
    OpenSnipeExecutor private executor;

    function setUp() public {
        vm.deal(address(this), 100 ether);
        manager = new TokenAwarePoolManager();
        token = new MockToken();
        weth = new MockWETH();
        executor = new OpenSnipeExecutor(manager, address(weth));
        token.mint(address(manager), 1_000_000 ether);
        manager.setSettlementToken(address(token));
    }

    function testConstructorRejectsMissingDependencyCode() public {
        bool reverted;
        try new OpenSnipeExecutor(IPoolManager(address(1)), address(weth)) returns (
            OpenSnipeExecutor
        ) { } catch {
            reverted = true;
        }
        assert(reverted);
    }

    function testBuyUsesRealOwnerBalanceGuard() public {
        OpenSnipeExecutor.SnipeParams memory params = _params(false);
        uint256 beforeBalance = token.balanceOf(address(this));
        executor.snipe{ value: params.maxSpend }(params);
        assert(token.balanceOf(address(this)) - beforeBalance == 2 ether);
    }

    function testAtomicSellProbeAndMainBuy() public {
        OpenSnipeExecutor.SnipeParams memory params = _params(true);
        uint256 beforeBalance = token.balanceOf(address(this));
        uint256 ethBefore = address(this).balance;
        executor.snipe{ value: params.maxSpend }(params);
        assert(token.balanceOf(address(this)) - beforeBalance == 1.99 ether);
        assert(ethBefore - address(this).balance == 0.9951 ether);
    }

    function testAtomicProbeRejectsTransferTax() public {
        token.setTax(100);
        OpenSnipeExecutor.SnipeParams memory params = _params(true);
        bool reverted;
        try executor.snipe{ value: params.maxSpend }(params) { }
        catch {
            reverted = true;
        }
        assert(reverted);
    }

    function testAtomicProbeRejectsSellRestrictedToken() public {
        token.setBlockedRecipient(address(manager));
        OpenSnipeExecutor.SnipeParams memory params = _params(true);
        bool reverted;
        try executor.snipe{ value: params.maxSpend }(params) { }
        catch {
            reverted = true;
        }
        assert(reverted);
    }

    function testHookCodeHashMismatchReverts() public {
        OpenSnipeExecutor.SnipeParams memory params = _params(false);
        params.expectedHookCodeHash = bytes32(uint256(1));
        bool reverted;
        try executor.snipe{ value: params.maxSpend }(params) { }
        catch {
            reverted = true;
        }
        assert(reverted);
    }

    function testUnpinnedNonSwapHookIsAllowed() public {
        address nonSwapHook = address(0x10001);
        vm.etch(nonSwapHook, hex"00");
        OpenSnipeExecutor.SnipeParams memory params = _params(false);
        params.poolKey.hooks = nonSwapHook;
        params.expectedPoolId = keccak256(abi.encode(params.poolKey));
        executor.snipe{ value: params.maxSpend }(params);
    }

    function testUnpinnedSwapHookReverts() public {
        address swapHook = address(0x10040);
        vm.etch(swapHook, hex"00");
        OpenSnipeExecutor.SnipeParams memory params = _params(false);
        params.poolKey.hooks = swapHook;
        params.expectedPoolId = keccak256(abi.encode(params.poolKey));
        bool reverted;
        try executor.snipe{ value: params.maxSpend }(params) { }
        catch {
            reverted = true;
        }
        assert(reverted);
    }

    function testHookDataHashMismatchReverts() public {
        OpenSnipeExecutor.SnipeParams memory params = _params(false);
        params.expectedBuyHookDataHash = bytes32(uint256(1));
        bool reverted;
        try executor.snipe{ value: params.maxSpend }(params) { }
        catch {
            reverted = true;
        }
        assert(reverted);
    }

    function testDistinctBuyAndSellHookDataReachPoolManager() public {
        MockHook hook = new MockHook();
        OpenSnipeExecutor.SnipeParams memory params = _params(true);
        params.poolKey.hooks = address(hook);
        params.expectedPoolId = keccak256(abi.encode(params.poolKey));
        params.expectedHookCodeHash = address(hook).codehash;
        params.buyHookData = hex"1234";
        params.sellHookData = hex"5678";
        params.expectedBuyHookDataHash = keccak256(params.buyHookData);
        params.expectedSellHookDataHash = keccak256(params.sellHookData);

        executor.snipe{ value: params.maxSpend }(params);
        assert(manager.hookDataHashes(0) == keccak256(hex"1234"));
        assert(manager.hookDataHashes(1) == keccak256(hex"5678"));
        assert(manager.hookDataHashes(2) == keccak256(hex"1234"));
    }

    function testExpiredBlockReverts() public {
        OpenSnipeExecutor.SnipeParams memory params = _params(false);
        params.maxBlockNumber = block.number - 1;
        bool reverted;
        try executor.snipe{ value: params.maxSpend }(params) { }
        catch {
            reverted = true;
        }
        assert(reverted);
    }

    function testWrongPoolIdReverts() public {
        OpenSnipeExecutor.SnipeParams memory params = _params(false);
        params.expectedPoolId = bytes32(uint256(1));
        bool reverted;
        try executor.snipe{ value: params.maxSpend }(params) { }
        catch {
            reverted = true;
        }
        assert(reverted);
    }

    function testTransferTaxRevertsRealOutputGuard() public {
        token.setTax(1000);
        OpenSnipeExecutor.SnipeParams memory params = _params(false);
        bool reverted;
        try executor.snipe{ value: params.maxSpend }(params) { }
        catch {
            reverted = true;
        }
        assert(reverted);
    }

    function testPartialSwapRevertsWhenPriceLimitReached() public {
        manager.setPartial(true);
        OpenSnipeExecutor.SnipeParams memory params = _params(false);
        bool reverted;
        try executor.snipe{ value: params.maxSpend }(params) { }
        catch {
            reverted = true;
        }
        assert(reverted);
    }

    function _params(bool probe)
        private
        view
        returns (OpenSnipeExecutor.SnipeParams memory params)
    {
        IPoolManager.PoolKey memory key = IPoolManager.PoolKey({
            currency0: address(0),
            currency1: address(token),
            fee: 3000,
            tickSpacing: 60,
            hooks: address(0)
        });
        params = OpenSnipeExecutor.SnipeParams({
            poolKey: key,
            zeroForOne: true,
            amountIn: 1 ether,
            minAmountOut: 19 ether / 10,
            sqrtPriceLimitX96: 4_295_128_740,
            maxBlockNumber: block.number + 1,
            maxSpend: 1 ether,
            expectedPoolId: keccak256(abi.encode(key)),
            expectedHookCodeHash: bytes32(0),
            expectedBuyHookDataHash: keccak256(""),
            expectedSellHookDataHash: keccak256(""),
            enableSellProbe: probe,
            sellProbeBps: 50,
            minProbeReturnBps: 9000,
            buyHookData: "",
            sellHookData: ""
        });
    }

    receive() external payable { }
}
