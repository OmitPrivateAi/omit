# Omit

Private AI with anonymous credits. Ask anything. Omit yourself.

Website: https://useomit.xyz · X: https://x.com/OmitPrivateAi

Omit is a small program you run on your own computer. It looks like the normal OpenAI API, so any AI app can use it,
and it keeps three things out of every request:

1. **Who is asking.** Requests reach the Omit gateway only through Tor, so the gateway never sees your IP address.
2. **Who paid.** You buy credits with ETH on Ethereum, then swap the purchase for credit tokens signed with RSA blind
   signatures (RFC 9474). The gateway signs tokens it cannot see, so when you spend one it cannot tell which purchase
   it came from, or link it to your other requests by payment.
3. **How you write.** Apps' system prompts are replaced by one fixed prompt, and an optional local model rewrites your
   message into neutral plain English before it leaves your machine.

Answers come from open-weight models served by [Engy](https://engy.ai), always with its zero data retention flag on.
Omit is independent and is not affiliated with Engy, Tor or the Ethereum Foundation.

> **Status: alpha, live on Ethereum mainnet since 19 December 2026.** Not audited. One separate AI-run review has been done and its findings
> fixed ([docs/review-2026-12-18.md](docs/review-2026-12-18.md)); a full end-to-end rehearsal ran on a private
> mainnet fork with real Tor and real model calls. Do not rely on it for anything sensitive yet.

## How it works

```
your app ──> omit (127.0.0.1) ──Tor──> Omit gateway ──ZDR──> model
                 │                         │
                 └─ credit tokens ─────────┘  (blind signed, spent once, change returned blind)
```

- **Buying.** `omit wallet buy` creates an order from a random secret and prints the exact payment to make to the
  `OmitCredits` contract: 0.01, 0.05 or 0.25 ETH. Each week the contract publishes how many dollars of credit 0.01 ETH
  buys; once posted it cannot change, and your purchase records exactly what it bought.
- **Redeeming.** After a random delay, `omit wallet redeem` checks the gateway's signing keys against the hashes
  posted on-chain (write-once, one key set per 30 days, so nobody can be given a key of their own), blinds fresh
  tokens and has the gateway sign them.
- **Spending.** `omit serve` attaches tokens to each request and gets exact change back as new blind-signed tokens.
  A token can be spent once. If the gateway fails mid-request you are refunded.

Full detail: [docs/protocol.md](docs/protocol.md), prices: [docs/credits.md](docs/credits.md), running a gateway:
[docs/operations.md](docs/operations.md).

## What Omit does not do

Read this before you use it.

- **Content still counts.** The rewriter reduces style signals. It does not remove names, places or facts you type.
- **Timing.** Buying and then using credits at once links the two in time. The client waits a random delay before
  redeeming; spread your use out as well.
- **Few users, small crowd.** While there are few users, patterns such as the mix of small change tokens in a wallet
  can let the gateway group some requests from the same person.
- **The gateway reads prompts.** It has to, to run the model. It keeps no prompt, response, token serial or IP logs,
  but that is a promise backed by open code, not by cryptography.
- **Not post-quantum.** RSA blind signatures could be forged by a large quantum computer. Unlinkability does not
  depend on that: past spends stay unlinkable.

The full list, with what was fixed and what is still open, is in [docs/self-review.md](docs/self-review.md) and the
separate review in [docs/review-2026-12-18.md](docs/review-2026-12-18.md).

## Build

Needs a recent stable Rust toolchain. For the contract and the end-to-end test, [Foundry](https://getfoundry.sh).

```sh
git clone --recursive https://github.com/OmitPrivateAi/omit
cd omit/rust
cargo build --release
cargo test
```

End-to-end test on a local chain with a mock model (no real network, no real money):

```sh
cd omit/rust && ./e2e.sh
```

Contract tests:

```sh
cd omit/contracts && forge test
```

## Use

Tor must be running locally (SOCKS on 127.0.0.1:9050).

```sh
omit init --gateway http://clq75preox3wtxlyp5rxzetna7sm6ytdxmqqkkzfhgxuffqmtz5cn5id.onion \
          --rpc https://ethereum-rpc.publicnode.com \
          --contract 0xAf8d301Af0465913deF5ADA9e81EA52e87fd185F
omit wallet buy --size small      # pay the printed amount from any wallet
omit wallet redeem
omit serve                        # then point your app at http://127.0.0.1:8787/v1
```

Live addresses (also on [useomit.xyz](https://useomit.xyz/#start)):

- Gateway (Tor onion service): `clq75preox3wtxlyp5rxzetna7sm6ytdxmqqkkzfhgxuffqmtz5cn5id.onion`
- OmitCredits on Ethereum mainnet: [`0xAf8d301Af0465913deF5ADA9e81EA52e87fd185F`](https://etherscan.io/address/0xAf8d301Af0465913deF5ADA9e81EA52e87fd185F#code) (source verified)

Any Ethereum RPC works for `--rpc`; the client reaches it over Tor.

## Inspiration

The three-layer idea (network, payment, writing style) follows Vitalik Buterin's lunarproxy experiment. Omit is a
separate, independent implementation, shares no code with it, and is not affiliated with or endorsed by
Vitalik Buterin.

## Security

Please report vulnerabilities privately, see [SECURITY.md](SECURITY.md).

## Licence

Apache-2.0, see [LICENSE](LICENSE).
