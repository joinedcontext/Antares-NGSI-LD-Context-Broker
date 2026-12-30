#!/usr/bin/env bash
# ONE ETSI pipeline — identical locally and in CI (the ScorpioBroker
# dev/etsi-serial.sh pattern: the workflow is a thin wrapper around THIS).
#
# Stack: compose-files/docker-compose-etsi.yml — 5 brokers + 5 databases.
# Serial suites run against broker1, the IOP suite against all five.
#
# Env knobs (defaults = local dev loop; CI overrides them):
#   STORE=memory|file|postgres|timescale  mode under test         (default memory)
#   STOP_ON_ERROR=1                  halt at the FIRST failing TP  (CI sets 0)
#   SKIP_BUILD=1                     reuse antares-local:latest    (default: build)
#   KEEP_UP=1                        leave the stack running after the run
#   MEM_LIMIT_MB=350                 per-broker peak-RSS gate (Scorpio's limit)
#   CALLBACK_HOST=localhost          host the brokers POST notifications to
#   MQTT=1                           include the 058_* MQTT TPs; 0 skips
#                                    them on boxes where docker can't run
#   SUITES=                          comma list filtering which suites run
#                                    (substring match on the serial suite
#                                    names, "IOP" selects the IOP step).
#                                    Default: everything. Example:
#                                    STORE=file SUITES=Consumption …
#   RESULTS_DIR=results/$STORE       where this invocation writes its results
#                                    (dev/etsi-local.sh gives each serial
#                                    matrix cell its own dir)
#   SAMPLE_INTERVAL=1                seconds between CPU/RSS samples
#   TESTSUITE=ours                   which copy of the ETSI suite runs:
#                                    ours (./ngsi-ld-test-suite, the gate),
#                                    etsi (the official suite, cloned fresh
#                                    from forge.etsi.org for this run into a
#                                    temp dir, deleted at the end; gated by
#                                    its baseline, dev/etsi-baseline.py) or
#                                    both (ours, then etsi, same stack)
#   ETSI_REF=develop                 branch, tag or commit of the official suite
#   ETSI_RESULTS_DIR=$RESULTS_DIR-etsi  where the official copy's results go
#   ETSI_BASELINE=conformance/etsi-baseline/$STORE.txt  its known failures
#                                    (ETSI_BASELINE_CELL names another cell's)
#   ETSI_STOP_ON_ERROR=0             the official copy runs through by default:
#                                    its baseline is judged on a whole run
#   HA=1                             layer the HA overlay: haproxy owns 9090,
#                                    two broker1 replicas behind it — the
#                                    suite talks to the LB and cannot tell
#   ROLL_DURING_RUN=1                (needs HA=1 or ROLES_SPLIT=1) roll
#                                    the replicas in a loop for the whole run
#                                    via dev/rolling-update.sh. The suite has
#                                    no retries and asserts exact single
#                                    responses, so ANY failure is a real
#                                    drain bug, not flake. postgres/timescale
#                                    only (shared state makes replicas one
#                                    broker; file cannot roll — exclusive lock)
#   ROLES_SPLIT=1                    layer the TRUE
#                                    role-split overlay instead of the HA
#                                    pair: 5 roles x 2 replicas = 10 broker
#                                    containers behind the LB, bus=nats, one
#                                    shared PG. postgres/timescale only.
#                                    Results default to results/roles-$STORE.
#                                    Combine with ROLL_DURING_RUN=1 for the
#                                    rolling-fleet cell (pg-nats/ts-nats).
#
# Locally run ONE cell at a time:   STORE=postgres SUITES=Consumption dev/etsi-pipeline.sh
# (dev/etsi-local.sh loops the full store × suite matrix serially; CI builds
# the image ONCE and runs the same 32 cells in parallel with SKIP_BUILD=1.)
#
# Output per mode, under results/$STORE/ (all uploaded as CI artifacts):
#   <suite>/output.xml + log.html   Robot's own results and drill-down
#   resource-samples.csv            EVERY 1 Hz CPU/RSS sample, each labelled
#                                   with the suite AND the TP that was running
#   resource-by-test.csv            per test × broker rollup: avg/peak CPU+RSS
#   failures.csv                    every failing TP with its full message
#   run-summary.md                  the human view incl. the top-10 spike
#                                   tables (which test caused the peak)
#   gate-status.txt                 PASS/FAIL — suites green AND RSS ≤ limit
#   WASM=1                           Node tier: the suite runs against the
#                                    BROWSER artifact — five node shims
#                                    (www/node-shim.mjs, the same .wasm a page
#                                    loads) on 9090..9094 instead of the
#                                    docker brokers. STORE=memory|file only
#                                    (file = persistentWithHandle over
#                                    node:fs — the same redb shadow OPFS
#                                    backs in a browser), MQTT=0 (no MQTT
#                                    sink in a browser build), refuses
#                                    HA/ROLL (nothing to roll).
#   WASM_DOCKER=1                    (needs WASM=1) the five shims run as
#                                    host-networked containers from
#                                    Dockerfile.wasm — SAME www/pkg bytes,
#                                    node:22 image — instead of bare node
#                                    processes (the wasm-file matrix cell).
#   BROWSER=1                        (needs WASM=1) browser tier: ONE
#                                    headless-Chromium page hosts the module
#                                    (www/test/etsi-proxy.mjs forwards suite
#                                    HTTP into it) instead of the node shims.
#                                    Run with the browser-green set:
#                                    SUITES=CommonBehaviours,Provision,Consumption,jsonldContext
#                                    (Subscription/ContextSource/DO/IOP stay
#                                    Node-tier-only).
# -e stays off: a failing suite is a result to report, not an abort.
set -uo pipefail
cd "$(dirname "$0")/.."

STORE="${STORE:-memory}"
if [ "${WASM:-0}" = 1 ]; then
  [ "${HA:-0}" = 1 ] || [ "${ROLL_DURING_RUN:-0}" = 1 ] || [ "${ROLES_SPLIT:-0}" = 1 ] && { echo "WASM=1 has no HA/roll story"; exit 2; }
  case "$STORE" in
    memory | file) ;; # file = persistentWithHandle over node:fs in the shim
    *) echo "WASM=1 supports STORE=memory|file (the artifact's only backends)"; exit 2 ;;
  esac
  export MQTT=0
elif [ "${BROWSER:-0}" = 1 ]; then
  echo "BROWSER=1 needs WASM=1 (it is the browser tier of the wasm artifact)"; exit 2
fi
case "$STORE" in
  memory)    DB_IMAGE="" ; PROFILE=() ;;
  file)      DB_IMAGE="" ; PROFILE=() ;;   # brokers only; redb lives on the per-broker volume
  postgres)  DB_IMAGE="ghcr.io/baosystems/postgis:17-3.5" ; PROFILE=(--profile db) ;;  # multi-arch (postgis/postgis has no arm64)
  timescale) DB_IMAGE="timescale/timescaledb-ha:pg17" ; PROFILE=(--profile db) ;;
  *) echo "unknown STORE=$STORE (memory|file|postgres|timescale)"; exit 2 ;;
esac

# Honesty banner: which modes have a store backend. A green column for a
# mode whose backend does not exist validates infrastructure, not storage.
BACKED="memory file postgres timescale"
case "$STORE" in file) SECTION="B" ;; postgres) SECTION="C" ;; timescale) SECTION="D" ;; *) SECTION="?" ;; esac
case " $BACKED " in *" $STORE "*) BACKED_NOTE="" ;;
  *) BACKED_NOTE="store backend for \`$STORE\` is NOT implemented yet — this run validates the stack, not the storage" ;;
esac
export BACKED_NOTE
export STORE DB_IMAGE
COMPOSE=(docker compose -f compose-files/docker-compose-etsi.yml)
# The HA overlay moves antares1 behind an LB on 9090; with
# ROLL_DURING_RUN the replicas roll continuously under the running suite.
if [ "${ROLES_SPLIT:-0}" = 1 ]; then
  [ "${HA:-0}" = 1 ] && { echo "ROLES_SPLIT=1 and HA=1 are exclusive (both own the LB on 9090)"; exit 2; }
  case "$STORE" in
    postgres|timescale) ;;
    *) echo "ROLES_SPLIT=1 needs STORE=postgres|timescale (the roles overlay is ANTARES_BUS=nats)"; exit 2 ;;
  esac
  COMPOSE+=(-f compose-files/docker-compose-roles.yml)
elif [ "${HA:-0}" = 1 ]; then
  COMPOSE+=(-f compose-files/docker-compose-ha.yml)
  # Replicas of one broker talk over NATS (shared matcher durable,
  # claimed interval firings). memory mode keeps bus=local — it exercises
  # only the LB/drain mechanics, and ANTARES_BUS=nats refuses per-process
  # state by design.
  case "$STORE" in
    postgres|timescale) export HA_BUS=nats ;;
    *) export HA_BUS=local ;;
  esac
  if [ "${ROLL_DURING_RUN:-0}" = 1 ]; then
    case "$STORE" in
      postgres|timescale) ;;
      *) echo "ROLL_DURING_RUN needs shared state: STORE=postgres|timescale (file: exclusive redb lock; memory: replicas diverge)"; exit 2 ;;
    esac
  fi
elif [ "${ROLL_DURING_RUN:-0}" = 1 ]; then
  echo "ROLL_DURING_RUN=1 requires HA=1 or ROLES_SPLIT=1 (nothing to roll without the LB)"; exit 2
fi
COMPOSE+=("${PROFILE[@]}")
if [ "${ROLES_SPLIT:-0}" = 1 ]; then
  RESULTS="${RESULTS_DIR:-results/roles-$STORE}"
else
  RESULTS="${RESULTS_DIR:-results/$STORE}"
fi
MEM_LIMIT_MB="${MEM_LIMIT_MB:-350}"
TESTSUITE="${TESTSUITE:-ours}"
case "$TESTSUITE" in
  ours) RUN_OURS=1 RUN_ETSI=0 ;;
  etsi) RUN_OURS=0 RUN_ETSI=1 ;;
  both) RUN_OURS=1 RUN_ETSI=1 ;;
  *) echo "unknown TESTSUITE=$TESTSUITE (ours|etsi|both)"; exit 2 ;;
esac
# Our copy's 206 cases read a 20-instance history against a ceiling of 9.
# The official copy pages by firstN/lastN (TS 104 176 6.4.7.3) and expects
# whole histories, so it runs on the broker's default. Under `both` the one
# stack keeps ours, and 7 official TPs that read more than 9 instances fail.
[ "$RUN_OURS" = 1 ] && ceiling=9 || ceiling=1000
export ANTARES_TEMPORAL_INSTANCE_LIMIT="${ANTARES_TEMPORAL_INSTANCE_LIMIT:-$ceiling}"
ETSI_RESULTS="${ETSI_RESULTS_DIR:-$RESULTS-etsi}"
# the official copy alone: the run's own files (samples, shim and roll
# logs) go to its results dir
[ "$RUN_OURS" = 1 ] || RESULTS="$ETSI_RESULTS"
mkdir -p "$RESULTS"

# The exit traps delete the fetched suite and the stack. A background shell
# killed before it has become its command runs the traps it was forked with, so
# they act in this shell only.
main_shell() {
  [ "$BASHPID" = "$$" ] || { echo "exit trap in forked shell $BASHPID, skipped" >&2; return 1; }
}

# 0. The official suite, fetched for this run only (dev/etsi-upstream.sh):
# a temp clone plus its own venv, removed on exit. Forge unreachable skips
# that copy — reported, never gated; ours still runs and gates.
ETSI_OK=0
if [ "$RUN_ETSI" = 1 ]; then
  ETSI_TMP=$(mktemp -d)
  trap 'main_shell && rm -rf "$ETSI_TMP"' EXIT
  mkdir -p "$ETSI_RESULTS"
  ETSI_BASELINE="${ETSI_BASELINE:-conformance/etsi-baseline/${ETSI_BASELINE_CELL:-$STORE}.txt}"
  rm -f "$ETSI_RESULTS"/upstream-changed.*
  if dev/etsi-upstream.sh fetch "$ETSI_TMP" >/dev/null; then
    ETSI_SUITE="$ETSI_TMP/ngsi-ld-test-suite"
    ETSI_VENV="$ETSI_TMP/venv"
    # what changed upstream since the baseline was made: TPs in those files
    # that fail are reported for review, not gated
    base=$(sed -n 's/^commit: *//p' "$ETSI_BASELINE" 2>/dev/null | head -1)
    if [ -n "$base" ]; then
      dev/etsi-upstream.sh changed "$ETSI_SUITE" "$base" > "$ETSI_RESULTS/upstream-changed.txt" \
        || { echo "$base" > "$ETSI_RESULTS/upstream-changed.unreachable"; rm -f "$ETSI_RESULTS/upstream-changed.txt"; }
    fi
    if dev/etsi-upstream.sh venv "$ETSI_SUITE" "$ETSI_VENV"; then
      ETSI_OK=1
    else
      sed -i 's/^status=.*/status=error: venv for the official suite failed/' "$ETSI_TMP/etsi-upstream.txt"
    fi
  fi
  cp "$ETSI_TMP/etsi-upstream.txt" "$ETSI_RESULTS/"
  echo "ETSI upstream: $(tr '\n' ' ' < "$ETSI_RESULTS/etsi-upstream.txt")"
  if [ "$ETSI_OK" = 0 ] && [ "$RUN_OURS" = 0 ]; then
    # nothing to run against a stack: record the outcome and stop here
    python3 dev/etsi-baseline.py check "$ETSI_RESULTS" --baseline "$ETSI_BASELINE"
    exit $?
  fi
fi

# 1. The artifact under test: the docker image — or, WASM=1, the browser
# build (the exact bytes a page loads, served through the Node shim).
if [ "${WASM:-0}" = 1 ]; then
  # A failed build MUST abort — the script runs under set -uo (no -e), and
  # falling through here once ran the whole suite against a stale artifact.
  if [ "${SKIP_BUILD:-}" != 1 ]; then
    ./dev/wasm-build.sh || { echo "wasm build failed — aborting"; exit 1; }
  fi
  [ -f www/pkg/antares_wasm_bg.wasm ] || { echo "www/pkg missing — run dev/wasm-build.sh"; exit 1; }
else
  if [ "${SKIP_BUILD:-}" != 1 ]; then
    docker build -t antares-local:latest . || { echo "image build failed — aborting"; exit 1; }
  fi
fi

# 2. The mosquitto network. The compose file references it as external, so it
# must exist for EVERY run (MQTT or not): the suite's MqttUtils launches its
# mosquitto container onto it by name, and the db containers deliberately live
# on their own bridge so mosquitto stays this network's only occupant and
# always lands on .2 (the brokers' extra_hosts mapping counts on that).
[ "${WASM:-0}" = 1 ] || docker network inspect compose-files_default >/dev/null 2>&1 \
  || docker network create --subnet 172.29.9.0/24 compose-files_default

# MQTT prerequisites. The suite launches its OWN mosquitto per 058 test
# (MqttUtils.resource: `docker run --network compose-files_default
# --name ngsi-ld-test-suite-mosquitto-container scorpio-test-mosquitto`).
# Provide the image (built from the suite's own confs — the single source) and
# name resolution for the runner.
# The official copy runs its own unmodified MqttUtils (a published port on
# 127.0.0.1, which the host-networked brokers reach): nothing to prepare.
if [ "${MQTT:-1}" = 1 ] && [ "$RUN_OURS" = 1 ]; then
  docker build -t scorpio-test-mosquitto:latest \
    -f compose-files/mosquitto/Dockerfile \
    ngsi-ld-test-suite/resources/mqttUtils/mosquitto
  grep -q ngsi-ld-test-suite-mosquitto-container /etc/hosts \
    || echo "172.29.9.2 ngsi-ld-test-suite-mosquitto-container" | sudo tee -a /etc/hosts >/dev/null
  # Vendored overlay: the suite's Start Mqtt Server has
  # no readiness wait after `docker run -d`, so the first connect races the
  # mosquitto start and loses on a cold daemon. Same overlay pattern as
  # variables.py — applied for the run, restored in teardown.
  cp dev/MqttUtils.resource ngsi-ld-test-suite/resources/mqttUtils/MqttUtils.resource
fi
export MQTT="${MQTT:-1}"

# Which suites this invocation runs (default: all serial + IOP).
. dev/etsi-suites.sh
[ "$RUN_OURS" = 0 ] || check_suites_complete ngsi-ld-test-suite || exit 2
RUN_IOP=1
SERIAL_SUITES="$SERIAL_ALL"
if [ -n "${SUITES:-}" ]; then
  RUN_IOP=0
  SERIAL_SUITES=""
  IFS=',' read -ra _parts <<<"$SUITES"
  for _p in "${_parts[@]}"; do
    if [ "$_p" = "IOP" ]; then RUN_IOP=1; continue; fi
    hit=""
    for _s in $SERIAL_ALL; do
      case "$_s" in *"$_p"*) SERIAL_SUITES="$SERIAL_SUITES $_s"; hit=1 ;; esac
    done
    [ -n "$hit" ] || [ "$RUN_OURS" = 0 ] || { echo "SUITES: '$_p' matches no suite (of: $SERIAL_ALL IOP)"; exit 2; }
  done
fi
# The official copy's robot dirs come from its own tree; SUITES filters them
# the same way (a part matching none of them is only a note: names differ
# between the copies).
if [ "$ETSI_OK" = 1 ]; then
  ETSI_ALL=$(dev/etsi-upstream.sh suites "$ETSI_SUITE")
  ETSI_SERIAL="$ETSI_ALL"
  if [ -n "${SUITES:-}" ]; then
    ETSI_SERIAL=""
    for _p in "${_parts[@]}"; do
      [ "$_p" = "IOP" ] && continue
      hit=""
      for _s in $ETSI_ALL; do
        case "$_s" in *"$_p"*) ETSI_SERIAL="$ETSI_SERIAL $_s"; hit=1 ;; esac
      done
      [ -n "$hit" ] || echo "SUITES: '$_p' matches no suite of the official copy"
    done
  fi
fi

# 3. The ONE stack (WASM=1: five node shims instead — same ports, same suite;
# BROWSER=1: one Chromium page behind www/test/etsi-proxy.mjs).
WASM_PIDS=()
if [ "${WASM:-0}" = 1 ]; then
  mkdir -p "$RESULTS"
  if [ "${BROWSER:-0}" = 1 ]; then
    node www/test/etsi-proxy.mjs > "$RESULTS/browser-proxy.log" 2>&1 &
    WASM_PIDS+=($!)
  elif [ "${WASM_DOCKER:-0}" = 1 ]; then
    # The SAME www/pkg bytes a page loads, wrapped in a node image
    # (Dockerfile.wasm) — host-networked so the shims keep localhost
    # reachability to the suite's mocks, exactly like the bare-node tier.
    [ "${SKIP_BUILD:-}" = 1 ] || docker build -f Dockerfile.wasm -t antares-wasm-local:latest . \
      || { echo "wasm shim image build failed — aborting"; exit 1; }
    WASM_STORE_DIR="$(mktemp -d)"
    for port in 9090 9091 9092 9093 9094; do
      # The store is a bind mount of a host directory, and a bind mount keeps
      # the host's ownership: the image's own unprivileged user cannot write
      # there and the shim exits on its first open. Running as the invoking
      # user keeps the container unprivileged and leaves the redb files owned
      # by whoever started the run.
      docker run -d --name "antares-wasm-$port" --network host \
        --user "$(id -u):$(id -g)" \
        -e ANTARES_STORE="$STORE" -e ANTARES_FILE="/data/antares-$port.redb" \
        -e ANTARES_SWEEP_SECS="${ANTARES_SWEEP_SECS:-2}" \
        -e ANTARES_HOST_ALIAS="antares$((port - 9089))" \
        -e ANTARES_TEMPORAL_INSTANCE_LIMIT="$ANTARES_TEMPORAL_INSTANCE_LIMIT" \
        -e ANTARES_PUBLIC_URL="http://localhost:$port" \
        -v "$WASM_STORE_DIR:/data" \
        antares-wasm-local:latest "$port" >/dev/null \
        || { echo "shim container :$port failed to start"; exit 1; }
    done
  else
    WASM_STORE_DIR="$(mktemp -d)"
    for port in 9090 9091 9092 9093 9094; do
      ANTARES_STORE="$STORE" ANTARES_FILE="$WASM_STORE_DIR/antares-$port.redb" \
      ANTARES_SWEEP_SECS="${ANTARES_SWEEP_SECS:-2}" \
      ANTARES_HOST_ALIAS="antares$((port - 9089))" \
      ANTARES_TEMPORAL_INSTANCE_LIMIT="$ANTARES_TEMPORAL_INSTANCE_LIMIT" \
      ANTARES_PUBLIC_URL="http://localhost:$port" \
        node www/node-shim.mjs "$port" > "$RESULTS/shim-$port.log" 2>&1 &
      WASM_PIDS+=($!)
    done
  fi
else
  "${COMPOSE[@]}" up -d --wait
fi
for port in 9090 9091 9092 9093 9094; do
  for t in $(seq 1 30); do curl -sf "localhost:$port/q/health" >/dev/null && break || sleep 1; done
  curl -sf "localhost:$port/q/health" >/dev/null || { echo "broker on :$port not healthy"; exit 1; }
done

# Roll the HA pair in a loop underneath the whole run. The suite is a
# brutally strict drain client (no retries, exact single responses) — any red
# TP here is a real drain bug. The loop's log lands in the results dir.
ROLL_PID=""
if [ "${ROLL_DURING_RUN:-0}" = 1 ]; then
  ( while :; do
      STORE="$STORE" ROLES_SPLIT="${ROLES_SPLIT:-0}" bash dev/rolling-update.sh \
        || echo "ROLL FAILED rc=$? at $(date +%T)"
      sleep 5
    done > "$RESULTS/roll-loop.log" 2>&1 ) &
  ROLL_PID=$!
  if [ "${ROLES_SPLIT:-0}" = 1 ]; then
    echo "roles: rolling the 10-pod role fleet continuously (pid $ROLL_PID)"
  else
    echo "rolling antares1/antares1b continuously (pid $ROLL_PID)"
  fi
fi

# 4. Resource monitor: CPU + RSS of every antares container, every second, for
# the whole run. PHASE_FILE carries the suite currently under test so each
# sample can be traced back to what caused it; the report step then joins the
# samples to individual TPs on their Robot timestamps.
start_sampler() { # $1 = results dir the samples belong to
  PHASE_FILE="$1/.current-phase"
  echo "startup" > "$PHASE_FILE"
  export PHASE_FILE
  python3 dev/etsi-sampler.py \
    --out "$1/resource-samples.csv" \
    --phase-file "$PHASE_FILE" \
    --interval "${SAMPLE_INTERVAL:-1}" &
  MONITOR_PID=$!
}
start_sampler "$RESULTS"

# dev/etsi-local-context.sh for the official clone
etsi_context() {
  CONTEXT_SUITE="$ETSI_SUITE" CONTEXT_PORT=8078 RESULTS="$ETSI_RESULTS" \
  CONTEXT_RAW=https://forge.etsi.org/rep/data/ngsi-ld-test-suite/-/raw/develop/resources/jsonld-contexts/ \
    dev/etsi-local-context.sh "$1"
}

teardown() {
  kill "$MONITOR_PID" 2>/dev/null || true
  [ -n "${ETSI_CONTEXT:-}" ] && { etsi_context stop || true; }
  [ -n "${ETSI_TMP:-}" ] && rm -rf "$ETSI_TMP"
  [ -n "$ROLL_PID" ] && { kill "$ROLL_PID" 2>/dev/null || true; }
  rm -f "$PHASE_FILE"
  RESULTS="$RESULTS" dev/etsi-local-context.sh stop || true
  # Leave the suite tree clean — the IOP step seds variables.py and
  # the MQTT step overlays MqttUtils.resource.
  git -C ngsi-ld-test-suite checkout -- resources/variables.py \
    resources/mqttUtils/MqttUtils.resource 2>/dev/null || true
  if [ "${WASM:-0}" = 1 ]; then
    [ "${#WASM_PIDS[@]}" -gt 0 ] && kill "${WASM_PIDS[@]}" 2>/dev/null || true
    if [ "${WASM_DOCKER:-0}" = 1 ]; then
      for port in 9090 9091 9092 9093 9094; do
        # crash forensics BEFORE rm — a mid-run shim death is invisible
        # otherwise (a shim died mid-IOP once and its logs went with the rm)
        docker logs "antares-wasm-$port" > "$RESULTS/shim-$port.log" 2>&1 || true
        docker inspect --format 'exit={{.State.ExitCode}} oom={{.State.OOMKilled}} {{.State.Error}}' \
          "antares-wasm-$port" >> "$RESULTS/shim-$port.log" 2>&1 || true
        docker rm -f "antares-wasm-$port" >/dev/null 2>&1 || true
      done
    fi
    [ -n "${WASM_STORE_DIR:-}" ] && rm -rf "$WASM_STORE_DIR"
  else
    [ "${KEEP_UP:-}" = 1 ] || "${COMPOSE[@]}" down -v >/dev/null 2>&1 || true
  fi
}
trap 'main_shell && teardown' EXIT

# 4b. The suite's @context from this checkout, not from GitHub on `dev`:
# teardown puts the rewritten files back. A caller that already
# serves it and rewrote the suite to it (external-suites, forge-free.sh)
# names it in SUITE_CONTEXT, as etsi-run.sh allows: a second rewrite would
# hand the broker one URL and the expectations another.
local_context=0
if [ "$RUN_OURS" = 1 ] && [ -z "${SUITE_CONTEXT:-}" ]; then
  SUITE_CONTEXT=$(RESULTS="$RESULTS" dev/etsi-local-context.sh start) \
    || { echo "could not serve the suite context locally"; exit 1; }
  local_context=1
fi
export SUITE_CONTEXT

# 5. Serial suites against broker1 (STOP_ON_ERROR respected by etsi-run.sh).
serial_status=0
if [ "$RUN_OURS" = 1 ] && [ -n "${SERIAL_SUITES// /}" ]; then
  TESTSUITE=ours \
  BROKER_URL=http://localhost:9090/ngsi-ld/v1 \
  CALLBACK_HOST="${CALLBACK_HOST:-localhost}" \
  RESULTS_DIR="$RESULTS" \
  SUITES="$SERIAL_SUITES" \
  STOP_ON_ERROR="${STOP_ON_ERROR:-1}" \
    ./dev/etsi-run.sh
  serial_status=$?
  if [ "$serial_status" != 0 ] && [ "${STOP_ON_ERROR:-1}" = 1 ]; then
    echo "stopped at first failing TP (STOP_ON_ERROR=1) — see $RESULTS/<suite>/log.html"
    exit "$serial_status"
  fi
fi

# 6. IOP suite against all five brokers of the same stack. Configure
# variables.py HERE — etsi-run.sh restores it on exit, so this step must
# never rely on that sed surviving.
if [ "$RUN_OURS" = 1 ] && [ "$RUN_IOP" = 1 ]; then
echo "IOP" > "$PHASE_FILE"
# The venv bootstrap lives in etsi-run.sh, which an IOP-only invocation
# (CI cell SUITES=IOP) never executes. Without this, ../.venv/bin/robot is
# absent, robot dies instantly, || true swallows it and the cell reports an
# empty "0 passed — gate FAIL".
# Same recipe as etsi-run.sh (release cooldown, rebuild on a stale HttpCtrl
# path, which poisons every mock-server keyword).
if ! dev/etsi-upstream.sh venv-ok .venv; then
  echo "venv: (re)building .venv under the release cooldown"
  dev/etsi-upstream.sh venv ngsi-ld-test-suite "$PWD/.venv" \
    && .venv/bin/python -c "import HttpCtrl" \
    || { echo "venv: bootstrap failed (HttpCtrl not importable) — aborting"; exit 1; }
fi
# A suite whose own `url` names no /ngsi-ld/v1 adds the path itself (forge's later commits), as
# etsi-run.sh does: with it the IOP TPs sent /ngsi-ld/v1/ngsi-ld/v1 and every setup got 404.
iop_api=/ngsi-ld/v1
grep -q "^url = '.*/ngsi-ld/v1/\?'" ngsi-ld-test-suite/resources/variables.py || iop_api=
( cd ngsi-ld-test-suite/resources
  sed -i "s|^url = .*|url = 'http://localhost:9090$iop_api'|" variables.py
  sed -i "s|^temporal_api_url = .*|temporal_api_url = 'http://localhost:9090$iop_api'|" variables.py
  sed -i "s|^notification_server_host = .*|notification_server_host = '${CALLBACK_HOST:-localhost}'|" variables.py
  sed -i "s|^context_source_host = .*|context_source_host = '${CALLBACK_HOST:-localhost}'|" variables.py
  sed -i "s|^context_server_host = .*|context_server_host = '${CALLBACK_HOST:-localhost}'|" variables.py
  printf "\nngsild_test_suite_context = '%s'\n" "$SUITE_CONTEXT" >> variables.py )
# Console tee'd into the results dir: when robot dies before writing
# output.xml (import error, unreachable broker), the artifact must still
# say why — a 1 KB artifact with no clue is undebuggable in CI.
( cd ngsi-ld-test-suite && ../.venv/bin/robot --outputdir "../$RESULTS/IOP" \
    --variable b1_url:http://localhost:9090$iop_api \
    --variable b2_url:http://localhost:9091$iop_api \
    --variable b3_url:http://localhost:9092$iop_api \
    --variable b4_url:http://localhost:9093$iop_api \
    --variable b5_url:http://localhost:9094$iop_api \
    IOP_TP ) 2>&1 | tee "$RESULTS/IOP-console.log" || true
fi

# 7a. No TP may have resolved the suite context outside this run.
context_status=0
[ "$local_context" = 0 ] || RESULTS="$RESULTS" dev/etsi-local-context.sh check | tee "$RESULTS/local-context-check.txt" \
  || context_status=1

# 7. Report: suite table, per-broker CPU/RSS, spike attribution, downloadable
# failure + sample CSVs, image size and the memory gate.
IMAGE_BYTES=$(docker image inspect antares-local:latest --format '{{.Size}}' 2>/dev/null || echo 0)
ours_status=0
if [ "$RUN_OURS" = 1 ]; then
# the official copy alone keeps the sampler it started with
kill "$MONITOR_PID" 2>/dev/null || true
RESULTS="$RESULTS" STORE="$STORE" MEM_LIMIT_MB="$MEM_LIMIT_MB" IMAGE_BYTES="$IMAGE_BYTES" \
  python3 dev/etsi-report.py
# the cell gate is this file (etsi-matrix.yml): a context fetched off-run fails it
[ "$context_status" = 0 ] || echo FAIL > "$RESULTS/gate-status.txt"

grep -q '^PASS$' "$RESULTS/gate-status.txt" && [ "$context_status" = 0 ] || ours_status=1
fi

# 8. The official suite, as published, on the same stack: serial dirs
# against broker1, every *_TP tree against all five. Same broker URLs and
# callback host as ours, given as robot --variable; its MQTT host stays its
# own. Its @context files are served from the clone: forge marks them
# must-revalidate after 60 s, so every slow answer of forge failed a TP
# (LdContextNotAvailable). Gate: dev/etsi-baseline.py, not 100% green.
etsi_status=0
if [ "$RUN_ETSI" = 1 ]; then
  if [ "$ETSI_OK" = 1 ]; then
    if [ "$RUN_OURS" = 1 ]; then rm -f "$PHASE_FILE"; start_sampler "$ETSI_RESULTS"; fi
    ETSI_CONTEXT=$(etsi_context start) \
      || { echo "could not serve the official suite's context locally"; exit 1; }
    export ETSI_CONTEXT
    if [ -n "${ETSI_SERIAL// /}" ]; then
      TESTSUITE=etsi ETSI_SUITE="$ETSI_SUITE" ETSI_VENV="$ETSI_VENV" \
      BROKER_URL=http://localhost:9090/ngsi-ld/v1 \
      CALLBACK_HOST="${CALLBACK_HOST:-localhost}" \
      RESULTS_DIR="$ETSI_RESULTS" \
      SUITES="$ETSI_SERIAL" \
      STOP_ON_ERROR="${ETSI_STOP_ON_ERROR:-0}" \
        ./dev/etsi-run.sh
    fi
    if [ "$RUN_IOP" = 1 ]; then
      etsi_api=/ngsi-ld/v1
      grep -q "^url = '.*/ngsi-ld/v1/\?'" "$ETSI_SUITE/resources/variables.py" || etsi_api=
      etsi_out=$(cd "$ETSI_RESULTS" && pwd)
      for tree in "$ETSI_SUITE"/*_TP; do
        [ -d "$tree" ] || continue
        name=$(basename "$tree"); name="${name%_TP}"
        echo "$name" > "$PHASE_FILE"
        echo "=== ETSI upstream: $name ==="
        ( cd "$ETSI_SUITE" && "$ETSI_VENV/bin/robot" --outputdir "$etsi_out/$name" \
            --variable "url:http://localhost:9090$etsi_api" \
            --variable "temporal_api_url:http://localhost:9090$etsi_api" \
            --variable "notification_server_host:${CALLBACK_HOST:-localhost}" \
            --variable "context_source_host:${CALLBACK_HOST:-localhost}" \
            --variable "context_server_host:${CALLBACK_HOST:-localhost}" \
            --variable "ngsild_test_suite_context:$ETSI_CONTEXT" \
            --variable "b1_url:http://localhost:9090$etsi_api" \
            --variable "b2_url:http://localhost:9091$etsi_api" \
            --variable "b3_url:http://localhost:9092$etsi_api" \
            --variable "b4_url:http://localhost:9093$etsi_api" \
            --variable "b5_url:http://localhost:9094$etsi_api" \
            "$(basename "$tree")" ) 2>&1 | tee "$etsi_out/$name-console.log" || true
      done
    fi
    kill "$MONITOR_PID" 2>/dev/null || true
    # recorded, not gated: a TP that read its context from forge is still a result
    etsi_context check | tee "$ETSI_RESULTS/local-context-check.txt" || true
    commit=$(sed -n 's/^commit=//p' "$ETSI_RESULTS/etsi-upstream.txt")
    RESULTS="$ETSI_RESULTS" STORE="$STORE" MEM_LIMIT_MB="$MEM_LIMIT_MB" IMAGE_BYTES="$IMAGE_BYTES" \
    SUITE_LABEL="ETSI suite ${ETSI_REF:-develop} @ ${commit:0:12}, $(sed -n 's/^date=//p' "$ETSI_RESULTS/etsi-upstream.txt")" \
      python3 dev/etsi-report.py >/dev/null
  fi
  python3 dev/etsi-baseline.py check "$ETSI_RESULTS" --baseline "$ETSI_BASELINE" || etsi_status=1
fi

[ "$ours_status" = 0 ] && [ "$etsi_status" = 0 ]
