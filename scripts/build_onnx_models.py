"""Builds the AI method's ONNX pipelines in assets/onnx/ (run again only to change them).

    python -m venv .venv && .venv\\Scripts\\pip install onnx numpy
    .venv\\Scripts\\python scripts\\build_onnx_models.py <4xNomosUni_span_multijpg_fp16_opset17.onnx>

The model is SPAN 4x "4xNomosUni_span_multijpg" by Philip Hofmann (Phhofm), CC BY 4.0:
https://github.com/Phhofm/models/releases/tag/4xNomosUni_span_multijpg

Each pipeline takes one frame as FFmpeg's rgb24 (uint8, H x W x 3) and returns it upscaled,
resized to the output size and converted to BT.709 limited-range YUV 4:4:4, planar uint8
(3 x OH x OW = FFmpeg's yuv444p), so all per-pixel work runs on the graphics card. The output
size is a placeholder that the app patches in before loading (`onnx::OUT_SIZE_SENTINEL`).

Two versions, because the two runtimes each refuse one resize: TensorRT-RTX has no
antialiased resize, and DirectML runs a cubic one on the CPU.
"""
import sys
from pathlib import Path

import numpy as np
import onnx
from onnx import TensorProto, helper, numpy_helper

SENTINEL_H, SENTINEL_W = 7_777_001, 7_777_002
OUT = Path(__file__).resolve().parent.parent / "assets" / "onnx"


def pipeline(span: onnx.ModelProto, resize: dict) -> onnx.ModelProto:
    g = span.graph
    fp16 = g.input[0].type.tensor_type.elem_type == TensorProto.FLOAT16
    ft, npf = (TensorProto.FLOAT16, np.float16) if fp16 else (TensorProto.FLOAT, np.float32)
    core = list(g.node)
    for node in core:
        node.input[:] = ["x" if v == g.input[0].name else v for v in node.input]
        node.output[:] = ["y" if v == g.output[0].name else v for v in node.output]
    n, i = [], list(g.initializer)
    # The cast comes first: TensorRT takes no uint8 inside its graph.
    n.append(helper.make_node("Cast", ["rgb"], ["rgb_f"], to=ft))
    n.append(helper.make_node("Transpose", ["rgb_f"], ["chw"], perm=[2, 0, 1]))
    i.append(numpy_helper.from_array(np.array([0], np.int64), "axis0"))
    n.append(helper.make_node("Unsqueeze", ["chw", "axis0"], ["nchw"]))
    i.append(numpy_helper.from_array(np.array(1 / 255, npf), "inv255"))
    n.append(helper.make_node("Mul", ["nchw", "inv255"], ["x"]))
    n += core
    i.append(numpy_helper.from_array(np.array([1, 3, SENTINEL_H, SENTINEL_W], np.int64), "out_size"))
    n.append(helper.make_node("Resize", ["y", "", "", "out_size"], ["sized"], **resize))
    i.append(numpy_helper.from_array(np.array(0, npf), "zero"))
    i.append(numpy_helper.from_array(np.array(1, npf), "one"))
    n.append(helper.make_node("Clip", ["sized", "zero", "one"], ["rgb_out"]))
    # BT.709 limited range as a 1x1 convolution; +0.5 rounds on the cast to uint8.
    kr, kb = 0.2126, 0.0722
    kg = 1 - kr - kb
    m = np.array([
        [kr, kg, kb],
        [-kr / (2 * (1 - kb)), -kg / (2 * (1 - kb)), 0.5],
        [0.5, -kg / (2 * (1 - kr)), -kb / (2 * (1 - kr))],
    ]) * np.array([[219], [224], [224]])
    i.append(numpy_helper.from_array(m.reshape(3, 3, 1, 1).astype(npf), "yuv_w"))
    i.append(numpy_helper.from_array(np.array([16.5, 128.5, 128.5]).astype(npf), "yuv_b"))
    n.append(helper.make_node("Conv", ["rgb_out", "yuv_w", "yuv_b"], ["yuv_f"]))
    n.append(helper.make_node("Squeeze", ["yuv_f", "axis0"], ["yuv3"]))
    n.append(helper.make_node("Cast", ["yuv3"], ["yuv"], to=TensorProto.UINT8))
    graph = helper.make_graph(
        n, "span4x_pipeline",
        [helper.make_tensor_value_info("rgb", TensorProto.UINT8, ["h", "w", 3])],
        [helper.make_tensor_value_info("yuv", TensorProto.UINT8, [3, "oh", "ow"])],
        i,
    )
    model = helper.make_model(graph, opset_imports=[helper.make_opsetid("", 18)], producer_name="video-upscaler")
    model.ir_version = 9
    onnx.checker.check_model(model)
    return model


def main():
    span = Path(sys.argv[1])
    OUT.mkdir(parents=True, exist_ok=True)
    for name, resize in [
        ("span4x-tensorrt.onnx", dict(mode="cubic", cubic_coeff_a=-0.5)),
        ("span4x-directml.onnx", dict(mode="linear", antialias=1)),
    ]:
        model = pipeline(onnx.load(span), resize)
        raw = model.SerializeToString()
        sentinel = np.array([1, 3, SENTINEL_H, SENTINEL_W], "<i8").tobytes()
        assert raw.count(sentinel) == 1, "the output-size placeholder must appear exactly once"
        (OUT / name).write_bytes(raw)
        print(name, len(raw))


if __name__ == "__main__":
    main()
