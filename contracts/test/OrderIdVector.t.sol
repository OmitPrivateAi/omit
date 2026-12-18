// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {Test} from "forge-std/Test.sol";
import {OmitCredits} from "../src/OmitCredits.sol";

/// Pins the wire encoding of orderId shared with the Rust gateway and client:
/// orderId = keccak256 over the 32 raw bytes of the secret, i.e. keccak256(abi.encode(bytes32 secret)).
/// The same vector is asserted in rust/crates/omit-core (order_id_matches_solidity_vector).
contract OrderIdVectorTest is Test {
    bytes32 constant SECRET = 0x000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f;
    bytes32 constant PRICES = keccak256("price-table");
    bytes32 constant ORDER_ID = 0x8ae1aa597fa146ebd3aa2ceddf360668dea5e526567e92b0321816a4e895bd2d;

    function test_orderIdVector() public pure {
        assertEq(keccak256(abi.encode(SECRET)), ORDER_ID);
        assertEq(keccak256(abi.encodePacked(SECRET)), ORDER_ID);
    }

    function test_buyWithVectorOrderId() public {
        address issuer = makeAddr("issuer");
        OmitCredits credits = new OmitCredits(payable(makeAddr("treasury")), issuer);
        vm.startPrank(issuer);
        credits.postKey(0, keccak256("k"));
        credits.postRate(0, 14, PRICES);
        vm.stopPrank();
        credits.buy{value: 0.01 ether}(keccak256(abi.encode(SECRET)), 0);
        assertTrue(credits.ordered(ORDER_ID));
    }
}
