# Omit wire protocol (gateway v0.1)

All bodies are JSON. Binary values are lowercase hex without a 0x prefix unless noted. Errors look like
`{"error": {"code": "...", "message": "...", "type": "omit_error"}}`; `code` is stable, messages are fixed texts.

## Order id

    secret  = 32 random bytes, generated and kept by the client
    orderId = keccak256(secret)            over the 32 raw bytes

In Solidity: `keccak256(abi.encode(bytes32 secret))` (identical to `abi.encodePacked`). Vector: secret
`0x000102...1e1f` gives `0x8ae1aa597fa146ebd3aa2ceddf360668dea5e526567e92b0321816a4e895bd2d`, asserted on the EVM
side by `contracts/test/OrderIdVector.t.sol` and in Rust by `order_id_matches_solidity_vector`; reproducible with
`cast keccak`. Note: the helper `_order(string)` in `OmitCredits.t.sol` hashes `abi.encode(string)` only to make
distinct test ids from labels; it is not the wire encoding.

The user pays by calling `buy(bytes32 orderId, uint32 minTopTokens)` with exactly 0.01, 0.05 or 0.25 ETH from any
wallet. `minTopTokens` is the least number of top tokens the buyer accepts (0 for no minimum). The payment reverts
with `BelowMinimum()` if the rate of the week it is mined in gives less, so a rate posted after the buyer signed
cannot give them less than they were shown. `omit wallet buy` fills it with the amount it printed.

## Weekly rate and the Bought event

    week             = (block.timestamp - genesis) / 7 days            currentWeek()
    weekRate(week)   = top tokens a 0.01 ETH deposit buys that week     uint32, 0 = not posted, at most 160
    weekPrices(week) = hash of the model price table of that week       bytes32, 0 = not posted
    topTokens        = weekRate(week) * (1 small | 5 medium | 25 large)

    event Bought(bytes32 indexed orderId, uint8 size, uint256 indexed epoch, uint32 topTokens, uint256 week)
    topic0 = keccak256("Bought(bytes32,uint8,uint256,uint32,uint256)")
           = 0xc2823638b5ac6339f2e2f4fa72f9a520a27e219da9371fcf8f88d7082c10980a
    topics = [topic0, orderId, epoch]        data = size, topTokens, week (one 32-byte word each, 96 bytes)

The credits of an order are `topTokens * 2^20`, taken from this event by the gateway and by the client. Neither
reads the amount from a config file or from the other side. A log is rejected unless it has exactly these topics,
96 bytes of data, a size of 1 to 3, and a `topTokens` that is a nonzero multiple of the size multiplier and at most
160 times it (`omit_core::chain::parse_bought`). `buy` reverts with `NoRateForWeek()` while `weekRate(currentWeek())`
is zero. The issuer posts rates with `postRate(uint256 week, uint32 topTokensPerSmall, bytes32 priceTableHash)`:
write-once, current or future week only, rate and price table hash always together. A log is also rejected if its
`address` is not the contract or if the node marks it `removed`.

## Price table hash

    priceTableHash = keccak256( "omit-prices-v1\n" || for each model in id order (byte order):
                                id || ":" || input_per_1k || ":" || output_per_1k || "\n" )

Prices are decimal integers (credits per 1000 tokens). Reproducible with
`printf 'omit-prices-v1\nmodel-a:54:108\nmodel-b:2:3\n' | od -An -tx1 | tr -d ' \n'` fed to `cast keccak 0x...`.
A client accepts a price table from the gateway only if this hash equals `weekPrices(currentWeek())` read through
its own RPC endpoint or, when the running week has no post (buying is then paused, spending is not), the hash of the
latest earlier week that has one, looking back at most 12 weeks. A table with any other hash is refused: it could
have been made for one session.

## Key sets and the on-chain hash

One key set per 30-day epoch: 21 RSA public keys, index = denomination (token worth 2^index credits).

    keyHash = keccak256( "omit-keyset-v1" || u8(count) || for each key in index order: u16be(len(DER)) || DER )

DER is the key's SubjectPublicKeyInfo with the plain rsaEncryption algorithm identifier (what `openssl rsa -pubout
-outform DER` produces). `keyHash` is posted with `OmitCredits.postKey(epoch, keyHash)`, write-once. A client accepts
a key set only if this hash equals `epochKey(epoch)` read from the chain through its own RPC endpoint; non-canonical
DER is rejected.

`GET /keys` returns `{scheme, contract, chain_id, current_epoch, top_denom, credits_per_top_token,
epochs: [{epoch, key_hash, keys: [hex DER, ...]}]}` for the epochs still valid. It no longer carries a credit table;
clients ignore any amounts a gateway might publish. Clients take the current epoch from
the contract (`currentEpoch()`), not from this document. `valid_epochs` (3), `max_spend_tokens` (64) and the largest
`max_tokens` (8192) are protocol constants compiled into the client; the copies the gateway publishes are for
information only.

## Tokens

    token = {e: epoch, d: denomination index, s: serial (32 random bytes), r: randomizer (32 bytes), g: signature}

The signed message is `"omit-credit-v1:" || u64be(e) || u8(d) || s`, prepared and blinded as in RFC 9474
(RSABSSA-SHA384-PSS-Randomized; `r` is the RFC's message randomizer). Epoch and denomination are part of the signed
message, so a signature cannot count for another epoch or value even if a key were used twice; the gateway also
refuses to start when two loaded keys are equal. The gateway sees `s`, `r`, `g` only when the token is spent.

## POST /redeem

Request: `{"secret": hex32, "blinded": [{"d": index, "m": hex blinded message}, ...]}`.
`blinded` must be exactly `topTokens` messages of denomination 20 (the top token), under the key set of the epoch
in the order's `Bought` event. The client reads `topTokens` from the event itself. Requests with any other
denomination, with no messages, with more than 4000, or with a message that does not have the length of the key
modulus are refused before any chain access and before a redeem slot is taken; a count that differs from the
event's `topTokens` is refused after it (`invalid_blinded` in both cases). The gateway remembers the confirmed event
of an order, so repeating a request costs no further chain calls, and after 5 refused attempts for one order id it
answers `too_many_attempts` until it is restarted. The body limit of this route is 3 MiB, which fits the largest
order (4000 messages).

Response: `{"epoch": n, "signatures": [hex, ...]}` in the same order.

The gateway finds the event with `eth_call ordered(orderId)` and `eth_getLogs` up to the chain's `finalized` block
(or up to `head - confirmations` when the operator sets a number; 0 on a local test chain), signs,
stores the order id with the signatures in one insert, and only then answers. The same secret with the same blinded
set returns the stored signatures again (for a lost response). The same secret with any other set gets
`order_redeemed`.

Codes: `order_not_found` 404, `order_not_confirmed` 425, `order_redeemed` 409, `invalid_blinded` 400,
`too_many_attempts` 429, `epoch_expired` 410, `busy` 503, `unavailable` 503 (chain state not readable, or the key
set of the order's epoch is not loaded: retry later, the order is not lost).

## POST /v1/chat/completions

An OpenAI chat completion request with one extra top-level field (a body field, not a header: tokens and change
slots are several kilobytes):

    "omit": {
      "tokens": [token, ...],                         1 to 64 tokens worth at least max_cost
      "change": {"epoch": current epoch, "blinded": [hex, ...]}
    }

`change.blinded` has one blinded message for each denomination 0..19 in order, then `floor(paid / 2^20)` messages
for denomination 20, all under the current epoch's keys. That shape lets the gateway return any amount from 0 to
`paid` and is the same for everybody. `paid - max_cost` must be less than one top token (`overpaid` otherwise).

The gateway rebuilds the request from an allow-list: `model`, `messages` (role, text content, `tool_calls`,
`tool_call_id`), `max_tokens`, `stream`, `temperature`, `top_p`, `presence_penalty`, `frequency_penalty`, `stop`,
`tools`, `tool_choice`, `response_format`. Everything else is dropped, including `user`, `metadata`, `store`, `seed`,
message `name`, client headers and any `provider` field. It then sets `"provider": {"zdr": true}`. Only text content
is accepted.

Order of work: verify tokens, mark all serials spent and open a spend record in one transaction, call the provider,
compute the real cost, sign change, store the result, answer.

Non-streaming response: the provider's JSON plus

    "omit": {"charged": credits, "paid": credits, "epoch": n, "change": [hex or null, ...]}

`change[i]` is the blind signature for `change.blinded[i]`, or null where that slot is not owed. The signed slots
are exactly the binary form of `paid - charged`.

Streaming (`"stream": true`): provider SSE lines are passed through as they arrive. The provider's `data: [DONE]` is
held back; when the stream ends the gateway sends

    event: omit.change
    data: {"charged": ..., "paid": ..., "epoch": ..., "change": [...]}

    data: [DONE]

The gateway always asks the provider for usage on streams; the usage chunk is passed on.

If the provider refuses the request or cannot be reached, the response is HTTP 502 `upstream_error` with an `omit`
object that refunds everything (`charged` 0). Once the provider has accepted a request (it answered 200, or the
call timed out after the connection was made) the charge is never zero: a request whose answer is unreadable or cut
off is charged the estimate of its input (one token per three bytes of the input bound), and a stream is read to
the end and charged by its real usage even if the client left before any byte arrived. The provider call may take
`120 s + max_tokens / 5 s`, at most the configured ceiling (600 s). Provider error text is never passed on.

Codes before anything is spent: `payment_required` 402, `invalid_tokens` 400, `bad_token` 402, `token_expired` 402,
`insufficient_tokens` 402, `overpaid` 400, `stale_epoch` 409, `invalid_change` 400, `model_not_allowed` 400,
`invalid_request` 400, `busy` 503. `token_spent` 402 means at least one serial was already spent; nothing new is
marked.

## POST /v1/change

Body `{"omit": {...}}` with the same tokens and the same change set as an earlier chat request. Returns the stored
`omit` result of that spend. If the gateway stopped between marking the tokens and settling, it returns a full
refund. `spend_not_found` 404 means the tokens were never marked (they are still good); `in_progress` 409 means the
request is still running; `change_mismatch` 409 means the change set differs.

## POST /v1/swap

Body `{"omit": {"tokens": [...], "change": {...}}}` in the same form as a chat request, without any request. The
gateway marks the tokens spent and returns `{"charged": 0, "paid": ..., "epoch": ..., "change": [...]}`: the same
value as fresh blind signatures under the current epoch's keys. There is no upper limit on the value other than
the 64 tokens a request may carry. A swap is stored like a spend, so a lost answer can be fetched at `/v1/change`.
Codes as for a chat request, without the cost checks. Clients use it for tokens the gateway has already seen in a
request it refused: those serials are never put next to another request.

## GET /v1/models

OpenAI list shape; each entry has `"omit": {"input_per_1k", "output_per_1k"}` (credits per 1000 tokens). The
client checks the table against the on-chain price table hash before using it.

## Client behaviour (omit)

- Reaches the gateway and the RPC node through Tor SOCKS5 (`socks5h`, default 127.0.0.1:9050) with fresh random
  SOCKS credentials for every request, which puts each request on its own circuit. `--no-tor` must be given on each
  run to connect directly.
- Accepts a gateway or RPC address only if it is `https://`, an onion service, or on this machine. Plain `http://`
  to anything else needs `--insecure-transport` on each run and prints a warning: a Tor exit node could read
  prompts and order secrets and forge chain answers.
- Drops every system or developer message and puts one fixed system prompt at the start.
- Optional rewriter: if `--rewriter-url` (loopback only, checked on the parsed host; proxy settings are ignored) is
  set, every user message that is plain text is rewritten by the local model with the prompt in `REWRITE_PROMPT`
  (serve.rs). The process remembers the rewritten form of each message by the hash of its original text (memory
  only, up to 4096 messages), so the history an application resends goes out in the same rewritten words as
  before and never in the user's own. Best effort: it reduces style signals and removes no facts; assistant
  messages, tool results and non-text content pass unchanged. If the rewriter fails the request is refused unless
  `--rewriter-fail-open` is given (the affected message then goes out as written).
- Takes the price table from `/v1/models` only after checking its hash against the contract, and takes the current
  epoch from the contract. It knows when the epoch and the week end (both count from `genesis`) and reloads its
  view at each boundary before sending anything.
- Picks tokens at random, records the spend in the wallet before sending, stores change when it arrives, and asks
  `/v1/change` for anything left open. Change that says more was charged than the request's maximum cost (worked
  out by the client from the verified price table) is refused; the spend stays pending and the user is told
  (`omit wallet recover --accept-overcharge` stores it anyway).
- A token counts as used once it has left the machine. Tokens of a request the gateway refused without taking
  them are never put into another request: they are held as one group and exchanged through `/v1/swap` before that. The
  one retry after `stale_epoch` is the same request with the same tokens.
- `omit wallet buy` reads `currentWeek()`, `weekRate(week)`, `weekRate(week + 1)`, `genesis()`, `currentEpoch()` and
  the latest block timestamp through its own RPC endpoint, fetches the gateway's keys and checks them against the
  contract, prints the rate, what the order gets, the minimum that goes into the payment and the redeem deadline,
  and warns when the week or the key epoch ends within one hour. If the running week has no rate, the chain cannot
  be read, or the gateway has no verified key set for the current epoch, it creates no order.
- `omit wallet redeem` goes over all open orders in one pass and skips the ones without a deposit. It rebuilds an
  order's blinded set if the `Bought` event is not the one the set was built for, retries on `busy`, prints the
  redeem deadline, removes the order and its secret from the wallet once the tokens are stored, and lets new
  credits rest for a random 10 to 60 minutes before they can be spent (`--rest`). `omit wallet orders` lists open
  orders; `omit wallet drop` removes one that will not be paid (refused for an order that is paid on-chain).
- Wallet file: Argon2id (64 MiB, 3 passes) and ChaCha20-Poly1305, mode 0600, one writer at a time.
- The local endpoint answers only to a loopback Host header (all routes), accepts chat requests only with
  `Content-Type: application/json`, and with `--local-key` requires `Authorization: Bearer <key>`.
