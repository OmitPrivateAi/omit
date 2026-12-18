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

   It prints the rate, what each size buys, the current week and when it ends, the current rate, the hash of the
   price table in that config, and one line that starts with `cast send`:

       cast send <contract> "postRate(uint256,uint32,bytes32)" <next week> <rate> <price table hash>

   The hash commits the gateway's model prices for that week: clients refuse a price table with any other hash.
   Give the helper the config the gateway will run with in that week (or `--prices-hash`).

   It prints a WARNING if the new rate differs from the current one by more than 20%, refuses a price that gives a
   rate of 0 or above 160, and says so if that week already has a rate.
3. Run the printed command with the issuer key, adding your RPC and signer flags, for example
   `--rpc-url $ETH_RPC_URL --account omit-issuer` (or `--ledger`, or `--interactive`). Never put the key on the
   gateway host; the gateway does not need it.
4. Check it: `cast call <contract> "weekRate(uint256)(uint32)" <next week>` must print the rate, and
   `cast call <contract> "weekPrices(uint256)(bytes32)" <next week>` the hash.

The gateway needs no restart and no config change as long as the prices stay the same. It reads each order's amount
from the `Bought` event.

## Changing model prices

Prices are fixed per week by the hash in the weekly post. To change them (or to add or remove a model):

1. Prepare the new config. Run the rate helper with it for the coming week and post the printed command. The
   helper prints a NOTE when the hash differs from the running week's.
2. When that week starts, restart the gateway with the new config. Until then keep the old one.

The gateway prints `price table: matches the hash posted on-chain for week N` at start and again whenever that
changes, and a `WARNING` when its table is not the committed one. While they differ, clients refuse to send
requests (nothing is lost; they retry after their next reload). A price table cannot change inside a week.

## If a week is missed

Nothing breaks. From the opening second of a week without a rate:

- `buy` reverts with `NoRateForWeek`. A buyer who tries loses only the gas of the reverted transaction, and their
  order id stays usable.
- `omit wallet buy` tells the user that buying is paused and creates no order.
- Redeeming earlier orders, spending credits and getting change all work as before.

Clients keep using the price table committed for the latest earlier week (they look back up to 12 weeks).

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

Days before each 30-day epoch starts, not on the day: `omit-gateway keygen --key-dir <dir> --epoch <n>`, post the
printed hash with `OmitCredits.postKey(n, hash)`, restart the gateway so it loads the new key set. The gateway
loads every key file it finds, also for epochs that have not started, so the restart can be done well ahead. If the
key set of a new epoch is not loaded when the epoch starts, every chat request is refused with `stale_epoch` and
redeems of new orders get `unavailable` until it is. Buying also needs the epoch's key hash (`NoKeyForEpoch`
otherwise). A week can straddle two epochs; the rate and the key are independent.

Always generate a new key set. The gateway refuses to start if the same key appears twice, within one set or in two
epochs (a copied key file).

## Restarts

On SIGTERM or Ctrl-C the gateway stops taking requests and waits up to two minutes for requests in flight to
settle. A request cut off between the provider's answer and its settlement would be refunded in full although it
was served, so do not kill the process hard unless it hangs.

## Chain view: chain id, epoch, finality

- `chain_id` in the config is required (1 for Ethereum mainnet). The gateway refuses to start when its RPC node
  reports another chain.
- The current epoch lives in the gateway's database and never goes down. A reading from the node is adopted only
  if it is not below the stored one and agrees with `genesis` and this host's clock (15 minutes of slack). Keep the
  host clock synchronised. A refused reading prints one line starting with `ALARM:` and raises the `epoch_alarms`
  counter; the gateway keeps serving on the stored epoch and prunes nothing. An alarm means the RPC node or the
  clock is wrong: fix it, do not delete the database.
- Never delete or replace the database while tokens are in circulation: it is the only record of spent tokens and
  redeemed orders.
- A deposit is redeemed once it is in a block the chain reports as `finalized` (about 13 minutes on mainnet). Set
  `confirmations` in the config (or `OMIT_CONFIRMATIONS`) to use a fixed number of blocks instead, for example if
  the RPC node does not support the `finalized` tag.

## Output

Start-up lines, alarms, price table status changes, and one line of counters per hour when they changed. The
counter line is hourly on purpose: printed more often it would be a timeline of single redeems and requests.

## At start-up: model list check

`omit-gateway run` asks the provider for `GET /v1/models` (with the provider key in the Authorization header; the
key is never printed) and compares it with the configured models:

- `warning: configured model "<id>" is not listed by the provider's /v1/models`: requests for that model will fail
  and be refunded. Fix the id in the config or remove the model.
- `note: the provider lists N models that are not offered here: ...`: new models to price and add, if wanted.
- `warning: could not read the provider's /v1/models`: the check was skipped. The gateway serves anyway.

## Config changes

`chain_id` is now required. `confirmations` now defaults to the finalized block (see above).

The `credits` table is gone from the gateway config. A config file that still has it is refused at start-up with a
message that says why. Remove the field; there is nothing to replace it with.
