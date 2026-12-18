# Gateway and client self-review (2026-12-18)

Scope: `rust/` (omit-core, omit-gateway, omit-client) as built on 2026-12-18, read again as a hostile auditor after
the end-to-end test passed. This is the author reviewing their own work. It does not replace the independent review
in the build plan.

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
(F1), tokens are picked at random, change shape is fixed, overpayment is bounded. Not solved. Options for a later
version: client-side "wash" requests that swap many small tokens for fresh ones at random times, or fixed price
classes. An honest limit to publish.

R2 (M) Timing. The gateway sees the redeem of a known order and, soon after, spends from a new Tor circuit. The
client waits a random 2 to 15 minutes between seeing the deposit and redeeming, and nothing between redeeming and
spending. Users should not start spending right after redeeming. Small user numbers make this worse.

R3 (M) Parameters not committed on-chain. Two parts:

- R3a, credits per deposit size: CLOSED 2026-12-18. An earlier build kept the credit amounts in the gateway config
  and published them at `/keys`, so the gateway could have credited two buyers of the same size differently. Now the
  issuer posts one write-once rate per week on-chain, the `Bought` event carries the number of top tokens, and both
  sides take the amount only from that event. The gateway has no credit table (an old config with one is refused)
  and the client ignores anything a gateway publishes about amounts. Covered by forge tests, `bought_log_decoding`,
  `legacy_credits_table_is_rejected` and the e2e (two weeks with different rates, a week without a rate).
- R3b, price per model: STILL OPEN. `/v1/models` is fetched on a fresh circuit, so the gateway cannot aim at a
  person, but it could serve one session a unique table and recognise that session's payments. The client and the
  gateway both print a fingerprint of the table so it can be compared with a published value. Better: include a
  parameters hash in what is posted on-chain, or sign and publish the table.

R4 (M) Epoch partition. A token shows its key epoch, which says in which 30-day window it (or its ancestor) was
issued. Change is always signed under the current epoch, which moves used balances forward. Early in an epoch the
set of holders of new-epoch tokens is small.

R5 (M) Request content and parameters. The gateway sees prompts in plaintext, and sampling parameters, tool
definitions, `max_tokens` and the conversation history pass through unchanged. An application with unusual
parameters is recognisable; every turn of a conversation carries the earlier turns. The rewriter only touches the
last user message and is best effort.

R6 (L) The client's RPC node learns which order id a Tor circuit asks about during redeem. With `--no-tor` it learns
the IP address. A dishonest RPC node colluding with the gateway could defeat the key hash check; use a node you
trust.

R7 (L) Gateway storage. Spent serials, redeemed order ids with their blind signatures, and one record per spend
(hash of its serials, amount paid, signed change) until the epoch expires. No timestamps, no row order, no prompt
or response data, `secure_delete` on. The spend record is what makes lost responses and crashes recoverable; it
stores no more than the gateway saw anyway. No-logs remains a policy, not a proof.

R8 (L) Error codes are distinct (`bad_token`, `token_expired`, `token_spent`, ...). They reveal nothing about other
users but do let a holder of a token test whether it was spent. Provider errors are collapsed to `upstream_error`.

R9 (L) Process output. Counters only (requests, refusals, credits issued and charged), printed once a minute when
they change. The provider key is held in a type whose debug output is `[redacted]`, is sent only in the
Authorization header, and RPC errors never include the URL. Checked in the e2e (key, prompt, response, secret and
order id absent from logs and database). Not checked: what a reverse proxy or the onion service in front of the
gateway logs.

R10 (L) Week of purchase. The week and the amount of every order are public in its event (they were already
derivable from the block time and the size). Tokens do not carry them: wallets redeemed in different weeks hold
different numbers of the same top tokens under the same epoch key, so the weekly rate adds no new mark to a spend.

## Correctness: what remains

C1 (M) Crash after the provider answered but before settlement: the spend is still open, so the client gets a full
refund for a request that was served. Operator loss, bounded by requests in flight at the moment of a crash.

C2 (M) Reorgs deeper than the confirmation setting (12 by default off anvil) could leave tokens issued for a deposit
that vanished. Operator risk.

C3 (M) Trust in the gateway's RPC node for deposits. A lying node could invent deposits. Run your own node.

C4 (L) Orders must be redeemed before their epoch's key set expires (60 to 90 days). After that the deposit is
lost. The client prints nothing about this deadline yet.

C5 (L) If the provider's usage report exceeds the bound the client paid for, the charge is capped at what was paid.

C6 (L) A blinded change message outside the key's range cannot be signed; that slot is returned empty and the
sender loses that part. Only a broken client produces one.

C8 (M) Weekly rate is fixed in advance and cannot be changed. If ETH falls during a week, deposits of that week buy
more usage in USD than they are worth. The margin is 5% (operating costs only) plus the rounding down, so a
fall of more than about 5% within a week is a loss the operator carries; post rates conservatively. A wrong rate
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

D3 (L) The client reads `/keys` and `/v1/models` without a size limit; a hostile gateway could waste client memory.

## Not built or not tested

- No call to the real provider was made. ZDR behaviour per model, real usage fields and real streaming format are
  untested.
- No real Tor run. The SOCKS path is the `socks` feature of reqwest with `socks5h` and random credentials; it was
  not exercised in tests (they use `--no-tor`).
- No key rotation tooling beyond `keygen` and `keyhash`; no automatic posting of key hashes or weekly rates
  (`omit-gateway rate` prints the command; the operator sends it).
- The start-up model check was only run against the mock provider.
- Passphrase prompt echoes input (use `--passphrase-file` or `OMIT_PASSPHRASE`).
- No images or other non-text content.
- $OMIT discount path: not part of v1.
