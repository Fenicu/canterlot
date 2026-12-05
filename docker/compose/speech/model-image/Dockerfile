# Образ с пакетом модели диктовки: одни файлы в /model/ и скрипт, который кладёт их в
# том speech-models. busybox нужен, чтобы было чем копировать (в FROM scratch нет ни
# одной команды). Собирает scripts/speech/publish-model-image.sh, он же готовит контекст:
# model/, copy-model.sh и GIGAAM-LICENSE (лицензия весов, MIT). База закреплена по digest
# (regctl image digest busybox:stable-musl).
FROM busybox:stable-musl@sha256:3c6ae8008e2c2eedd141725c30b20d9c36b026eb796688f88205845ef17aa213

ARG MODEL_ID
ENV CANTERLOT_SPEECH_MODEL_BAKED=$MODEL_ID

COPY model/ /model/
# Вне /model/: пакет, его манифест и копирование в том лицензия не меняет.
COPY GIGAAM-LICENSE /licenses/GigaAM-LICENSE
COPY --chmod=755 copy-model.sh /usr/local/bin/copy-model.sh

CMD ["/usr/local/bin/copy-model.sh"]
