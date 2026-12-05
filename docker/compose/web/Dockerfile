# Образ web compose-установки: Caddy и PWA выпуска. Три Caddyfile печатает при сборке
# `canterlot aio-caddyfile` из CSP выпуска (один источник с установщиком); утилита
# собрана под glibc, поэтому печать идёт в отдельной стадии Debian, а в образ попадают
# только готовые файлы. Контекст собирает docker/compose/build-context.sh: bin/canterlot,
# csp.txt (canterlot-csp-X.Y.Z.txt выпуска), pwa/ и entrypoint.sh.
FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0 AS caddyfiles

COPY --chmod=0755 bin/canterlot /usr/local/bin/canterlot
COPY csp.txt /tmp/csp.txt
RUN mkdir /out \
    && for mode in off acme internal; do \
        canterlot aio-caddyfile --mode "$mode" --csp-file /tmp/csp.txt >"/out/Caddyfile.$mode"; \
    done

FROM caddy:2.11-alpine@sha256:003a97808e781aa9f7e75cc2f43d34d461099031faf5e20faefb9f61126836f0

COPY --from=caddyfiles /out/ /etc/caddy/
COPY pwa/ /srv/canterlot-web/build/
COPY --chmod=0755 entrypoint.sh /usr/local/bin/canterlot-web-entrypoint
# Каталог тома proxy-secret: секрет пишет `bootstrap secrets`.
RUN install -d -m 0755 /run/secrets /run/secrets/proxy \
    && chmod -R a+rX /srv/canterlot-web

ENTRYPOINT ["/usr/local/bin/canterlot-web-entrypoint"]
