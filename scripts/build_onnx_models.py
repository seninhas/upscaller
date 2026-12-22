"""Builds the AI method's ONNX pipelines in assets/onnx/ (run again only to change them).

    python -m venv .venv && .venv\\Scripts\\pip install onnx numpy
    .venv\\Scripts\\python scripts\\build_onnx_models.py <4xNomosUni_span_multijpg_fp16_opset17.onnx>
    .venv\\Scripts\\python scripts\\build_onnx_models.py span2x <2x_span.onnx> [out_dir]
    .venv\\Scripts\\python scripts\\build_onnx_models.py x4plus <RealESRGAN_x4plus.pth> assets\\onnx\\realesrgan-x4plus.onnx

The second makes the Sharp style's model from Real-ESRGAN's x4plus weights (BSD-3,
https://github.com/xinntao/Real-ESRGAN/releases/tag/v0.1.0).

The model is SPAN 4x "4xNomosUni_span_multijpg" by Philip Hofmann (Phhofm), CC BY 4.0:
https://github.com/Phhofm/models/releases/tag/4xNomosUni_span_multijpg

Each pipeline takes one frame as FFmpeg's rgb24 (uint8, H x W x 3) and returns it upscaled,
resized to the output size and converted to BT.709 limited-range YUV 4:4:4, planar uint8
(3 x OH x OW = FFmpeg's yuv444p), so all per-pixel work runs on the graphics card. The output
size is a placeholder that the app patches in before loading (`onnx::OUT_SIZE_SENTINEL`).

Two versions, because the two runtimes each refuse one resize: TensorRT-RTX has no
antialiased resize, and DirectML runs a cubic one on the CPU.
"""
import collections
import io
import pickle
import sys
import zipfile
from pathlib import Path

import numpy as np
import onnx
from onnx import TensorProto, helper, numpy_helper

SENTINEL_H, SENTINEL_W = 7_777_001, 7_777_002
OUT = Path(__file__).resolve().parent.parent / "assets" / "onnx"


OUTPUT_INFO = {
    "yuv": helper.make_tensor_value_info("yuv", TensorProto.UINT8, [3, "oh", "ow"]),
    "rgb24": helper.make_tensor_value_info("rgb24", TensorProto.UINT8, ["oh", "ow", 3]),
}


def pipeline(span: onnx.ModelProto, resize: dict | None, outputs=("yuv",)) -> onnx.ModelProto:
    """`span` wrapped to take rgb24 and give yuv444p ("yuv"), rgb24 ("rgb24"), or both. With
    `resize` None, the output stays at the model's own scale (FFmpeg resizes it), and the size
    needs no placeholder.

    Images use rgb24, because 8-bit limited-range YUV keeps only about 220 of the 256 grey
    levels, which bands in smooth skies. Each output costs time even when a run doesn't ask for
    it (SPAN at 4K: about 2 ms a frame, 15%), so video models have only "yuv"."""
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
    if resize is None:
        n.append(helper.make_node("Identity", ["y"], ["sized"]))
    else:
        i.append(numpy_helper.from_array(np.array([1, 3, SENTINEL_H, SENTINEL_W], np.int64), "out_size"))
        n.append(helper.make_node("Resize", ["y", "", "", "out_size"], ["sized"], **resize))
    i.append(numpy_helper.from_array(np.array(0, npf), "zero"))
    i.append(numpy_helper.from_array(np.array(1, npf), "one"))
    n.append(helper.make_node("Clip", ["sized", "zero", "one"], ["rgb_out"]))
    if "yuv" in outputs:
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
    if "rgb24" in outputs:
        # Round explicitly and clip again: runtimes differ on how a cast to uint8 rounds, and
        # TensorRT's turned 255.5 into 0 (white became black).
        i.append(numpy_helper.from_array(np.array(255, npf), "c255"))
        n.append(helper.make_node("Mul", ["rgb_out", "c255"], ["rgb_255"]))
        n.append(helper.make_node("Round", ["rgb_255"], ["rgb_r"]))
        n.append(helper.make_node("Clip", ["rgb_r", "zero", "c255"], ["rgb_round"]))
        n.append(helper.make_node("Squeeze", ["rgb_round", "axis0"], ["rgb_chw"]))
        n.append(helper.make_node("Transpose", ["rgb_chw"], ["rgb_hwc"], perm=[1, 2, 0]))
        n.append(helper.make_node("Cast", ["rgb_hwc"], ["rgb24"], to=TensorProto.UINT8))
    graph = helper.make_graph(
        n, g.name + "_pipeline",
        [helper.make_tensor_value_info("rgb", TensorProto.UINT8, ["h", "w", 3])],
        [OUTPUT_INFO[o] for o in outputs],
        i,
    )
    model = helper.make_model(graph, opset_imports=[helper.make_opsetid("", 18)], producer_name="video-upscaler")
    model.ir_version = 9
    onnx.checker.check_model(model)
    return model


# --- Real-ESRGAN x4plus (RRDBNet), from its .pth ----------------------------------------
# The .pth is read with a restricted unpickler that only builds arrays: nothing in the file can
# run code.
DTYPES = {"FloatStorage": np.float32, "HalfStorage": np.float16}


class _Storage:
    pass


def _rebuild_tensor(storage, offset, size, stride, *_):
    arr = storage.data
    return np.lib.stride_tricks.as_strided(arr[offset:], shape=size, strides=[s * arr.itemsize for s in stride]).copy()


class _SafeUnpickler(pickle.Unpickler):
    def __init__(self, f, zf, prefix):
        super().__init__(f)
        self.zf, self.prefix = zf, prefix

    def find_class(self, module, name):
        if (module, name) == ("torch._utils", "_rebuild_tensor_v2"):
            return _rebuild_tensor
        if (module, name) == ("collections", "OrderedDict"):
            return collections.OrderedDict
        if module == "torch" and name in DTYPES:
            return name
        raise pickle.UnpicklingError(f"refusing {module}.{name}")

    def persistent_load(self, pid):
        _, kind, key, _location, _numel = pid
        st = _Storage()
        st.data = np.frombuffer(self.zf.read(f"{self.prefix}/data/{key}"), dtype=DTYPES[kind])
        return st


def load_pth(path: Path) -> dict:
    zf = zipfile.ZipFile(path)
    pkl = next(n for n in zf.namelist() if n.endswith("data.pkl"))
    obj = _SafeUnpickler(io.BytesIO(zf.read(pkl)), zf, pkl[: -len("/data.pkl")]).load()
    for k in ("params_ema", "params"):
        if isinstance(obj, dict) and k in obj:
            obj = obj[k]
    return obj


def rrdbnet(sd: dict) -> onnx.ModelProto:
    """RRDBNet (64 features, 23 blocks, growth 32, 4x) in fp16, input "x" [1,3,h,w] in 0..1."""
    nodes, inits = [], []
    ft = TensorProto.FLOAT16
    counter = [0]

    def name(prefix):
        counter[0] += 1
        return f"{prefix}_{counter[0]}"

    def conv(x, key, act):
        w, b = f"{key}.weight", f"{key}.bias"
        if w not in [t.name for t in inits[-2:]]:
            inits.append(numpy_helper.from_array(sd[w].astype(np.float16), w))
            inits.append(numpy_helper.from_array(sd[b].astype(np.float16), b))
        y = name(key)
        nodes.append(helper.make_node("Conv", [x, w, b], [y], pads=[1, 1, 1, 1]))
        if act:
            z = name(key + "_act")
            nodes.append(helper.make_node("LeakyRelu", [y], [z], alpha=0.2))
            return z
        return y

    inits.append(numpy_helper.from_array(np.array(0.2, np.float16), "k02"))

    def scaled_add(a, residual):
        m = name("scaled")
        nodes.append(helper.make_node("Mul", [a, "k02"], [m]))
        out = name("sum")
        nodes.append(helper.make_node("Add", [m, residual], [out]))
        return out

    def rdb(x, key):
        feats = [x]
        for c in range(1, 6):
            if len(feats) == 1:
                inp = x
            else:
                inp = name("cat")
                nodes.append(helper.make_node("Concat", feats, [inp], axis=1))
            y = conv(inp, f"{key}.conv{c}", act=c < 5)
            feats.append(y)
        return scaled_add(feats[-1], x)

    def up2(x):
        y = name("up")
        nodes.append(helper.make_node("Resize", [x, "", "up_scales"], [y], mode="nearest"))
        return y

    inits.append(numpy_helper.from_array(np.array([1, 1, 2, 2], np.float32), "up_scales"))
    feat = conv("x", "conv_first", act=False)
    body = feat
    blocks = sorted({int(k.split(".")[1]) for k in sd if k.startswith("body.")})
    for b in blocks:
        h = body
        for r in (1, 2, 3):
            h = rdb(h, f"body.{b}.rdb{r}")
        body = scaled_add(h, body)
    body = conv(body, "conv_body", act=False)
    trunk = name("trunk")
    nodes.append(helper.make_node("Add", [feat, body], [trunk]))
    x = conv(up2(trunk), "conv_up1", act=True)
    x = conv(up2(x), "conv_up2", act=True)
    x = conv(x, "conv_hr", act=True)
    y = conv(x, "conv_last", act=False)
    nodes.append(helper.make_node("Identity", [y], ["y_out"]))
    graph = helper.make_graph(
        nodes, "realesrgan_x4plus",
        [helper.make_tensor_value_info("x", ft, [1, 3, "h", "w"])],
        [helper.make_tensor_value_info("y_out", ft, [1, 3, "oh", "ow"])],
        inits,
    )
    return helper.make_model(graph, opset_imports=[helper.make_opsetid("", 18)])


def main():
    if sys.argv[1] == "x4plus":
        # The Sharp style: Real-ESRGAN x4plus, one file for both runtimes (no resize inside).
        model = pipeline(rrdbnet(load_pth(Path(sys.argv[2]))), None, ("yuv", "rgb24"))
        onnx.checker.check_model(model)
        Path(sys.argv[3]).write_bytes(model.SerializeToString())
        print(sys.argv[3], Path(sys.argv[3]).stat().st_size)
        return
    if sys.argv[1] == "span2x":
        # Optional native 2x SPAN models for <=2x upscales (placed in models/ next to x4plus).
        span = Path(sys.argv[2])
        out_dir = Path(sys.argv[3]) if len(sys.argv) > 3 else OUT
        out_dir.mkdir(parents=True, exist_ok=True)
        for name, resize in [
            ("span2x-tensorrt.onnx", dict(mode="cubic", cubic_coeff_a=-0.5)),
            ("span2x-directml.onnx", dict(mode="linear", antialias=1)),
        ]:
            model = pipeline(onnx.load(span), resize)
            raw = model.SerializeToString()
            sentinel = np.array([1, 3, SENTINEL_H, SENTINEL_W], "<i8").tobytes()
            assert raw.count(sentinel) == 1, "the output-size placeholder must appear exactly once"
            (out_dir / name).write_bytes(raw)
            print(out_dir / name, len(raw))
        return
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
    # For images: no resize (FFmpeg does it), rgb24 out, one file for both runtimes.
    raw = pipeline(onnx.load(span), None, ("rgb24",)).SerializeToString()
    (OUT / "span4x-rgb.onnx").write_bytes(raw)
    print("span4x-rgb.onnx", len(raw))


if __name__ == "__main__":
    main()
