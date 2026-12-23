# Security policy

Omit exists to keep people private, so a flaw that links a request to a person, a deposit, an IP address or another
request is a security bug, not only a crash or a loss of funds.

## What counts

- Linking: anything that lets the gateway, an observer or another user connect two requests, a request to a deposit,
  or a request to an IP address, beyond the limits listed in the documentation.
- Tagging: any way the issuer could give one user a key, a token or a response that others would not get.
- Credits: forging, double spending, or minting credits without paying; losing a user's paid credits.
- Contract: any way to take ETH, block purchases, or change a posted epoch key.
- Leaks: secrets, prompts, responses or token serials written to logs, errors or disk where the documentation says
  they are not.

## How to report

Email OmitPrivateAi@proton.me (subject starting with "Security") with the details and, if you can, a proof of concept. You do not need to give your
name. Please do not open a public issue for an unfixed security bug.

We aim to reply within 3 days and to fix serious issues within 14 days. We will credit you in the release notes if
you want to be credited.

## Scope

In scope: this repository (client, gateway, contract) and the live gateway at the published addresses.
Out of scope: the upstream model provider, Tor itself, and attacks that need control of the user's own machine.

Please do not run tests that degrade the live service for others or access data that is not yours.
