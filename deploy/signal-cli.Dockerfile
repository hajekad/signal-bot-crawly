# signal-cli and its call tunnel, both built from the forks in vendor/ (git submodules; clone
# with --recursive). Needs network (Gradle, the prebuilt WebRTC) and ~8 GB RAM (native image).
#
# signal-call-tunnel: RingRTC media for signal-cli's calls, with pipe audio, video and group
# calls over unix sockets the bot connects to.
FROM rust:1.91.1-trixie AS tunnel
RUN apt-get update \
    && apt-get install -y --no-install-recommends git python3 cmake protobuf-compiler clang \
       libclang-dev pkg-config libpulse-dev \
    && rm -rf /var/lib/apt/lists/*
COPY vendor/signal-call-tunnel /src
WORKDIR /src
# build.rs applies these patches and then stops, asking for a second build. Applying them
# first makes one build enough (git apply works without the submodule's .git).
RUN test -f third-party/ringrtc/src/rust/Cargo.toml \
       || { echo "vendor/signal-call-tunnel/third-party/ringrtc is empty: git submodule update --init --recursive" >&2; exit 1; } \
    && cd third-party/ringrtc \
    && git apply ../../signal-call-tunnel/patches/ringrtc-disable-vpio.patch \
    && git apply ../../signal-call-tunnel/patches/ringrtc-custom-audio-backend.patch \
    && git apply ../../signal-call-tunnel/patches/ringrtc-default-video-codec.patch
# The prebuilt WebRTC download is checked against ringrtc's pinned checksums.
RUN cd signal-call-tunnel && cargo build --release --locked

# signal-cli's GraalVM native build (no JRE): group calls, and received attachments stored
# encrypted with a key that only lives in its memory.
FROM container-registry.oracle.com/graalvm/native-image:25 AS signal-cli
COPY vendor/signal-cli /src
WORKDIR /src
RUN ./gradlew nativeCompile --no-daemon -q -Porg.gradle.java.installations.auto-download=false \
    && strip --strip-all build/native/nativeCompile/signal-cli || true

FROM debian:trixie-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates zlib1g libstdc++6 libpulse0 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -m -u 1000 signal
COPY --from=signal-cli /src/build/native/nativeCompile/signal-cli /usr/local/bin/
COPY --from=tunnel /src/signal-call-tunnel/target/release/signal-call-tunnel /usr/local/bin/
# signal-cli starts one tunnel per call; in pipe mode it serves the call's audio (and video,
# next to it) on a unix socket in this directory, which the bot's container mounts.
ENV SIGNAL_CALL_TUNNEL_BIN=/usr/local/bin/signal-call-tunnel \
    SIGNAL_CALL_TUNNEL_AUDIO_MODE=pipe \
    SIGNAL_CALL_TUNNEL_SOCKET_DIR=/run/signal-calls \
    SIGNAL_CALL_TUNNEL_HIDE_IP=1 \
    RUST_LOG=warn
USER signal
ENTRYPOINT ["signal-cli", "--config", "/data"]
