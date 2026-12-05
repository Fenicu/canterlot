# Образ хаба compose-установки. Один образ на три роли: `secrets` и `init` (от root,
# `canterlot-hub bootstrap`) и `hub` (uid 980, `serve`). uid и пути те же, что у
# установщика. Контекст собирает docker/compose/build-context.sh: только bin/canterlot-hub
# из dist выпуска.
FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0

ARG DEBIAN_FRONTEND=noninteractive
SHELL ["/bin/bash", "-o", "pipefail", "-c"]

# postgresql-client-18 — pg_dump и pg_restore для проверенного дампа перед миграцией; в
# trixie только 17, поэтому PGDG. Ключ PGDG закреплён по sha256.
ARG PGDG_KEY_SHA256=0144068502a1eddd2a0280ede10ef607d1ec592ce819940991203941564e8e76
ADD --checksum=sha256:${PGDG_KEY_SHA256} https://www.postgresql.org/media/keys/ACCC4CF8.asc /usr/share/postgresql-common/pgdg/apt.postgresql.org.asc
RUN chmod 0644 /usr/share/postgresql-common/pgdg/apt.postgresql.org.asc \
    && printf 'deb [signed-by=/usr/share/postgresql-common/pgdg/apt.postgresql.org.asc] http://apt.postgresql.org/pub/repos/apt trixie-pgdg main\n' \
        >/etc/apt/sources.list.d/pgdg.list \
    && apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates postgresql-client-18 \
    && rm -rf /var/lib/apt/lists/* \
    && pg_dump --version | grep -q ' 18\.'

# Каталоги томов создаются в образе: пустой именованный том получает их владельца и
# права. speech-run принадлежит службе речи (uid 981) с группой хаба: сокет 0660 в нём
# доступен хабу, какой бы из двух контейнеров ни смонтировал том первым.
RUN groupadd --system --gid 980 canterlot \
    && useradd --system --uid 980 --gid 980 --home-dir /var/lib/canterlot/hub --no-create-home \
        --shell /usr/sbin/nologin canterlot \
    && install -d -m 0755 /etc/canterlot /var/lib/canterlot /var/lib/canterlot/hub \
        /var/lib/canterlot/backups /run/secrets /run/secrets/pg /run/secrets/proxy /worker-conf \
    && install -d -m 2750 -o 981 -g 980 /run/canterlot-speech

COPY --chmod=0755 bin/canterlot-hub /usr/local/bin/canterlot-hub

USER 980:980
WORKDIR /var/lib/canterlot/hub
CMD ["canterlot-hub", "serve", "--config", "/etc/canterlot/hub/hub.toml"]
