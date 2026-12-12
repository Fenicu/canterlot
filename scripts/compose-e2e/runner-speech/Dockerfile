# espeak-ng для машин без системного движка: тот же голос, что у пакета Debian, без сети
# при синтезе. База закреплена по digest — тому же debian:trixie-slim, что у образов
# compose; обновлять вместе с ними. Собирает runner-speech/build.sh по просьбе оператора,
# не выпуск и не гейт.
ARG DEBIAN_BASE
FROM ${DEBIAN_BASE}

ARG DEBIAN_FRONTEND=noninteractive
RUN apt-get update \
    && apt-get install -y --no-install-recommends espeak-ng \
    && rm -rf /var/lib/apt/lists/*

ENTRYPOINT ["espeak-ng"]
