#!/usr/bin/env bash
# End-to-end test of the Omit gateway and client on a LOCAL anvil chain with a MOCK upstream.
# Nothing here touches a public network or the real model provider. The only private keys used
# are anvil's published default test keys.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
CONTRACTS="$HERE/../contracts"
export PATH="$HOME/.foundry/bin:$HOME/.cargo/bin:$PATH"

ANVIL_PORT=18545; MOCK_PORT=18601; GW_PORT=18402; CLIENT_PORT=18787
RPC="http://127.0.0.1:$ANVIL_PORT"
GW="http://127.0.0.1:$GW_PORT"
MOCK="http://127.0.0.1:$MOCK_PORT"
# anvil default accounts 0 (deployer, issuer), 1 (treasury), 2 (buyer). Public test keys.
KEY0=0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80
KEY2=0x5de4111afa1a4b94908f83103eb1f1706367c2e68ca870fc3fb9a804cdab365a
ADDR0=0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266
ADDR1=0x70997970C51812dc3A010C7d01b50e0d17dc79C8
# Stand-in for the provider key. The real key is never read by this script.
export OMIT_ENGY_API_KEY=test-upstream-key

WORK="$(mktemp -d /tmp/omit-e2e.XXXXXX)"
PIDS=()
cleanup() {
  for p in "${PIDS[@]:-}"; do kill "$p" 2>/dev/null || true; done
  wait 2>/dev/null || true
  if [ "${KEEP:-0}" = 1 ]; then echo "work dir kept: $WORK"; else rm -rf "$WORK"; fi
}
trap cleanup EXIT

ok()   { echo "  PASS  $1"; }
fail() { echo "  FAIL  $1"; exit 1; }
# Moves the local chain's clock: the next block gets this timestamp.
warp() { cast rpc evm_setNextBlockTimestamp "$1" --rpc-url $RPC >/dev/null; cast rpc evm_mine --rpc-url $RPC >/dev/null; }
# Runs the postRate command printed by `omit-gateway rate` (file $1), signed with anvil's account 0.
post_printed_rate() {
  local cmd; cmd=$(grep '^cast send ' "$1") || fail "rate helper printed no cast send command"
  bash -c "$cmd --rpc-url $RPC --private-key $KEY0" >/dev/null
}
week_rate() { cast call "$CONTRACT" "weekRate(uint256)(uint32)" "$1" --rpc-url $RPC; }
# pay <buy output file> <eth>: makes the payment `omit wallet buy` printed, with its order id and its minimum.
pay() {
  local id min; id=$(awk '$1 == "orderId" {print $3}' "$1"); min=$(awk '$1 == "minimum" {print $3}' "$1")
  [ -n "$id" ] && [ -n "$min" ] || fail "buy output must show the order id and the minimum"
  cast send "$CONTRACT" "buy(bytes32,uint32)" "$id" "$min" --value "$2"ether --rpc-url $RPC --private-key $KEY2
}
# has <pattern> <command...>: runs the command to the end, then looks for the pattern in its
# standard output. (A plain `command | grep -q` can kill the command with SIGPIPE on a match
# and, under pipefail, fail at random.)
has() { local pat="$1" out; shift; out=$("$@" 2>/dev/null) || true; grep -q -- "$pat" <<<"$out"; }
wait_http() { for _ in $(seq 1 100); do curl -s -o /dev/null "$1" && return 0; sleep 0.1; done; fail "timeout waiting for $1"; }

echo "== build"
(cd "$HERE" && cargo build --quiet --bins)
BIN="$HERE/target/debug"

echo "== chain (anvil) and contract"
anvil --port $ANVIL_PORT --silent & PIDS+=($!)
for _ in $(seq 1 100); do cast block-number --rpc-url $RPC >/dev/null 2>&1 && break; sleep 0.1; done
CONTRACT=$(cd "$CONTRACTS" && forge create src/OmitCredits.sol:OmitCredits --rpc-url $RPC --private-key $KEY0 --broadcast \
  --constructor-args $ADDR1 $ADDR0 2>/dev/null | awk '/Deployed to:/ {print $3}')
[ -n "$CONTRACT" ] || fail "contract deployment"
ok "OmitCredits deployed on anvil at $CONTRACT"

echo "== epoch key set"
"$BIN/omit-gateway" keygen --key-dir "$WORK/keys" --epoch 0 > "$WORK/keygen.out"
KEYHASH=$("$BIN/omit-gateway" keyhash --key-dir "$WORK/keys" --epoch 0)
[ "$(stat -c %a "$WORK/keys/epoch-0.json")" = 600 ] || fail "key file mode"
cast send "$CONTRACT" "postKey(uint256,bytes32)" 0 "$KEYHASH" --rpc-url $RPC --private-key $KEY0 >/dev/null
[ "$(cast call "$CONTRACT" "epochKey(uint256)(bytes32)" 0 --rpc-url $RPC)" = "$KEYHASH" ] || fail "key hash on-chain"
ok "21-key epoch set generated, hash posted on-chain"

echo "== gateway config and price table hash"
cat > "$WORK/gateway.json" <<JSON
{
  "rpc_url": "$RPC",
  "chain_id": 31337,
  "contract": "$CONTRACT",
  "key_dir": "$WORK/keys",
  "db_path": "$WORK/gateway.sqlite",
  "upstream_url": "$MOCK/v1",
  "listen": "127.0.0.1:$GW_PORT",
  "models": {
    "mock-model": {"input_per_1k": 1000, "output_per_1k": 3000},
    "mock-cheap": {"input_per_1k": 1, "output_per_1k": 1},
    "mock-fail":  {"input_per_1k": 1000, "output_per_1k": 3000},
    "mock-garbage": {"input_per_1k": 1000, "output_per_1k": 3000},
    "mock-slow":  {"input_per_1k": 1000, "output_per_1k": 3000}
  }
}
JSON
# The hash the issuer commits with each weekly rate, worked out here without the project's code:
# keccak256 over "omit-prices-v1" and one id:input:output line per model in id order.
PHASH=$(cast keccak "0x$(printf 'omit-prices-v1\nmock-cheap:1:1\nmock-fail:1000:3000\nmock-garbage:1000:3000\nmock-model:1000:3000\nmock-slow:1000:3000\n' | od -An -tx1 | tr -d ' \n')")
ok "gateway config written; price table hash $PHASH"

echo "== weekly rate"
GENESIS=$(cast call "$CONTRACT" "genesis()(uint256)" --rpc-url $RPC | awk '{print $1}')
WEEK=604800
NORATE=$(cast sig "NoRateForWeek()")
PROBE=0x$(printf '11%.0s' $(seq 1 32))
cast send "$CONTRACT" "buy(bytes32,uint32)" "$PROBE" 0 --value 0.01ether --rpc-url $RPC --private-key $KEY2 > "$WORK/norate0.out" 2>&1 && fail "buy must revert before any rate is posted" || true
grep -q "NoRateForWeek\|$NORATE" "$WORK/norate0.out" || { cat "$WORK/norate0.out"; fail "expected NoRateForWeek"; }
[ "$(cast call "$CONTRACT" "ordered(bytes32)(bool)" "$PROBE" --rpc-url $RPC)" = false ] || fail "reverted order must stay unused"
ok "buy reverts with NoRateForWeek while week 0 has no rate"
# The ops helper only reads the chain and prints a command; the test runs that command with anvil's key.
"$BIN/omit-gateway" rate --usd-per-eth 1430.92 --week 0 --config "$WORK/gateway.json" > "$WORK/rate0.out"
grep -q "current week's rate : NOT POSTED" "$WORK/rate0.out" || { cat "$WORK/rate0.out"; fail "helper should report the missing rate"; }
grep -q "^cast send $CONTRACT \"postRate(uint256,uint32,bytes32)\" 0 14 $PHASH$" "$WORK/rate0.out" || { cat "$WORK/rate0.out"; fail "helper command for week 0"; }
[ "$(week_rate 0)" = 0 ] || fail "the helper must not send anything"
post_printed_rate "$WORK/rate0.out"
[ "$(week_rate 0)" = 14 ] || fail "rate for week 0 on-chain"
[ "$(cast call "$CONTRACT" "weekPrices(uint256)(bytes32)" 0 --rpc-url $RPC)" = "$PHASH" ] || fail "price table hash for week 0 on-chain"
"$BIN/omit-gateway" rate --usd-per-eth 1550 --rpc $RPC --contract "$CONTRACT" --prices-hash "$PHASH" > "$WORK/rate1.out"
grep -q "^cast send $CONTRACT \"postRate(uint256,uint32,bytes32)\" 1 15 $PHASH$" "$WORK/rate1.out" || { cat "$WORK/rate1.out"; fail "helper command for the next week"; }
grep -q "medium 0.05 ETH -> 75 tokens" "$WORK/rate1.out" || fail "helper shows what each size buys"
post_printed_rate "$WORK/rate1.out"
[ "$(week_rate 1)" = 15 ] || fail "rate for week 1 on-chain"
has "already has the rate 15" "$BIN/omit-gateway" rate --usd-per-eth 1600 --config "$WORK/gateway.json" || fail "helper should say week 1 is already posted"
cast send "$CONTRACT" "postRate(uint256,uint32,bytes32)" 1 16 "$PHASH" --rpc-url $RPC --private-key $KEY0 >/dev/null 2>&1 && fail "a posted rate must not be replaceable" || true
cast send "$CONTRACT" "postRate(uint256,uint32,bytes32)" 2 14 "$PHASH" --rpc-url $RPC --private-key $KEY2 >/dev/null 2>&1 && fail "only the issuer posts rates" || true
"$BIN/omit-gateway" rate --usd-per-eth 143092 --config "$WORK/gateway.json" >/dev/null 2>&1 && fail "helper must refuse an absurd price" || true
"$BIN/omit-gateway" rate --usd-per-eth 1400 --rpc $RPC --contract "$CONTRACT" >/dev/null 2>&1 && fail "helper needs a price table (config) or its hash" || true
ok "omit-gateway rate: floor(0.01 x price), prints the postRate command with the price table hash, sends nothing; weeks 0 (14) and 1 (15) posted, write-once, issuer only"

echo "== mock upstream and gateway"
"$BIN/mock-upstream" 127.0.0.1:$MOCK_PORT 2> "$WORK/mock.log" & PIDS+=($!)
# A config that still carries the per-size credit table of the first build is refused.
jq '. + {credits: {small: 99999999999, medium: 73400320, large: 367001600}}' "$WORK/gateway.json" > "$WORK/gateway-legacy.json"
"$BIN/omit-gateway" run --config "$WORK/gateway-legacy.json" > "$WORK/legacy.out" 2>&1 && fail "legacy credits table must be refused" || true
grep -q '"credits" is no longer supported' "$WORK/legacy.out" || { cat "$WORK/legacy.out"; fail "clear error for the legacy credits table"; }
ok "gateway refuses a config with a credits table (credits come only from the chain)"
# A node on another chain than the configured one is refused (a failover to the wrong network).
jq '.chain_id = 1' "$WORK/gateway.json" > "$WORK/gateway-chain.json"
"$BIN/omit-gateway" run --config "$WORK/gateway-chain.json" > "$WORK/chain.out" 2>&1 && fail "wrong chain id must be refused" || true
grep -q "the config says chain_id 1" "$WORK/chain.out" || { cat "$WORK/chain.out"; fail "clear error for the wrong chain"; }
ok "gateway refuses to start when the RPC node is not on the configured chain"
wait_http "$MOCK/_last"
"$BIN/omit-gateway" run --config "$WORK/gateway.json" > "$WORK/gateway.log" 2>&1 & GW_PID=$!; PIDS+=($GW_PID)
wait_http "$GW/health"
grep -q "confirmations 0" "$WORK/gateway.log" || fail "anvil should default to 0 confirmations"
ok "gateway up (0 confirmations on chain id 31337)"
grep -q 'warning: configured model "mock-fail" is not listed' "$WORK/gateway.log" || { cat "$WORK/gateway.log"; fail "missing-model warning"; }
grep -q 'warning: configured model "mock-model"' "$WORK/gateway.log" && fail "listed model must not be warned about" || true
grep -q 'not offered here: mock-extra' "$WORK/gateway.log" || fail "note about provider models that are not offered"
ok "start-up model check: warns about the configured model the provider does not list, serves anyway"
for _ in $(seq 1 50); do grep -q "price table:" "$WORK/gateway.log" && break; sleep 0.1; done
grep -q "price table: matches the hash posted on-chain for week 0" "$WORK/gateway.log" || { cat "$WORK/gateway.log"; fail "gateway compares its price table with the chain"; }
ok "gateway's price table matches the hash committed on-chain for the week"

echo "== adversarial driver (raw protocol)"
read -r SECRET ORDER < <("$BIN/e2e-driver" new-secret)
cast send "$CONTRACT" "buy(bytes32,uint32)" "$ORDER" 14 --value 0.01ether --rpc-url $RPC --private-key $KEY2 >/dev/null
ok "small deposit made on anvil (minimum 14 top tokens)"
"$BIN/e2e-driver" run --gateway $GW --rpc $RPC --contract "$CONTRACT" --mock $MOCK --secret "$SECRET"

echo "== client CLI (omit) with --no-tor"
export OMIT_DIR="$WORK/client" OMIT_PASSPHRASE="e2e test passphrase"
OMIT="$BIN/omit"
"$OMIT" init --gateway $GW --rpc $RPC --contract "$CONTRACT" >/dev/null
"$OMIT" wallet buy --size medium --no-tor > "$WORK/buy.out" 2>/dev/null
ORDER2=$(awk '$1 == "orderId" {print $3}' "$WORK/buy.out")
grep -q "0.05 ETH" "$WORK/buy.out" || fail "buy output shows the value"
grep -q "rate     : week 0, 14 top tokens" "$WORK/buy.out" || { cat "$WORK/buy.out"; fail "buy output shows this week's rate"; }
grep -q "you get  : 70 tokens of 1 USD = 73400320 credits" "$WORK/buy.out" || fail "buy output shows what the user gets"
grep -q "minimum  : 70 top tokens" "$WORK/buy.out" || { cat "$WORK/buy.out"; fail "buy output shows the minimum that goes into the payment"; }
grep -q "redeem by: within [0-9]* days (key epoch 0)" "$WORK/buy.out" || fail "buy output shows the redeem deadline"
grep -q "WARNING" "$WORK/buy.out" && fail "no week-end warning expected days before the week ends" || true
[ "$(stat -c %a "$WORK/client/wallet.omit")" = 600 ] || fail "wallet file mode"
grep -q "orders" "$WORK/client/wallet.omit" && fail "wallet is not encrypted" || true
ok "omit wallet buy: rate read from chain (week 0: 14, medium gets 70 tokens), order stored in the encrypted wallet (0600)"
# A plain http gateway that is neither an onion service nor this machine is refused.
OMIT_GATEWAY=http://gateway.example "$OMIT" wallet buy --size small --no-tor > "$WORK/insecure.out" 2>&1 && fail "plain http gateway must be refused" || true
grep -q "neither an onion service nor this machine" "$WORK/insecure.out" || { cat "$WORK/insecure.out"; fail "clear error for a plain http gateway"; }
ok "omit refuses a plain http gateway address (https, onion or loopback only)"
# The payment carries the minimum the client showed; one top token more than the rate gives reverts.
cast send "$CONTRACT" "buy(bytes32,uint32)" "$ORDER2" 71 --value 0.05ether --rpc-url $RPC --private-key $KEY2 > "$WORK/min.out" 2>&1 && fail "buy must revert below the minimum" || true
grep -q "BelowMinimum\|$(cast sig 'BelowMinimum()')" "$WORK/min.out" || { cat "$WORK/min.out"; fail "expected BelowMinimum"; }
pay "$WORK/buy.out" 0.05 >/dev/null
"$OMIT" wallet drop --order "$ORDER2" --no-tor > "$WORK/drop-paid.out" 2>&1 && fail "a paid order must not be dropped" || true
grep -q "paid on-chain" "$WORK/drop-paid.out" || { cat "$WORK/drop-paid.out"; fail "drop of a paid order"; }
ok "payment with the printed minimum accepted; a higher minimum reverts (BelowMinimum); a paid order cannot be dropped by mistake"
"$OMIT" wallet redeem --delay 0 --rest 30 --no-tor > "$WORK/redeem.out" 2>/dev/null
grep -q "redeemed 73400320 credits" "$WORK/redeem.out" || fail "redeem"
grep -q "it must be redeemed within [0-9]* days" "$WORK/redeem.out" || fail "redeem prints the deadline"
"$OMIT" wallet balance > "$WORK/resting.out"
grep -q "balance: 0 credits" "$WORK/resting.out" && grep -q "resting: 73400320 credits" "$WORK/resting.out" || { cat "$WORK/resting.out"; fail "new credits rest before they can be spent"; }
sleep 31
ok "omit wallet redeem: deposit found, keys verified on-chain, 73400320 credits resting for the chosen 30 s"
has "no open orders" "$OMIT" wallet redeem --delay 0 --rest 0 --no-tor || fail "second redeem"
has "no open orders" "$OMIT" wallet orders || fail "the redeemed order and its secret are gone from the wallet"
ok "omit wallet redeem again: nothing left to redeem, the order secret is not kept"

"$OMIT" serve --no-tor --listen 127.0.0.1:$CLIENT_PORT --rewriter-url "$MOCK/v1" --rewriter-model local > "$WORK/client.log" 2>&1 & CL_PID=$!; PIDS+=($CL_PID)
LOCAL="http://127.0.0.1:$CLIENT_PORT"
wait_http "$LOCAL/v1/models"
REQ='{"model":"mock-model","max_tokens":64,"user":"bob","messages":[{"role":"system","content":"You are SecretApp v9 for customer 4411"},{"role":"user","content":"yo whats the capitol of france lol"}]}'
OUT=$(curl -s "$LOCAL/v1/chat/completions" -H 'content-type: application/json' -d "$REQ")
[ "$(echo "$OUT" | jq -r '.choices[0].message.content')" = "Hello from the mock upstream." ] || fail "local chat completion"
[ "$(echo "$OUT" | jq 'has("omit")')" = false ] || fail "omit field leaked to the application"
ok "omit serve: chat completion through the local endpoint"
LAST=$(curl -s "$MOCK/_last")
[ "$(echo "$LAST" | jq -r '.body.messages[0].content')" = "You are a helpful assistant. Answer clearly and accurately." ] || fail "canonical system prompt"
[ "$(echo "$LAST" | jq '.body.messages | length')" = 2 ] || fail "system prompt replaced, not added"
[ "$(echo "$LAST" | jq -r '.body.messages[1].content')" = "What is the capital of France?" ] || fail "rewriter applied"
[ "$(echo "$LAST" | jq '.body | has("user")')" = false ] || fail "user field stripped"
[ "$(echo "$LAST" | jq -c '.body.provider')" = '{"zdr":true}' ] || fail "zdr forced"
echo "$LAST" | grep -q "SecretApp" && fail "application system prompt leaked upstream" || true
echo "$LAST" | grep -q "capitol" && fail "original wording leaked upstream" || true
ok "upstream saw the canonical system prompt, the rewritten message, zdr=true and no user field"
# Second turn: the application resends the first turn in the user's own words. It must go out
# in the rewritten form it had before, taken from the client's memory (one new rewriter call only).
RW_BEFORE=$(curl -s "$MOCK/_last" | jq '.rewrites')
REQ2='{"model":"mock-model","max_tokens":64,"messages":[{"role":"user","content":"yo whats the capitol of france lol"},{"role":"assistant","content":"Hello from the mock upstream."},{"role":"user","content":"and of spain??"}]}'
curl -s "$LOCAL/v1/chat/completions" -H 'content-type: application/json' -d "$REQ2" >/dev/null
LAST=$(curl -s "$MOCK/_last")
[ "$(echo "$LAST" | jq -r '.body.messages[1].content')" = "What is the capital of France?" ] || fail "earlier turn sent in its rewritten form"
[ "$(echo "$LAST" | jq -r '.body.messages[3].content')" = "What is the capital of Spain?" ] || fail "new turn rewritten"
echo "$LAST" | jq -c '.body' | grep -q "capitol\|spain??" && fail "original wording of a turn leaked upstream" || true
[ "$(echo "$LAST" | jq '.rewrites')" = $((RW_BEFORE + 1)) ] || fail "the earlier turn must come from memory, not from a second rewrite"
ok "second turn: the earlier user message goes out rewritten as before, never in the original wording"
# The local endpoint answers only to a loopback Host header, on every route.
[ "$(curl -s -H 'Host: evil.example' "$LOCAL/v1/models" | jq -r '.error.code')" = forbidden ] || fail "GET /v1/models must check the Host header"
[ "$(curl -s "$LOCAL/v1/models" | jq -r '.data | length')" = 5 ] || fail "local model list"
ok "local endpoint: /v1/models refuses a foreign Host header (DNS rebinding)"

SREQ='{"model":"mock-model","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"hi"}]}'
SOUT=$(curl -sN "$LOCAL/v1/chat/completions" -H 'content-type: application/json' -d "$SREQ")
TEXT=$(echo "$SOUT" | sed -n 's/^data: //p' | grep -v '^\[DONE\]$' | jq -rj '.choices[0].delta.content // empty')
[ "$TEXT" = "Hello from mock" ] || fail "streamed text"
echo "$SOUT" | grep -q '^data: \[DONE\]$' || fail "stream terminator"
echo "$SOUT" | grep -q 'omit' && fail "omit.change leaked to the application" || true
echo "$SOUT" | grep -q '"usage"' && fail "usage chunk shown though not requested" || true
ok "omit serve: streaming works, change event consumed by the client"

# cost per request = ceil((11*1000 + 7*3000)/1000) = 32 credits; three requests so far
sleep 0.3
"$OMIT" wallet balance > "$WORK/balance.out"
grep -q "balance: 73400224 credits" "$WORK/balance.out" || { cat "$WORK/balance.out"; fail "balance after two requests"; }
grep -q "in flight" "$WORK/balance.out" && fail "a spend is still pending" || true
ok "omit wallet balance: 73400320 - 3 x 32 = 73400224 credits, change stored"

echo "== crash between mark-spent and settlement"
# Freeze the upstream, send a request, kill the gateway hard while it waits, restart it.
# (A second client without the rewriter, because the rewriter is served by the same mock.)
kill $CL_PID; wait $CL_PID 2>/dev/null || true
"$OMIT" serve --no-tor --listen 127.0.0.1:$CLIENT_PORT > "$WORK/client2.log" 2>&1 & CL_PID=$!; PIDS+=($CL_PID)
wait_http "$LOCAL/v1/models"
kill -STOP "${PIDS[1]}"
curl -s -m 3 "$LOCAL/v1/chat/completions" -H 'content-type: application/json' -d "$REQ" >/dev/null 2>&1 & CURL_PID=$!
sleep 1.5
kill -9 $GW_PID; wait $GW_PID 2>/dev/null || true
wait $CURL_PID 2>/dev/null || true
kill -CONT "${PIDS[1]}"
kill $CL_PID; wait $CL_PID 2>/dev/null || true
has "in flight" "$OMIT" wallet balance || fail "client should hold a pending spend after the crash"
"$BIN/omit-gateway" run --config "$WORK/gateway.json" >> "$WORK/gateway.log" 2>&1 & GW_PID=$!; PIDS+=($GW_PID)
wait_http "$GW/health"
has "1 settled" "$OMIT" wallet recover --no-tor || fail "recover after crash"
"$OMIT" wallet balance > "$WORK/balance2.out"
grep -q "balance: 73400224 credits" "$WORK/balance2.out" || { cat "$WORK/balance2.out"; fail "full refund after crash"; }
ok "gateway killed mid-request: tokens were marked spent, client recovered a full refund after restart"

echo "== confirmations"
# A second gateway (own database, settings through environment overrides) that wants 3 confirmations.
GW2_PORT=18403; GW2="http://127.0.0.1:$GW2_PORT"
OMIT_CONFIRMATIONS=3 OMIT_LISTEN=127.0.0.1:$GW2_PORT OMIT_DB_PATH="$WORK/gateway2.sqlite" \
  "$BIN/omit-gateway" run --config "$WORK/gateway.json" > "$WORK/gateway2.log" 2>&1 & PIDS+=($!)
wait_http "$GW2/health"
grep -q "confirmations 3" "$WORK/gateway2.log" || fail "confirmations override"
export OMIT_DIR="$WORK/client-b"
"$OMIT" init --gateway $GW2 --rpc $RPC --contract "$CONTRACT" >/dev/null
"$OMIT" wallet buy --size small --no-tor > "$WORK/buy3.out" 2>/dev/null
pay "$WORK/buy3.out" 0.01 >/dev/null
"$OMIT" wallet redeem --delay 0 --rest 0 --timeout 2 --poll 1 --no-tor > "$WORK/redeem3.out" 2>&1 && fail "redeem must wait for confirmations" || true
grep -q "order_not_confirmed" "$WORK/redeem3.out" || { cat "$WORK/redeem3.out"; fail "expected order_not_confirmed"; }
cast rpc anvil_mine 0x3 --rpc-url $RPC >/dev/null
has "redeemed 14680064 credits" "$OMIT" wallet redeem --delay 0 --rest 0 --no-tor || fail "redeem after confirmations"
ok "deposit with too few confirmations refused (order_not_confirmed), accepted after 3 more blocks"
export OMIT_DIR="$WORK/client"

echo "== week boundary: the rate of the block's week applies"
# 30 minutes before week 0 ends: the client warns and shows next week's rate.
warp $((GENESIS + WEEK - 1800))
"$OMIT" wallet buy --size small --no-tor > "$WORK/buy4.out" 2>/dev/null
ORDER4=$(awk '$1 == "orderId" {print $3}' "$WORK/buy4.out")
grep -q "rate     : week 0, 14 top tokens" "$WORK/buy4.out" || { cat "$WORK/buy4.out"; fail "still week 0"; }
grep -q "WARNING: this week ends in [0-9]* minutes" "$WORK/buy4.out" || { cat "$WORK/buy4.out"; fail "week-end warning"; }
grep -q "Week 1's rate is 15: you would get 15 tokens of 1 USD = 15728640 credits" "$WORK/buy4.out" || { cat "$WORK/buy4.out"; fail "next week's rate in the warning"; }
ok "omit wallet buy 30 minutes before the week ends: warns and shows next week's rate (15)"
# The payment is mined after the boundary, so it is credited at week 1's rate.
warp $((GENESIS + WEEK + 5))
[ "$(cast call "$CONTRACT" "currentWeek()(uint256)" --rpc-url $RPC)" = 1 ] || fail "chain should be in week 1"
pay "$WORK/buy4.out" 0.01 >/dev/null
"$OMIT" wallet redeem --delay 0 --rest 0 --no-tor > "$WORK/redeem4.out" 2>/dev/null
grep -q "redeemed 15728640 credits (15 tokens of 1 USD at the rate of week 1" "$WORK/redeem4.out" || { cat "$WORK/redeem4.out"; fail "small order in week 1"; }
ok "order created in week 0 but mined in week 1: 15 tokens (week 0 small orders got 14)"
"$OMIT" wallet buy --size medium --no-tor > "$WORK/buy5.out" 2>/dev/null
grep -q "rate     : week 1, 15 top tokens" "$WORK/buy5.out" || fail "week 1 rate shown"
grep -q "you get  : 75 tokens of 1 USD = 78643200 credits" "$WORK/buy5.out" || fail "week 1 medium amount shown"
pay "$WORK/buy5.out" 0.05 >/dev/null
has "redeemed 78643200 credits (75 tokens" "$OMIT" wallet redeem --delay 0 --rest 0 --no-tor || fail "medium order in week 1"
BAL=$((73400224 + 15728640 + 78643200))
has "balance: $BAL credits" "$OMIT" wallet balance || fail "balance after week 1"
ok "medium in week 0 = 70 tokens (73400320), medium in week 1 = 75 tokens (78643200): credits follow the on-chain rate"

echo "== largest possible order (rate 160, large = 4000 tokens)"
"$BIN/omit-gateway" rate --usd-per-eth 16000 --config "$WORK/gateway.json" > "$WORK/rate2.out"
grep -q "WARNING: 160 differs from the current rate 15 by more than 20%" "$WORK/rate2.out" || { cat "$WORK/rate2.out"; fail "helper warns about a big jump"; }
post_printed_rate "$WORK/rate2.out"
warp $((GENESIS + 2 * WEEK + 5))
"$OMIT" wallet buy --size large --no-tor > "$WORK/buy6.out" 2>/dev/null
grep -q "you get  : 4000 tokens of 1 USD = 4194304000 credits" "$WORK/buy6.out" || { cat "$WORK/buy6.out"; fail "largest order amount shown"; }
pay "$WORK/buy6.out" 0.25 >/dev/null
"$OMIT" wallet redeem --delay 0 --rest 0 --no-tor > "$WORK/redeem6.out" 2>&1 || { cat "$WORK/redeem6.out"; fail "largest order redeem"; }
grep -q "redeemed 4194304000 credits (4000 tokens" "$WORK/redeem6.out" || { cat "$WORK/redeem6.out"; fail "largest order amount"; }
BAL=$((BAL + 4194304000))
has "balance: $BAL credits" "$OMIT" wallet balance || fail "balance after the largest order"
ok "large order at the maximum rate: 4000 blind signatures redeemed in one request"

echo "== a week without a rate"
# 10 minutes before week 2 ends, with nothing posted for week 3.
warp $((GENESIS + 3 * WEEK - 600))
"$OMIT" wallet buy --size small --no-tor > "$WORK/buy7.out" 2>/dev/null
ORDER7=$(awk '$1 == "orderId" {print $3}' "$WORK/buy7.out")
grep -q "Week 3 has no rate posted yet: a payment mined then reverts" "$WORK/buy7.out" || { cat "$WORK/buy7.out"; fail "warning about the missing next rate"; }
grep -q "minimum  : 160 top tokens" "$WORK/buy7.out" || fail "the minimum is the amount shown (rate 160 in week 2)"
warp $((GENESIS + 3 * WEEK + 5))
pay "$WORK/buy7.out" 0.01 > "$WORK/norate3.out" 2>&1 && fail "buy must revert in a week without a rate" || true
grep -q "NoRateForWeek\|$NORATE" "$WORK/norate3.out" || { cat "$WORK/norate3.out"; fail "expected NoRateForWeek in week 3"; }
[ "$(cast call "$CONTRACT" "ordered(bytes32)(bool)" "$ORDER7" --rpc-url $RPC)" = false ] || fail "reverted order must stay unused"
"$OMIT" wallet buy --size small --no-tor > "$WORK/buy8.out" 2>&1 && fail "omit wallet buy must refuse when no rate is posted" || true
grep -q "no rate is posted on-chain for week 3: buying is paused" "$WORK/buy8.out" || { cat "$WORK/buy8.out"; fail "client message for a week without a rate"; }
has "open orders: 1 " "$OMIT" wallet balance || fail "the refused buy must not create an order"
ok "week 3 has no rate: buy reverts (NoRateForWeek), the client refuses to create an order, nothing else breaks"
# Spending is not affected by the pause: the price table of the last posted week still applies.
# This client also requires a key on its local endpoint.
"$OMIT" serve --no-tor --listen 127.0.0.1:$CLIENT_PORT --local-key e2e-local-key > "$WORK/client3.log" 2>&1 & CL_PID=$!; PIDS+=($CL_PID)
wait_http "$LOCAL/v1/models"
[ "$(curl -s "$LOCAL/v1/chat/completions" -H 'content-type: application/json' -d "$REQ" | jq -r '.error.code')" = unauthorized ] || fail "local endpoint must ask for its key"
[ "$(curl -s "$LOCAL/v1/chat/completions" -H 'content-type: application/json' -H 'authorization: Bearer e2e-local-key' -d "$REQ" | jq -r '.choices[0].message.content')" = "Hello from the mock upstream." ] || fail "chat during the pause"
kill $CL_PID; wait $CL_PID 2>/dev/null || true
BAL=$((BAL - 32))
ok "requests are still served from existing credits while buying is paused; the local endpoint refuses callers without its key"
# A late post for the running week reopens buying; the same order id is still usable.
"$BIN/omit-gateway" rate --usd-per-eth 1400 --config "$WORK/gateway.json" > "$WORK/rate3.out"
grep -q "To reopen buying now, run this command again with --week 3" "$WORK/rate3.out" || { cat "$WORK/rate3.out"; fail "helper hint for the missed week"; }
"$BIN/omit-gateway" rate --usd-per-eth 1400 --week 3 --config "$WORK/gateway.json" > "$WORK/rate3b.out"
post_printed_rate "$WORK/rate3b.out"
# The order made in week 2 was shown 160 tokens. Week 3's rate, posted after that payment was
# prepared, gives 14: the payment reverts and costs gas only. Nobody is given a rate that was
# set after they signed.
pay "$WORK/buy7.out" 0.01 > "$WORK/late.out" 2>&1 && fail "a payment prepared at rate 160 must not go through at rate 14" || true
grep -q "BelowMinimum\|$(cast sig 'BelowMinimum()')" "$WORK/late.out" || { cat "$WORK/late.out"; fail "expected BelowMinimum for the stale order"; }
[ "$(cast call "$CONTRACT" "ordered(bytes32)(bool)" "$ORDER7" --rpc-url $RPC)" = false ] || fail "reverted order must stay unused"
ok "payment prepared at last week's rate (160) reverts at the rate posted later (14): BelowMinimum"
# A new order at the week 3 rate is paid. The older, unpaid order is still in the wallet and
# comes before it: redeem must skip it and reach the paid one.
"$OMIT" wallet buy --size small --no-tor > "$WORK/buy9.out" 2>/dev/null
grep -q "minimum  : 14 top tokens" "$WORK/buy9.out" || fail "week 3 minimum"
pay "$WORK/buy9.out" 0.01 >/dev/null
"$OMIT" wallet redeem --delay 0 --rest 0 --no-tor > "$WORK/redeem9.out" 2>&1 || { cat "$WORK/redeem9.out"; fail "redeem with an unpaid order in the wallet"; }
grep -q "redeemed 14680064 credits (14 tokens of 1 USD at the rate of week 3" "$WORK/redeem9.out" || { cat "$WORK/redeem9.out"; fail "redeem after the late post"; }
grep -q "1 open order(s) have no deposit yet" "$WORK/redeem9.out" || fail "the unpaid order is reported, not waited for"
ok "an order that was never paid does not block the paid one behind it"
has "$ORDER7  small" "$OMIT" wallet orders || fail "omit wallet orders lists the open order"
has "dropped order $ORDER7" "$OMIT" wallet drop --order "${ORDER7:0:14}" --no-tor || fail "omit wallet drop"
has "no open orders" "$OMIT" wallet orders || fail "order list after the drop"
ok "omit wallet orders / drop: the unpaid order is listed and removed"
BAL=$((BAL + 14680064))
has "balance: $BAL credits" "$OMIT" wallet balance || { "$OMIT" wallet balance; fail "final balance"; }
ok "late rate post for week 3 (14) reopens buying; final balance $BAL credits matches the four on-chain rates"

echo "== logs and storage"
grep -q "redeem_ok=\|chat_ok=" "$WORK/gateway.log" && fail "counter lines must be hourly, not within a short run" || true
for f in "$WORK/gateway.log" "$WORK/gateway2.log" "$WORK/client.log" "$WORK/client2.log" "$WORK/client3.log" "$WORK/legacy.out"; do
  grep -q "test-upstream-key" "$f" && fail "upstream key in $f" || true
  grep -qi "capitol\|capital of France\|capital of Spain\|spain??\|Hello from" "$f" && fail "prompt or response text in $f" || true
  grep -q "${SECRET}\|${ORDER#0x}" "$f" && fail "order secret or id in $f" || true
done
strings "$WORK/gateway.sqlite"* | grep -qi "capitol\|capital of France\|Hello from\|test-upstream-key" && fail "content in the gateway database" || true
[ "$(sqlite3 "$WORK/gateway.sqlite" 'select count(*) from orders')" = 6 ] || fail "six redeemed orders stored"
ok "no key, prompt, response, secret or order id in logs; database holds only serials, orders and change records"
echo "gateway log:"; sed 's/^/    /' "$WORK/gateway.log"

echo
echo "E2E PASSED"
