// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

/// @title OmitCredits
/// @notice Sells prepaid AI credits for ETH in three fixed sizes. The buyer commits to a secret (`orderId` is its
/// keccak256) and later redeems the order off-chain with the gateway for blind-signed credit tokens, so spending a
/// token cannot be linked back to this purchase.
/// @dev The issuer posts the hash of each epoch's blind-signing public key here before that epoch starts. Hashes are
/// write-once, so the issuer cannot hand one buyer a unique key to tag them: clients only accept a key whose hash is
/// on-chain for the epoch their order was bought in. Purchases are final; ETH leaves only to the fixed treasury.
///
/// The amount of credit a deposit buys is also fixed here. Once a week the issuer posts a rate: the number of top
/// tokens (one top token is 1 USD of usage) a SMALL deposit buys in that week. Rates are write-once and the `Bought`
/// event carries the number of top tokens bought, so every buyer of a size in a week gets the same amount and the
/// gateway has no say in it. The buyer states the least amount they accept, so a rate posted after they signed
/// cannot give them less than they were shown.
///
/// The same weekly post commits the hash of the gateway's model price table for that week, so a client can check
/// that the prices it is served are the ones everybody is served.
contract OmitCredits {
    uint256 public constant SMALL = 0.01 ether;
    uint256 public constant MEDIUM = 0.05 ether;
    uint256 public constant LARGE = 0.25 ether;

    uint256 public constant EPOCH_LENGTH = 30 days;
    uint256 public constant WEEK_LENGTH = 7 days;

    /// @notice Largest rate that can be posted: 160 top tokens per SMALL deposit, which is ETH at 16,000 USD.
    /// It keeps a LARGE order (25 x the rate, so at most 4000 tokens) within what one redeem can carry, and it
    /// rejects a mistaken post of the ETH price itself in place of the rate.
    uint32 public constant MAX_RATE = 160;

    /// @notice Receives all sale proceeds.
    address payable public immutable treasury;
    /// @notice The only account that can post epoch key hashes and weekly rates.
    address public immutable issuer;
    /// @notice Start of epoch 0 and of week 0.
    uint256 public immutable genesis;

    /// @notice keccak256 of the issuer's public key for each epoch (zero until posted).
    mapping(uint256 epoch => bytes32 keyHash) public epochKey;
    /// @notice Top tokens a SMALL deposit buys in each week (zero until posted). MEDIUM buys 5 times as many,
    /// LARGE 25 times.
    mapping(uint256 week => uint32 topTokensPerSmall) public weekRate;
    /// @notice Hash of the model price table the gateway serves in each week (zero until posted). Posted together
    /// with the week's rate; the encoding is in docs/protocol.md.
    mapping(uint256 week => bytes32 priceTableHash) public weekPrices;
    /// @notice Orders already bought; an orderId can be used once.
    mapping(bytes32 orderId => bool) public ordered;

    /// @param topTokens Number of top tokens (1 USD each) this order redeems for: the week's rate times 1, 5 or 25.
    /// @param week The week whose rate was applied (the week of the block the purchase was mined in).
    event Bought(bytes32 indexed orderId, uint8 size, uint256 indexed epoch, uint32 topTokens, uint256 week);
    event KeyPosted(uint256 indexed epoch, bytes32 keyHash);
    event RatePosted(uint256 indexed week, uint32 topTokensPerSmall, bytes32 priceTableHash);
    event Forwarded(uint256 amount);

    error NotIssuer();
    error WrongAmount();
    error OrderUsed();
    error NoKeyForEpoch();
    error NoRateForWeek();
    error BelowMinimum();
    error KeyAlreadyPosted();
    error RateAlreadyPosted();
    error EpochInPast();
    error WeekInPast();
    error EmptyKey();
    error ZeroRate();
    error EmptyPrices();
    error RateTooHigh();
    error ZeroAddress();
    error SweepFailed();

    constructor(address payable treasury_, address issuer_) {
        if (treasury_ == address(0) || issuer_ == address(0)) revert ZeroAddress();
        treasury = treasury_;
        issuer = issuer_;
        genesis = block.timestamp;
    }

    /// @notice Current epoch number (30-day key epochs).
    function currentEpoch() public view returns (uint256) {
        return (block.timestamp - genesis) / EPOCH_LENGTH;
    }

    /// @notice Current week number (7-day rate weeks).
    function currentWeek() public view returns (uint256) {
        return (block.timestamp - genesis) / WEEK_LENGTH;
    }

    /// @notice Size code for a payment: 1 small, 2 medium, 3 large, 0 not a valid size.
    function sizeOf(uint256 amount) public pure returns (uint8) {
        if (amount == SMALL) return 1;
        if (amount == MEDIUM) return 2;
        if (amount == LARGE) return 3;
        return 0;
    }

    /// @notice How many SMALL deposits a size code is worth: 1, 5 or 25 (0 for an invalid code).
    function multiplierOf(uint8 size) public pure returns (uint32) {
        if (size == 1) return 1;
        if (size == 2) return 5;
        if (size == 3) return 25;
        return 0;
    }

    /// @notice Buy one order of credits. `orderId` must be keccak256 of a fresh 32-byte secret only the buyer knows.
    /// The order is credited at the rate of the week this transaction is mined in. `minTopTokens` is the least
    /// number of top tokens the buyer accepts for this payment (0 for no minimum): if the week's rate gives less,
    /// for example because the payment was mined in a later week than the buyer expected, the payment reverts.
    function buy(bytes32 orderId, uint32 minTopTokens) external payable {
        uint8 size = sizeOf(msg.value);
        if (size == 0) revert WrongAmount();
        if (ordered[orderId]) revert OrderUsed();
        uint256 epoch = currentEpoch();
        if (epochKey[epoch] == bytes32(0)) revert NoKeyForEpoch();
        uint256 week = currentWeek();
        uint32 rate = weekRate[week];
        if (rate == 0) revert NoRateForWeek();
        uint32 topTokens = rate * multiplierOf(size);
        if (topTokens < minTopTokens) revert BelowMinimum();
        ordered[orderId] = true;
        emit Bought(orderId, size, epoch, topTokens, week);
    }

    /// @notice Post the key hash for the current or a future epoch. Write-once.
    function postKey(uint256 epoch, bytes32 keyHash) external {
        if (msg.sender != issuer) revert NotIssuer();
        if (keyHash == bytes32(0)) revert EmptyKey();
        if (epoch < currentEpoch()) revert EpochInPast();
        if (epochKey[epoch] != bytes32(0)) revert KeyAlreadyPosted();
        epochKey[epoch] = keyHash;
        emit KeyPosted(epoch, keyHash);
    }

    /// @notice Post the rate and the price table hash for the current or a future week. Write-once, both together.
    function postRate(uint256 week, uint32 topTokensPerSmall, bytes32 priceTableHash) external {
        if (msg.sender != issuer) revert NotIssuer();
        if (topTokensPerSmall == 0) revert ZeroRate();
        if (topTokensPerSmall > MAX_RATE) revert RateTooHigh();
        if (priceTableHash == bytes32(0)) revert EmptyPrices();
        if (week < currentWeek()) revert WeekInPast();
        if (weekRate[week] != 0) revert RateAlreadyPosted();
        weekRate[week] = topTokensPerSmall;
        weekPrices[week] = priceTableHash;
        emit RatePosted(week, topTokensPerSmall, priceTableHash);
    }

    /// @notice Send the whole balance to the treasury. Anyone can call.
    function forwardFunds() external {
        uint256 amount = address(this).balance;
        (bool ok,) = treasury.call{value: amount}("");
        if (!ok) revert SweepFailed();
        emit Forwarded(amount);
    }
}
