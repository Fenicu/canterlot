#!/usr/bin/env python3
"""Эталонный декодер GigaAM-ML2 на ONNX Runtime и NumPy.

Скрипт повторяет исправленный Python-эталон из спайка: мел считаем снаружи
графов, RNN-T разбираем жадно по правилам из спецификации. Нужен только
onnxruntime, numpy и sentencepiece; torch не требуется.
"""

from __future__ import annotations

import argparse
import json
import wave
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

import numpy as np
import onnxruntime as rt

SAMPLE_RATE = 16000
N_MELS = 64
N_FFT = 320
WIN = 320
HOP = 160
FRAME_MS = 40
SUBSAMPLING = 4
PRED_DIM = 320
ENC_DIM = 1024
MAX_SYMBOLS = 3
WINDOW = 8
N_LANGUAGE_SLOTS = 32

_TYPES = {
    "tensor(float16)": np.float16,
    "tensor(float)": np.float32,
    "tensor(double)": np.float64,
    "tensor(int64)": np.int64,
    "tensor(int32)": np.int32,
}


def input_dtype(session: rt.InferenceSession, name: str) -> np.dtype:
    """Тип входа графа по его имени."""
    for value in session.get_inputs():
        if value.name == name:
            return np.dtype(_TYPES.get(value.type, np.float32))
    raise KeyError(f"graph has no input {name!r}")


def session(path: Path, provider: str) -> rt.InferenceSession:
    """Сессия ORT; при cpu провайдер CUDA не подключается вовсе."""
    providers = [provider]
    if provider != "CPUExecutionProvider":
        providers.append("CPUExecutionProvider")
    return rt.InferenceSession(str(path), providers=providers)


def read_wav(path: Path) -> np.ndarray:
    """16 кГц моно PCM16 в float32 [-1, 1]."""
    with wave.open(str(path), "rb") as wav:
        if (
            wav.getnchannels() != 1
            or wav.getsampwidth() != 2
            or wav.getframerate() != SAMPLE_RATE
        ):
            raise ValueError(f"{path}: need 16 kHz mono s16 WAV")
        data = wav.readframes(wav.getnframes())
    return np.frombuffer(data, dtype=np.int16).astype(np.float32) / 32768.0


def load_filterbank(path: Path) -> np.ndarray:
    """[161, 64] float32, строки — частотные бины."""
    fb = np.fromfile(path, dtype="<f4")
    if fb.size != (N_FFT // 2 + 1) * N_MELS:
        raise ValueError(f"{path}: filterbank must be {(N_FFT // 2 + 1) * N_MELS} floats")
    return fb.reshape(N_FFT // 2 + 1, N_MELS).astype(np.float32)


def mel_features(pcm: np.ndarray, filterbank: np.ndarray) -> np.ndarray:
    """[64, frames] лог-мел, как у FeatureExtractor в gigaam."""
    pcm = np.asarray(pcm, dtype=np.float32)
    if pcm.shape[0] < N_FFT:
        return np.empty((N_MELS, 0), dtype=np.float32)
    frames = (pcm.shape[0] - N_FFT) // HOP + 1
    window = (0.5 - 0.5 * np.cos(2.0 * np.pi * np.arange(WIN) / WIN)).astype(np.float32)
    out = np.empty((N_MELS, frames), dtype=np.float32)
    for index in range(frames):
        frame = pcm[index * HOP : index * HOP + N_FFT] * window
        spectrum = np.fft.rfft(frame, n=N_FFT)
        power = (
            spectrum.real.astype(np.float32) ** 2
            + spectrum.imag.astype(np.float32) ** 2
        )
        mel = power @ filterbank
        out[:, index] = np.log(np.maximum(mel, 1e-9).astype(np.float32))
    return out


def language_vector(manifest: dict[str, Any], language: str) -> np.ndarray:
    """[1, 32] float32: слот 0 — auto, kz — псевдоним kk."""
    code = "kk" if language == "kz" else language
    slots = manifest["languages"]
    if code not in slots:
        raise ValueError(f"unknown language {language!r}; allowed: {', '.join(slots)}")
    vector = np.zeros((1, N_LANGUAGE_SLOTS), dtype=np.float32)
    vector[0, int(slots[code])] = 1.0
    return vector


@dataclass
class PredictorState:
    """Состояние предиктора и уже выданные токены."""

    h: np.ndarray
    c: np.ndarray
    dtype: np.dtype
    prev: int | None = None
    pred: np.ndarray | None = None
    tokens: list[int] = field(default_factory=list)
    frames: list[int] = field(default_factory=list)

    @classmethod
    def create(cls, dtype: np.dtype) -> "PredictorState":
        return cls(
            h=np.zeros((1, 1, PRED_DIM), dtype=dtype),
            c=np.zeros((1, 1, PRED_DIM), dtype=dtype),
            dtype=dtype,
        )


def _run_decoder(
    session_dec: rt.InferenceSession,
    label: int,
    h: np.ndarray,
    c: np.ndarray,
    dtype: np.dtype,
) -> tuple[np.ndarray, np.ndarray, np.ndarray]:
    x = np.array([[label]], dtype=np.int64)
    dec, ho, co = session_dec.run(
        None,
        {
            "x": x,
            "hi": h.astype(dtype, copy=False),
            "ci": c.astype(dtype, copy=False),
        },
    )
    return dec, ho, co


def greedy(
    encoded: np.ndarray,
    n_valid: int,
    state: PredictorState,
    session_dec: rt.InferenceSession,
    session_joint: rt.InferenceSession,
    blank: int,
    frame_offset: int,
    max_symbols: int = MAX_SYMBOLS,
) -> int:
    """Жадный RNN-T по [1024, frames].

    Счётчик max_symbols: +1 при delta == 0, иначе сброс в 1; на 3 — следующий
    кадр. Повторы меток не склеиваются.
    """
    if n_valid <= 0:
        return 0
    enc_dtype = input_dtype(session_joint, "enc")
    dec_dtype = input_dtype(session_joint, "dec")
    dec_in_dtype = input_dtype(session_dec, "hi")
    produced = 0
    position = 0
    repeats = 0
    frames = np.asarray(encoded)[:, :n_valid]

    while position < n_valid:
        if state.pred is None:
            label = blank if state.prev is None else state.prev
            dec, ho, co = _run_decoder(
                session_dec, label, state.h, state.c, dec_in_dtype
            )
            state.pred = dec
            state.h, state.c = ho, co

        count = min(WINDOW, n_valid - position)
        enc_window = frames[:, position : position + count][None, :, :]
        dec_window = np.transpose(state.pred, (0, 2, 1))
        logits = session_joint.run(
            None,
            {
                "enc": enc_window.astype(enc_dtype, copy=False),
                "dec": dec_window.astype(dec_dtype, copy=False),
            },
        )[0]
        labels = np.argmax(np.asarray(logits), axis=-1).reshape(-1)

        delta = None
        for index, token in enumerate(labels):
            if int(token) != blank:
                delta = index
                break
        if delta is None:
            position += count
            repeats = 0
            continue

        position += delta
        repeats = repeats + 1 if delta == 0 else 1
        token = int(labels[delta])
        state.tokens.append(token)
        state.frames.append(frame_offset + position)
        state.prev = token
        state.pred = None
        produced += 1
        if repeats >= max_symbols:
            position += 1
            repeats = 0

    return produced


class Detokenizer:
    """Детокенизация по e2e_vocab.txt без зависимости от sentencepiece.

    У токенизатора выключен byte fallback, поэтому достаточно заменить
    маркер начала слова на пробел и убрать ведущий пробел.
    """

    def __init__(self, pieces: list[str]) -> None:
        self.pieces = pieces

    @classmethod
    def load(cls, path: Path) -> "Detokenizer":
        return cls(path.read_text(encoding="utf-8").splitlines())

    def decode(self, tokens: list[int]) -> str:
        text = "".join(self.pieces[token].replace("▁", " ") for token in tokens)
        return text[1:] if text.startswith(" ") else text


@dataclass
class Sessions:
    """Набор сессий пакета и общие константы."""

    manifest: dict[str, Any]
    filterbank: np.ndarray
    whole: rt.InferenceSession
    frontend: rt.InferenceSession
    step: rt.InferenceSession
    decoder: rt.InferenceSession
    joint: rt.InferenceSession
    tokenizer: Detokenizer
    blank: int


def open_package(directory: Path, provider: str = "CPUExecutionProvider") -> Sessions:
    """Открыть пакет gigaam-ml2-s320 и прочитать манифест."""
    manifest = json.loads((directory / "manifest.json").read_text())
    tokenizer = Detokenizer.load(directory / "e2e_vocab.txt")
    return Sessions(
        manifest=manifest,
        filterbank=load_filterbank(directory / "mel_filterbank.f32"),
        whole=session(directory / "whole.onnx", provider),
        frontend=session(directory / "stream_frontend.onnx", provider),
        step=session(directory / "stream_step.onnx", provider),
        decoder=session(directory / "e2e_decoder.onnx", provider),
        joint=session(directory / "e2e_joint.onnx", provider),
        tokenizer=tokenizer,
        blank=int(manifest["blank_id"]),
    )


def _tokens(package: Sessions, state: PredictorState) -> dict[str, Any]:
    return {
        "tokens": [[int(token), int(frame)] for token, frame in zip(state.tokens, state.frames)],
        "text": package.tokenizer.decode(state.tokens),
    }


def full_decode(package: Sessions, pcm: np.ndarray, language: str = "auto") -> dict[str, Any]:
    """Полный проход: whole с context_frames=0, затем жадный e2e."""
    mel = mel_features(pcm, package.filterbank)
    if mel.shape[1] == 0:
        return {"tokens": [], "text": ""}
    manifest = package.manifest
    audio_dtype = input_dtype(package.whole, "audio_signal")
    length = np.array([mel.shape[1]], dtype=np.int64)
    context = np.array([0], dtype=np.int64)
    encoded, encoded_len = package.whole.run(
        None,
        {
            "audio_signal": mel[None, :, :].astype(audio_dtype, copy=False),
            "length": length,
            "context_frames": context,
            "language_vector": language_vector(manifest, language),
        },
    )
    n_valid = int(np.asarray(encoded_len).reshape(-1)[0])
    frames = np.asarray(encoded)[0]
    if frames.shape[0] != ENC_DIM:
        frames = frames.T
    state = PredictorState.create(input_dtype(package.decoder, "hi"))
    greedy(
        frames,
        n_valid,
        state,
        package.decoder,
        package.joint,
        package.blank,
        frame_offset=0,
        max_symbols=int(manifest["max_symbols"]),
    )
    return _tokens(package, state)


def stream_decode(
    package: Sessions,
    pcm: np.ndarray,
    language: str = "auto",
    packet_samples: int = 1600,
) -> dict[str, Any]:
    """Потоковый проход по 100 мс пакетам с хвостами окна и неполного шага."""
    manifest = package.manifest
    front_states = list(manifest.get("stream_frontend_caches", []))
    step_states = manifest["stream_caches"]
    front_dtypes = [
        np.dtype(_TYPES["tensor(" + item["dtype"] + ")"]) for item in front_states
    ]
    step_dtypes = [
        np.dtype(_TYPES["tensor(" + item["dtype"] + ")"]) for item in step_states
    ]
    frontend_caches = [
        np.zeros(item["shape"], dtype=dtype)
        for item, dtype in zip(front_states, front_dtypes)
    ]
    step_caches = [
        np.zeros(item["shape"], dtype=dtype)
        for item, dtype in zip(step_states, step_dtypes)
    ]
    step_mel = int(manifest["step_mel_frames"])
    language_in = language_vector(manifest, language)
    front_dtype = input_dtype(package.frontend, "features")
    step_dtype = input_dtype(package.step, "features")
    state = PredictorState.create(input_dtype(package.decoder, "hi"))
    position = 0
    valid = 0
    frame_offset = 0
    wav_tail = np.empty(0, dtype=np.float32)
    mel_pending = np.empty((N_MELS, 0), dtype=np.float32)
    offset = 0
    total = pcm.shape[0]

    while True:
        if offset < total:
            piece = pcm[offset : offset + packet_samples]
            offset += packet_samples
            final = False
        else:
            piece = np.empty(0, dtype=np.float32)
            final = True

        buffer = np.concatenate([wav_tail, piece]) if wav_tail.size else piece
        frames = (buffer.shape[0] - N_FFT) // HOP + 1 if buffer.shape[0] >= N_FFT else 0
        if frames > 0:
            count = (frames - 1) * HOP + N_FFT
            mel = mel_features(buffer[:count], package.filterbank)
            wav_tail = buffer[frames * HOP :].copy()
            mel_pending = np.concatenate([mel_pending, mel], axis=1)
        elif final and buffer.shape[0] > 0:
            wav_tail = np.empty(0, dtype=np.float32)

        available = mel_pending.shape[1]
        take = available if final else (available // step_mel * step_mel)
        if take == 0:
            if final:
                break
            continue
        ready = mel_pending[:, :take]
        mel_pending = mel_pending[:, take:].copy()
        physical = (take + step_mel - 1) // step_mel * step_mel
        if physical > take:
            ready = np.pad(ready, ((0, 0), (0, physical - take)))
        features = ready[None, :, :].astype(front_dtype, copy=False)
        feed = {
            "features": features,
            "feature_lengths": np.array([take], dtype=np.int64),
        }
        for index, cache in enumerate(frontend_caches):
            feed[f"front_{index}"] = cache.astype(front_dtypes[index], copy=False)
        pre_encoded, encoded_lengths, *next_front = package.frontend.run(None, feed)
        frontend_caches = [np.asarray(value) for value in next_front]

        feed = {
            "features": np.asarray(pre_encoded).astype(step_dtype, copy=False),
            "feature_lengths": np.asarray(encoded_lengths, dtype=np.int64),
            "position": np.array([position], dtype=np.int64),
            "cache_valid": np.array([valid], dtype=np.int64),
            "language_vector": language_in,
        }
        for index, cache in enumerate(step_caches):
            feed[f"cache_{index}"] = cache.astype(step_dtypes[index], copy=False)
        outputs = package.step.run(None, feed)
        encoded, encoded_len, next_position, next_valid, *next_caches = outputs
        position = int(np.asarray(next_position).reshape(-1)[0])
        valid = int(np.asarray(next_valid).reshape(-1)[0])
        step_caches = [np.asarray(value) for value in next_caches]
        n_new = int(np.asarray(encoded_len).reshape(-1)[0])
        if n_new > 0:
            encoded_frames = np.asarray(encoded)[0]
            if encoded_frames.shape[0] != ENC_DIM:
                encoded_frames = encoded_frames.T
            greedy(
                encoded_frames,
                n_new,
                state,
                package.decoder,
                package.joint,
                package.blank,
                frame_offset=frame_offset,
                max_symbols=int(manifest["max_symbols"]),
            )
            frame_offset += n_new
    return _tokens(package, state)


def reference(
    package_dir: Path,
    clips: list[Path],
    provider: str = "CPUExecutionProvider",
    language: str = "auto",
) -> list[dict[str, Any]]:
    """Эталон для списка клипов в формате reference.json."""
    package = open_package(package_dir, provider)
    result = []
    for clip in clips:
        pcm = read_wav(clip)
        result.append(
            {
                "clip": clip.name,
                "full": full_decode(package, pcm, language),
                "stream": stream_decode(package, pcm, language),
            }
        )
        print(f"decoded {clip.name}", flush=True)
    return result


def main() -> int:
    parser = argparse.ArgumentParser(description="GigaAM-ML2 ONNX reference decoder")
    parser.add_argument("--package", required=True, type=Path)
    parser.add_argument("--wav", required=True, type=Path)
    parser.add_argument("--mode", choices=["full", "stream"], required=True)
    parser.add_argument("--provider", default="CPUExecutionProvider")
    parser.add_argument("--language", default="auto")
    args = parser.parse_args()

    package = open_package(args.package, args.provider)
    pcm = read_wav(args.wav)
    decoded = (
        full_decode(package, pcm, args.language)
        if args.mode == "full"
        else stream_decode(package, pcm, args.language)
    )
    print(json.dumps(decoded, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
