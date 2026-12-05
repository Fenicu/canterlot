# Образ службы диктовки compose-сборки: canterlot-speech, ONNX Runtime без CUDA и
# Silero VAD. Модели внутри нет: пакет лежит в томе speech-models, его кладёт туда
# образ canterlot-speech-model (scripts/speech/publish-model-image.sh).
#
# Контекст сборки: bin/canterlot-speech (из dist выпуска), speech/entrypoint.sh и
# speech/speech-models.json. Всё остальное скачивается здесь и сверяется по sha256.
# База закреплена по digest (regctl image digest debian:trixie-slim).

FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0 AS fetch
SHELL ["/bin/bash", "-o", "pipefail", "-c"]
# hadolint ignore=DL3008
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl unzip \
    && rm -rf /var/lib/apt/lists/*

# Официальный CPU-only ONNX Runtime 1.23.2 берётся из колеса PyPI: релизные архивы
# GitHub из сети сборки отдают 404. Библиотека не зависит от версии Python колеса.
ARG ORT_WHEEL_URL=https://files.pythonhosted.org/packages/ef/88/9cc25d2bafe6bc0d4d3c1db3ade98196d5b355c0b273e6a5dc09c5d5d0d5/onnxruntime-1.23.2-cp312-cp312-manylinux_2_27_x86_64.manylinux_2_28_x86_64.whl
ARG ORT_WHEEL_SHA256=0f9b4ae77f8e3c9bee50c27bc1beede83f786fe1d52e99ac85aa8d65a01e9b77
# Silero VAD v6.2 (F32) и его лицензия с пометкой о конвертации, по ревизии репозитория.
ARG VAD_REPO=https://huggingface.co/handy-computer/silero-vad-v6.2-gguf/resolve/a9b2d61c20ae4ddf3644edb34969e8185a485448
ARG VAD_SHA256=0d871a800c420fdd5d1b17a3aea4296d1c39608f0ff4a9295eb76457eb1c88e6
ARG VAD_LICENSE_SHA256=2e63e9a38b6e8fc0c7bc37ce174caca1862870856c6daf5697cfb785e925520b
ARG VAD_NOTICE_SHA256=f1ea43096a23b40d4b14fcf131586710035444e69e35051c5d83c60725b50555

WORKDIR /fetch
RUN curl -fsSL --retry 3 -o ort.whl "$ORT_WHEEL_URL" \
    && curl -fsSL --retry 3 -o silero-vad-v6.2.gguf "$VAD_REPO/silero-vad-v6.2-F32.gguf" \
    && curl -fsSL --retry 3 -o silero-vad.LICENSE "$VAD_REPO/LICENSE" \
    && curl -fsSL --retry 3 -o silero-vad.NOTICE "$VAD_REPO/NOTICE" \
    && printf '%s  %s\n' \
        "$ORT_WHEEL_SHA256" ort.whl \
        "$VAD_SHA256" silero-vad-v6.2.gguf \
        "$VAD_LICENSE_SHA256" silero-vad.LICENSE \
        "$VAD_NOTICE_SHA256" silero-vad.NOTICE \
        | sha256sum -c - \
    && unzip -q ort.whl onnxruntime/capi/libonnxruntime.so.1.23.2 \
        onnxruntime/LICENSE onnxruntime/ThirdPartyNotices.txt

FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0
# jq читает speech-models.json в точке входа.
# Группа 980 — группа хаба: через неё он подключается к сокету службы.
# hadolint ignore=DL3008
RUN apt-get update \
    && apt-get install -y --no-install-recommends jq \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 980 canterlot \
    && groupadd --system --gid 981 canterlot-speech \
    && useradd --system --uid 981 --gid 981 --groups 980 --no-create-home \
        --home-dir /nonexistent --shell /usr/sbin/nologin canterlot-speech

# Каталоги заводятся до COPY: права из --chmod не должны достаться самим каталогам.
# Пустой именованный том берёт владельца и права каталога из образа. setgid на
# каталоге сокета отдаёт сокет группе хаба; модели служба только читает.
RUN install -d -m 0755 /usr/lib/canterlot-speech /usr/share/canterlot \
        /usr/share/doc/onnxruntime /usr/share/doc/silero-vad \
        /var/lib/canterlot-speech /var/lib/canterlot-speech/models \
    && install -d -o canterlot-speech -g canterlot -m 2750 /run/canterlot-speech \
    && install -d -o canterlot-speech -g canterlot-speech -m 0700 /run/canterlot-speech-config \
    && install -d -o canterlot-speech -g canterlot-speech -m 0750 /var/cache/canterlot-speech

COPY --from=fetch --chmod=644 /fetch/onnxruntime/capi/libonnxruntime.so.1.23.2 \
    /usr/lib/canterlot-speech/libonnxruntime.so.1.23.2
COPY --from=fetch --chmod=644 /fetch/silero-vad-v6.2.gguf /usr/share/canterlot/silero-vad-v6.2.gguf
COPY --from=fetch --chmod=644 /fetch/onnxruntime/LICENSE /fetch/onnxruntime/ThirdPartyNotices.txt \
    /usr/share/doc/onnxruntime/
COPY --from=fetch --chmod=644 /fetch/silero-vad.LICENSE /fetch/silero-vad.NOTICE \
    /usr/share/doc/silero-vad/
COPY --chmod=755 bin/canterlot-speech /usr/local/bin/canterlot-speech
COPY --chmod=755 speech/entrypoint.sh /usr/share/canterlot/entrypoint.sh
COPY --chmod=644 speech/speech-models.json /usr/share/canterlot/speech-models.json

USER 981:981
ENTRYPOINT ["/usr/share/canterlot/entrypoint.sh"]
