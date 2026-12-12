# signal-call-tunnel: RingRTC media for signal-cli's voice calls. This fork adds the pipe
# audio mode the bot reads calls through (upstream only offers PulseAudio devices).
FROM rust:1.91.1-bookworm AS tunnel
ARG TUNNEL_REPO=https://github.com/hara-seihun/signal-call-tunnel
ARG TUNNEL_COMMIT=6fe3298844dd04166f513568ab24577594999ab6
RUN apt-get update \
    && apt-get install -y --no-install-recommends git python3 cmake protobuf-compiler \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
RUN git init -q . \
    && git fetch -q --depth 1 "${TUNNEL_REPO}" "${TUNNEL_COMMIT}" \
    && git checkout -q FETCH_HEAD \
    && git submodule update --init --depth 1 third-party/ringrtc
# build.rs applies these patches and then stops, asking for a second build. Applying them
# first makes one build enough.
RUN cd third-party/ringrtc \
    && git apply ../../signal-call-tunnel/patches/ringrtc-disable-vpio.patch \
    && git apply ../../signal-call-tunnel/patches/ringrtc-custom-audio-backend.patch
# The prebuilt WebRTC download is checked against ringrtc's pinned checksums.
RUN cd signal-call-tunnel && cargo build --release --locked

# signal-cli's GraalVM native build: no JRE. Links only glibc and zlib.
FROM debian:bookworm-slim
ARG SIGNAL_CLI_VERSION=0.14.10
ARG SIGNAL_CLI_SHA256=db9297789c5bbc6131df505d2f37abe43efa0b54200585f5e56b478e1cd93916
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl zlib1g libstdc++6 \
    && curl -fsSL -o /tmp/signal-cli.tgz \
       "https://github.com/AsamK/signal-cli/releases/download/v${SIGNAL_CLI_VERSION}/signal-cli-${SIGNAL_CLI_VERSION}-Linux-native.tar.gz" \
    && echo "${SIGNAL_CLI_SHA256}  /tmp/signal-cli.tgz" | sha256sum -c - \
    && tar -xzf /tmp/signal-cli.tgz -C /usr/local/bin signal-cli \
    && rm /tmp/signal-cli.tgz \
    && apt-get purge -y curl && apt-get autoremove -y && rm -rf /var/lib/apt/lists/* \
    && useradd -m -u 1000 signal
COPY --from=tunnel /src/signal-call-tunnel/target/release/signal-call-tunnel /usr/local/bin/
# signal-cli starts one tunnel per call; in pipe mode it serves the call's audio on a unix
# socket in this directory, which the bot's container mounts at the same path.
ENV SIGNAL_CALL_TUNNEL_BIN=/usr/local/bin/signal-call-tunnel \
    SIGNAL_CALL_TUNNEL_AUDIO_MODE=pipe \
    SIGNAL_CALL_TUNNEL_SOCKET_DIR=/run/signal-calls
USER signal
ENTRYPOINT ["signal-cli", "--config", "/data"]
