FROM node:26-slim AS build
WORKDIR /app
COPY package.json package-lock.json ./
# better-sqlite3 ships prebuilt binaries and esbuild its binary in an optional package: no install scripts,
# no compiler
RUN nice -n 10 sh -c 'echo "BUILD-NICE stage=build nice=$(nice)"; exec npm ci --ignore-scripts --no-audit --no-fund'
COPY . .
ENV NEXT_TELEMETRY_DISABLED=1
# the pages of the web app exported as static files (out/, served by webapp-rs), agent (dist/agent.cjs), light agent
# (dist/light.cjs) and supervisor (dist/supervisor.cjs); the local relay and the fleet bundles are no image's
RUN nice -n 10 sh -c 'echo "BUILD-NICE stage=build nice=$(nice)"; TR_EXPORT=1 npx next build && node scripts/bundles.mjs agent light supervisor'
# What the agent loads at runtime besides its bundle. The standalone output traces only the web app, so these
# are copied explicitly: playwright-core whole (no dependencies), better-sqlite3 without its sources and with
# the binary of this architecture only (the image is built on the machine that runs it).
RUN mkdir -p /agent/node_modules/better-sqlite3/prebuilds \
 && cp -r node_modules/playwright-core /agent/node_modules/ \
 && cp -r node_modules/better-sqlite3/package.json node_modules/better-sqlite3/lib /agent/node_modules/better-sqlite3/ \
 && cp "node_modules/better-sqlite3/prebuilds/linux-$(node -p process.arch).node" /agent/node_modules/better-sqlite3/prebuilds/ \
 && cp dist/agent.cjs dist/agent.cjs.map dist/light.cjs dist/light.cjs.map dist/supervisor.cjs /agent/

# Native calling worker and its exact reviewed vendor artifacts. No package install scripts.
RUN cp -r node_modules/@roamhq /agent/node_modules/ \
 && cp -r node_modules/opusscript node_modules/ws node_modules/domexception node_modules/webidl-conversions /agent/node_modules/ \
 && cp scripts/calling-live-host.mjs scripts/calling-host-helpers.mjs scripts/calling-audio-bridge.mjs scripts/calling-meeting.mjs scripts/calling-meeting-call.mjs scripts/calling-trouter-url.mjs scripts/trouter-live-probe.mjs scripts/trouter-offline-probe.mjs /agent/ \
 && printf '{"private":true}' > /agent/package.json \
 && node scripts/fetch-calling.mjs

# The calling worker with the libwebrtc media backend: glibc,
# because the prebuilt libwebrtc archive does not link on musl. Pinned by digest as the harness image; its glibc is
# asserted here, and the --check of the browsers stage proves the binary loads on the runtime base. LLVM and the archive
# are fixed by sha256.
FROM rust:1-trixie@sha256:df62ac7989cb1de3fe91497ed50fdb5148534baafcb75bdabef0a5f7b965f7a2 AS calling
RUN [ "$(getconf GNU_LIBC_VERSION)" = "glibc 2.41" ] || { echo "toolchain is $(getconf GNU_LIBC_VERSION), want glibc 2.41" >&2; exit 1; }
RUN apt-get update -qq \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends pkg-config cmake make unzip xz-utils curl ca-certificates binutils libglib2.0-dev libasound2-dev libx11-dev libgl1-mesa-dev libxext-dev libdrm-dev libgbm-dev libxfixes-dev libxdamage-dev libxrandr-dev libxcomposite-dev \
 && rm -rf /var/lib/apt/lists/*
RUN curl --fail --location --silent --show-error --retry 3 -o /tmp/llvm.tar.xz.part https://github.com/llvm/llvm-project/releases/download/llvmorg-21.1.8/LLVM-21.1.8-Linux-X64.tar.xz \
 && echo "b3b7f2801d15d50736acea3c73982994d025b01c2f035b91ae3b49d1b575732b  /tmp/llvm.tar.xz.part" | sha256sum -c - \
 && mv /tmp/llvm.tar.xz.part /tmp/llvm.tar.xz \
 && mkdir -p /opt/llvm \
 && tar -xJf /tmp/llvm.tar.xz --strip-components=1 -C /opt/llvm \
 && rm /tmp/llvm.tar.xz
RUN curl --fail --location --silent --show-error --retry 3 -o /tmp/webrtc.zip.part https://github.com/livekit/rust-sdks/releases/download/webrtc-a545de4/webrtc-linux-x64-release.zip \
 && echo "2ece73b9a72a2cacd73d0c62ac3a414e202f37885c3c8f49dddb43c1443ac0bd  /tmp/webrtc.zip.part" | sha256sum -c - \
 && mv /tmp/webrtc.zip.part /tmp/webrtc.zip \
 && mkdir -p /opt/webrtc \
 && unzip -q /tmp/webrtc.zip -d /opt/webrtc \
 && rm /tmp/webrtc.zip \
 && [ -f /opt/webrtc/linux-x64-release/lib/libwebrtc.a ]
# panic=unwind only for this binary: the caught panics of the media code need it (the other four binaries keep abort).
# CARGO_BUILD_JOBS=2: the deploy build has no memory cap
ENV LK_CUSTOM_WEBRTC=/opt/webrtc/linux-x64-release CXX=/opt/llvm/bin/clang++ CC=/opt/llvm/bin/clang CMAKE_POLICY_VERSION_MINIMUM=3.5 CARGO_PROFILE_RELEASE_PANIC=unwind CARGO_BUILD_JOBS=2
# the libraries the binary may ask for directly, checked below
ENV CALLING_NEEDED_ALLOW="ld-linux-x86-64.so.2 libc.so.6 libgcc_s.so.1 libm.so.6"
WORKDIR /src
COPY webapp-rs/Cargo.toml webapp-rs/Cargo.lock ./
COPY webapp-rs/vendor ./vendor
COPY webapp-rs/src ./src
# one libopus, the copy inside libwebrtc.a: --no-default-features leaves audiopus_sys out. The cache ids keep the glibc target apart from webrs's
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,id=calling-target,target=/src/target \
    nice -n 10 sh -c 'echo "BUILD-NICE stage=calling nice=$(nice)"; exec cargo build --release --locked --no-default-features --features libwebrtc --bin teamsrelay-calling' \
 && cp target/release/teamsrelay-calling /teamsrelay-calling
RUN bash -o pipefail -c 'readelf -d /teamsrelay-calling | grep "(NEEDED)" | grep -o "\[.*\]" | tr -d "[]" | sort -u > /tmp/needed.txt \
 && printf "%s\n" $CALLING_NEEDED_ALLOW > /tmp/allow.txt \
 && cat /tmp/needed.txt \
 && { grep -vxFf /tmp/allow.txt /tmp/needed.txt > /tmp/extra.txt; rc=$?; case $rc in 1) ;; 0) echo "NEEDED outside the allowlist: $(tr "\n" " " < /tmp/extra.txt)" >&2; exit 1 ;; *) echo "grep of the NEEDED set exited with status $rc" >&2; exit 1 ;; esac; } \
 && rm /tmp/needed.txt /tmp/allow.txt /tmp/extra.txt'

# The web app, the light host, the supervisor and the browser agent in Rust (webapp-rs): static binaries. jiff carries the time zone database and reqwest the
# certificate roots, so they need no system file. Pinned by digest as calendar/server/agente-rs/Dockerfile.
FROM rust:1-alpine@sha256:8d0e82abfdf9a38071e07cabc5afba4ddbe077631a80e4e742a760c38beadc33 AS webrs
# cmake builds libopus for the default feature of the library (audiopus_sys static); its CMakeLists predates CMake 4
RUN apk add --no-cache musl-dev cmake make
ENV CMAKE_POLICY_VERSION_MINIMUM=3.5
WORKDIR /src
COPY webapp-rs/Cargo.toml webapp-rs/Cargo.lock ./
COPY webapp-rs/vendor ./vendor
COPY webapp-rs/src ./src
# the dependencies and the build stay in the BuildKit cache between deploys; the binaries leave the cache in the same step
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,id=webrs-target,target=/src/target \
    nice -n 10 sh -c 'echo "BUILD-NICE stage=webrs nice=$(nice)"; exec cargo build --release --locked --bin teamsrelay-web --bin teamsrelay-light --bin teamsrelay-agent --bin teamsrelay-supervisor' \
 && cp target/release/teamsrelay-web target/release/teamsrelay-light target/release/teamsrelay-supervisor target/release/teamsrelay-agent /

# Every Teams account: Chromium and the remote desktop of linuxserver, the agents, and the supervisor that runs
# them (s6 service svc-teamsrelay). The desktop no longer opens a browser by itself.
FROM lscr.io/linuxserver/chromium:latest@sha256:ff1b8235e20367c3b660d31892e14428687df75e2d62e274b7d8d40cf5537108 AS browsers
# wlrctl brings the window of an account to the front. abc, the user of the browsers, loses its passwordless
# sudo: a browser taken over by a web page must not reach root and, with it, data/ and vapid/.
RUN apt-get update \
 && apt-get install -y --no-install-recommends wlrctl \
 && rm -rf /var/lib/apt/lists/* \
 && gpasswd -d abc sudo
COPY --from=build /usr/local/bin/node /usr/local/bin/node
COPY --from=build /agent /app
# the light host, the supervisor, the browser agent and the calling worker run by default (LIGHT_RUST, SUPERVISOR_RUST,
# AGENT_RUST, CALLS_RUST); light.cjs, supervisor.cjs, agent.cjs and calling-live-host.mjs stay for 0
COPY --from=webrs /teamsrelay-light /teamsrelay-supervisor /teamsrelay-agent /app/
COPY --from=calling /teamsrelay-calling /app/
COPY docker/browsers/ /
# The remote desktop starts when a browser needs it (src/supervisor/desktop.ts): out of the boot bundle of s6-rc, still in
# its database
RUN cd /etc/s6-overlay/s6-rc.d/user/contents.d && rm -f svc-de svc-selkies svc-nginx svc-xorg svc-pulseaudio svc-xsettingsd svc-dbus
# fails the build if the agent cannot load its packages or its page scripts in this image
RUN chmod +x /etc/s6-overlay/s6-rc.d/svc-teamsrelay/run /usr/local/bin/desktop-microphone \
 && node /app/agent.cjs --check \
 && /app/teamsrelay-agent --check \
 && /app/teamsrelay-calling --check \
 && node /app/light.cjs --check \
 && /app/teamsrelay-light --check \
 && node /app/supervisor.cjs --check \
 && /app/teamsrelay-supervisor --check

# Web app: PWA, API, users and sessions, the pages from /ui. Root as the Node image was: data/ and app.db are root's.
# The healthcheck is `/teamsrelay-web --health` (no shell, no curl).
FROM scratch AS web
COPY --from=webrs /teamsrelay-web /teamsrelay-web
COPY --from=build /app/out /ui
ENV PORT=8090 HOSTNAME=0.0.0.0 UI_DIR=/ui
EXPOSE 8090
ENTRYPOINT ["/teamsrelay-web"]
