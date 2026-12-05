#!/usr/bin/env python3
# /// script
# requires-python = ">=3.12,<3.14"
# dependencies = [
#     "numpy==2.3.4",
#     "onnx==1.19.1",
#     "onnxruntime==1.23.2",
# ]
# ///
"""Собрать CPU-only int8-пакет из fp32-пакета GigaAM-ML2.

Запуск из корня репозитория:
  uv run scripts/speech/quantize-gigaam-cpu.py \
      --src /srv/models/gigaam-ml2-s320 \
      --work /var/tmp/gigaam-int8-work \
      --out /srv/models/gigaam-ml2-s320-int8-cpu

Полный и потоковый энкодеры переводятся в fp32, квантуются динамически
(MatMul/Gemm), а на границах получают прежние fp16-входы и выходы. Общие веса
энкодеров после этого не нужны: weights.bin перепаковывается только для
фронтенда и головы, а смещения внешних тензоров в их графах обновляются.
"""

from __future__ import annotations

import argparse
import copy
import hashlib
import json
import shutil
from pathlib import Path
from typing import Any

import numpy as np
import onnx
from onnx import numpy_helper
from onnx.external_data_helper import _get_all_tensors
from onnxruntime.quantization import QuantType, quantize_dynamic

F16 = onnx.TensorProto.FLOAT16
F32 = onnx.TensorProto.FLOAT
ENCODERS = ("whole", "stream_step")
PACKED_GRAPHS = ("stream_frontend", "e2e_decoder", "e2e_joint")
SMALL_FILES = ("e2e_vocab.txt", "mel_filterbank.f32")
WEIGHTS = "weights.bin"
ALIGN = 64


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def convert_tensor(tensor: onnx.TensorProto) -> onnx.TensorProto:
    if tensor.data_type != F16:
        return tensor
    array = numpy_helper.to_array(tensor)
    return numpy_helper.from_array(array.astype(np.float32), tensor.name)


def to_fp32(model: onnx.ModelProto) -> onnx.ModelProto:
    """Убрать fp16 из графа целиком: инициализаторы, Constant и Cast."""
    graph = model.graph
    for value in list(graph.input) + list(graph.output) + list(graph.value_info):
        if value.type.tensor_type.elem_type == F16:
            value.type.tensor_type.elem_type = F32
    for index, tensor in enumerate(graph.initializer):
        graph.initializer[index].CopyFrom(convert_tensor(tensor))
    for node in graph.node:
        for attribute in node.attribute:
            if attribute.type == onnx.AttributeProto.TENSOR and attribute.t.data_type == F16:
                attribute.t.CopyFrom(convert_tensor(attribute.t))
            elif attribute.type == onnx.AttributeProto.TENSORS:
                for index, tensor in enumerate(attribute.tensors):
                    if tensor.data_type == F16:
                        attribute.tensors[index].CopyFrom(convert_tensor(tensor))
        if node.op_type == "Cast":
            for attribute in node.attribute:
                if attribute.name == "to" and attribute.i == F16:
                    attribute.i = F32
    return model


def wrap_f16_io(
    model: onnx.ModelProto, inputs: list[str], outputs: list[str]
) -> onnx.ModelProto:
    """Вернуть f16 на границах: Cast после входа и перед выходом."""
    graph = model.graph
    used = {value.name for value in graph.input} | {value.name for value in graph.output}
    input_casts = []
    for name in inputs:
        index = next(i for i, value in enumerate(graph.input) if value.name == name)
        shape = onnx.TensorShapeProto()
        shape.CopyFrom(graph.input[index].type.tensor_type.shape)
        del graph.input[index]
        internal = f"__f16_to_f32_{name}"
        assert internal not in used, internal
        for node in graph.node:
            for i, value in enumerate(node.input):
                if value == name:
                    node.input[i] = internal
        new = onnx.ValueInfoProto()
        new.name = name
        new.type.tensor_type.elem_type = F16
        new.type.tensor_type.shape.CopyFrom(shape)
        graph.input.append(new)
        cast = onnx.NodeProto()
        cast.op_type = "Cast"
        cast.input.extend([name])
        cast.output.extend([internal])
        cast.attribute.add(name="to", type=onnx.AttributeProto.INT, i=F32)
        input_casts.append(cast)
    for name in outputs:
        value = next(v for v in graph.output if v.name == name)
        value.type.tensor_type.elem_type = F16
        internal = f"__f32_to_f16_{name}"
        assert internal not in used, internal
        for node in graph.node:
            for i, item in enumerate(node.output):
                if item == name:
                    node.output[i] = internal
            for i, item in enumerate(node.input):
                if item == name:
                    node.input[i] = internal
        cast = onnx.NodeProto()
        cast.op_type = "Cast"
        cast.input.extend([internal])
        cast.output.extend([name])
        cast.attribute.add(name="to", type=onnx.AttributeProto.INT, i=F16)
        graph.node.append(cast)
    for cast in reversed(input_casts):
        graph.node.insert(0, cast)
    return model


def quantize(src: Path, dst: Path, work: Path) -> None:
    original = onnx.load(str(src), load_external_data=False)
    f16_inputs = [
        value.name
        for value in original.graph.input
        if value.type.tensor_type.elem_type == F16
    ]
    f16_outputs = [
        value.name
        for value in original.graph.output
        if value.type.tensor_type.elem_type == F16
    ]
    del original
    model = onnx.load(str(src), load_external_data=True)
    to_fp32(model)
    fp32 = work / f"{dst.stem}.fp32.onnx"
    onnx.save_model(
        model,
        str(fp32),
        save_as_external_data=True,
        all_tensors_to_one_file=True,
        location=fp32.name + ".bin",
        size_threshold=1024,
    )
    del model
    quantize_dynamic(
        str(fp32),
        str(dst),
        weight_type=QuantType.QInt8,
        op_types_to_quantize=["MatMul", "Gemm"],
    )
    fp32.unlink()
    Path(str(fp32) + ".bin").unlink(missing_ok=True)
    quantized = onnx.load(str(dst))
    wrap_f16_io(quantized, f16_inputs, f16_outputs)
    onnx.checker.check_model(quantized)
    onnx.save(quantized, str(dst))
    print(f"{dst.name}: in={f16_inputs} out={f16_outputs}", flush=True)


def copy_range(source, target, length: int) -> None:
    remaining = length
    while remaining:
        block = source.read(min(remaining, 1 << 20))
        if not block:
            raise ValueError("weights.bin ends inside an initializer")
        target.write(block)
        remaining -= len(block)


def prune_weights(src: Path, out: Path, manifest: dict[str, Any]) -> None:
    """Оставить веса фронтенда и головы и поправить их внешние смещения."""
    retained = []
    for original in sorted(manifest["initializers"], key=lambda item: item["offset"]):
        graphs = [name for name in original["graphs"] if name not in ENCODERS]
        if not graphs:
            continue
        item = copy.deepcopy(original)
        item["graphs"] = graphs
        item["names"] = {name: original["names"][name] for name in graphs}
        retained.append(item)

    with (src / WEIGHTS).open("rb") as source, (out / WEIGHTS).open("xb") as target:
        for item in retained:
            offset = (target.tell() + ALIGN - 1) // ALIGN * ALIGN
            target.write(b"\0" * (offset - target.tell()))
            source.seek(item["offset"])
            copy_range(source, target, item["length"])
            item["offset"] = offset

    for graph in PACKED_GRAPHS:
        file = manifest["graphs"][graph]["file"]
        model = onnx.load(str(src / file), load_external_data=False)
        local = {
            item["names"][graph]: item
            for item in retained
            if graph in item["names"]
        }
        seen = set()
        for tensor in _get_all_tensors(model):
            item = local.get(tensor.name)
            if item is None:
                continue
            tensor.ClearField("external_data")
            for key, value in (
                ("location", WEIGHTS),
                ("offset", str(item["offset"])),
                ("length", str(item["length"])),
            ):
                field = tensor.external_data.add()
                field.key = key
                field.value = value
            tensor.data_location = onnx.TensorProto.EXTERNAL
            seen.add(tensor.name)
        missing = set(local) - seen
        if missing:
            raise ValueError(f"{graph}: external tensors not found: {sorted(missing)}")
        (out / file).write_bytes(model.SerializeToString())
        manifest["files"][file] = sha256(out / file)
    manifest["initializers"] = retained
    manifest["files"][WEIGHTS] = sha256(out / WEIGHTS)
    print(
        f"weights.bin: {len(retained)} tensors, {(out / WEIGHTS).stat().st_size} bytes",
        flush=True,
    )


def package(src: Path, out: Path) -> str:
    manifest = json.loads((src / "manifest.json").read_text(encoding="utf-8"))
    if manifest.get("quantized", False):
        raise ValueError("the source package is already quantized")
    for name in ENCODERS:
        target = f"{name}.int8.onnx"
        manifest["graphs"][name]["file"] = target
        manifest["files"].pop(f"{name}.onnx", None)
        manifest["files"][target] = sha256(out / target)
    # Фронтенд остаётся fp16: в нём нет MatMul, а ConvInteger на fp16 не работает.
    prune_weights(src, out, manifest)
    for name in SMALL_FILES:
        shutil.copyfile(src / name, out / name)
    manifest["model_id"] = "gigaam-ml2-e2e-s320-int8-cpu"
    manifest["quantized"] = True
    raw = (json.dumps(manifest, ensure_ascii=False, indent=2) + "\n").encode()
    (out / "manifest.json").write_bytes(raw)
    return hashlib.sha256(raw).hexdigest()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--src", type=Path, required=True)
    parser.add_argument("--work", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    if args.src.resolve() in (args.work.resolve(), args.out.resolve()):
        parser.error("--src, --work and --out must be different directories")
    if not (args.src / "manifest.json").is_file():
        parser.error("--src has no manifest.json")
    args.work.mkdir(parents=True, exist_ok=False)
    args.out.mkdir(parents=True, exist_ok=False)
    for name in ENCODERS:
        target = args.out / f"{name}.int8.onnx"
        quantize(args.src / f"{name}.onnx", target, args.work)
    sha = package(args.src, args.out)
    print(f"model_id=gigaam-ml2-e2e-s320-int8-cpu")
    print(f"manifest_sha256={sha}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
