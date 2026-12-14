#!/bin/bash
# Is this box a good place to run the miner from?
#
# The mint's clock is dominated by round trips to OpenSea, not by CPU. The first
# box this was run on sat in Asia: the TLS handshake to Cloudflare's edge took
# 23ms, yet a *trivial* GraphQL query took 750ms — the edge was next door and the
# answer still crossed an ocean. The US box that replaced it answers the same
# query in 41ms.
#
# Run this on a candidate and compare with the baseline it prints. The bar is now
# the box we already have, not the one we escaped from.
#
#   ./vps-check.sh                        # uses proxies.txt if it sits next to you
#   ./vps-check.sh 1.2.3.4:6789 5.6.7.8:5000
#
# Needs nothing but bash and curl.

set -u

UA='Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36'
GQL='https://gql.opensea.io/graphql'
RUNS=5

# --- baseline: the US box, measured 15 Aug 2026 ------------------------------
# The Asia box this replaced answered the same query in 750-840ms; a candidate
# now has to beat what we already have, not what we escaped from.
BASE_GQL_MS=41
BASE_PROXY_MS=70

say() { printf '%s\n' "$*"; }
ms()  { awk -v s="$1" 'BEGIN{printf "%d", s*1000}'; }

median_ms() { # reads seconds on stdin, prints milliseconds
  awk '{a[NR]=$1} END{
    if(NR==0){print "-"; exit}
    n=asort(a); printf "%d", (n%2 ? a[(n+1)/2] : (a[n/2]+a[n/2+1])/2)*1000
  }' 2>/dev/null || awk '{a[NR]=$1} END{
    if(NR==0){print "-"; exit}
    for(i=1;i<=NR;i++) for(j=i+1;j<=NR;j++) if(a[j]<a[i]){t=a[i];a[i]=a[j];a[j]=t}
    printf "%d", (NR%2 ? a[(NR+1)/2] : (a[NR/2]+a[NR/2+1])/2)*1000
  }'
}

# Keep our own arguments before the measurement loops touch the positional
# parameters: a stray `set --` fed curl timings into the proxy list.
ARGS=("$@")

say "=== where this box is ==="
say "  time zone : $(date +%Z\ %z)"
say ""

# --- 1. the host the calldata actually comes from ---------------------------
# This is the number that matters most. It is a query that asks OpenSea for
# nothing, so whatever it costs is the distance to their brain and back.
say "=== 1. gql.opensea.io — the calldata host ==="
tls=""
for i in $(seq 1 $RUNS); do
  out=$(curl -s -o /dev/null -m 15 -X POST "$GQL" \
    -H "user-agent: $UA" -H 'content-type: application/json' \
    -H 'origin: https://opensea.io' -d '{"query":"{__typename}"}' \
    -w '%{time_appconnect} %{time_starttransfer} %{http_code}' 2>/dev/null) || out=""
  [ -z "$out" ] && continue
  read -r out_tls out_ttfb out_code <<<"$out"
  [ -z "$tls" ] && tls=$out_tls
  [ "$out_code" = "000" ] && continue
  printf '%s\n' "$out_ttfb"
done > /tmp/.vps_gql.$$
gql_ms=$(median_ms < /tmp/.vps_gql.$$); rm -f /tmp/.vps_gql.$$
say "  TLS handshake (edge)   : $(ms "${tls:-0}") ms   <- says nothing on its own"
say "  answer, median of $RUNS   : ${gql_ms} ms   <- this is the one"
say "  baseline (US box)      : ${BASE_GQL_MS} ms   (the Asia box it replaced: 750 ms)"
say ""

# --- 2. the proxies ---------------------------------------------------------
# Every OpenSea request is tunnelled through one, so the hop to the proxy is
# paid on top of everything above.
say "=== 2. hop to the proxies ==="
targets=("${ARGS[@]}")
if [ ${#targets[@]} -eq 0 ] && [ -f proxies.txt ]; then
  # Host and port only. Timing a TCP connect needs no credentials, and this
  # script prints what it parses — an earlier version took everything after the
  # last `@`, which on a `host:port:user:pass` line meant printing the password.
  while read -r line; do
    case "$line" in ''|\#*) continue ;; esac
    case "$line" in
      *://*)                       # scheme://user:pass@host:port
        rest=${line#*://}; rest=${rest##*@}; rest=${rest%%/*}
        host=${rest%%:*}; port=${rest#*:}; port=${port%%:*}
        ;;
      *)                           # host:port[:user:pass]
        host=${line%%:*}; rest=${line#*:}; port=${rest%%:*}
        ;;
    esac
    case "$host:$port" in
      *[!0-9a-zA-Z.:-]*|:*|*:) continue ;;
    esac
    targets+=("$host:$port")
    [ ${#targets[@]} -ge 5 ] && break
  done < proxies.txt
fi
if [ ${#targets[@]} -eq 0 ]; then
  say "  no proxies given and no proxies.txt here — pass a few as arguments"
else
  for hp in "${targets[@]}"; do
    t=$(curl -s -o /dev/null -m 8 --connect-timeout 8 "http://$hp" -w '%{time_connect}' 2>/dev/null)
    case "$t" in ''|0.000000) t="" ;; esac
    if [ -n "$t" ]; then
      say "  $hp  ->  $(ms "$t") ms"
    else
      say "  $hp  ->  no answer on that port (fine, it may only speak proxy)"
    fi
  done
  say "  baseline (US box)      : about ${BASE_PROXY_MS} ms"
fi
say ""

# --- 3. is this IP blocked? -------------------------------------------------
# Not a given either way: the Asia box was refused with 403 in 30ms, the US box
# that replaced it gets 200. Where it is 200, proxies are no longer about
# reaching OpenSea at all — only about spreading wallets across IPs so the
# fleet does not trip a per-IP rate limit.
say "=== 3. direct access, no proxy ==="
code=$(curl -s -o /dev/null -m 10 -H "user-agent: $UA" https://opensea.io/ -w '%{http_code}')
say "  https://opensea.io/  ->  HTTP $code"
case "$code" in
  200) say "  this IP is not blocked — proxies here are for spreading load, not access" ;;
  403) say "  blocked, as datacenter ranges usually are — proxies are mandatory here" ;;
  *)   say "  unexpected; check by hand before trusting this box" ;;
esac
say ""

# --- verdict ----------------------------------------------------------------
say "=== verdict ==="
if [ "$gql_ms" = "-" ]; then
  say "  could not reach gql.opensea.io — check the network before judging this box"
elif [ "$gql_ms" -le "$((BASE_GQL_MS * 13 / 10))" ]; then
  say "  gql at ${gql_ms} ms against ${BASE_GQL_MS} ms: as good as what we run now."
  say "  Every SIWE handshake is two or three of these round trips, and the"
  say "  pre-fetch spends more of them polling before the phase opens."
elif [ "$gql_ms" -lt 200 ]; then
  say "  gql at ${gql_ms} ms against ${BASE_GQL_MS} ms: usable, but worse than the"
  say "  box we already have. Only worth it for some other reason."
else
  say "  gql at ${gql_ms} ms against ${BASE_GQL_MS} ms: much worse. Do not move here."
fi
say ""
say "  Note: OpenSea's own work — generating the signed calldata, measured at"
say "  about six seconds — is not network and no server will shorten it."
