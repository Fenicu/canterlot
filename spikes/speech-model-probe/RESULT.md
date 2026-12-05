# Проба: какую модель диктовки предложить в compose-сборке на CPU

Хост без CUDA: Intel Xeon E5-2697 v4, 36 vCPU. Пакет `gigaam-ml2-s320`
из `/tmp/speech-model-probe` (manifest `f1f75be0…`), int8 собран
`scripts/speech/quantize-gigaam-cpu.py` (manifest `c9cfc39f…`, модель
`gigaam-ml2-e2e-s320-int8-cpu`). GigaAM-v4 — ревизия `rnnt` с Хаба
(`ai-sage/GigaAM-v4`), Parakeet — `parakeet-tdt-0.6b-v3-Q8_0.gguf`
(sha256 сошёлся), Silero VAD — `silero-vad-v6.2-gguf` (сошёлся).
ORT — официальный CPU-only 1.23.2 (колесо PyPI: релизные tgz с GitHub
из этой сети отдают 404; сборка та же, что проверялась в пробе #448).

Таймируемое шло под lease: клипы и поток — под gate, WER — под build
(точность от нагрузки не зависит). На старте каждой секции печатались
`load1` и `nproc=36`: клипы 0.85–14.82 (повторы long-t8 попали на
load1 до 21 — медианы это сглаживают, но числа при верхней границе
на 5–10 % хуже пустой машины), v4/v4rss под gate 1.1–4.7, WER под
build 8.6–19.69.

Коротко: **дефолт — ML2 int8** (живой хвост, лучшая точность, RSS ~2 ГБ);
**Parakeet — вторым не надо** (точность заметно хуже, латиница — мусор,
хвоста нет; дешёвый по памяти и быстрый в загрузке, но текст проигрывает
обеим GigaAM); **v4 — не предлагать** (русский слабее ML2, IT-диктовка
хуже всех, пакет больше, а для движка нужен отдельный порт).

## Что видит пользователь (CPU, медиана 3 повторов)

Клипы: short 5.6 с, medium 12.5 с, long 37.4 с (склейка трёх средних).
`final` — от конца звука до `final`; у длинного это последний сегмент.
Хвост: шаг потока p50/p90 и лаг слова p90.

| Что | ML2 int8, 4 потока | ML2 int8, 8 потоков | ML2 fp32, 8 потоков | v4 fp32 / int8, 8 потоков | Parakeet, 8 потоков |
| --- | --- | --- | --- | --- | --- |
| Cold load движка | 16.0 с | 16.7 с | 11.9 с | 8.8 / 6.7 с (ORT-сессии) | 0.6–0.8 с |
| final, short 5.6 с | 252 мс | ~1 мс | 415 мс | whole 1.6–2.1 с на 37 с | ~1 мс |
| final, medium 12.5 с | 1306 мс | 637 мс | 1164 мс | (шаг — ниже) | 611 мс |
| final, long 37.4 с | 445 мс | ~1 мс | 477 мс | — | ~0 мс |
| Живой хвост | да | да | нет | да (в авторском рантайме) | нет |
| Шаг 320 мс p50/p90 | 138/147 мс | 114/118 мс | — | 69/71 / 41/45 мс | — |
| Лаг слова p90 | ~400 мс | ~360 мс | — | н/д (другой рантайм) | — |
| RTF полного прохода | 0.14 | 0.10 | 0.17–0.33 | 0.115 (torch) | ~0.1–0.2 |
| Пик RSS | 2.0–2.7 ГБ | 2.0–3.1 ГБ | 3.5–3.9 ГБ | 2.4 / 1.7 ГБ | 1.1–1.2 ГБ |
| Пакет на диске | 1.5 ГБ | 1.5 ГБ | 1.5 ГБ | 1.9 ГБ (fp32; int8-шаг 240 МБ) | 706 МБ |

Примечания: ML2 fp32 RSS 3.5–3.9 ГБ — выше лимита 3.5 ГБ, в контейнер
не лезет (как в пробе #448). ML2 int8 long 3.1 ГБ — выброс повтора под
load1≈21; типично 2.0–2.1 ГБ. v4 idle RSS (после загрузки, до звука):
fp32 2.19 ГБ, int8 1.45 ГБ — замер в процессе только с ORT, без torch
(с torch +1.7 ГБ; такие числа помечены). Parakeet cold load 0.6 с плюс
одноразовое хеширование 740 МБ при старте процесса (~5 с без SHA-NI).

## Точность

WER той же нормализацией, что проба #448 (нижний регистр, ё→е,
пунктуация в пробелы, цифры — num2words; дефис внутри слова живёт).
Подмножества — те же 300 уттераций FLEURS-ru и Golos farfield
(равномерная выборка, те же индексы) и все 20 Podlodka.

| Набор | ML2 fp32 | ML2 int8 | v4 (torch CPU) | Parakeet Q8_0 |
| --- | --- | --- | --- | --- |
| FLEURS-ru (300) | 0.0310 | 0.0311 | 0.0346 | 0.0657 |
| Golos farfield (300) | 0.0531 | 0.0531 | 0.0592 | 0.0877 |
| Podlodka (20) | 0.0682 | 0.0691 | 0.0629 | 0.1040 |

int8 не теряет точность против fp32 (0.0311 vs 0.0310). v4 — чуть хуже
ML2 на русском вслух (FLEURS, Golos), чуть лучше на подкастах; декодер
авторский (max_symbols 10 против 3 в движке canterlot), e2e-голова.

### IT-диктовка (42 фразы, 87 терминов, Piper ruslan-medium, 121 с)

Метрики: WER фразы; доля терминов в usable-форме — латинское написание
либо кириллица, которую закроет словарь замен (§10 dictation.md).
Все модели слышали один и тот же синтез (голос мямлит — сравнение
относительное).

| Модель | WER | latin | usable |
| --- | --- | --- | --- |
| ML2 fp32 | 0.5448 | 0/87 (0.000) | 15/87 (0.172) |
| ML2 int8 | 0.5485 | 0/87 (0.000) | 17/87 (0.195) |
| v4 (torch CPU) | 0.5299 | 1/87 (0.011) | 13/87 (0.149) |
| Parakeet Q8_0 | 0.5784 | 1/87 (0.011) | 11/87 (0.126) |

Как это выглядит: ML2 пишет всё кириллицей («Закамить в мейм
и запушить», «Посмотри логи энджиникс», «Сешн», «Джейсон» — словарь
замен такое закрывает частично: «мейм»→main, «Джейсон»→JSON, а «Сешн
с задачи» вместо session_spawn — уже нет). Parakeet даёт 6 фраз
с латинскими кусками, но это мусор («пол EQS», «WuD», «bitstatus»,
«MPM») плюс украинские протечки («Закаміть в моєм і запушить» —
англоязычная модель без языкового условия; на чистом русском
в FLEURS такого нет, но маркер показательный). v4: «Открой пол Юс»
(pull request), «А прав Джон вы дока компас» (JSON docker compose),
«Logic Engine X» вместо nginx — IT она коверкает сильнее всех.
Памятка из shared memory (Parakeet — латиница, GigaAM — кириллица)
на этом синтезе не воспроизвелась: Parakeet-латиница — это обломки
английских слов, а не термины.

## GigaAM-v4 в движке canterlot: что не сходится

Ревизия `rnnt`: рус./англ., 238M параметров, конфиг без
`language_conditioning` (`language_embedding`/`language_fusion` — None).
Токенизаторы по 1024 куска, `num_classes = 1025`, `blank_id = 1024`.
Энкодер Zapformer 4+11+4, выход **768** (у ML2 — 1024), joint/pred
hidden 320 (совпадают). Мел — те же параметры (n_fft 320, hop 160,
64 мела, htk): сверен с эталоном продукта бит в бит (макс. расхождение
1.2e-4, шум float32) — мел-путь и `mel_filterbank.f32` переиспользуются
как есть.

Сравнение авторского экспорта (`to_onnx(streaming=True)`, 320 мс)
с форматом `gigaam-ml2-s320`:

| Граф | ML2 (продукт) | v4 (авторский экспорт) | Дельта |
| --- | --- | --- | --- |
| whole | audio_signal,length,context_frames,language_vector → encoded[1,1024,T] | audio_signal,length,context_frames → (encoded_len, head_outputs[2,B,T,320]) | нет language_vector; отдаёт проекции joint.enc обеих голов, а не encoded — полный проход движка (greedy по encoded в Rust) к нему не применим |
| stream_frontend | features,length + 4 кэша → pre_encoded | те же имена; кэши [1,1,2,64],[1,16,1,64],[1,32,1,31],[1,64,2,15] (у ML2 третьи/четвёртые [1,64,1,31],[1,128,2,15]) | только формы кэшей (они и так из манифеста) |
| stream_step | features,feature_lengths,position,cache_valid,language_vector + 100 кэшей → encoded | те же имена минус language_vector; features [1,T,768]; 54 кэша ([1,32,768]/[1,768,2]) | нет language_vector; другая ширина и топология кэшей |
| e2e_decoder | x,hi,ci[1,B,320] | то же самое | нет |
| e2e_joint | enc[B,1024,T],dec → joint[…,4027] | enc[B,768,T],dec → joint[…,1025] | только ширина и число классов |
| advance | нет (greedy в Rust, max_symbols 3) | projected→tokens, весь цикл в ONNX | альтернативный путь полного прохода |
| vocab | 4026 кусков, blank 4026 | 1024 куска, blank 1024 | инвариант `blank_id == vocab_size` выполняется и там, и там |

Список правок движка, чтобы грузить v4 как есть (по файлам):

1. `crates/canterlot-speech/src/gigaam/manifest.rs` (S): поле
   `encoder_dim` (768 vs 1024) — сейчас ширина зашита в коде, а не
   в манифесте; `language_vector` и `languages` — опциональные
   (у v4 языкового условия нет).
2. `crates/canterlot-speech/src/gigaam/engine.rs` (M): `ENC_DIM`
   из манифеста вместо `const 1024`; пропуск `language_vector`
   в whole-подготовке (`language_vector()`, `LanguageVector` в
   `GigaSession`); whole-выход — либо экспорт v4 с `export_head=false`
   (тогда отдаёт encoded и правится только ширина), либо разбор
   `head_outputs` + прогон `advance` (новый путь декодирования, M).
3. `crates/canterlot-speech/src/gigaam/stream.rs` (M): чанки
   `[frames][1024]` → ширина из манифеста; пропуск `language_vector`
   в step (константа `LANGUAGE_VECTOR`, `TensorMeta` входа);
   остальное (кэши, имена) уже generic по манифесту.
4. `crates/canterlot-speech/src/gigaam/sessions.rs` (S): проверка
   имён/форм — generic, покрывает оба пакета после пп. 1–3.
5. Пакет и скрипты (M): собрать `gigaam-v4-rnnt-s320{,-int8-cpu}`
   по образцу `export-gigaam.py`/`quantize-gigaam-cpu.py`; в квантовании
   исключить 8 Conv step-графа из динамического int8 (иначе
   `ConvInteger` без реализации — та же болезнь, что фронт ML2,
   решение то же); whole квантовать отдельно (здесь квантован только
   step: 948→240 МБ).
6. `docs/` и конфиг (S): `dictation.md` §3.4 (состав пакета v4:
   `*_encoder.onnx`, `*_stream_frontend.onnx`, `*_stream_step.onnx`,
   `*_advance.onnx`, `*_e2e_decoder/joint.onnx`, токенизаторы,
   `streaming.json`), `configuration.md` (пример `speech.toml` для v4),
   `docs/deploy/pilot.md` §12.4 (экспорт и публикация пакета v4).

### Parakeet: что вернуть

Старый движок (коммит до `ad20aa809`) — `native.rs` на transcribe-cpp
0.4.2: Parakeet Q8_0 + Silero VAD, оконный живой хвост (tentative каждые
500 мс нового звука, только на GPU: `live.set_tentative(l.mode ==
Mode::Gpu)`). Чтобы предложить Parakeet рядом с ML2 в compose-стеке:

1. ASR-бэкенд (L): вернуть `NativeLoader`/`NativeAsr` на transcribe-cpp
   рядом с GigaAM-бэкендом — выбор движка по конфигу (`native.rs`,
   `engine.rs`, `server.rs`, `config.rs`: секция `[model]` с gguf-путём
   вместо `[asr]` с `model_dir`). Два движка в одном бинарнике: фичи
   `transcribe-cpp` + `ort` рядом, рост времени сборки и образа.
2. Оконный хвост на CPU (M): окно считается полным проходом Parakeet
   по всему сегменту — на CPU это ~1–2 с на окно против 320 мс шага
   GigaAM; либо оставить «без хвоста на CPU» как было, и тогда Parakeet
   в compose — только итог по сегментам.
3. Словарь замен (S, общий): кириллицу Parakeet («сешн спон», «Мэйн»)
   словарь закроет так же, как кириллицу ML2; мусорные латинские куски
   («EQS», «WuD») не закроет ничто.
4. Пакет и образ (S): GGUF 706 МБ + Silero VAD рядом с int8-пакетом ML2
   в speech-образе: +0.7 ГБ к образу, отдельный каталог моделей,
   отдельный sha256 в `speech.toml`.

## Сколько стоит предложить каждую модель в compose-стеке

| Модель | Правки движка | Пакет и сборка | Образ | Лимит памяти |
| --- | --- | --- | --- | --- |
| ML2 int8 (дефолт, уже есть) | 0 (закрыто #454) | готов, 1.5 ГБ, файлы-only OCI `canterlot-speech-model:<model_id>` | speech-образ +1.5 ГБ | 3 ГБ (пик 2.0–3.1) |
| ML2 fp32 | 0, но без хвоста и с RSS 3.5–3.9 ГБ | тот же экспорт | тот же | 4.5 ГБ — не лезет в типовой контейнер, не предлагать |
| Parakeet Q8_0 | L (второй бэкенд) + M (окно на CPU) | GGUF 706 МБ + VAD, sha в конфиге | +0.7 ГБ | 1.5 ГБ (пик 1.2) |
| v4 | M (пп. 1–4 выше) + M (пакет) + S (доки) | экспорт + квантование с исключением 8 Conv, ~1.4 ГБ int8 | +1.4 ГБ | 2.5 ГБ (пик 1.7 int8 / 2.4 fp32) |

Хостинг пакетов — как в T12: файлы-only OCI-образы
`ghcr.io/fenicu/canterlot-speech-model:<model_id>` с пином по digest
и записью manifest sha256 в репозитории; релизные сборки экспорт не
перезапускают. Вторая модель в стеке — второй том модели + выбор
в `compose.yaml` и рендер `speech.toml` (S).

## Прямой ответ

- Предлагать: **ML2 int8** (единственная). Дефолт — она же.
- Не предлагать: **v4** (хуже IT, больше пакет, порт M+M+S ради русского
  слабее) и **Parakeet** (хуже точность везде, хвоста нет, латиница —
  мусор; цена L+M за текст хуже дефолта).
- Если места мало: ML2 int8 всё равно (1.5 ГБ) — Parakeet не замена,
  это другая, худшая диктовка, а не «та же, но меньше».

## Точные команды таймируемых прогонов

Gate (клипы + v4 + v4rss), 1315 с:

```bash
canterlot-worker lease run --kind gate --label speech-model-probe -- \
  bash spikes/speech-model-probe/run-timed.sh gate
```

`load1` на старте секций: clips 21.07; v4 2.89, v4-stream-fp32-t4 2.89,
v4-stream-int8-t4 1.18, v4-stream-fp32-t8 1.22, v4-stream-int8-t8 1.17;
v4rss 1.14, mel dump 1.14, v4-ort-fp32-t4 1.13, v4-ort-int8-t4 2.35,
v4-ort-fp32-t8 2.66, v4-ort-int8-t8 4.70; везде `nproc=36`.

Build (WER всех моделей + IT), 2960 с:

```bash
canterlot-worker lease run --kind build --label speech-model-probe-wer -- \
  bash spikes/speech-model-probe/run-timed.sh wer
```

`load1`: wer start 19.69; ml2-fp32 fleurs 19.69; ml2-int8 fleurs 14.71;
parakeet fleurs 10.32; ml2-fp32 golos 16.91; ml2-int8 golos 14.01;
parakeet golos 14.50; ml2-fp32 podlodka 11.90; ml2-int8 podlodka 9.01;
parakeet podlodka 8.59; ml2-fp32 IT 9.46; ml2-int8 IT 9.16;
parakeet IT 8.48; везде `nproc=36` (нагрузка влияет только на скорость,
текст от неё не зависит).

Сводка и скоринг (без lease):

```bash
./spikes/speech-model-probe/run.sh score
python3 spikes/speech-model-probe/scripts/summarize.py --out <results>
```

Все числа выше — медианы трёх повторов `probe --realtime --json`
(клипы) и `bench`/`bench_old` (WER/IT), плюс `v4-ort-*.json` (чистый ORT
без torch) и `v4-stream-*.log`.
