#!/bin/bash
# Checks to run before a push to main, which deploys: the repository has no CI. The steps are those the CI of each
# module ran before the merge.
#   scripts/check.sh <calendar|teams-relay|mcp|all>... [--docker]
# --docker adds compose files, Caddy and the images (Docker needed); for calendar also the agent and gateway images
# end to end (calendar/scripts/integrazione.sh). Runs in Git Bash on Windows too.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)

usage() { echo "usage: $0 <calendar|teams-relay|mcp|all>... [--docker]" >&2; exit 2; }
docker=0
mods=()
for a in "$@"; do
  case $a in
    --docker) docker=1 ;;
    all) mods+=(calendar teams-relay mcp) ;;
    calendar|teams-relay|mcp) mods+=("$a") ;;
    *) usage ;;
  esac
done
[ ${#mods[@]} -gt 0 ] || usage

step() { printf '\n== %s\n' "$*"; }
# Git Bash: paths inside docker arguments belong to the container and must not become Windows paths
docker() { MSYS_NO_PATHCONV=1 command docker "$@"; }
# no install scripts: better-sqlite3 would run node-gyp, and Windows has no compiler (the package ships its binaries)
install() { npm ci --ignore-scripts --no-audit --no-fund; }

check_calendar() {
  cd "$root/calendar"
  step "calendar: Python and shell syntax"
  python3 -m py_compile server/strumenti/*.py
  for f in server/strumenti/*.sh; do bash -n "$f"; done
  step "calendar: gateway"
  # the Rust gateway serves the static export of the same pages (agente-rs/gateway.Dockerfile)
  (cd server/web-ts && install && npm run typecheck && npm test && npm run build && OE_ESPORTA=1 npm run build)
  step "calendar: agent"
  (cd server/agente-ts && install && npm run typecheck && npm test)
  step "calendar: agent in Rust"
  # the TS agent gets mcas-auth-forms.mjs at every deploy, the Rust one has a hand translation that records the hash it follows
  mcas=$(sha256sum "$root/teams-relay/app/scripts/mcas-auth-forms.mjs" | cut -d' ' -f1)
  grep -q "sorgente-sha256: $mcas" server/agente-rs/rete/src/mcas_auth_forms.rs \
    || { echo "teams-relay/app/scripts/mcas-auth-forms.mjs changed: port it to agente-rs/rete/src/mcas_auth_forms.rs, then update its sorgente-sha256" >&2; exit 1; }
  # the Google Chat schema is in both agents; the Rust golden vectors come from protobufjs over the TS copy
  cmp server/agente-ts/proto/googlechat.proto server/agente-rs/rete/proto/googlechat.proto
  # the HTTP goldens live in server/strumenti/golden: the whole server folder is mounted. A Windows GNU toolchain has no C compiler
  # for ring and the bundled SQLite, hence the Linux Rust image as for teams-relay
  if [ "$docker" = 1 ]; then
    # not as root: the agent's golden scenarios *-senza-permessi chmod calendar.db to 000 and expect a read error, which root never gets
    docker run --rm --user 10001:10001 -v "$(cd server && (pwd -W 2>/dev/null || pwd)):/server:ro" -w /server/agente-rs -e CARGO_HOME=/tmp/cargo -e CARGO_TARGET_DIR=/tmp/target rust:1 cargo test --locked
  elif command -v cargo >/dev/null; then
    (cd server/agente-rs && cargo test --locked)
  else
    echo "no cargo: agente-rs not tested"
  fi
  [ "$docker" = 1 ] || return 0
  step "calendar: compose"
  # no service sits behind a profile: the list is what `docker compose up` starts
  (cd server && export API_KEY=prova && docker compose config -q \
    && test "$(docker compose config --services | sort | tr '\n' ' ')" = "agent caddy-ui gateway ")
  step "calendar: images end to end"
  bash scripts/integrazione.sh
  step "calendar: EverID in front of the interface"
  bash scripts/everid.sh
}

check_teams_relay() {
  cd "$root/teams-relay/app"
  step "teams-relay: app"
  install
  npm run lint
  npm run typecheck
  npm test
  # the bundles no image carries: the local relay and the fleet
  node scripts/bundles.mjs relay cmdapi fleet fleet-agent
  node --check public/sw.js
  node dist/relay.cjs --check
  step "teams-relay: Rust web app"
  # a Windows GNU toolchain has no C compiler for ring and the bundled SQLite, hence the Linux Rust image
  if [ "$docker" = 1 ]; then
    # cmake builds libopus for the calling worker (audiopus_sys static), as in app/Dockerfile; its CMakeLists predates CMake 4
    docker run --rm -v "$(pwd -W 2>/dev/null || pwd)/webapp-rs:/webapp-rs:ro" -w /webapp-rs -e CARGO_TARGET_DIR=/tmp/target -e CMAKE_POLICY_VERSION_MINIMUM=3.5 rust:1 \
      sh -c 'apt-get update -qq && apt-get install -y -qq cmake >/dev/null && cargo test --locked'
  elif command -v cargo >/dev/null; then
    # NODE_BIN: the light host's calling worker test runs a real Node on its IPC channel
    (cd webapp-rs && NODE_BIN="$(command -v node)" cargo test --locked)
  else
    echo "no cargo: webapp-rs not tested"
  fi
  cd "$root/teams-relay/mobile"
  step "teams-relay: Android app (page tests, shared Rust)"
  install
  npm test
  # with Docker in a Linux Rust image, as on the old runner (a Windows GNU toolchain has no C compiler for ring)
  if [ "$docker" = 1 ]; then
    docker run --rm -v "$(pwd -W 2>/dev/null || pwd)/core:/core:ro" -w /core -e CARGO_TARGET_DIR=/tmp/target rust:1 cargo test
  elif command -v cargo >/dev/null; then
    cargo test --manifest-path core/Cargo.toml
  else
    echo "no cargo: core/ not tested"
  fi
  cd "$root/teams-relay"
  step "teams-relay: shell syntax"
  bash -n deploy/remote-deploy.sh
  bash -n deploy/render-env.sh
  [ "$docker" = 1 ] || return 0
  export DOMAIN=example.com
  step "teams-relay: compose files"
  docker compose config -q
  docker compose --env-file compose.local.env -f docker-compose.yml -f compose.local.yml config -q
  step "teams-relay: Caddyfile"
  # both EverID modes (caddy/everid), as remote-deploy.sh loads it before a restart
  for mode in off on; do
    EVERID_MODE=$mode docker compose run --rm --no-deps caddy caddy validate --config /etc/caddy/Caddyfile
  done
  docker compose down -v --remove-orphans 2>/dev/null
  step "teams-relay: images"
  # the two build targets of docker-compose.yml; the browsers image runs node agent.cjs --check and node
  # supervisor.cjs --check while it builds. Plain docker build: Compose on Windows fails renaming its build metadata file
  # --target browsers now also builds the calling stage (glibc, libwebrtc): it downloads LLVM and the libwebrtc archive, and the stage needs about 6.5 GB of storage
  docker build -q --target web -t teamsrelay app
  docker build -q --target browsers -t teamsrelay-browsers app
}

check_mcp() {
  cd "$root/mcp"
  step "mcp: Rust server"
  # a Windows GNU toolchain has no C compiler for ring, hence the Linux Rust image as for the calendar agent
  if [ "$docker" = 1 ]; then
    docker run --rm -v "$(pwd -W 2>/dev/null || pwd):/mcp:ro" -w /mcp -e CARGO_TARGET_DIR=/tmp/target rust:1 cargo test --locked
  elif command -v cargo >/dev/null; then
    cargo test --locked
  else
    echo "no cargo: the Rust server not tested"
  fi
  step "mcp: TypeScript reference"
  (cd ts && install && npm run typecheck && npm test)
  [ "$docker" = 1 ] || return 0
  step "mcp: image"
  docker build -q -t communication-mcp-check .
}

for m in "${mods[@]}"; do
  case $m in
    calendar) check_calendar ;;
    teams-relay) check_teams_relay ;;
    mcp) check_mcp ;;
  esac
done
step "all checks passed: ${mods[*]}"
