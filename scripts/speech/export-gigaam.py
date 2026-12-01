#!/usr/bin/env python3
"""Экспорт GigaAM-Multilingual-v2 в каталог gigaam-ml2-s320.

Скрипт собирает пять графов (полный контекст, два потоковых и голову e2e),
выносит все крупные веса в один выровненный weights.bin и пишет манифест.
В режиме --check он прогоняет эталонный декодер и сравнивает текст с эталоном
спайка. Комментарии — по-русски, сообщения и ошибки — по-английски.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import subprocess
import tempfile
from pathlib import Path
from typing import Any

import numpy as np

SAMPLE_RATE = 16000
N_MELS = 64
N_FFT = 320
WIN = 320
HOP = 160
ENCODER_FRAME_MS = 40
SUBSAMPLING = 4
MAX_SYMBOLS = 3
OPSET = 17
ALIGN = 64
MIN_EXTERNAL_BYTES = 1024
GRAPH_KEYS = ("whole", "stream_frontend", "stream_step", "e2e_decoder", "e2e_joint")


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def find_checkpoint(path: Path) -> tuple[Path, Path]:
    """Каталог модели и файл чекпойнта."""
    if path.is_file():
        return path.parent, path
    candidates = sorted(path.glob("*.ckpt"))
    preferred = path / "multilingual_v2_rnnt.ckpt"
    if preferred.is_file():
        return path, preferred
    if len(candidates) == 1:
        return path, candidates[0]
    raise FileNotFoundError(f"cannot find the GigaAM checkpoint in {path}")


def gigaam_commit() -> str:
    """Короткий хеш исходников gigaam, если они лежат в git-репозитории."""
    try:
        import gigaam

        root = Path(gigaam.__file__).resolve().parent.parent
        return subprocess.check_output(
            ["git", "-C", str(root), "rev-parse", "--short=7", "HEAD"],
            text=True,
            stderr=subprocess.DEVNULL,
        ).strip()
    except (ImportError, OSError, subprocess.SubprocessError):
        # Проверенная версия gigaam для этого пакета.
        return os.environ.get("GIGAAM_COMMIT", "e9bbf2e")


def load_model(ckpt_dir: Path, ckpt: Path):
    """Загрузить ML2 на CPU: экспорт не должен занимать GPU."""
    import gigaam

    return gigaam.load_model(
        str(ckpt),
        fp16_encoder=False,
        use_flash=False,
        device="cpu",
        download_root=str(ckpt_dir),
    )


def to_fp16(source: Path, target_dir: Path, key: str) -> Path:
    """Перевести готовый fp32-граф в fp16, оставив language_vector во float32.

    Экспорт gigaam на CPU поднимает часть весов до float32, а на CUDA требует
    свободную видеопамять. Поэтому графы всегда пишем в fp32 и переводим
    конвертером ONNX Runtime; веса и кэши становятся fp16.
    """
    import onnx
    from onnxruntime.transformers.float16 import convert_float_to_float16

    target_dir.mkdir(parents=True, exist_ok=True)
    model = convert_float_to_float16(str(source), keep_io_types=["language_vector"])
    target = target_dir / f"{key}.onnx"
    onnx.save_model(
        model,
        str(target),
        save_as_external_data=True,
        all_tensors_to_one_file=True,
        location=f"{key}.bin",
        size_threshold=1024,
    )
    return target


def export_graphs(model: Any, work: Path, chunk_ms: int) -> dict[str, Path]:
    """Экспортировать пять графов и вернуть их исходные файлы."""
    import torch
    from gigaam.streaming import GigaAMStreaming
    from gigaam.utils import onnx_converter

    stream = GigaAMStreaming(model, chunk_ms)
    prefix = stream.to_onnx(str(work), dtype=torch.float32, dynamic_context=False)
    context = stream._contexts[chunk_ms]
    chunk = int(chunk_ms / ENCODER_FRAME_MS)
    left = int(context["left_context"])

    # whole в потоковом экспорте — это голова e2e/raw с уже спроецированным
    # выходом. Нам нужен сырой выход энкодера [1, 1024, frames], поэтому
    # собираем свой небольшой модуль поверх forward_for_export.
    encoder = model.encoder
    encoder._onnx_context = {"chunk": chunk, "left_context": left}
    encoder.export_head = False
    encoder.export_language_dim = (
        model.language_embedding.weight.shape[0]
        if model.language_embedding is not None
        else 0
    )

    class WholeEncoder(torch.nn.Module):
        def __init__(self, inner: Any) -> None:
            super().__init__()
            self.inner = inner

        def forward(self, audio_signal, length, context_frames, language_vector):
            encoded, encoded_len = self.inner.forward_for_export(
                audio_signal, length, context_frames, language_vector
            )
            return encoded.transpose(1, 2), encoded_len

    inputs = encoder.input_example(batch_size=2, seqlen=96)
    input_names = encoder.input_names()
    axes = {
        "audio_signal": {0: "batch_size", 2: "seq_len"},
        "length": {0: "batch_size"},
        "encoded": {0: "batch_size", 2: "frames"},
        "encoded_len": {0: "batch_size"},
        "language_vector": {0: "batch_size"},
    }
    with encoder.onnx_export_mode():
        onnx_converter(
            "whole",
            WholeEncoder(model),
            str(work),
            inputs,
            input_names,
            ["encoded", "encoded_len"],
            axes,
            opset_version=OPSET,
            export_dtype=None,
        )

    generated = {
        "whole": work / "whole.onnx",
        "stream_frontend": work / f"{prefix}_stream_frontend.onnx",
        "stream_step": work / f"{prefix}_stream_step.onnx",
        "e2e_decoder": work / f"{prefix}_e2e_decoder.onnx",
        "e2e_joint": work / f"{prefix}_e2e_joint.onnx",
    }
    missing = [str(path) for path in generated.values() if not path.is_file()]
    if missing:
        raise FileNotFoundError("export did not produce: " + ", ".join(missing))

    fp16_dir = work / "fp16"
    result = {
        key: to_fp16(generated[key], fp16_dir, key)
        for key in ("whole", "stream_frontend", "stream_step")
    }
    result["e2e_decoder"] = generated["e2e_decoder"]
    result["e2e_joint"] = generated["e2e_joint"]
    return result


def _tensor_bytes(tensor: Any, source_dir: Path) -> bytes | None:
    if tensor.HasField("raw_data") and len(tensor.raw_data) > 0:
        return bytes(tensor.raw_data)
    if tensor.external_data:
        fields = {item.key: item.value for item in tensor.external_data}
        location = source_dir / fields["location"]
        offset = int(fields.get("offset", 0))
        if "length" in fields:
            length = int(fields["length"])
        else:
            # PyTorch иногда кладёт тензор в отдельный файл без length.
            length = location.stat().st_size - offset
        with location.open("rb") as handle:
            handle.seek(offset)
            return handle.read(length)
    return None


def _dtype_name(value: int) -> str:
    import onnx

    return onnx.TensorProto.DataType.Name(value).lower()


def graph_input_dtypes(path: Path) -> dict[str, str]:
    """Типы входов финального графа: конвертер мог изменить кэши."""
    import onnx

    model = onnx.load(str(path), load_external_data=False)
    return {
        value.name: _dtype_name(value.type.tensor_type.elem_type)
        for value in model.graph.input
    }


def repack_weights(graphs: dict[str, Path], out_dir: Path) -> tuple[list[dict[str, Any]], dict[str, Any]]:
    """Вынести крупные тензоры в один weights.bin и собрать таблицу общих весов."""
    import onnx
    from onnx.external_data_helper import _get_all_tensors

    entries: dict[tuple[str, int, tuple[int, ...]], dict[str, Any]] = {}
    graph_info: dict[str, Any] = {}
    blob_path = out_dir / "weights.bin"
    with blob_path.open("wb") as blob:
        for key in GRAPH_KEYS:
            source = graphs[key]
            model = onnx.load(str(source), load_external_data=False)
            graph_info[key] = {
                "file": f"{key}.onnx",
                "inputs": [value.name for value in model.graph.input],
                "outputs": [value.name for value in model.graph.output],
            }
            for tensor in _get_all_tensors(model):
                raw = _tensor_bytes(tensor, source.parent)
                if raw is None or len(raw) < MIN_EXTERNAL_BYTES:
                    continue
                digest = hashlib.sha256(raw).hexdigest()
                identity = (digest, int(tensor.data_type), tuple(int(d) for d in tensor.dims))
                entry = entries.get(identity)
                if entry is None:
                    offset = (blob.tell() + ALIGN - 1) // ALIGN * ALIGN
                    blob.write(b"\0" * (offset - blob.tell()))
                    blob.write(raw)
                    entry = entries[identity] = {
                        "name": tensor.name,
                        "offset": offset,
                        "length": len(raw),
                        "dtype": _dtype_name(tensor.data_type),
                        "shape": [int(d) for d in tensor.dims],
                        "names": {},
                    }
                entry["names"].setdefault(key, tensor.name)
                tensor.ClearField("raw_data")
                tensor.ClearField("external_data")
                for name, value in (
                    ("location", "weights.bin"),
                    ("offset", str(entry["offset"])),
                    ("length", str(entry["length"])),
                ):
                    item = tensor.external_data.add()
                    item.key = name
                    item.value = value
                tensor.data_location = onnx.TensorProto.EXTERNAL
            target = out_dir / graph_info[key]["file"]
            target.write_bytes(model.SerializeToString())
            print(f"packed {key}", flush=True)
        blob.flush()
        os.fsync(blob.fileno())

    initializers = []
    for entry in sorted(entries.values(), key=lambda item: item["offset"]):
        names = entry.pop("names")
        initializers.append(
            {
                **entry,
                "graphs": [key for key in GRAPH_KEYS if key in names],
                "names": names,
            }
        )
    return initializers, graph_info


def write_vocab(tokenizer_path: Path, target: Path) -> int:
    from sentencepiece import SentencePieceProcessor

    tokenizer = SentencePieceProcessor()
    tokenizer.load(str(tokenizer_path))
    pieces = [tokenizer.id_to_piece(index) for index in range(tokenizer.get_piece_size())]
    if any("\n" in piece for piece in pieces):
        raise ValueError("tokenizer contains a piece with a newline")
    target.write_text("\n".join(pieces) + "\n", encoding="utf-8")
    return len(pieces)


def language_table(model: Any) -> dict[str, int]:
    languages = []
    if getattr(model, "language_embedding", None) is not None:
        languages = list(model.language_embedding.languages)
    table = {"auto": 0}
    for index, code in enumerate(languages, start=1):
        table[code] = index
    if "kk" in table:
        table["kz"] = table["kk"]
    return table


def write_fixtures(directory: Path, filterbank: np.ndarray) -> None:
    """Синтетический вход: тоны плюс шум, без настоящей речи."""
    from gigaam_ref import mel_features

    directory.mkdir(parents=True, exist_ok=True)
    rng = np.random.default_rng(0x47494741)
    samples = int(1.5 * SAMPLE_RATE)
    time = np.arange(samples, dtype=np.float32) / SAMPLE_RATE
    signal = (
        0.12 * np.sin(2.0 * np.pi * 440.0 * time)
        + 0.06 * np.sin(2.0 * np.pi * 880.0 * time + 0.3)
        + 0.03 * np.sin(2.0 * np.pi * 1320.0 * time + 0.6)
        + rng.normal(0.0, 0.01, samples)
    )
    pcm = np.clip(signal, -1.0, 1.0)
    pcm_i16 = np.round(pcm * 32767.0).astype("<i2")
    (directory / "synthetic.pcm").write_bytes(pcm_i16.tobytes())
    mel = mel_features(pcm_i16.astype(np.float32) / 32768.0, filterbank)
    mel.T.astype("<f4").tofile(directory / "synthetic.mel.f32")
    (directory / "synthetic.json").write_text(
        json.dumps({"samples": samples, "mel_frames": int(mel.shape[1])}) + "\n"
    )
    tiny = [
        "<unk>",
        "▁",
        "а",
        "б",
        "в",
        "г",
        "д",
        "е",
        "ж",
        "з",
        "и",
        "й",
        "к",
        "л",
        "м",
        "н",
        "о",
        "п",
        "р",
        "с",
        "т",
        "у",
        "ф",
        "х",
        "ц",
        "ч",
        "ш",
        "щ",
        "ъ",
        "ы",
        "ь",
        "э",
        "ю",
        "я",
        ".",
    ]
    (directory / "tiny_vocab.txt").write_text("\n".join(tiny) + "\n", encoding="utf-8")


def build_package(args: argparse.Namespace) -> None:
    ckpt_dir, checkpoint = find_checkpoint(args.checkpoint)
    model = load_model(ckpt_dir, checkpoint)
    out_dir = args.out
    out_dir.mkdir(parents=True, exist_ok=True)
    tokenizer_path = ckpt_dir / "multilingual_v2_rnnt_e2e_tokenizer.model"
    if not tokenizer_path.is_file():
        raise FileNotFoundError(f"missing e2e tokenizer: {tokenizer_path}")

    with tempfile.TemporaryDirectory(prefix="gigaam-export-", dir=out_dir.parent) as tmp:
        work = Path(tmp)
        graphs = export_graphs(model, work, args.chunk_ms)
        stream_manifest = json.loads((work / "streaming.json").read_text())
        initializers, graph_info = repack_weights(graphs, out_dir)
        frontend_dtypes = graph_input_dtypes(graphs["stream_frontend"])
        step_dtypes = graph_input_dtypes(graphs["stream_step"])
        frontend_states = [
            {
                "name": f"front_{index}",
                "shape": [int(value) for value in state["shape"]],
                "dtype": frontend_dtypes[f"front_{index}"],
            }
            for index, state in enumerate(stream_manifest["frontend"]["states"])
        ]
        step_states = [
            {
                "name": f"cache_{index}",
                "shape": [int(value) for value in state["shape"]],
                "dtype": step_dtypes[f"cache_{index}"],
            }
            for index, state in enumerate(stream_manifest["states"])
        ]

    vocab_size = write_vocab(tokenizer_path, out_dir / "e2e_vocab.txt")
    mel = model.preprocessor.featurizer[0]
    filterbank = (
        mel.mel_scale.fb.detach().cpu().numpy().astype("<f4", copy=False)
    )
    if filterbank.shape != (N_FFT // 2 + 1, N_MELS):
        raise ValueError(f"unexpected filterbank shape {filterbank.shape}")
    filterbank.tofile(out_dir / "mel_filterbank.f32")

    step_mel_frames = int(args.chunk_ms / ENCODER_FRAME_MS * SUBSAMPLING)
    first_step_samples = (step_mel_frames - 1) * HOP + WIN
    step_samples = step_mel_frames * HOP
    payload = {
        "whole.onnx",
        "stream_frontend.onnx",
        "stream_step.onnx",
        "e2e_decoder.onnx",
        "e2e_joint.onnx",
        "weights.bin",
        "e2e_vocab.txt",
        "mel_filterbank.f32",
    }
    files = {name: sha256_file(out_dir / name) for name in sorted(payload)}
    manifest = {
        "format": 1,
        "model_id": f"gigaam-ml2-e2e-s{args.chunk_ms}",
        "source": {
            "checkpoint_sha256": sha256_file(checkpoint),
            "gigaam_commit": gigaam_commit(),
        },
        "sample_rate": SAMPLE_RATE,
        "mel": {"n_fft": N_FFT, "win": WIN, "hop": HOP, "n_mels": N_MELS, "floor": 1e-9},
        "chunk_ms": args.chunk_ms,
        "step_mel_frames": step_mel_frames,
        "encoder_frame_ms": ENCODER_FRAME_MS,
        "first_step_samples": first_step_samples,
        "step_samples": step_samples,
        "vocab_size": vocab_size,
        "blank_id": vocab_size,
        "max_symbols": MAX_SYMBOLS,
        "languages": language_table(model),
        "graphs": graph_info,
        "initializers": initializers,
        "stream_frontend_caches": frontend_states,
        "stream_caches": step_states,
        "files": files,
    }
    (out_dir / "manifest.json").write_text(
        json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    print(f"package {out_dir}", flush=True)
    print(f"manifest sha256 {sha256_file(out_dir / 'manifest.json')}", flush=True)

    if args.fixtures is not None:
        write_fixtures(args.fixtures, filterbank)
        print(f"fixtures {args.fixtures}", flush=True)


def _expected_text(data: dict[str, Any], clip: str) -> str:
    matches = [
        value
        for key, value in data.items()
        if key == clip or key.endswith("/" + clip)
    ]
    if not matches:
        raise KeyError(f"expected text for {clip} not found")
    value = matches[0]
    if isinstance(value, dict):
        value = value["e2e"]
    return value


def check_package(args: argparse.Namespace) -> int:
    from gigaam_ref import open_package, read_wav, stream_decode, full_decode

    clips = [
        Path(line.strip())
        for line in args.clips.read_text().splitlines()
        if line.strip() and not line.lstrip().startswith("#")
    ]
    package = open_package(args.check, args.provider)
    result = []
    for clip in clips:
        pcm = read_wav(clip)
        result.append(
            {
                "clip": clip.name,
                "full": full_decode(package, pcm),
                "stream": stream_decode(
                    package,
                    pcm,
                    packet_samples=args.packet_ms * SAMPLE_RATE // 1000,
                ),
            }
        )
        print(f"decoded {clip.name}", flush=True)
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(result, ensure_ascii=False, indent=2) + "\n")

    if args.expected_full is None and args.expected_stream is None:
        return 0
    expected_full = (
        json.loads(args.expected_full.read_text()) if args.expected_full else None
    )
    expected_stream = (
        json.loads(args.expected_stream.read_text()) if args.expected_stream else None
    )
    ok = 0
    for item in result:
        clip = item["clip"]
        good = True
        if expected_full is not None:
            want = _expected_text(expected_full, clip)
            got = item["full"]["text"]
            if want != got:
                good = False
                print(f"full mismatch {clip}\n  want: {want}\n  got:  {got}", flush=True)
        if expected_stream is not None:
            want = _expected_text(expected_stream, clip)
            got = item["stream"]["text"]
            if want != got:
                good = False
                print(f"stream mismatch {clip}\n  want: {want}\n  got:  {got}", flush=True)
        if good:
            ok += 1
    print(f"parity ok {ok}/{len(result)}", flush=True)
    return 0 if ok == len(result) else 1


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Export GigaAM-ML2 to gigaam-ml2-s320")
    parser.add_argument("--checkpoint", type=Path, help="checkpoint file or directory")
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--chunk-ms", type=int, default=320)
    parser.add_argument("--fixtures", type=Path)
    parser.add_argument("--check", type=Path, metavar="DIR")
    parser.add_argument("--clips", type=Path)
    parser.add_argument("--expected-full", type=Path)
    parser.add_argument("--expected-stream", type=Path)
    parser.add_argument("--provider", default="CPUExecutionProvider")
    parser.add_argument("--packet-ms", type=int, default=100)
    args = parser.parse_args()
    if args.check is not None:
        if args.clips is None:
            parser.error("--check requires --clips")
    elif args.checkpoint is None:
        parser.error("export requires --checkpoint")
    return args


def main() -> int:
    args = parse_args()
    if args.check is not None:
        return check_package(args)
    build_package(args)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
