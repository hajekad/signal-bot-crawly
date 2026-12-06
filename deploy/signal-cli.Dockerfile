# signal-cli's GraalVM native build: no JRE. Links only glibc and zlib.
FROM debian:bookworm-slim
ARG SIGNAL_CLI_VERSION=0.14.10
ARG SIGNAL_CLI_SHA256=db9297789c5bbc6131df505d2f37abe43efa0b54200585f5e56b478e1cd93916
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl zlib1g \
    && curl -fsSL -o /tmp/signal-cli.tgz \
       "https://github.com/AsamK/signal-cli/releases/download/v${SIGNAL_CLI_VERSION}/signal-cli-${SIGNAL_CLI_VERSION}-Linux-native.tar.gz" \
    && echo "${SIGNAL_CLI_SHA256}  /tmp/signal-cli.tgz" | sha256sum -c - \
    && tar -xzf /tmp/signal-cli.tgz -C /usr/local/bin signal-cli \
    && rm /tmp/signal-cli.tgz \
    && apt-get purge -y curl && apt-get autoremove -y && rm -rf /var/lib/apt/lists/* \
    && useradd -m -u 1000 signal
USER signal
ENTRYPOINT ["signal-cli", "--config", "/data"]
