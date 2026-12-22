FROM node:26-slim AS base
RUN apt-get update \
    && apt-get install -y --no-install-recommends python3 ca-certificates \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /work

FROM base AS codex
COPY --from=host-codex codex /usr/lib/openai-codex/bin/codex

FROM base AS fx
RUN apt-get update \
    && apt-get install -y --no-install-recommends socat \
    && rm -rf /var/lib/apt/lists/*
COPY --from=host-fx fx /usr/bin/fx

FROM base AS pi
COPY --from=host-pi . /usr/lib/pi-coding-agent
COPY --from=host-bin pi /usr/bin/pi

FROM base AS opencode
COPY --from=host-opencode opencode /usr/lib/opencode/opencode
COPY --from=host-bin opencode /usr/bin/opencode

FROM base AS pi-durable
COPY --from=host-pi-durable . /opt/pi-durable

FROM base AS eve
COPY --from=host-eve . /opt/eve
