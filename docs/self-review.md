# Gateway and client self-review (2026-12-18)

Scope: `rust/` (omit-core, omit-gateway, omit-client) as built on 2026-12-18, read again as a hostile auditor after
the end-to-end test passed. This is the author reviewing their own work. It does not replace the independent review
in the build plan. That review took place on 2026-12-18; its findings and what was done about each are in the last
section of this file, and the entries below were brought up to date with it.

Severity: H = breaks unlinkability or lets someone take money, M = weakens privacy or costs the operator in some
conditions, L = hardening.

## Fixed during this review

| # | Sev | Finding | Fix |
|---|-----|---------|-----|
| F1 | H | Deposit size leaked at spend time. Credits per size were not multiples of the top token, so each size left its own set of small "remainder" tokens in a fresh wallet; spending them revealed the size bought. | Credit unit changed to 2^-20 USD so every size is a whole number of 1 USD tokens (14, 70, 350). Since the weekly-rate change the contract enforces this: an order is `rate x (1, 5, 25)` top tokens and nothing else can be redeemed. |
| F2 | H | Tagging through gateway-supplied limits. The client took `valid_epochs`, `max_spend_tokens` and the `max_tokens` ceiling from the gateway. A gateway could hand one session unusual values and recognise that session's later requests (for example by the value `max_tokens` is clamped to, which is forwarded). | These are protocol constants compiled into the client (`VALID_EPOCHS`, `MAX_SPEND_TOKENS`, `MAX_OUTPUT_TOKENS`). The gateway's copies are informational. The current epoch is read from the contract, never from the gateway. |
| F3 | M | Streaming underpayment. A client that dropped the connection before the usage chunk was billed by a byte estimate, which can be below real usage. | After a client disconnect the gateway keeps reading the provider stream to the end and bills real usage; the change waits at `/v1/change`. The estimate is now used only when the provider itself sends no usage. |
| F4 | M | Cancelled accounting (caught while writing the handler, never in a tested build). If a spend were settled inside the HTTP handler, a client could disconnect between mark-spent and settlement and later claim a refund for a served request. | Settlement runs in a detached task that owns the in-flight marker; a disconnect cannot cancel it. Refund on recovery is only given when the spend is open and not in flight (a real crash). Covered by `recovery_after_interruption` and the e2e crash case. |
| F5 | M | Redeem queue. Redeem requests waited for a slot without bound, each holding up to 1 MiB. | `try_acquire`: answer `busy` at once when all slots are taken. The body shape is checked before any chain call. |
| F6 | M | Unbounded work from numbers. A huge `credits` value (config, or served to a client) meant a huge loop of blinded messages. | Cap of 4096 messages per redeem on both sides (`MAX_REDEEM_MESSAGES`). |
| F7 | M | Two client processes on one wallet could overwrite each other's tokens. | Exclusive file lock for writers; `wallet balance` opens read-only. |
| F8 | M | Browser attacks on the local endpoint. Any web page could POST to 127.0.0.1 and burn credits (no CORS needed for a simple request), or reach it by DNS rebinding. | The local endpoint requires `Content-Type: application/json` and a loopback Host header; a warning is printed for a non-loopback `--listen`. |
| F9 | L | Flaky unit test (a message blinded for one key can be out of range for another). | Test accepts either failure. |
| F10 | L | `cost()` could overflow u128 with absurd prices. | Saturating arithmetic, tested. |

## Linkability: what remains

R1 (M) Denomination patterns. Change is the binary form of `paid - cost`, so a wallet that has been used holds a
particular mix of small tokens, and the mix it presents later narrows down which earlier change it came from. With
few users the gateway could chain some requests of one wallet. Mitigations in place: fresh wallets are all alike
(F1), tokens are picked at random, change shape is fixed, overpayment is bounded. Not solved. The gateway now has a
swap endpoint (`/v1/swap`), which the client uses for tokens of refused requests; a swap returns the same value in
its canonical split, so it does not by itself hide a wallet's mix. Options for a later version: swaps that split
and merge at random times, or fixed price classes. An honest limit to publish.

R2 (M) Timing. The gateway sees the redeem of a known order and, soon after, spends from a new Tor circuit. The
client waits a random 2 to 15 minutes between seeing the deposit and redeeming, and new credits then rest for a
random 10 to 60 minutes before the client will spend them (`--rest`; the user can shorten it). Longer is better,
and small user numbers make this worse. See M8 in the last section: a fresh wallet is still recognisable.

R3 (M) Parameters not committed on-chain. Two parts:

- R3a, credits per deposit size: CLOSED 2026-12-18. The initial build kept the credit amounts in the gateway config
  and published them at `/keys`, so the gateway could have credited two buyers of the same size differently. Now the
  issuer posts one write-once rate per week on-chain, the `Bought` event carries the number of top tokens, and both
  sides take the amount only from that event. The gateway has no credit table (an old config with one is refused)
  and the client ignores anything a gateway publishes about amounts. Covered by forge tests, `bought_log_decoding`,
  `legacy_credits_table_is_rejected` and the e2e (two weeks with different rates, a week without a rate).
- R3b, price per model: CLOSED 2026-12-18 (review M9). The hash of the price table is committed on-chain with
  every weekly rate (`weekPrices`), and the client refuses a table from the gateway whose hash is not the committed
  one. What remains is in the last section under M9.

R4 (M) Epoch partition. A token shows its key epoch, which says in which 30-day window it (or its ancestor) was
issued. Change is always signed under the current epoch, which moves used balances forward. Early in an epoch the
set of holders of new-epoch tokens is small.

R5 (M) Request content and parameters. The gateway sees prompts in plaintext, and sampling parameters, tool
definitions, `max_tokens` and the conversation history pass through unchanged. An application with unusual
parameters is recognisable; every turn of a conversation carries the earlier turns. The rewriter is best effort. It
now rewrites every plain-text user message and reuses the earlier rewritten form of a message, so the history does
not go out in the user's own wording (review M5); assistant messages, tool results and non-text content pass
unchanged, and with `--rewriter-fail-open` a message goes out as written when the rewriter fails.

R6 (L) The client's RPC node learns which order id a Tor circuit asks about during redeem. With `--no-tor` it learns
the IP address. A dishonest RPC node colluding with the gateway could defeat the key hash check; use a node you
trust.

R7 (L) Gateway storage. Spent serials, redeemed order ids with their blind signatures, and one record per spend
(hash of its serials, amount paid, signed change) until the epoch expires. No timestamps, no row order, no prompt
or response data, `secure_delete` on. The spend record is what makes lost responses and crashes recoverable; it
stores no more than the gateway saw anyway. No-logs remains a policy, not a proof.

R8 (L) Error codes are distinct (`bad_token`, `token_expired`, `token_spent`, ...). They reveal nothing about other
users but do let a holder of a token test whether it was spent. Provider errors are collapsed to `upstream_error`.

R9 (L) Process output. Counters only (requests, refusals, credits issued and charged), printed once an hour when
they change (once a minute before the review, see L2), plus alarm lines about the chain view. The provider key is held in a type whose debug output is `[redacted]`, is sent only in the
Authorization header, and RPC errors never include the URL. Checked in the e2e (key, prompt, response, secret and
order id absent from logs and database). Not checked: what a reverse proxy or the onion service in front of the
gateway logs.

R10 (L) Week of purchase. The week and the amount of every order are public in its event (they were already
derivable from the block time and the size). Tokens do not carry them: wallets redeemed in different weeks hold
different numbers of the same top tokens under the same epoch key, so the weekly rate adds no new mark to a spend.

## Correctness: what remains

C1 (M) Crash after the provider answered but before settlement: the spend is still open, so the client gets a full
refund for a request that was served. Operator loss, bounded by requests in flight at the moment of a crash. A
normal stop (SIGTERM) now waits for requests in flight, so only a hard kill or a crash has this effect.

C2 (M) Reorgs: by default a deposit is redeemed only once it is in a finalized block (review L10), so this needs a
finality failure of the chain. With `confirmations` set to a number, a reorg deeper than that number could leave
tokens issued for a deposit that vanished. Operator risk.

C3 (M) Trust in the gateway's RPC node for deposits. A lying node could invent deposits. Run your own node.

C4 (L) Orders must be redeemed before their epoch's key set expires (60 to 90 days). After that the deposit is
lost. `omit wallet buy` and `omit wallet redeem` print the deadline.

C5 (L) If the provider's usage report exceeds the bound the client paid for, the charge is capped at what was paid.

C6 (L) A blinded change message outside the key's range cannot be signed; that slot is returned empty and the
sender loses that part. Only a broken client produces one.

C8 (M) Weekly rate is fixed in advance and cannot be changed. If ETH falls during a week, deposits of that week buy
more usage in USD than they are worth. The margin is now 5% (operating costs only) plus the rounding down, so a
fall of more than about 5% within a week is a loss the operator carries; post rates conservatively. The same holds
for the price table, which is now committed per week: a rise in the provider's list prices inside a week is carried
by the operator. A wrong rate
(posted too high, or far ahead) cannot be corrected, only bounded: `MAX_RATE` is 160 and the helper refuses absurd
prices and warns on a change of more than 20%. Operator risk; see `operations.md`.

C9 (L) A missed week pauses buying (`NoRateForWeek`) until a rate for the running week is posted. Redeeming and
spending are not affected. Tested in the e2e.

C10 (L) `/redeem` now accepts bodies up to 3 MiB (was 1 MiB) so that the largest order (4000 messages) fits. The
redeem slots still bound signing work; body reading itself is not bounded by them (as before).

C7 (L) Checked and found sound: concurrent spends of one token (SQLite primary key inside an IMMEDIATE transaction,
8-thread test); partial spends (all serials or none); replay of `/redeem` (same set gives the stored answer, another
set is refused, concurrent attempts race on the primary key); replay of `/v1/change` (stored result, never a second
different signature set); relabelled denomination or epoch (each has its own key); re-randomised token (the spent
set is keyed by serial); recovery racing with a running request (in-flight marker is set before the serials are
marked and dropped after settlement).

## Denial of service: what remains

D1 (M) No per-client rate limit, by design (no IP addresses). Limits in place: 1 MiB bodies, 512 messages, 64 tokens
per spend, fixed change shape, 4 concurrent redeems, 256 concurrent chats, 8 MiB provider responses, 1 MiB SSE
lines, provider timeout 600 s. Signature checks before spending cost about 64 RSA verifications per request at most.
Connection floods must be handled in front of the gateway (onion service settings, reverse proxy).

D2 (L) `/redeem` with a well-shaped body and a random secret costs one `eth_call`. Bounded by the redeem slots.
Repeated requests for one paid order no longer cost chain calls and are cut off after 5 refusals (review M2).

D3 (L) The client reads `/keys` and `/v1/models` without a size limit; a hostile gateway could waste client memory.

## Not built or not tested

- No call to the real provider was made. ZDR behaviour per model, real usage fields and real streaming format are
  untested.
- No real Tor run. The SOCKS path is the `socks` feature of reqwest with `socks5h` and random credentials; it was
  not exercised in tests (they use `--no-tor`).
- The `finalized` block tag and the clock check of the epoch are off on the local test chain, so neither has run before the
  testnet rehearsal.
- No key rotation tooling beyond `keygen` and `keyhash`; no automatic posting of key hashes or weekly rates
  (`omit-gateway rate` prints the command; the operator sends it).
- The start-up model check was only run against the mock provider.
- Passphrase prompt echoes input (use `--passphrase-file` or `OMIT_PASSPHRASE`).
- No images or other non-text content.
- Token discount path: not part of v1.

## Separate review 2026-12-18

A separate review session, run by an AI reviewer that did not write the code; it is not a professional audit.
The full report is `docs/review-2026-12-18.md` (0 critical, 2 high, 9 medium, 10 low, 6 info). One line
per finding: fixed (how, which test), mitigated (what remains) or accepted (why). Tests are Rust unit tests unless
marked forge (contract tests), client (`omit-client/tests/review.rs`) or e2e (`rust/e2e.sh` and its driver). State
after the fixes: `forge test` 30/30, `cargo test` 61/61, `rust/e2e.sh` 88 checks, all on a local chain with a mock
provider. The fixes have not been reviewed by a second party yet.

High:

- H1 fixed. The gateway's epoch and a pruning floor are stored in its database and never go down; tokens and
  orders of an epoch below the floor are refused whatever epoch is reported later; a reading is adopted only if it
  is not below the stored one and agrees with `genesis` and the host clock (or, without a clock, rises by at most
  one); rows are kept one epoch past the floor; the chain id is in the config and a mismatch stops the start;
  requests can trigger a chain reading at most every 5 seconds. Tests:
  `epoch_going_backwards_does_not_reopen_spent_tokens_or_redeemed_orders` (the reviewer's proof, inverted),
  `epoch_adoption_rules`, `epoch_and_floor_only_go_up`, e2e "gateway refuses to start when the RPC node is not on
  the configured chain".
- H2 fixed. A token counts as used once it has left the client: tokens of a refused request are held as a group,
  never selected for another request, and exchanged for fresh ones through the new `POST /v1/swap` before reuse;
  the retry after `stale_epoch` is the same request with the same tokens; the client reloads its view at every
  epoch and week boundary (it knows `genesis`) and never sends on a view it knows to be over, and the gateway
  rereads the chain before refusing a request that names a later epoch. Tests: client
  `tokens_shown_in_a_refused_request_are_never_reused` (the reviewer's proof, inverted: 0 reuses in 40 wallets) and
  `shown_tokens_are_swapped_for_fresh_ones_before_reuse`, `swap_returns_the_same_value_as_fresh_tokens`, e2e "swap"
  block. Remains: a gateway that refuses requests and swaps alike can hold those credits back, but learns nothing
  more from them; it sees that a swap follows a refusal, which links only things it had already seen together.

Medium:

- M1 mitigated. After the provider has accepted a request the charge is never zero: a stream is read to the end
  and billed by real usage even if the client left before any byte arrived; an unreadable, oversized or cut-off
  answer and a timeout after the connection was made are charged the input estimate; the time allowed follows
  `max_tokens`. Tests: e2e "provider answered 200 then garbage" and "abandoned before any byte arrived",
  `upstream_timeout_follows_max_tokens`. Remains: output the provider generated before a timeout of a non-streamed
  request is not charged, and how the provider bills cancelled requests is unconfirmed until the rehearsal.
- M2 fixed. Message length is checked before a slot is taken or the chain is asked; the confirmed event of an
  order is remembered, so repeats cost no chain calls; 5 refused attempts lock an order id until restart; the
  client retries on `busy`. Tests: `refused_redeem_attempts_lock_the_order`, e2e "blinded message of the wrong
  length refused before the chain is asked". Remains: the memory of events and attempts is per process.
- M3 fixed. `omit wallet redeem` goes over all open orders in one pass and skips the unpaid ones; `omit wallet
  orders` and `omit wallet drop` exist (a paid order is not dropped without `--force`); the blinded set is rebuilt
  when the event is not the one it was built for; the redeem deadline is printed. Tests: e2e "an order that was
  never paid does not block the paid one behind it", "omit wallet orders / drop", "a paid order cannot be dropped
  by mistake".
- M4 fixed. The client stores the maximum cost with each spend and refuses change that says more was charged; the
  spend stays pending and the user is told (`omit wallet recover --accept-overcharge` to take what came back).
  Test: client `client_refuses_a_charge_above_the_request_maximum` (the reviewer's proof, inverted); the e2e driver
  applies the same limit to every change it receives.
- M5 fixed for plain-text user messages. Every user message is rewritten, and a message rewritten before gets the
  same rewritten text again from a map kept in memory. Test: e2e "second turn: the earlier user message goes out
  rewritten as before". Remains (listed under R5): assistant messages, tool results and non-text content pass
  unchanged; after a restart earlier turns are rewritten afresh and may differ in wording from the earlier run;
  `--rewriter-fail-open` sends the original.
- M6 fixed. Gateway and RPC addresses must be https, an onion service or the local machine; anything else needs
  `--insecure-transport` on each run and prints a warning. Tests: `transport_rules`, e2e "omit refuses a plain http
  gateway address".
- M7 fixed. `buy(bytes32 orderId, uint32 minTopTokens)` reverts with `BelowMinimum` when the week's rate gives
  less; the client fills in the amount it showed. The `Bought` event is unchanged. Tests: forge
  `test_minTopTokens_rateSetAfterSigningCannotGiveLess` (the reviewer's proof, inverted),
  `test_minTopTokens_exactAndBetterRatePass`, `testFuzz_minTopTokens`; e2e "payment prepared at last week's rate
  (160) reverts at the rate posted later (14)".
- M8 mitigated, still an open risk (with R1 and R2). New credits rest for a random 10 to 60 minutes before the
  client spends them, enforced by the client. Test: `rested_tokens_are_released_on_time`, e2e "credits resting".
  Remains: a fresh wallet still holds only top tokens, so its opening requests each pay with one 1 USD token, and
  with few users that points at recent redeems. The swap endpoint returns the same split it was given, so it does
  not break up top tokens. A full fix needs splitting swaps at random times or fixed price classes; not done in v1
  because a split that is itself unusual would be a new mark, and it wants real traffic to be tuned against.
- M9 fixed by committing the price table hash on-chain: `postRate(week, rate, priceTableHash)` stores it in
  `weekPrices`, write-once with the rate, and the client refuses a table whose hash differs. Tests: forge
  `test_priceTableHashIsRequiredAndWriteOnce`, `price_table_hash_is_canonical`, e2e "a price table that differs
  from the on-chain hash is rejected" and "gateway's price table matches the hash committed on-chain". Remains,
  as an accepted cost: prices can only change between weeks; in a week without a post the client uses the latest
  earlier one, so a late post in that week can change the table mid-week (clients pick it up at their next
  reload); the issuer still chooses the table, the same one for everybody.

Low:

- L1 fixed. The signed message contains epoch and denomination, and the gateway refuses to start when a key
  appears twice. Tests: `wrong_key_and_tampering_fail`, `a_key_set_with_a_repeated_key_is_refused`,
  `a_key_file_copied_to_another_epoch_is_refused` (the reviewer's proof, inverted).
- L2 fixed. The counter line is printed at most once an hour. Test: e2e "counter lines must be hourly".
- L3 partly fixed. A redeemed order is removed from the wallet with its secret (e2e "the order secret is not
  kept"). Accepted for v1: the gateway keeps `paid`, `charged` and the change of each spend until the epoch expires,
  because dropping them earlier needs a time column and the tables have none by design; WAL mode stays for crash
  safety.
- L4 fixed. `omit wallet buy` fetches the gateway's keys, checks them against the contract, needs a key set for
  the current epoch, prints the redeem deadline and warns near the end of an epoch, all before an order is created.
  Test: e2e "buy output shows the redeem deadline" (every e2e buy goes through the key check).
- L5 fixed. The rewriter address is checked on the parsed host and its HTTP client ignores proxy settings. Tests:
  `transport_rules`, `rewriter_must_be_local`.
- L6 fixed. A streamed line is offered to the client for 30 seconds; after that the client counts as gone and the
  request is settled as usual. Not reproduced by the reviewer and not covered by a test of its own.
- L7 accepted for now. Whether a provider's chat template can push prompt tokens above the byte bound, and whether
  reasoning tokens always fall under `max_tokens`, can only be measured with real calls; it is on the list for the
  testnet rehearsal. Until then the charge stays capped at the maximum cost and the operator carries a difference.
- L8 fixed. Every route of the local endpoint checks the Host header, and `--local-key` makes it require a bearer
  key. Tests: `local_endpoint_refuses_browser_style_requests`, `local_key_is_checked_when_set`, e2e "/v1/models
  refuses a foreign Host header" and "the local endpoint refuses callers without its key". Without `--local-key`
  any local program can still spend; the client says so at start.
- L9 fixed. On shutdown the gateway waits up to two minutes for requests in flight; a redeem for an epoch whose
  key set is not loaded gets `unavailable`, not `epoch_expired`; `operations.md` says to generate and load the
  next key set days ahead. Test: `redeem_once_and_idempotent` (the `unavailable` case). A hard kill still refunds
  (C1).
- L10 fixed. Off the local test chain the log scan stops at the chain's `finalized` block unless the operator sets
  a number of confirmations. Not exercised by the e2e (see "Not built or not tested").

Info:

- I1 accepted. The issuer stays immutable and can post for any future epoch or week: rotation would add an admin
  path to a contract that has none, and the damage of a stolen key is bounded to wrong posts (no funds move), after
  which the contract is replaced. The issuer key is kept offline and posts are made one week or epoch ahead. A
  treasury that cannot take ETH only delays the sweep; the address is checked by a test sweep on the testnet.
- I2 accepted. Taking a pending order id costs the taker a deposit and the victim only gas; the victim can redeem
  what the taker paid for.
- I3 fixed. `credits.md` example recomputed with the 5% prices, `design.md` test count and validity wording, the
  contract comment about 4000 messages, the test comments in `chat.rs`; `protocol.md` and `operations.md` follow
  the code after these fixes.
- I4 accepted for v1. Signing keys are files on the gateway host (mode 0600): a host compromise means minting
  until the epoch ends, which is why epochs are 30 days. Secrets are not wiped from memory and the passphrase
  prompt echoes; wiping needs a dependency that is not in the tree. Use `--passphrase-file` on a machine others
  can watch.
- I5 fixed. A `Bought` log is refused unless its `address` is the contract and it is not marked `removed`. Test:
  `bought_log_decoding`. The gateway still trusts its node for the truth of deposits (C3).
- I6 fixed. `price_per_1k` saturates. Test: `price_formula`.
