#!/usr/bin/env python3
"""Собрать int8-копию энкодерных графов GigaAM-ML2.

fp16 -> fp32 -> dynamic quantize (MatMul/Gemm) -> Cast обратно в fp16 на
границах графа. Так продуктовая загрузка на CPU видит те же имена и типы
входов/выходов, что и у fp16-пакета, и не требует правок движка.

Запуск (нужны onnx и onnxruntime):
  uv venv --python 3.13 /tmp/ort-venv
  uv pip install --python /tmp/ort-venv/bin/python 'onnxruntime==1.23.2' onnx numpy
  /tmp/ort-venv/bin/python build-int8.py \
      --src /tmp/speech-cpu-probe/gigaam-ml2-s320 \
      --work /tmp/speech-cpu-probe/int8-work \
      --out /tmp/speech-cpu-probe/int8-pkg
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
from pathlib import Path

import numpy as np
import onnx
from onnx import numpy_helper
from onnxruntime.quantization import QuantType, quantize_dynamic

F16 = onnx.TensorProto.FLOAT16
F32 = onnx.TensorProto.FLOAT
ENCODERS = ("whole", "stream_step")
SMALL_FILES = ("e2e_decoder.onnx", "e2e_joint.onnx", "e2e_vocab.txt", "mel_filterbank.f32")
WEIGHTS = "weights.bin"


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def convert_tensor(tensor):
    if tensor.data_type != F16:
        return tensor
    array = numpy_helper.to_array(tensor)
    return numpy_helper.from_array(array.astype(np.float32), tensor.name)


def to_fp32(model):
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


def wrap_f16_io(model, inputs, outputs):
    """Вернуть f16 на границах: Cast f16->f32 после входа и f32->f16 перед выходом."""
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


def package(src: Path, out: Path) -> str:
    manifest = json.loads((src / "manifest.json").read_text())
    for name in ENCODERS:
        target = f"{name}.int8.onnx"
        manifest["graphs"][name]["file"] = target
        manifest["files"].pop(f"{name}.onnx", None)
        manifest["files"][target] = sha256(out / target)
    # stream_frontend остаётся fp16: в нём нет MatMul, а ConvInteger на fp16 не работает.
    shutil.copyfile(src / "stream_frontend.onnx", out / "stream_frontend.onnx")
    manifest["graphs"]["stream_frontend"]["file"] = "stream_frontend.onnx"
    manifest["files"]["stream_frontend.onnx"] = sha256(out / "stream_frontend.onnx")
    for name in SMALL_FILES:
        shutil.copyfile(src / name, out / name)
    weights = out / WEIGHTS
    if not weights.exists():
        try:
            os.link(src / WEIGHTS, weights)
        except OSError:
            shutil.copyfile(src / WEIGHTS, weights)
    raw = json.dumps(manifest, ensure_ascii=False, separators=(",", ":")).encode()
    (out / "manifest.json").write_bytes(raw)
    return hashlib.sha256(raw).hexdigest()


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--src", type=Path, required=True)
    parser.add_argument("--work", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    args.work.mkdir(parents=True, exist_ok=True)
    args.out.mkdir(parents=True, exist_ok=True)
    for name in ENCODERS:
        quantize(args.src / f"{name}.onnx", args.work / f"{name}.int8.onnx", args.work)
        shutil.move(args.work / f"{name}.int8.onnx", args.out / f"{name}.int8.onnx")
    sha = package(args.src, args.out)
    print(f"manifest_sha256={sha}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
