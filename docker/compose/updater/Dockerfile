# Образ обновления compose-установки: утилита `canterlot` (`updater serve` и `updater
# helper`) и Docker CLI с плагином compose из репозитория Docker. Больше ничего: ни
# агентских CLI, ни Node — слой проверяет scripts/compose/scan-layers.py и пропускает
# Docker CLI только в этом образе. Контекст собирает docker/compose/build-context.sh:
# только bin/canterlot из dist выпуска.
FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0

ARG DEBIAN_FRONTEND=noninteractive
SHELL ["/bin/bash", "-o", "pipefail", "-c"]

# Docker CLI и плагин compose — из репозитория Docker, как советует его документация:
# в trixie пакет docker.io старше и без плагина. Ключ закреплён по sha256, версии — по
# номеру: обновление образа только вместе с выпуском.
ARG DOCKER_GPG_SHA256=1500c1f56fa9e26b9b8f42452a553675796ade0807cdce11975eb98170b3a570
ARG DOCKER_CE_CLI_VERSION=5:29.9.3-1~debian.13~trixie
ARG DOCKER_COMPOSE_VERSION=5.8.1-1~debian.13~trixie
# Корневые сертификаты нужны раньше репозитория Docker: в slim их нет, а он по HTTPS.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
ADD --checksum=sha256:${DOCKER_GPG_SHA256} https://download.docker.com/linux/debian/gpg /usr/share/keyrings/docker.asc
RUN chmod 0644 /usr/share/keyrings/docker.asc \
    && printf 'deb [signed-by=/usr/share/keyrings/docker.asc] https://download.docker.com/linux/debian trixie stable\n' \
        >/etc/apt/sources.list.d/docker.list \
    && apt-get update \
    && apt-get install -y --no-install-recommends \
        "docker-ce-cli=${DOCKER_CE_CLI_VERSION}" \
        "docker-compose-plugin=${DOCKER_COMPOSE_VERSION}" \
    && rm -rf /var/lib/apt/lists/* \
    && docker --version \
    && docker compose version

# Каталог сокета создаётся в образе: пустой именованный том updater-run получает его
# владельца и права (root:980, 0750), поэтому сокет 0660 доступен хабу и только ему.
# /state — том записей прогона; /install — точка монтирования каталога установки.
RUN groupadd --system --gid 980 canterlot \
    && useradd --system --uid 980 --gid 980 --home-dir /var/lib/canterlot/hub --no-create-home \
        --shell /usr/sbin/nologin canterlot \
    && install -d -m 2750 -o 0 -g 980 /run/updater \
    && install -d -m 0755 /state /install

COPY --chmod=0755 bin/canterlot /usr/local/bin/canterlot

# Корень контейнера только для чтения; Docker CLI пишет настройки во временный каталог,
# который служба и helper монтируют как tmpfs.
ENV DOCKER_CONFIG=/tmp/docker-config
WORKDIR /state
CMD ["canterlot", "updater", "serve"]
