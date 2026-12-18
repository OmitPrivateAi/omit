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

The user pays by calling `buy(bytes32 orderId)` with exactly 0.01, 0.05 or 0.25 ETH from any wallet.

## Weekly rate and the Bought event

    week           = (block.timestamp - genesis) / 7 days            currentWeek()
    weekRate(week) = top tokens a 0.01 ETH deposit buys that week     uint32, 0 = not posted, at most 160
    topTokens      = weekRate(week) * (1 small | 5 medium | 25 large)

    event Bought(bytes32 indexed orderId, uint8 size, uint256 indexed epoch, uint32 topTokens, uint256 week)
    topic0 = keccak256("Bought(bytes32,uint8,uint256,uint32,uint256)")
           = 0xc2823638b5ac6339f2e2f4fa72f9a520a27e219da9371fcf8f88d7082c10980a
    topics = [topic0, orderId, epoch]        data = size, topTokens, week (one 32-byte word each, 96 bytes)

The credits of an order are `topTokens * 2^20`, taken from this event by the gateway and by the client. Neither
reads the amount from a config file or from the other side. A log is rejected unless it has exactly these topics,
96 bytes of data, a size of 1 to 3, and a `topTokens` that is a nonzero multiple of the size multiplier and at most
160 times it (`omit_core::chain::parse_bought`). `buy` reverts with `NoRateForWeek()` while `weekRate(currentWeek())`
is zero. The issuer posts rates with `postRate(uint256 week, uint32 topTokensPerSmall)`: write-once, current or
future week only.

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

The signed message is `"omit-credit-v1:" || s`, prepared and blinded as in RFC 9474 (RSABSSA-SHA384-PSS-Randomized;
`r` is the RFC's message randomizer). The gateway sees `s`, `r`, `g` only when the token is spent.

## POST /redeem

Request: `{"secret": hex32, "blinded": [{"d": index, "m": hex blinded message}, ...]}`.
`blinded` must be exactly `topTokens` messages of denomination 20 (the top token), under the key set of the epoch
in the order's `Bought` event. The client reads `topTokens` from the event itself. Requests with any other
denomination, with no messages or with more than 4000 are refused before any chain access; a count that differs from
the event's `topTokens` is refused after it (`invalid_blinded` in both cases). The body limit of this route is
3 MiB, which fits the largest order (4000 messages).

Response: `{"epoch": n, "signatures": [hex, ...]}` in the same order.

The gateway finds the event with `eth_call ordered(orderId)` and `eth_getLogs` up to `head - confirmations`, signs,
stores the order id with the signatures in one insert, and only then answers. The same secret with the same blinded
set returns the stored signatures again (for a lost response). The same secret with any other set gets
`order_redeemed`.

Codes: `order_not_found` 404, `order_not_confirmed` 425, `order_redeemed` 409, `invalid_blinded` 400,
`epoch_expired` 410, `busy` 503, `unavailable` 503.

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

If the provider fails or refuses, the response is HTTP 502 `upstream_error` with an `omit` object that refunds
everything (`charged` 0). Provider error text is never passed on.

Codes before anything is spent: `payment_required` 402, `invalid_tokens` 400, `bad_token` 402, `token_expired` 402,
`insufficient_tokens` 402, `overpaid` 400, `stale_epoch` 409, `invalid_change` 400, `model_not_allowed` 400,
`invalid_request` 400, `busy` 503. `token_spent` 402 means at least one serial was already spent; nothing new is
marked.

## POST /v1/change

Body `{"omit": {...}}` with the same tokens and the same change set as an earlier chat request. Returns the stored
`omit` result of that spend. If the gateway stopped between marking the tokens and settling, it returns a full
refund. `spend_not_found` 404 means the tokens were never marked (they are still good); `in_progress` 409 means the
request is still running; `change_mismatch` 409 means the change set differs.

## GET /v1/models

OpenAI list shape; each entry has `"omit": {"input_per_1k", "output_per_1k"}` (credits per 1000 tokens).

## Client behaviour (omit)

- Reaches the gateway and the RPC node through Tor SOCKS5 (`socks5h`, default 127.0.0.1:9050) with fresh random
  SOCKS credentials for every request, which puts each request on its own circuit. `--no-tor` must be given on each
  run to connect directly.
- Drops every system or developer message and puts one fixed system prompt at the start.
- Optional rewriter: if `--rewriter-url` (loopback only) is set, the last user message is rewritten by the local
  model with the prompt in `REWRITE_PROMPT` (serve.rs). Best effort: it reduces style signals and removes no facts.
  If the rewriter fails the request is refused unless `--rewriter-fail-open` is given.
- Picks tokens at random, records the spend in the wallet before sending, stores change when it arrives, and asks
  `/v1/change` for anything left open.
- `omit wallet buy` reads `currentWeek()`, `weekRate(week)`, `weekRate(week + 1)`, `genesis()` and the latest block
  timestamp through its own RPC endpoint, prints the rate and what the order gets, and warns when the week ends within
  one hour. If the running week has no rate, or the chain cannot be read, it creates no order.
- Wallet file: Argon2id (64 MiB, 3 passes) and ChaCha20-Poly1305, mode 0600, one writer at a time.
- The local endpoint only accepts `Content-Type: application/json` with a loopback Host header.
