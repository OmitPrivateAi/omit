# Omit credits and prices

Status: margin 5% (operating costs only), all priced Engy models, and the ETH price behind the credit amounts is set
once a week and committed on-chain.

## Unit

- 1 credit = 2^-20 US dollars of metered usage (about 0.00000095 USD).
- Tokens come in 21 denominations: 2^0, 2^1, ... 2^20 credits. The largest token is worth exactly 1.00 USD of usage.
- Each denomination has its own RSA key (RFC 9474, RSABSSA-SHA384-PSS-Randomized, 2048 bit). The ordered list of
  21 public keys is the epoch "key set"; its hash is what `OmitCredits.postKey` stores (see `protocol.md`).

Why denominations and not one token per credit: with one-credit tokens either a credit is coarse (a 0.01 USD credit
would overcharge a typical 0.0003 USD request thirty times over) or a deposit needs hundreds of thousands of
signatures. With powers of two a request pays with a few tokens and any change fits in at most 20 small tokens plus
whole-dollar tokens.

## Credits per deposit size: the weekly rate

What a deposit buys is fixed by the contract, not by the gateway.

- Weeks are 7 days long and are counted from the contract's `genesis`, like the 30-day key epochs
  (`currentWeek() = (block.timestamp - genesis) / 7 days`).
- For each week the issuer posts one number with `postRate(week, topTokensPerSmall)`: how many top tokens (1 USD of
  usage each) a SMALL deposit of 0.01 ETH buys in that week. MEDIUM (0.05 ETH) buys 5 times as many, LARGE (0.25 ETH)
  25 times as many.
- The rate is `floor(0.01 x ETH price in USD)`. At a reference price of 1430.92 USD the rate is 14.
- A rate is write-once, cannot be zero, cannot be for a past week and cannot exceed `MAX_RATE = 160` (ETH at
  16,000 USD; a large order is then 4000 tokens, the most one redeem carries; it also rejects posting the price
  itself by mistake).
- `buy` reverts with `NoRateForWeek` while the running week has no rate.
- The event `Bought(orderId, size, epoch, topTokens, week)` carries the amount: `topTokens = rate x (1, 5 or 25)`.
  The gateway and the client both take the credits of an order from this event and from nowhere else:

      credits(order) = topTokens * 2^20

  The gateway has no credit table (a config file that still has one is refused), so it cannot give two buyers of
  the same size in the same week different amounts, and anybody can check every order against the posted rate.

Every order is a whole number of 1 USD tokens. That is deliberate: every freshly redeemed wallet holds only top
tokens, so the tokens in a spend do not hint at which size was bought.

Example for a week with rate 14 (ETH reference 1400 to 1499.99 USD):

| Size   | Deposit  | Tokens redeemed | Credits       | Usage value |
|--------|----------|-----------------|---------------|-------------|
| small  | 0.01 ETH | 14 x 2^20       | 14,680,064    | 14 USD      |
| medium | 0.05 ETH | 70 x 2^20       | 73,400,320    | 70 USD      |
| large  | 0.25 ETH | 350 x 2^20      | 367,001,600   | 350 USD     |

Which week applies: the week of the block the payment is mined in. A payment sent just before a week ends can be
mined in the next week and is then credited at the next week's rate (or reverts if that week has no rate yet).
`omit wallet buy` reads the rate from the chain, shows what the order will get, and warns when the week ends within
one hour.

The weekly routine for the operator, and what happens when a week is missed, is in `operations.md`.

## Price per model

    credits_per_1k_tokens = ceil(usd_per_1M_tokens * 2^20 / 1000 * (1 + MARGIN))

MARGIN = 5% (500 basis points), purely for operating costs (server, RPC, failed-request costs, rounding in the
user's favour on refunds). There is no profit margin. ETH price movement within a week is carried by the operator. Implemented as `omit_core::chat::price_per_1k`; a unit
test (`example_config_matches_price_formula`) checks that `rust/gateway.example.json` equals this formula applied to
`rust/engy-prices.json`.

Engy list prices were read from https://engy.ai/pricing on 2026-12-18 (USD per 1M tokens):

| Model | Engy input | Engy output | Credits per 1k input | Credits per 1k output | Omit USD per 1M input | Omit USD per 1M output |
|---|---|---|---|---|---|---|
| `ergo-1.0` | 0.65 | 1.95 | 716 | 2147 | 0.6828 | 2.0475 |
| `kimi-k3.1-pro` | 0.24 | 6.00 | 265 | 6607 | 0.2527 | 6.3009 |
| `kimi-k3` | 0.40 | 8.25 | 441 | 9084 | 0.4206 | 8.6632 |
| `deepseek-v4.1-flash-1214` | 0.06 | 0.24 | 67 | 265 | 0.0639 | 0.2527 |
| `deepseek-v4.1-flash-1017` | 0.06 | 0.24 | 67 | 265 | 0.0639 | 0.2527 |
| `deepseek-v4-flash-0731` | 0.045 | 0.09 | 50 | 100 | 0.0477 | 0.0954 |
| `qwen4-35b-a3b` | 0.042 | 0.252 | 47 | 278 | 0.0448 | 0.2651 |
| `qwen3.8-27b` | 0.045 | 0.32 | 50 | 353 | 0.0477 | 0.3366 |
| `qwen3.6-35b-a3b` | 0.045 | 0.30 | 50 | 331 | 0.0477 | 0.3157 |
| `glm-5.3` | 0.98 | 3.08 | 1079 | 3392 | 1.0290 | 3.2349 |
| `glm-5.3-flash` | 0.135 | 0.45 | 149 | 496 | 0.1421 | 0.4730 |
| `glm-5.2` | 0.68 | 1.50 | 749 | 1652 | 0.7143 | 1.5755 |

Model ids are the ones Engy's `GET /v1/models` returns. The pricing page prints the row of
`deepseek-v4.1-flash-1017` without the last hyphen ("deepseek-v4.1-flash1017"); the first example config copied that
spelling, which the API does not know. Fixed 2026-12-18.

Not offered:
- `deepseek-v4.1-flash` (no date suffix). The API lists it, but the pricing page has no row for it and says nothing
  about aliases (checked 2026-12-18). It is not priced by guess. It is recorded under `unpriced` in
  `rust/engy-prices.json`; once its price is known, move it to `models` there and add it to
  `rust/gateway.example.json` (the unit test checks both files against the formula and against the model list).
- `MiniMax-H3` (priced per second, not per token).

At start-up the gateway asks the provider for `/v1/models` and prints a warning for every configured model that is
not listed there (and a note naming listed models that are not offered). It serves either way.

Notes on the source:
- The pricing page marks no model as ZDR. It says zero data retention is a per-request flag. The gateway sets
  `"provider": {"zdr": true}` on every request; per the Engy terms a request with the flag fails rather than falling
  back to a worker that retains data, and a failed request is refunded in full. Which of the models actually
  have ZDR workers must be confirmed with one real request per model before launch (not done: tests never call Engy).
- Engy bills cache hits at a lower rate. Omit charges the full input price for all prompt tokens; the difference is
  extra margin.

## What a request costs

Real cost, charged after the answer:

    cost = ceil((prompt_tokens * input_per_1k + completion_tokens * output_per_1k) / 1000)      credits

`prompt_tokens` and `completion_tokens` are the usage the provider reports.

Maximum cost, which the tokens attached to a request must cover:

    max_cost = ceil((input_bound * input_per_1k + max_tokens * output_per_1k) / 1000)
    input_bound = bytes of the forwarded JSON request + 16 * number_of_messages + 64

A token is at least one byte, so `input_bound` is a safe ceiling on prompt tokens without a tokenizer. `max_tokens`
is at most 8192 (protocol constant) and defaults to 1024. The difference between what was paid and the real cost
comes back as change in the same response.

Example: `glm-5.3`, a 2,000 byte request, `max_tokens` 1024.
max_cost = ceil((2096 * 1234 + 1024 * 3876) / 1000) = 6,556 credits (0.0063 USD). If the provider reports 480 prompt
and 300 completion tokens, cost = ceil((480 * 1234 + 300 * 3876) / 1000) = 1,756 credits (0.0017 USD) and 4,800
credits come back (when paid with exactly 6,556; when paid with one 1 USD token, 1,046,820 come back).

If the provider reports no usage (a cut stream), the gateway bills an estimate of one token per three bytes of
prompt bound and of generated text, capped at max_cost; if nothing was generated it bills nothing.

## Validity

A key set signs for its own 30-day epoch and its tokens are accepted for three epochs (its own and the next two).
Change is always signed with the current epoch's keys, so tokens that are used keep moving forward. An order must be
redeemed while its epoch's key set is still valid (at least 60 days after the deposit). Purchases are final.
