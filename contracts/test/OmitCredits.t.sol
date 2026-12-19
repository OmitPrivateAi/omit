// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {Test} from "forge-std/Test.sol";
import {OmitCredits} from "../src/OmitCredits.sol";

contract RejectingTreasury {
    receive() external payable {
        revert("no");
    }
}

contract OmitCreditsTest is Test {
    OmitCredits credits;
    address payable treasury = payable(makeAddr("treasury"));
    address issuer = makeAddr("issuer");
    address buyer = makeAddr("buyer");
    bytes32 constant KEY0 = keccak256("epoch-0-public-key");

    bytes32 constant PRICES = keccak256("price-table");

    uint32 constant RATE0 = 14;

    event Bought(bytes32 indexed orderId, uint8 size, uint256 indexed epoch, uint32 topTokens, uint256 week);
    event RatePosted(uint256 indexed week, uint32 topTokensPerSmall, bytes32 priceTableHash);

    function setUp() public {
        credits = new OmitCredits(treasury, issuer);
        vm.startPrank(issuer);
        credits.postKey(0, KEY0);
        credits.postRate(0, RATE0, PRICES);
        vm.stopPrank();
        vm.deal(buyer, 1000 ether);
    }

    function _order(string memory secret) internal pure returns (bytes32) {
        return keccak256(abi.encode(secret));
    }

    function test_buyEachSize() public {
        uint256[3] memory sizes = [credits.SMALL(), credits.MEDIUM(), credits.LARGE()];
        uint32[3] memory mult = [uint32(1), 5, 25];
        for (uint8 i; i < 3; i++) {
            bytes32 id = _order(string(abi.encode(i)));
            vm.expectEmit(true, true, false, true);
            emit Bought(id, i + 1, 0, RATE0 * mult[i], 0);
            vm.prank(buyer);
            credits.buy{value: sizes[i]}(id, 0);
            assertTrue(credits.ordered(id));
        }
        assertEq(address(credits).balance, 0.31 ether);
    }

    function test_wrongAmountReverts() public {
        vm.prank(buyer);
        vm.expectRevert(OmitCredits.WrongAmount.selector);
        credits.buy{value: 0.02 ether}(_order("a"), 0);
    }

    function testFuzz_onlyExactSizes(uint256 amount) public {
        amount = bound(amount, 0, 10 ether);
        vm.assume(amount != 0.01 ether && amount != 0.05 ether && amount != 0.25 ether);
        vm.prank(buyer);
        vm.expectRevert(OmitCredits.WrongAmount.selector);
        credits.buy{value: amount}(_order("f"), 0);
    }

    function test_orderIdOnce() public {
        bytes32 id = _order("once");
        vm.prank(buyer);
        credits.buy{value: 0.01 ether}(id, 0);
        vm.prank(buyer);
        vm.expectRevert(OmitCredits.OrderUsed.selector);
        credits.buy{value: 0.01 ether}(id, 0);
    }

    function test_noKeyNoSale() public {
        vm.prank(issuer);
        credits.postRate(4, RATE0, PRICES);
        vm.warp(block.timestamp + 30 days); // epoch 1 (week 4, rate posted), no key posted
        vm.prank(buyer);
        vm.expectRevert(OmitCredits.NoKeyForEpoch.selector);
        credits.buy{value: 0.01 ether}(_order("k"), 0);
    }

    function test_futureKeyThenBuyInThatEpoch() public {
        vm.startPrank(issuer);
        credits.postKey(1, keccak256("k1"));
        credits.postRate(4, 15, PRICES);
        vm.stopPrank();
        vm.warp(block.timestamp + 30 days);
        assertEq(credits.currentEpoch(), 1);
        assertEq(credits.currentWeek(), 4);
        bytes32 id = _order("e1");
        vm.expectEmit(true, true, false, true);
        emit Bought(id, 1, 1, 15, 4);
        vm.prank(buyer);
        credits.buy{value: 0.01 ether}(id, 0);
    }

    function test_keyIsWriteOnce() public {
        vm.prank(issuer);
        vm.expectRevert(OmitCredits.KeyAlreadyPosted.selector);
        credits.postKey(0, keccak256("swap"));
        assertEq(credits.epochKey(0), KEY0);
    }

    function test_onlyIssuerPostsKeys() public {
        vm.prank(buyer);
        vm.expectRevert(OmitCredits.NotIssuer.selector);
        credits.postKey(1, keccak256("x"));
    }

    function test_noPastOrEmptyKeys() public {
        vm.warp(block.timestamp + 61 days); // epoch 2
        vm.startPrank(issuer);
        vm.expectRevert(OmitCredits.EpochInPast.selector);
        credits.postKey(1, keccak256("late"));
        vm.expectRevert(OmitCredits.EmptyKey.selector);
        credits.postKey(2, bytes32(0));
        vm.stopPrank();
    }

    function test_sweepToTreasury() public {
        vm.prank(buyer);
        credits.buy{value: 0.25 ether}(_order("s"), 0);
        credits.forwardFunds();
        assertEq(treasury.balance, 0.25 ether);
        assertEq(address(credits).balance, 0);
    }

    function test_sweepRevertsIfTreasuryRejects() public {
        OmitCredits c = new OmitCredits(payable(address(new RejectingTreasury())), issuer);
        vm.startPrank(issuer);
        c.postKey(0, KEY0);
        c.postRate(0, RATE0, PRICES);
        vm.stopPrank();
        vm.prank(buyer);
        c.buy{value: 0.01 ether}(_order("r"), 0);
        vm.expectRevert(OmitCredits.SweepFailed.selector);
        c.forwardFunds();
    }

    function test_plainEthTransferRejected() public {
        vm.prank(buyer);
        (bool ok,) = address(credits).call{value: 0.01 ether}("");
        assertFalse(ok);
    }

    function test_constructorRejectsZero() public {
        vm.expectRevert(OmitCredits.ZeroAddress.selector);
        new OmitCredits(payable(address(0)), issuer);
        vm.expectRevert(OmitCredits.ZeroAddress.selector);
        new OmitCredits(treasury, address(0));
    }

    // ---- weekly rate ----

    function test_rateConstantsAndViews() public view {
        assertEq(credits.WEEK_LENGTH(), 7 days);
        assertEq(credits.EPOCH_LENGTH(), 30 days);
        assertEq(credits.MAX_RATE(), 160);
        assertEq(credits.currentWeek(), 0);
        assertEq(credits.weekRate(0), RATE0);
        assertEq(credits.weekRate(1), 0);
        assertEq(credits.multiplierOf(0), 0);
        assertEq(credits.multiplierOf(1), 1);
        assertEq(credits.multiplierOf(2), 5);
        assertEq(credits.multiplierOf(3), 25);
        assertEq(credits.multiplierOf(4), 0);
        // The multipliers are the ratios of the deposit sizes.
        assertEq(credits.MEDIUM(), 5 * credits.SMALL());
        assertEq(credits.LARGE(), 25 * credits.SMALL());
    }

    function test_postRateEmitsAndStores() public {
        vm.expectEmit(true, false, false, true);
        emit RatePosted(3, 21, PRICES);
        vm.prank(issuer);
        credits.postRate(3, 21, PRICES);
        assertEq(credits.weekRate(3), 21);
        assertEq(credits.weekPrices(3), PRICES);
        assertEq(credits.weekPrices(4), bytes32(0));
    }

    function test_priceTableHashIsRequiredAndWriteOnce() public {
        vm.startPrank(issuer);
        vm.expectRevert(OmitCredits.EmptyPrices.selector);
        credits.postRate(1, 14, bytes32(0));
        credits.postRate(1, 14, PRICES);
        vm.expectRevert(OmitCredits.RateAlreadyPosted.selector);
        credits.postRate(1, 14, keccak256("other-table"));
        vm.stopPrank();
        assertEq(credits.weekPrices(0), PRICES);
        assertEq(credits.weekPrices(1), PRICES);
    }

    // ---- minimum amount (review M7) ----

    // The buyer signs in week 0 expecting rate 14 (350 tokens for 0.25 ETH). The payment is mined in week 1,
    // whose rate the issuer posts only after seeing it pending. Without a minimum this bought 25 tokens.
    function test_minTopTokens_rateSetAfterSigningCannotGiveLess() public {
        bytes32 id = _order("late");
        vm.warp(block.timestamp + 7 days);
        vm.prank(issuer);
        credits.postRate(1, 1, PRICES);
        vm.prank(buyer);
        vm.expectRevert(OmitCredits.BelowMinimum.selector);
        credits.buy{value: 0.25 ether}(id, 350);
        assertFalse(credits.ordered(id));
        assertEq(address(credits).balance, 0);
        assertEq(buyer.balance, 1000 ether);
    }

    function test_minTopTokens_exactAndBetterRatePass() public {
        vm.prank(issuer);
        credits.postRate(1, 15, PRICES);
        bytes32 a = _order("exact");
        vm.expectEmit(true, true, false, true);
        emit Bought(a, 2, 0, 70, 0);
        vm.prank(buyer);
        credits.buy{value: 0.05 ether}(a, 70);
        vm.prank(buyer);
        vm.expectRevert(OmitCredits.BelowMinimum.selector);
        credits.buy{value: 0.05 ether}(_order("one-more"), 71);
        // Mined a week later at a better rate: the buyer gets more, never less.
        vm.warp(block.timestamp + 7 days);
        bytes32 b = _order("better");
        vm.expectEmit(true, true, false, true);
        emit Bought(b, 2, 0, 75, 1);
        vm.prank(buyer);
        credits.buy{value: 0.05 ether}(b, 70);
    }

    function testFuzz_minTopTokens(uint32 rate, uint32 min, uint8 sizeIdx) public {
        rate = uint32(bound(rate, 1, 160));
        sizeIdx = uint8(bound(sizeIdx, 0, 2));
        uint256[3] memory sizes = [credits.SMALL(), credits.MEDIUM(), credits.LARGE()];
        uint32[3] memory mult = [uint32(1), 5, 25];
        vm.prank(issuer);
        credits.postRate(1, rate, PRICES);
        vm.warp(block.timestamp + 7 days);
        bytes32 id = keccak256(abi.encode(rate, min, sizeIdx));
        uint32 gets = rate * mult[sizeIdx];
        vm.prank(buyer);
        if (min > gets) vm.expectRevert(OmitCredits.BelowMinimum.selector);
        credits.buy{value: sizes[sizeIdx]}(id, min);
        assertEq(credits.ordered(id), min <= gets);
    }

    function test_rateIsWriteOnce() public {
        vm.startPrank(issuer);
        vm.expectRevert(OmitCredits.RateAlreadyPosted.selector);
        credits.postRate(0, 15, PRICES);
        vm.expectRevert(OmitCredits.RateAlreadyPosted.selector);
        credits.postRate(0, RATE0, PRICES); // the same value again is refused too
        credits.postRate(1, 20, PRICES);
        vm.expectRevert(OmitCredits.RateAlreadyPosted.selector);
        credits.postRate(1, 19, PRICES);
        vm.stopPrank();
        assertEq(credits.weekRate(0), RATE0);
        assertEq(credits.weekRate(1), 20);
    }

    function test_onlyIssuerPostsRates() public {
        vm.prank(buyer);
        vm.expectRevert(OmitCredits.NotIssuer.selector);
        credits.postRate(1, 14, PRICES);
        vm.prank(treasury);
        vm.expectRevert(OmitCredits.NotIssuer.selector);
        credits.postRate(1, 14, PRICES);
        assertEq(credits.weekRate(1), 0);
    }

    function test_noPastWeekRate() public {
        vm.warp(block.timestamp + 15 days); // week 2
        assertEq(credits.currentWeek(), 2);
        vm.startPrank(issuer);
        vm.expectRevert(OmitCredits.WeekInPast.selector);
        credits.postRate(1, 14, PRICES);
        credits.postRate(2, 14, PRICES); // the current week is allowed (late post)
        credits.postRate(9, 14, PRICES); // and any future week
        vm.stopPrank();
    }

    function test_rateBounds() public {
        vm.startPrank(issuer);
        vm.expectRevert(OmitCredits.ZeroRate.selector);
        credits.postRate(1, 0, PRICES);
        vm.expectRevert(OmitCredits.RateTooHigh.selector);
        credits.postRate(1, 161, PRICES);
        vm.expectRevert(OmitCredits.RateTooHigh.selector);
        credits.postRate(1, 1400, PRICES); // the ETH price posted by mistake in place of the rate
        vm.expectRevert(OmitCredits.RateTooHigh.selector);
        credits.postRate(1, type(uint32).max, PRICES);
        credits.postRate(1, 160, PRICES);
        credits.postRate(2, 1, PRICES);
        vm.stopPrank();
        assertEq(credits.weekRate(1), 160);
    }

    function test_buyWithoutRateReverts() public {
        vm.warp(block.timestamp + 7 days); // week 1, same key epoch, no rate posted
        assertEq(credits.currentEpoch(), 0);
        assertEq(credits.currentWeek(), 1);
        bytes32 id = _order("norate");
        vm.prank(buyer);
        vm.expectRevert(OmitCredits.NoRateForWeek.selector);
        credits.buy{value: 0.01 ether}(id, 0);
        assertFalse(credits.ordered(id));
        assertEq(address(credits).balance, 0);
        // A late post for the running week opens buying again; the order id is still free.
        vm.prank(issuer);
        credits.postRate(1, 13, PRICES);
        vm.expectEmit(true, true, false, true);
        emit Bought(id, 1, 0, 13, 1);
        vm.prank(buyer);
        credits.buy{value: 0.01 ether}(id, 0);
    }

    function test_eventValuesAcrossWeekBoundary() public {
        uint256 start = block.timestamp;
        vm.prank(issuer);
        credits.postRate(1, 17, PRICES);
        uint256[3] memory sizes = [credits.SMALL(), credits.MEDIUM(), credits.LARGE()];
        uint32[3] memory mult = [uint32(1), 5, 25];

        // Last second of week 0: the old rate.
        vm.warp(start + 7 days - 1);
        assertEq(credits.currentWeek(), 0);
        for (uint8 i; i < 3; i++) {
            bytes32 id = keccak256(abi.encode("w0", i));
            vm.expectEmit(true, true, false, true);
            emit Bought(id, i + 1, 0, RATE0 * mult[i], 0);
            vm.prank(buyer);
            credits.buy{value: sizes[i]}(id, 0);
        }
        // First second of week 1: the new rate. 17, 85, 425 top tokens.
        vm.warp(start + 7 days);
        assertEq(credits.currentWeek(), 1);
        for (uint8 i; i < 3; i++) {
            bytes32 id = keccak256(abi.encode("w1", i));
            vm.expectEmit(true, true, false, true);
            emit Bought(id, i + 1, 0, 17 * mult[i], 1);
            vm.prank(buyer);
            credits.buy{value: sizes[i]}(id, 0);
        }
        // Week 2 has no rate: closed.
        vm.warp(start + 14 days);
        vm.prank(buyer);
        vm.expectRevert(OmitCredits.NoRateForWeek.selector);
        credits.buy{value: 0.01 ether}(_order("w2"), 0);
    }

    function test_maxRateLargeOrder() public {
        vm.prank(issuer);
        credits.postRate(1, 160, PRICES);
        vm.warp(block.timestamp + 7 days);
        bytes32 id = _order("max");
        vm.expectEmit(true, true, false, true);
        emit Bought(id, 3, 0, 4000, 1);
        vm.prank(buyer);
        credits.buy{value: 0.25 ether}(id, 0);
    }

    function testFuzz_rateAndWeek(uint32 rate, uint256 week, uint256 offset, uint8 sizeIdx) public {
        rate = uint32(bound(rate, 1, 160));
        week = bound(week, 1, 4); // weeks 1..4 start inside key epoch 0 (week 4 ends in epoch 1)
        offset = bound(offset, 0, 7 days - 1);
        sizeIdx = uint8(bound(sizeIdx, 0, 2));
        uint256[3] memory sizes = [credits.SMALL(), credits.MEDIUM(), credits.LARGE()];
        uint32[3] memory mult = [uint32(1), 5, 25];
        vm.startPrank(issuer);
        credits.postKey(1, keccak256("k1"));
        credits.postRate(week, rate, PRICES);
        vm.stopPrank();
        uint256 t = credits.genesis() + week * 7 days + offset;
        vm.warp(t);
        assertEq(credits.currentWeek(), week);
        uint256 epoch = (t - credits.genesis()) / 30 days;
        bytes32 id = keccak256(abi.encode(rate, week, offset, sizeIdx));
        vm.expectEmit(true, true, false, true);
        emit Bought(id, sizeIdx + 1, epoch, rate * mult[sizeIdx], week);
        vm.prank(buyer);
        credits.buy{value: sizes[sizeIdx]}(id, 0);
        // Every other week without a rate stays closed.
        vm.warp(credits.genesis() + (week + 1) * 7 days);
        if (credits.epochKey(credits.currentEpoch()) != bytes32(0)) {
            vm.prank(buyer);
            vm.expectRevert(OmitCredits.NoRateForWeek.selector);
            credits.buy{value: 0.01 ether}(keccak256(abi.encode(id)), 0);
        }
    }

    function testFuzz_postRateRules(uint256 nowWeek, uint256 week, uint32 rate) public {
        nowWeek = bound(nowWeek, 0, 500);
        week = bound(week, 0, 1000);
        vm.warp(credits.genesis() + nowWeek * 7 days + 3 days);
        vm.prank(issuer);
        if (rate == 0) {
            vm.expectRevert(OmitCredits.ZeroRate.selector);
        } else if (rate > 160) {
            vm.expectRevert(OmitCredits.RateTooHigh.selector);
        } else if (week < nowWeek) {
            vm.expectRevert(OmitCredits.WeekInPast.selector);
        } else if (week == 0) {
            vm.expectRevert(OmitCredits.RateAlreadyPosted.selector);
        }
        credits.postRate(week, rate, PRICES);
        if (rate != 0 && rate <= 160 && week >= nowWeek && week != 0) {
            assertEq(credits.weekRate(week), rate);
            vm.prank(issuer);
            vm.expectRevert(OmitCredits.RateAlreadyPosted.selector);
            credits.postRate(week, rate == 160 ? 159 : rate + 1, PRICES);
        }
    }
}
