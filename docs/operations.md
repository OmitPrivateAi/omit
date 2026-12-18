# Omit operations

Routines for the operator. Nothing in the software sends a transaction: every on-chain step below is a command the
operator runs with the issuer key.

## Weekly: post next week's rate

What the rate is: the number of 1 USD tokens a 0.01 ETH deposit buys during one week, `floor(0.01 x ETH price)`.
Weeks are 7 days, counted from the contract's `genesis`. Details and the reasoning are in `credits.md`.

When: any time before the next week starts. A day or two ahead is a good habit. Do not post many weeks ahead: a
posted rate can never be changed.

Steps:

1. Pick the ETH reference price in USD for next week. Round down or take a little off spot if the market is
   falling; the rate cannot be lowered later.
2. Let the helper work out the rate and the week number. It reads the chain and sends nothing:

       omit-gateway rate --usd-per-eth 1432.50 --config gateway.json
       # or: omit-gateway rate --usd-per-eth 1432.50 --rpc <url> --contract <0x..>

   It prints the rate, what each size buys, the current week and when it ends, the current rate, and one line that
   starts with `cast send`:

       cast send <contract> "postRate(uint256,uint32)" <next week> <rate>

   It prints a WARNING if the new rate differs from the current one by more than 20%, refuses a price that gives a
   rate of 0 or above 160, and says so if that week already has a rate.
3. Run the printed command with the issuer key, adding your RPC and signer flags, for example
   `--rpc-url $ETH_RPC_URL --account omit-issuer` (or `--ledger`, or `--interactive`). Never put the key on the
   gateway host; the gateway does not need it.
4. Check it: `cast call <contract> "weekRate(uint256)(uint32)" <next week>` must print the rate.

The gateway needs no restart and no config change. It reads each order's amount from the `Bought` event.

## If a week is missed

Nothing breaks. From the start of a week without a rate:

- `buy` reverts with `NoRateForWeek`. A buyer who tries loses only the gas of the reverted transaction, and their
  order id stays usable.
- `omit wallet buy` tells the user that buying is paused and creates no order.
- Redeeming earlier orders, spending credits and getting change all work as before.

To reopen buying, post a rate for the running week (allowed at any time during that week):

    omit-gateway rate --usd-per-eth <price> --week <current week> --config gateway.json

The helper prints the current week number and this hint whenever the running week has no rate. Past weeks cannot be
posted and do not need to be.

## If a wrong rate was posted

A posted rate is final for its week. There is no on-chain way to change it and the gateway honours every order at the
amount in its event.

- Too low: buyers get less usage per ETH for that week. Tell users; post the right rate for the week after.
- Too high: the operator pays the difference in provider cost for that week's deposits. The contract caps the damage
  at rate 160. If the gap is large, the remaining lever is off-chain and visible to everyone: stop the gateway's
  redeem endpoint for new orders and announce it. Decide this case by case; it breaks the promise the rate makes.

This is why the helper warns on big changes and why the rate should be posted only one week ahead.

## Monthly: key epoch

Unchanged. Before each 30-day epoch starts: `omit-gateway keygen --key-dir <dir> --epoch <n>`, post the printed hash
with `OmitCredits.postKey(n, hash)`, restart the gateway so it loads the new key set. Buying also needs the epoch's key
hash (`NoKeyForEpoch` otherwise). A week can straddle two epochs; the rate and the key are independent.

## At start-up: model list check

`omit-gateway run` asks the provider for `GET /v1/models` (with the provider key in the Authorization header; the
key is never printed) and compares it with the configured models:

- `warning: configured model "<id>" is not listed by the provider's /v1/models`: requests for that model will fail
  and be refunded. Fix the id in the config or remove the model.
- `note: the provider lists N models that are not offered here: ...`: new models to price and add, if wanted.
- `warning: could not read the provider's /v1/models`: the check was skipped. The gateway serves anyway.

## Config change from the earlier build

The `credits` table is gone from the gateway config. A config file that still has it is refused at start-up with a
message that says why. Remove the field; there is nothing to replace it with.
