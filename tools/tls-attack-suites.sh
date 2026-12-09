#!/usr/bin/env bash
# tls-attack-suites.sh — run tlsfuzzer and TLS-Anvil against a loopback m6-http edge.
#
# m6-http serves TLS through rustls (m6-http/Cargo.toml). HTTP conformance is
# covered by tools/conformance.sh (h1spec, h2spec, h3spec) and the session
# resumption probes. This script is the third party: two independent TLS attack
# and conformance suites pointed at the same loopback edge, to find defects in
# the TLS layer that no HTTP-level tester can see.
#
#   tlsfuzzer    github.com/tlsfuzzer/tlsfuzzer    attack scripts (TLS 1.2, 1.3)
#   TLS-Anvil    github.com/tls-attacker/TLS-Anvil RFC 8446 (TLS 1.3) and
#                                                 RFC 5246 (TLS 1.2), server mode
#
# Both testers are INDEPENDENT implementations. That is the point, exactly as
# for h2spec and h3spec in conformance.sh: a tester written by the same hand as
# the implementation encodes the same misreading of the RFC twice.
#
# ── Expectations, not raw scores ───────────────────────────────────────────────
#
# tlsfuzzer and TLS-Anvil do not produce a clean "N of M passed" for rustls.
# rustls deliberately omits whole features that these suites were written
# around: CBC-mode TLS 1.2 cipher suites, TLS 1.2 renegotiation, TLS 1.3 early
# data, and tolerance of a ChangeCipherSpec injected by a middlebox. A script
# that exists to test one of those fails against rustls by design, so its
# expected pass count is 0 and the reason is recorded, not hidden.
#
# Each invocation has a floor in tools/tls-attack-suites.expected, the same
# mechanism as conformance-scores.txt. A run below its floor fails. A run above
# it prints the new number and tells you to raise the floor with --update, in
# the commit that earned it. A floor of TBD is not gated until --update fills
# in the measured score, but the invocation is still required to run and
# measure.
#
# Usage:
#   tools/tls-attack-suites.sh               # everything
#   tools/tls-attack-suites.sh --update      # rewrite floors to the measured scores
#   tools/tls-attack-suites.sh --allow-missing-tools
#                                            # let an absent tlsfuzzer/TLS-Anvil SKIP
#                                            # rather than fail. For a laptop only.
#
# Tools are located by environment, so CI and a developer can each point at the
# copy they have:
#
#   TLSFUZZER_DIR   a tlsfuzzer checkout (scripts run with PYTHONPATH=this)
#   TLSFUZZER_PYTHON the python that has tlslite-ng and ecdsa (default python3)
#   TLSANVIL_JAR    a built TLS-Anvil.jar (java -jar)
#   TLSANVIL_IMAGE  a TLS-Anvil Docker image (docker run), used when the jar is
#                   not set. CI uses the official ghcr.io/tls-attacker/tlsanvil.
#
# A GATE THAT CANNOT MEASURE MUST FAIL, NOT PASS. An absent tester, or a
# tester that produces no parseable result, fails the run unless
# --allow-missing-tools is passed.
set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
EXPECTED="$HERE/tls-attack-suites.expected"

# Per-account, because /tmp is shared and sticky; the same reason conformance.sh
# names its work directory this way.
WORK="${TLS_SUITES_WORK:-/tmp/m6-tls-suites-$(id -un)}"
TLS_PORT=10543

UPDATE=false
ALLOW_MISSING=false
for arg in "$@"; do
  case "$arg" in
    --update) UPDATE=true ;;
    --allow-missing-tools) ALLOW_MISSING=true ;;
    *) echo "usage: $0 [--update] [--allow-missing-tools]"; exit 2 ;;
  esac
done

GREEN='\033[0;32m'; RED='\033[0;31m'; YELLOW='\033[1;33m'; RESET='\033[0m'
pass() { echo -e "${GREEN}PASS${RESET} $*"; }
fail() { echo -e "${RED}FAIL${RESET} $*"; }
info() { echo -e "${YELLOW}----${RESET} $*"; }

PIDS=()
cleanup() {
  # Kill by recorded PID. NEVER pkill -f with a pattern naming the port or the
  # config path: over ssh the command line contains that string too, so pkill
  # matches its own session and kills the connection.
  for p in ${PIDS[@]+"${PIDS[@]}"}; do kill "$p" 2>/dev/null || true; done
  sleep 0.3
  for p in ${PIDS[@]+"${PIDS[@]}"}; do kill -9 "$p" 2>/dev/null || true; done
}
trap cleanup EXIT

have() { command -v "$1" >/dev/null 2>&1; }

# Wait for a port, but only accept it if OUR child is still the one alive.
# A bare connect check is not proof that the process just started is the one
# listening, for the same reason conformance.sh documents: a leftover instance
# from an earlier run can hold the port and be measured as if it were ours.
wait_port_owned_by() {  # wait_port_owned_by <pid> <port> <what>
  local pid="$1" port="$2" what="$3"
  for _ in $(seq 1 100); do
    if ! kill -0 "$pid" 2>/dev/null; then
      fail "$what exited during startup; see the log in $WORK"
      RESULT=1
      return 1
    fi
    if (exec 3<>/dev/tcp/127.0.0.1/"$port") 2>/dev/null; then exec 3>&- 3<&-; return 0; fi
    sleep 0.1
  done
  fail "$what never listened on $port"
  RESULT=1
  return 1
}

# Refuse to run if the port is already taken: whatever is there is not ours.
require_free_port() {  # require_free_port <port> <what>
  if (exec 3<>/dev/tcp/127.0.0.1/"$1") 2>/dev/null; then
    exec 3>&- 3<&-
    fail "port $1 is already in use; $2 would measure whatever is there, not this build"
    RESULT=1
    return 1
  fi
  return 0
}

mkdir -p "$WORK"
BIN="${M6_BIN_DIR:-$ROOT/target/debug}"
MEASURED="$WORK/measured.txt"
: > "$MEASURED"
RESULT=0
SKIPPED=""

SETSID=""
have setsid && SETSID="setsid"

# ── Loopback edge ─────────────────────────────────────────────────────────────
#
# The same shape as conformance.sh's start_edge: a self-contained site, cert and
# backend built in $WORK, never a hand-configured long-running instance. The TLS
# suites only need the handshake layer, so one m6-file backend suffices where
# conformance.sh uses two: a TLS test does not care whether the HTTP answer is
# a 200 or a 404, only that the handshake and the alerting behave.

start_edge() {
  # Idempotent. tlsfuzzer and TLS-Anvil both need the edge and both call this;
  # a second call used to collide with the first on the port and the backend
  # socket, for the same reason conformance.sh documents on its own start_edge.
  if [[ "${EDGE_UP:-false}" == "true" ]]; then
    return 0
  fi
  local site="$WORK/edge-site"
  mkdir -p "$site/public" "$site/configs"

  if [[ ! -x "$BIN/m6-http" || ! -x "$BIN/m6-file" ]]; then
    fail "no build in $BIN; run: cargo build -p m6-http -p m6-file --bins"
    RESULT=1
    return 1
  fi

  # rustls rejects an X.509 v1 certificate, so -addext forces v3. Regenerated
  # when missing OR within an hour of expiry, never merely when missing: $WORK
  # survives between runs and a stale certificate is indistinguishable from a
  # broken server to every tester here.
  if [[ ! -f "$WORK/cert.pem" ]] \
     || ! openssl x509 -in "$WORK/cert.pem" -noout -checkend 3600 >/dev/null 2>&1; then
    rm -f "$WORK/cert.pem" "$WORK/key.pem"
    openssl ecparam -name prime256v1 -genkey -noout -out "$WORK/key.pem" 2>/dev/null \
      && openssl req -x509 -new -key "$WORK/key.pem" -out "$WORK/cert.pem" \
      -days 2 -subj "/CN=localhost" \
      -addext "subjectAltName=DNS:localhost,IP:127.0.0.1" 2>/dev/null
  fi

  printf 'PUBLIC CONTENT\n' > "$site/public/open.txt"
  printf '[[route]]\npath = "/public/{*relpath}"\nhandler = "files"\nroot = "public/"\n' \
    > "$site/configs/m6-file.conf"
  cat > "$site/site.toml" <<TOML
[site]
name   = "tls-suites"
domain = "localhost"

[log]
level  = "warn"

[analytics]
enabled = false

[rate_limit]
enabled = false

[[backend]]
name    = "m6-file"
sockets = "$WORK/edge-m6-file-*.sock"

[[route]]
path    = "/public/{relpath}"
backend = "m6-file"
TOML
  cat > "$WORK/conf.toml" <<TOML
[server]
bind     = "127.0.0.1:$TLS_PORT"
tls_cert = "$WORK/cert.pem"
tls_key  = "$WORK/key.pem"

[node]
name = "tls-suites"
TOML

  # Backend first: m6-http discovers sockets by rescan, so a backend that
  # appears late means an empty pool and 502 on every request.
  local sock="$WORK/edge-m6-file-1.sock"
  rm -f "$sock"
  M6_SOCKET_OVERRIDE="$sock" $SETSID nohup "$BIN/m6-file" \
    "$site" "$site/configs/m6-file.conf" > "$WORK/edge-file.log" 2>&1 &
  local fpid=$!
  PIDS+=("$fpid")
  for _ in $(seq 1 300); do [[ -S "$sock" ]] && break; sleep 0.02; done
  [[ -S "$sock" ]] || { fail "edge backend never created $sock"; RESULT=1; return 1; }

  require_free_port "$TLS_PORT" "the loopback edge" || return 1
  $SETSID nohup "$BIN/m6-http" "$site" "$WORK/conf.toml" \
    > "$WORK/edge.log" 2>&1 &
  local pid=$!
  PIDS+=("$pid")
  wait_port_owned_by "$pid" "$TLS_PORT" "the loopback edge" || return 1
  # The backend pool is filled by a periodic rescan, so listening is not the
  # same as being able to serve.
  sleep 2.5
  EDGE_UP=true
  return 0
}

# ── tlsfuzzer ─────────────────────────────────────────────────────────────────

run_tlsfuzzer() {
  local dir="${TLSFUZZER_DIR:-}"
  if [[ -z "$dir" ]]; then
    if [[ "$ALLOW_MISSING" == "true" ]]; then
      fail "tlsfuzzer: SKIPPED — TLSFUZZER_DIR is not set. THIS RUN DID NOT TEST tlsfuzzer."
      SKIPPED="$SKIPPED tlsfuzzer"
      return 1
    fi
    fail "tlsfuzzer: TLSFUZZER_DIR is not set. A gate that cannot measure must fail, not pass."
    info "  set TLSFUZZER_DIR to a tlsfuzzer checkout (scripts run with PYTHONPATH=that)"
    RESULT=1
    return 1
  fi
  [[ -d "$dir/scripts" ]] || {
    fail "tlsfuzzer: $dir/scripts does not exist"
    RESULT=1
    return 1
  }
  info "tlsfuzzer — $dir (TLS 1.2 and TLS 1.3 attack scripts)"
  start_edge || { fail "tlsfuzzer: the edge never came up, so nothing was measured"; RESULT=1; return 1; }

  local kind name args _floor _total _reason
  while IFS='|' read -r kind name args _floor _total _reason; do
    [[ -z "$kind" || "$kind" == \#* ]] && continue
    [[ "$kind" != "tlsfuzzer" ]] && continue
    tlsfuzzer_one "$dir" "$name" "$args"
  done < "$EXPECTED"
}

tlsfuzzer_one() {  # tlsfuzzer_one <dir> <script> <args>
  local dir="$1" script="$2" args="$3"
  local key="$script"
  local py="${TLSFUZZER_PYTHON:-python3}"
  local log="$WORK/tlsfuzzer-${script%.py}.out"
  local out got tot
  # shellcheck disable=SC2086  # args is a single field holding the script's flags
  out="$(PYTHONPATH="$dir" "$py" "$dir/scripts/$script" -h 127.0.0.1 -p "$TLS_PORT" $args 2>&1)"
  echo "$out" > "$log"
  got="$(echo "$out" | grep -E '^PASS:' | tr -cd '0-9')"
  tot="$(echo "$out" | grep -E '^TOTAL:' | tr -cd '0-9')"
  if [[ -z "$got" || -z "$tot" || "$tot" -eq 0 ]]; then
    fail "$key: measured NOTHING — no PASS/TOTAL could be parsed. Output: $log"
    info "  a gate that cannot measure must fail, not pass."
    tail -20 "$log" | sed 's/^/      /' >&2
    RESULT=1
    return 1
  fi
  printf '%s %s %s\n' "$key" "$got" "$tot" >> "$MEASURED"
  check "$key" "$got" "$tot" "$log"
}

# ── TLS-Anvil ─────────────────────────────────────────────────────────────────

run_tlsanvil() {
  local args
  args="$(awk -F '|' '$1=="tlsanvil" {print $3; exit}' "$EXPECTED")"
  [[ -n "$args" ]] || args="-connectionTimeout 1000 -parallelTests 8 -strength 1"

  # The launcher is an array so a path with spaces survives. The output folder
  # differs by mode: a local jar writes to a host path, a container writes to
  # its /output volume, which is mounted onto the same host path, so the report
  # lands in the same place either way.
  local -a launcher=()
  local output_path
  if [[ -n "${TLSANVIL_JAR:-}" ]]; then
    [[ -f "$TLSANVIL_JAR" ]] || {
      fail "TLS-Anvil: TLSANVIL_JAR is set but $TLSANVIL_JAR does not exist"
      RESULT=1
      return 1
    }
    launcher=(java -jar "$TLSANVIL_JAR")
    output_path="$WORK/anvil-out"
  elif [[ -n "${TLSANVIL_IMAGE:-}" ]]; then
    have docker || {
      fail "TLS-Anvil: TLSANVIL_IMAGE is set but docker is not installed"
      RESULT=1
      return 1
    }
    output_path="$WORK/anvil-out"
    # --network host so the container reaches the loopback edge on the host,
    # which is where m6-http listens. Linux runners only, which is where CI runs.
    launcher=(docker run --rm --network host -v "$output_path:/output" "$TLSANVIL_IMAGE")
    output_path=/output
  elif [[ "$ALLOW_MISSING" == "true" ]]; then
    fail "TLS-Anvil: SKIPPED — neither TLSANVIL_JAR nor TLSANVIL_IMAGE is set."
    SKIPPED="$SKIPPED tlsanvil"
    return 1
  else
    fail "TLS-Anvil: neither TLSANVIL_JAR nor TLSANVIL_IMAGE is set."
    info "  set TLSANVIL_IMAGE to ghcr.io/tls-attacker/tlsanvil (CI) or TLSANVIL_JAR to a built jar"
    RESULT=1
    return 1
  fi

  info "TLS-Anvil — RFC 8446 (TLS 1.3) and RFC 5246 (TLS 1.2), server mode"
  start_edge || { fail "TLS-Anvil: the edge never came up, so nothing was measured"; RESULT=1; return 1; }

  local out="$WORK/anvil-out"
  rm -rf "$out"
  mkdir -p "$out"
  # Run from $WORK: TLS-Anvil writes its scan cache and logs into the current
  # directory, and the repository root is not a scratch pad.
  # shellcheck disable=SC2086  # args holds the assembled CLI flags
  (cd "$WORK" && "${launcher[@]}" -disableTcpDump -outputFolder "$output_path" $args server -connect "127.0.0.1:$TLS_PORT") \
    > "$WORK/tlsanvil.log" 2>&1
  local report="$out/report.json"
  [[ -f "$report" ]] || {
    fail "TLS-Anvil: no report.json in $out — see $WORK/tlsanvil.log"
    tail -20 "$WORK/tlsanvil.log" | sed 's/^/      /' >&2
    RESULT=1
    return 1
  }

  local key="server"
  local got tot
  tot="$(jq -r '.TotalTests' "$report")"
  local fully_failed; fully_failed="$(jq -r '.FullyFailedTests' "$report")"
  local finished; finished="$(jq -r '.FinishedTests' "$report")"
  local running; running="$(jq -r '.Running' "$report")"
  local errors; errors="$(jq -r '.TestSuiteErrorTests' "$report")"
  # A run that did not finish, or that finished fewer than it discovered, has
  # not measured the suite. Pass = discovered minus the hard failures, so a
  # partially-failed test still counts toward "covered", exactly as a
  # conformance score does: the floor catches how many are fully broken.
  got=$(( tot - fully_failed ))
  printf '%s %s %s\n' "$key" "$got" "$tot" >> "$MEASURED"
  if [[ "$running" != "false" || "$finished" -lt "$tot" ]]; then
    fail "$key: run did not finish ($finished of $tot tests, Running=$running)."
    RESULT=1
    return 1
  fi
  if [[ "$errors" -ne 0 ]]; then
    fail "$key: $errors test template(s) errored — a suite error is not a measurement."
    RESULT=1
  fi
  check "$key" "$got" "$tot" "$WORK/tlsanvil.log"
}

# ── Floor check, shared with conformance.sh's mechanism ───────────────────────

floor_for() { awk -F '|' -v k="$1" '$2==k {print $4}' "$EXPECTED" 2>/dev/null; }

check() {  # check <key> <passed> <total> [log-path]
  local key="$1" got="$2" tot="$3" log="${4:-}"
  local floor; floor="$(floor_for "$key")"
  if [[ -z "$floor" ]]; then
    info "$key: $got/$tot (no floor recorded yet)"
    return
  fi
  if [[ "$floor" == "TBD" ]]; then
    info "$key: $got/$tot — floor is TBD; record it with --update on the build host"
    return
  fi
  if (( got < floor )); then
    fail "$key: $got/$tot — floor is $floor. The TLS suite went BACKWARDS."
    [[ -n "$log" ]] && report_failures "$log"
    RESULT=1
  elif (( got > floor )); then
    pass "$key: $got/$tot — above the floor of $floor. Raise it with --update, in the commit that earned it."
  else
    pass "$key: $got/$tot"
  fi
}

# Name the failing tests, so a CI failure can be read after the runner is gone.
report_failures() {  # report_failures <log-path>
  local log="$1"
  [[ -f "$log" ]] || { info "  no output file at $log"; return; }
  local found
  found="$(grep -a -nE '^\s*FAILED:|FULLY_FAILED|failure reason|^\s*✗|^\s*×' "$log" | head -40 || true)"
  if [[ -n "$found" ]]; then
    info "  the failing tests, from $log:"
    printf '%s\n' "$found" | sed 's/^/      /' >&2
  else
    info "  no failure markers matched; the tail of $log:"
    tail -30 "$log" | sed 's/^/      /' >&2
  fi
}

# ── Run ───────────────────────────────────────────────────────────────────────

mkdir -p "$WORK"
run_tlsfuzzer
run_tlsanvil

if [[ "$UPDATE" == "true" ]]; then
  # MERGE, never rewrite: keep the reasons and the entries this run did not
  # measure. The header comment is preserved the same way.
  cp "$EXPECTED" "$EXPECTED.new"
  while read -r k g t; do
    [[ -z "$k" ]] && continue
    awk -F '|' -v key="$k" -v floor="$g" -v total="$t" \
      'BEGIN { OFS="|" }
       $2 == key { $4 = floor; $5 = total; print; next }
       { print }' "$EXPECTED.new" > "$EXPECTED.tmp" && mv "$EXPECTED.tmp" "$EXPECTED.new"
  done < "$MEASURED"
  mv "$EXPECTED.new" "$EXPECTED"
  info "floors updated in $EXPECTED — commit this alongside the change that earned it"
  exit 0
fi

# A target with a floor that this run did not attempt at all is a failure, for
# the same reason conformance.sh checks this: a target that is not measured is
# not gated.
missing=""
while IFS='|' read -r _kind name _args floor _total _reason; do
  [[ -z "$_kind" || "$_kind" == \#* ]] && continue
  [[ -z "$floor" || "$floor" == "0" ]] && continue
  case "$SKIPPED" in *"$name"*) continue ;; esac
  grep -qE "^$name " "$MEASURED" || missing="$missing $name"
done < "$EXPECTED"
if [[ -n "$missing" ]]; then
  fail "these targets have a floor and were NOT MEASURED:$missing"
  RESULT=1
fi

echo
if [[ -n "$SKIPPED" ]]; then
  fail "tls attack suites INCOMPLETE — NOT TESTED:$SKIPPED"
  info "  this run proves nothing about those suites. Do not read it as a pass."
  exit $RESULT
fi
if (( RESULT == 0 )); then
  pass "tls attack suites: every target measured, nothing went backwards"
else
  fail "tls attack suites regressed or could not measure — see above"
fi
exit $RESULT
