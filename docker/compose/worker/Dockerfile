# Образ воркера compose-установки: canterlot-worker, Node 24 и закрепление CLI выпуска.
# Самих агентских CLI в образе нет: точка входа ставит их при старте в том worker-home
# (`canterlot-worker cli ensure`), слои проверяет scripts/compose/scan-layers.py.
# Контекст собирает docker/compose/build-context.sh: bin/canterlot-worker, cli/
# (cli-manifest.json и locks/), entrypoint.sh и worker-init.sh.
FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0

ARG DEBIAN_FRONTEND=noninteractive
SHELL ["/bin/bash", "-o", "pipefail", "-c"]

# libnss-wrapper даёт запись passwd uid, которого нет в образе (CANTERLOT_UID не 1000):
# без неё ssh и os.userInfo() в Node отказывают. xz-utils нужен только распаковке Node.
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        curl \
        git \
        libnss-wrapper \
        openssh-client \
        xz-utils \
    && rm -rf /var/lib/apt/lists/*

# Node 24 — по версии и sha256 из nodejs.org/dist, как в docker/release-build.
ARG NODE_VERSION=24.22.1
ARG NODE_SHA256=6c172a9ab6718f7b801fb5a7bd486af2ee5e32758086a04b84fcce2aa77095e6
RUN curl -fsSLo /tmp/node.tar.xz "https://nodejs.org/dist/v${NODE_VERSION}/node-v${NODE_VERSION}-linux-x64.tar.xz" \
    && echo "${NODE_SHA256}  /tmp/node.tar.xz" | sha256sum -c - \
    && mkdir -p /usr/local/node \
    && tar -xJf /tmp/node.tar.xz -C /usr/local/node --strip-components=1 --no-same-owner \
    && rm /tmp/node.tar.xz \
    && for bin in node npm npx; do ln -s "/usr/local/node/bin/${bin}" "/usr/local/bin/${bin}"; done \
    && node --version

# Пользователь по умолчанию — uid 1000; compose запускает воркер от CANTERLOT_UID:GID.
# Каталог /home/canterlot — точка монтирования worker-home.
RUN groupadd --gid 1000 canterlot \
    && useradd --uid 1000 --gid 1000 --home-dir /home/canterlot --shell /bin/bash canterlot \
    && install -d -m 0755 -o 1000 -g 1000 /home/canterlot /workspace \
    && install -d -m 0755 /worker-conf /usr/share/canterlot /usr/local/lib/canterlot

COPY --chmod=0755 bin/canterlot-worker /usr/local/bin/canterlot-worker
COPY cli/ /usr/share/canterlot/
COPY --chmod=0755 entrypoint.sh worker-init.sh /usr/local/lib/canterlot/

# Каталоги `current` CLI в томе: `docker compose exec worker claude` находит их без пути.
ENV HOME=/home/canterlot \
    CANTERLOT_WORKER_CONFIG=/worker-conf/worker.toml \
    PATH=/home/canterlot/.local/share/canterlot-cli/claude/current/node_modules/.bin:/home/canterlot/.local/share/canterlot-cli/codex/current/node_modules/.bin:/home/canterlot/.local/share/canterlot-cli/opencode/current/node_modules/.bin:/home/canterlot/.local/share/canterlot-cli/pi/current/node_modules/.bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

USER 1000:1000
WORKDIR /workspace
ENTRYPOINT ["/usr/local/lib/canterlot/entrypoint.sh"]
CMD ["canterlot-worker", "run", "--config", "/worker-conf/worker.toml"]
