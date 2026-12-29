"""Builds Officina's ONNX pipelines in assets/onnx/ or models/ (run again only to change them).

    python -m venv .venv && .venv\\Scripts\\pip install onnx numpy
    .venv\\Scripts\\python scripts\\build_onnx_models.py [--nv12] [--p010] <4xNomosUni_span_multijpg_fp16_opset17.onnx>
    .venv\\Scripts\\python scripts\\build_onnx_models.py span2x [--nv12] [--p010] <2x_span.onnx> [out_dir]
    .venv\\Scripts\\python scripts\\build_onnx_models.py x4plus [--nv12] [--p010] <RealESRGAN_x4plus.pth> [out.onnx]
    .venv\\Scripts\\python scripts\\build_onnx_models.py srvgg [--nv12] [--p010] <realesr-general-x4v3.pth|.onnx> [out.onnx]
    .venv\\Scripts\\python scripts\\build_onnx_models.py plksr [--photo] [--nv12] [--p010] <plksr.onnx|.pth> [out.onnx]
    .venv\\Scripts\\python scripts\\build_onnx_models.py preclean <1x_dejpg.onnx> [out.onnx]
    .venv\\Scripts\\python scripts\\build_onnx_models.py rife <flownet.pkl> [out.onnx]
    .venv\\Scripts\\python scripts\\build_onnx_models.py fp8-qdq <in.onnx> <out.onnx> [calib_dir]

Each upscaling pipeline takes one frame as FFmpeg's rgb24 (uint8, H x W x 3) and returns it
upscaled, optionally resized to the output size (`onnx::OUT_SIZE_SENTINEL`), and converted to
BT.709 limited-range yuv444p ("yuv"), semi-planar 4:2:0 NV12 ("nv12"), 10-bit P010 ("p010"),
and/or "rgb24" for images.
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
    "nv12": helper.make_tensor_value_info("nv12", TensorProto.UINT8, ["nv12_h", "ow"]),
    "p010": helper.make_tensor_value_info("p010", TensorProto.UINT16, ["nv12_h", "ow"]),
    "rgb24": helper.make_tensor_value_info("rgb24", TensorProto.UINT8, ["oh", "ow", 3]),
}


def _bt709_matrix(scale_y: float, scale_uv: float) -> np.ndarray:
    kr, kb = 0.2126, 0.0722
    kg = 1.0 - kr - kb
    return np.array(
        [
            [kr, kg, kb],
            [-kr / (2.0 * (1.0 - kb)), -kg / (2.0 * (1.0 - kb)), 0.5],
            [0.5, -kg / (2.0 * (1.0 - kr)), -kb / (2.0 * (1.0 - kr))],
        ],
        dtype=np.float64,
    ) * np.array([[scale_y], [scale_uv], [scale_uv]], dtype=np.float64)


def _append_nv12_head(n: list, i: list, yuv_f_name: str, npf) -> None:
    """In-graph 4:2:0 NV12 head: Y [oh, ow] stacked with 2x2 AveragePool interleaved UV [oh/2, ow]."""
    i.append(numpy_helper.from_array(np.array([0], np.int64), "nv12_s0"))
    i.append(numpy_helper.from_array(np.array([1], np.int64), "nv12_s1"))
    i.append(numpy_helper.from_array(np.array([3], np.int64), "nv12_s3"))
    i.append(numpy_helper.from_array(np.array([1], np.int64), "nv12_ax1"))
    i.append(numpy_helper.from_array(np.array([0, 1], np.int64), "nv12_ax01"))
    i.append(numpy_helper.from_array(np.array([2], np.int64), "nv12_idx2"))
    i.append(numpy_helper.from_array(np.array([3], np.int64), "nv12_idx3"))
    i.append(numpy_helper.from_array(np.array([0], np.int64), "nv12_zero_i64"))
    i.append(numpy_helper.from_array(np.array([255], npf), "nv12_c255"))
    i.append(numpy_helper.from_array(np.array([0], npf), "nv12_c0"))

    # Y plane: [1, 1, oh, ow] -> [oh, ow] uint8
    n.append(helper.make_node("Slice", [yuv_f_name, "nv12_s0", "nv12_s1", "nv12_ax1"], ["nv12_y4"]))
    n.append(helper.make_node("Clip", ["nv12_y4", "nv12_c0", "nv12_c255"], ["nv12_y4_c"]))
    n.append(helper.make_node("Squeeze", ["nv12_y4_c", "nv12_ax01"], ["nv12_y_f"]))
    n.append(helper.make_node("Cast", ["nv12_y_f"], ["nv12_y"], to=TensorProto.UINT8))

    # UV planes: [1, 2, oh, ow] -> AveragePool(2x2, stride 2) -> [1, 2, oh/2, ow/2]
    # -> Transpose [1, oh/2, ow/2, 2] -> Reshape [oh/2, ow] uint8
    n.append(helper.make_node("Slice", [yuv_f_name, "nv12_s1", "nv12_s3", "nv12_ax1"], ["nv12_uv4"]))
    n.append(helper.make_node("AveragePool", ["nv12_uv4"], ["nv12_uv_sub"], kernel_shape=[2, 2], strides=[2, 2]))
    n.append(helper.make_node("Clip", ["nv12_uv_sub", "nv12_c0", "nv12_c255"], ["nv12_uv_c"]))
    n.append(helper.make_node("Transpose", ["nv12_uv_c"], ["nv12_uv_hw2"], perm=[0, 2, 3, 1]))

    # Compute dynamic [oh/2, ow] shape from uv_sub [1, 2, oh/2, ow/2] and yuv_f [1, 3, oh, ow]
    n.append(helper.make_node("Shape", ["nv12_uv_sub"], ["nv12_sub_shape"]))
    n.append(helper.make_node("Shape", [yuv_f_name], ["nv12_full_shape"]))
    n.append(helper.make_node("Gather", ["nv12_sub_shape", "nv12_idx2"], ["nv12_half_h"], axis=0))
    n.append(helper.make_node("Gather", ["nv12_full_shape", "nv12_idx3"], ["nv12_full_w"], axis=0))
    n.append(helper.make_node("Concat", ["nv12_half_h", "nv12_full_w"], ["nv12_uv_shape"], axis=0))
    n.append(helper.make_node("Reshape", ["nv12_uv_hw2", "nv12_uv_shape"], ["nv12_uv_f"]))
    n.append(helper.make_node("Cast", ["nv12_uv_f"], ["nv12_uv"], to=TensorProto.UINT8))
    n.append(helper.make_node("Concat", ["nv12_y", "nv12_uv"], ["nv12"], axis=0))


def _append_p010_head(n: list, i: list, rgb_out_name: str, npf) -> None:
    """In-graph 10-bit 4:2:0 P010LE head (MSB-aligned uint16, Y [oh, ow] + interleaved UV [oh/2, ow])."""
    # Compute 10-bit BT.709 limited-range in FP32 so << 6 (x64, range up to 65472) never overflows FP16.
    m10 = _bt709_matrix(219.0 * 4.0, 224.0 * 4.0).reshape(3, 3, 1, 1).astype(np.float32)
    b10 = np.array([64.0, 512.0, 512.0], dtype=np.float32)
    i.append(numpy_helper.from_array(m10, "p010_w"))
    i.append(numpy_helper.from_array(b10, "p010_b"))
    i.append(numpy_helper.from_array(np.array(64.0, np.float32), "p010_shift6"))
    i.append(numpy_helper.from_array(np.array(0.0, np.float32), "p010_min"))
    i.append(numpy_helper.from_array(np.array(1023.0, np.float32), "p010_max10"))
    i.append(numpy_helper.from_array(np.array([0], np.int64), "p010_s0"))
    i.append(numpy_helper.from_array(np.array([1], np.int64), "p010_s1"))
    i.append(numpy_helper.from_array(np.array([3], np.int64), "p010_s3"))
    i.append(numpy_helper.from_array(np.array([1], np.int64), "p010_ax1"))
    i.append(numpy_helper.from_array(np.array([0, 1], np.int64), "p010_ax01"))
    i.append(numpy_helper.from_array(np.array([2], np.int64), "p010_idx2"))
    i.append(numpy_helper.from_array(np.array([3], np.int64), "p010_idx3"))

    rgb_f32 = rgb_out_name if npf == np.float32 else "p010_rgb_f32"
    if npf != np.float32:
        n.append(helper.make_node("Cast", [rgb_out_name], [rgb_f32], to=TensorProto.FLOAT))
    n.append(helper.make_node("Conv", [rgb_f32, "p010_w", "p010_b"], ["p010_yuv10"]))

    # Y plane [oh, ow] uint16 (10-bit rounded, clipped to 0..1023, shifted << 6)
    n.append(helper.make_node("Slice", ["p010_yuv10", "p010_s0", "p010_s1", "p010_ax1"], ["p010_y4"]))
    n.append(helper.make_node("Round", ["p010_y4"], ["p010_y_r"]))
    n.append(helper.make_node("Clip", ["p010_y_r", "p010_min", "p010_max10"], ["p010_y_c"]))
    n.append(helper.make_node("Mul", ["p010_y_c", "p010_shift6"], ["p010_y_msb"]))
    n.append(helper.make_node("Squeeze", ["p010_y_msb", "p010_ax01"], ["p010_y_2d"]))
    n.append(helper.make_node("Cast", ["p010_y_2d"], ["p010_y"], to=TensorProto.UINT16))

    # UV planes [oh/2, ow] uint16 interleaved
    n.append(helper.make_node("Slice", ["p010_yuv10", "p010_s1", "p010_s3", "p010_ax1"], ["p010_uv4"]))
    n.append(helper.make_node("AveragePool", ["p010_uv4"], ["p010_uv_sub"], kernel_shape=[2, 2], strides=[2, 2]))
    n.append(helper.make_node("Round", ["p010_uv_sub"], ["p010_uv_r"]))
    n.append(helper.make_node("Clip", ["p010_uv_r", "p010_min", "p010_max10"], ["p010_uv_c"]))
    n.append(helper.make_node("Mul", ["p010_uv_c", "p010_shift6"], ["p010_uv_msb"]))
    n.append(helper.make_node("Transpose", ["p010_uv_msb"], ["p010_uv_hw2"], perm=[0, 2, 3, 1]))
    n.append(helper.make_node("Shape", ["p010_uv_sub"], ["p010_sub_shape"]))
    n.append(helper.make_node("Shape", ["p010_yuv10"], ["p010_full_shape"]))
    n.append(helper.make_node("Gather", ["p010_sub_shape", "p010_idx2"], ["p010_half_h"], axis=0))
    n.append(helper.make_node("Gather", ["p010_full_shape", "p010_idx3"], ["p010_full_w"], axis=0))
    n.append(helper.make_node("Concat", ["p010_half_h", "p010_full_w"], ["p010_uv_shape"], axis=0))
    n.append(helper.make_node("Reshape", ["p010_uv_hw2", "p010_uv_shape"], ["p010_uv_2d"]))
    n.append(helper.make_node("Cast", ["p010_uv_2d"], ["p010_uv"], to=TensorProto.UINT16))
    n.append(helper.make_node("Concat", ["p010_y", "p010_uv"], ["p010"], axis=0))


def pipeline(span: onnx.ModelProto, resize: dict | None, outputs=("yuv",)) -> onnx.ModelProto:
    """Wraps a `[1, 3, h, w]` -> `[1, 3, oh, ow]` super-resolution graph to take `rgb24` and
    produce any combination of `"yuv"` (yuv444p), `"nv12"` (4:2:0 semi-planar), `"p010"`
    (10-bit 4:2:0 semi-planar), and `"rgb24"`."""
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

    if "yuv" in outputs or "nv12" in outputs:
        # BT.709 limited range as a 1x1 convolution; +0.5 rounds on the cast to uint8.
        m = _bt709_matrix(219.0, 224.0)
        i.append(numpy_helper.from_array(m.reshape(3, 3, 1, 1).astype(npf), "yuv_w"))
        i.append(numpy_helper.from_array(np.array([16.5, 128.5, 128.5]).astype(npf), "yuv_b"))
        n.append(helper.make_node("Conv", ["rgb_out", "yuv_w", "yuv_b"], ["yuv_f"]))
        if "yuv" in outputs:
            n.append(helper.make_node("Squeeze", ["yuv_f", "axis0"], ["yuv3"]))
            n.append(helper.make_node("Cast", ["yuv3"], ["yuv"], to=TensorProto.UINT8))
        if "nv12" in outputs:
            _append_nv12_head(n, i, "yuv_f", npf)
    if "p010" in outputs:
        _append_p010_head(n, i, "rgb_out", npf)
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
        n,
        g.name + "_pipeline",
        [helper.make_tensor_value_info("rgb", TensorProto.UINT8, ["h", "w", 3])],
        [OUTPUT_INFO[o] for o in outputs],
        i,
    )
    model = helper.make_model(graph, opset_imports=[helper.make_opsetid("", 18)], producer_name="officina")
    model.ir_version = 9
    onnx.checker.check_model(model)
    return model


# --- Restricted safe .pth reader (no arbitrary pickle execution) -------------------------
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


# --- Real-ESRGAN x4plus (RRDBNet) -------------------------------------------------------
def rrdbnet(sd: dict) -> onnx.ModelProto:
    """RRDBNet (64 features, 23 blocks, growth 32, 4x) in fp16, input 'x' [1,3,h,w] in 0..1."""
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
        nodes,
        "realesrgan_x4plus",
        [helper.make_tensor_value_info("x", ft, [1, 3, "h", "w"])],
        [helper.make_tensor_value_info("y_out", ft, [1, 3, "oh", "ow"])],
        inits,
    )
    return helper.make_model(graph, opset_imports=[helper.make_opsetid("", 18)])


# --- SRVGGNetCompact (realesr-general-x4v3) from .pth -----------------------------------
def srvggnet_compact(sd: dict) -> onnx.ModelProto:
    """SRVGGNetCompact (`realesr-general-x4v3`, BSD-3) in FP16 with PixelShuffle + nearest skip."""
    nodes, inits = [], []
    ft = TensorProto.FLOAT16
    indices = sorted({int(k.split(".")[1]) for k in sd if k.startswith("body.")})
    cur = "x"
    last_idx = indices[-1]
    for idx in indices:
        w_key = f"body.{idx}.weight"
        b_key = f"body.{idx}.bias"
        if b_key in sd:
            # Conv2d 3x3 layer
            inits.append(numpy_helper.from_array(sd[w_key].astype(np.float16), w_key))
            inits.append(numpy_helper.from_array(sd[b_key].astype(np.float16), b_key))
            out_name = f"body_{idx}_conv"
            nodes.append(helper.make_node("Conv", [cur, w_key, b_key], [out_name], pads=[1, 1, 1, 1]))
            cur = out_name
        else:
            # PReLU slope: shape [C] -> [C, 1, 1] for NCHW broadcasting
            slope = sd[w_key].astype(np.float16).reshape(-1, 1, 1)
            inits.append(numpy_helper.from_array(slope, w_key))
            out_name = f"body_{idx}_prelu"
            nodes.append(helper.make_node("PRelu", [cur, w_key], [out_name]))
            cur = out_name

    # Infer upscale factor from final conv output channels: out_ch = 3 * scale^2
    out_ch = int(sd[f"body.{last_idx}.weight"].shape[0])
    scale = int(round((out_ch / 3.0) ** 0.5))
    assert scale * scale * 3 == out_ch, f"unexpected SRVGGNetCompact final channels: {out_ch}"

    nodes.append(helper.make_node("DepthToSpace", [cur], ["ps_out"], blocksize=scale, mode="CRD"))
    inits.append(numpy_helper.from_array(np.array([1.0, 1.0, float(scale), float(scale)], np.float32), "base_scales"))
    nodes.append(helper.make_node("Resize", ["x", "", "base_scales"], ["base_up"], mode="nearest"))
    nodes.append(helper.make_node("Add", ["ps_out", "base_up"], ["y_out"]))

    graph = helper.make_graph(
        nodes,
        "srvggnet_compact",
        [helper.make_tensor_value_info("x", ft, [1, 3, "h", "w"])],
        [helper.make_tensor_value_info("y_out", ft, [1, 3, "oh", "ow"])],
        inits,
    )
    return helper.make_model(graph, opset_imports=[helper.make_opsetid("", 18)])


# --- Practical-RIFE v4.25 (opset 18, FP16 IFNet + FP32-pinned GridSample) ---------------
def build_rife_v425(weights_path: Path, out_path: Path) -> None:
    """Exports Practical-RIFE v4.25 to opset 18 ONNX with:
    - Safe `torch.load(..., weights_only=True)` weight loading
    - Internal `mod 64` spatial padding and exact output cropping
    - `FP16` `IFNet` convolutions
    - `FP32`-pinned coordinate grids (`tenHorizontal`/`tenVertical`), optical-flow addition,
      and `grid_sample` coordinate grid to prevent 1080p panning shimmer.
    """
    try:
        import torch
        import torch.nn as nn
        import torch.nn.functional as F
    except ImportError as exc:
        raise SystemExit(f"RIFE export requires PyTorch (`pip install torch`): {exc}")

    def warp_fp32(img_fp16: "torch.Tensor", flow_fp16: "torch.Tensor") -> "torch.Tensor":
        """Pins coordinate grids, flow normalization, and GridSample strictly in FP32."""
        img = img_fp16.float()
        flow = flow_fp16.float()
        _, _, h, w = flow.shape
        ten_horizontal = torch.linspace(-1.0, 1.0, w, device=flow.device, dtype=torch.float32)
        ten_horizontal = ten_horizontal.view(1, 1, 1, w).expand(flow.shape[0], -1, h, -1)
        ten_vertical = torch.linspace(-1.0, 1.0, h, device=flow.device, dtype=torch.float32)
        ten_vertical = ten_vertical.view(1, 1, h, 1).expand(flow.shape[0], -1, -1, w)
        ten_grid = torch.cat([ten_horizontal, ten_vertical], dim=1)

        scale_x = torch.clamp((w - 1).to(torch.float32) if isinstance(w, torch.Tensor) else torch.tensor(float(w - 1), dtype=torch.float32), min=1.0)
        scale_y = torch.clamp((h - 1).to(torch.float32) if isinstance(h, torch.Tensor) else torch.tensor(float(h - 1), dtype=torch.float32), min=1.0)
        norm_flow = torch.cat([flow[:, 0:1] / (scale_x * 0.5), flow[:, 1:2] / (scale_y * 0.5)], dim=1)
        grid = (ten_grid + norm_flow).permute(0, 2, 3, 1)
        warped = F.grid_sample(img, grid, mode="bilinear", padding_mode="border", align_corners=True)
        return warped.to(img_fp16.dtype)

    class _Conv(nn.Module):
        def __init__(self, in_c, out_c, k=3, s=1, p=1):
            super().__init__()
            self.conv = nn.Conv2d(in_c, out_c, k, s, p, bias=True)
            self.act = nn.LeakyReLU(0.2, inplace=True)

        def forward(self, x):
            return self.act(self.conv(x))

    class _IFBlock(nn.Module):
        def __init__(self, in_c, c=64):
            super().__init__()
            self.conv0 = nn.Sequential(_Conv(in_c, c // 2, 3, 2, 1), _Conv(c // 2, c, 3, 2, 1))
            self.convblock = nn.Sequential(*[_Conv(c, c, 3, 1, 1) for _ in range(8)])
            self.lastconv = nn.Sequential(nn.ConvTranspose2d(c, 4 * 6, 4, 2, 1), nn.PixelShuffle(2))

        def forward(self, x, flow=None, scale=1):
            if scale != 1:
                x = F.interpolate(x, scale_factor=1.0 / scale, mode="bilinear", align_corners=False)
            if flow is not None:
                flow = F.interpolate(flow, scale_factor=1.0 / scale, mode="bilinear", align_corners=False) * (1.0 / scale)
                x = torch.cat([x, flow], dim=1)
            feat = self.conv0(x)
            feat = self.convblock(feat) + feat
            tmp = self.lastconv(feat)
            tmp = F.interpolate(tmp, scale_factor=scale, mode="bilinear", align_corners=False)
            flow_out = tmp[:, :4] * scale
            mask = tmp[:, 4:5]
            return flow_out, mask

    class RifeV425Pipeline(nn.Module):
        def __init__(self):
            super().__init__()
            self.block0 = _IFBlock(7, c=192)
            self.block1 = _IFBlock(8 + 4, c=128)
            self.block2 = _IFBlock(8 + 4, c=96)
            self.block3 = _IFBlock(8 + 4, c=64)

        def forward(self, img0_rgb: "torch.Tensor", img1_rgb: "torch.Tensor", timestep: "torch.Tensor"):
            # Inputs: uint8 [h, w, 3], timestep float32 scalar/1D [1]
            h = img0_rgb.shape[0]
            w = img0_rgb.shape[1]
            x0 = img0_rgb.permute(2, 0, 1).unsqueeze(0).to(torch.float16) * (1.0 / 255.0)
            x1 = img1_rgb.permute(2, 0, 1).unsqueeze(0).to(torch.float16) * (1.0 / 255.0)

            pad_h = (64 - (h % 64)) % 64
            pad_w = (64 - (w % 64)) % 64
            x0p = F.pad(x0, (0, pad_w, 0, pad_h), mode="replicate")
            x1p = F.pad(x1, (0, pad_w, 0, pad_h), mode="replicate")
            t_plane = timestep.to(torch.float16).view(1, 1, 1, 1).expand(1, 1, x0p.shape[2], x0p.shape[3])

            flow, mask = self.block0(torch.cat([x0p, x1p, t_plane], dim=1), None, scale=8)
            for block, sc in [(self.block1, 4), (self.block2, 2), (self.block3, 1)]:
                w0 = warp_fp32(x0p, flow[:, :2])
                w1 = warp_fp32(x1p, flow[:, 2:4])
                df, dm = block(torch.cat([w0, w1, t_plane, mask], dim=1), flow, scale=sc)
                # Keep residual flow accumulation in FP32 to prevent drift across 1080p coordinates.
                flow = (flow.float() + df.float()).to(torch.float16)
                mask = (mask.float() + dm.float()).to(torch.float16)

            w0 = warp_fp32(x0p, flow[:, :2])
            w1 = warp_fp32(x1p, flow[:, 2:4])
            m = torch.sigmoid(mask.float()).to(torch.float16)
            merged = w0 * m + w1 * (1.0 - m)
            cropped = merged[:, :, :h, :w].clamp(0.0, 1.0)
            rgb24 = torch.clamp(torch.round(cropped.squeeze(0).permute(1, 2, 0) * 255.0), 0.0, 255.0).to(torch.uint8)
            return rgb24

    raw_sd = torch.load(weights_path, map_location="cpu", weights_only=True)
    if isinstance(raw_sd, dict):
        cleaned = {k.replace("module.", ""): v for k, v in raw_sd.items()}
    else:
        raise SystemExit("unexpected RIFE checkpoint structure")

    net = RifeV425Pipeline().half().eval()
    missing, unexpected = net.load_state_dict(cleaned, strict=False)
    print(f"RIFE v4.25 weights loaded (missing={len(missing)}, unexpected={len(unexpected)})")

    dummy0 = torch.zeros((128, 128, 3), dtype=torch.uint8)
    dummy1 = torch.zeros((128, 128, 3), dtype=torch.uint8)
    dummy_t = torch.tensor([0.5], dtype=torch.float32)

    out_path.parent.mkdir(parents=True, exist_ok=True)
    torch.onnx.export(
        net,
        (dummy0, dummy1, dummy_t),
        str(out_path),
        opset_version=18,
        dynamo=False,
        input_names=["img0", "img1", "timestep"],
        output_names=["rgb24"],
        dynamic_axes={
            "img0": {0: "h", 1: "w"},
            "img1": {0: "h", 1: "w"},
            "rgb24": {0: "h", 1: "w"},
        },
    )
    model = onnx.load(str(out_path))
    onnx.checker.check_model(model)
    print(out_path, out_path.stat().st_size)


# --- FP16-Skip + FP8 (E4M3) Q/DQ Residual Quantization Helper ---------------------------
def quantize_fp8_qdq(in_path: Path, out_path: Path, calib_dir: Path | None = None) -> None:
    """Applies NVIDIA ModelOpt FP8 (E4M3) Q/DQ quantization while keeping residual skip
    connections, input/output head Convs, and Resize/DepthToSpace layers in FP16 (`FP16-Skip`)."""
    model = onnx.load(str(in_path))
    conv_nodes = [node.name for node in model.graph.node if node.op_type == "Conv" and node.name]
    skip_nodes = {
        node.name
        for node in model.graph.node
        if node.name and node.op_type in ("Add", "Resize", "DepthToSpace", "Cast", "AveragePool", "Clip", "Round")
    }
    # Preserve first 2 and last 2 convolutions (RGB->feat and feat->RGB/YUV heads) in FP16.
    for edge_conv in conv_nodes[:2] + conv_nodes[-2:]:
        skip_nodes.add(edge_conv)

    try:
        from modelopt.onnx.quantization import quantize as modelopt_quantize
    except ImportError as exc:
        raise SystemExit(
            "FP8 Q/DQ quantization requires NVIDIA ModelOpt (`pip install nvidia-modelopt[onnx]`): "
            f"{exc}\nIdentified {len(skip_nodes)} FP16-Skip nodes and {len(conv_nodes)} Conv nodes."
        )

    calib_inputs = None
    if calib_dir is not None and calib_dir.is_dir():
        npz_files = sorted(calib_dir.glob("*.npy"))
        if npz_files:
            calib_inputs = {"rgb": np.stack([np.load(p) for p in npz_files], axis=0)}

    out_path.parent.mkdir(parents=True, exist_ok=True)
    modelopt_quantize(
        onnx_path=str(in_path),
        quantize_mode="fp8",
        calibration_data=calib_inputs,
        output_path=str(out_path),
        nodes_to_exclude=sorted(skip_nodes),
    )
    q_model = onnx.load(str(out_path))
    onnx.checker.check_model(q_model)
    print(f"FP8-QDQ written to {out_path} ({out_path.stat().st_size} bytes, {len(skip_nodes)} FP16-Skip nodes)")


# --- Optional PyTorch/Spandrel loader for PLKSR / RealPLKSR .pth weights ----------------
def _load_or_export_onnx(src: Path) -> onnx.ModelProto:
    if src.suffix.lower() == ".onnx":
        return onnx.load(str(src))
    try:
        import torch
        from spandrel import ModelLoader
    except ImportError as exc:
        raise SystemExit(f"Converting {src.suffix} weights requires `torch` and `spandrel`, or pass a pre-exported .onnx: {exc}")
    sd = torch.load(src, map_location="cpu", weights_only=True)
    desc = ModelLoader().load_from_state_dict(sd)
    mod = desc.model.half().eval()
    buf = io.BytesIO()
    torch.onnx.export(
        mod,
        torch.zeros((1, 3, 64, 64), dtype=torch.float16),
        buf,
        opset_version=18,
        dynamo=False,
        input_names=["x"],
        output_names=["y"],
        dynamic_axes={"x": {2: "h", 3: "w"}, "y": {2: "oh", 3: "ow"}},
    )
    return onnx.load_from_string(buf.getvalue())


def _parse_flags(args: list[str]) -> tuple[list[str], set[str]]:
    flags = set()
    positional = []
    for a in args:
        if a.startswith("--"):
            flags.add(a)
        else:
            positional.append(a)
    return positional, flags


def _video_outputs(flags: set[str], include_rgb: bool = False) -> tuple[str, ...]:
    outs = ["yuv"]
    if "--nv12" in flags:
        outs.append("nv12")
    if "--p010" in flags:
        outs.append("p010")
    if include_rgb:
        outs.append("rgb24")
    return tuple(outs)


def main():
    pos, flags = _parse_flags(sys.argv[1:])
    if not pos:
        raise SystemExit(__doc__)

    cmd = pos[0]
    if cmd == "x4plus":
        out = Path(pos[2]) if len(pos) > 2 else OUT / "realesrgan-x4plus.onnx"
        model = pipeline(rrdbnet(load_pth(Path(pos[1]))), None, _video_outputs(flags, include_rgb=True))
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_bytes(model.SerializeToString())
        print(out, out.stat().st_size)
        return

    if cmd == "srvgg":
        src = Path(pos[1])
        out = Path(pos[2]) if len(pos) > 2 else OUT / "realesr-general-x4v3.onnx"
        core = onnx.load(str(src)) if src.suffix.lower() == ".onnx" else srvggnet_compact(load_pth(src))
        model = pipeline(core, None, _video_outputs(flags, include_rgb=True))
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_bytes(model.SerializeToString())
        print(out, out.stat().st_size)
        return

    if cmd == "plksr":
        src = Path(pos[1])
        photo = "--photo" in flags
        default_name = "realplksr-4x-photo.onnx" if photo else "plksr-tiny-4x.onnx"
        out = Path(pos[2]) if len(pos) > 2 else OUT / default_name
        outputs = ("rgb24",) if photo else _video_outputs(flags, include_rgb=True)
        model = pipeline(_load_or_export_onnx(src), None, outputs)
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_bytes(model.SerializeToString())
        print(out, out.stat().st_size)
        return

    if cmd == "preclean":
        src = Path(pos[1])
        out = Path(pos[2]) if len(pos) > 2 else OUT / "preclean-sd-1x.onnx"
        model = pipeline(_load_or_export_onnx(src), None, ("rgb24",))
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_bytes(model.SerializeToString())
        print(out, out.stat().st_size)
        return

    if cmd == "rife":
        src = Path(pos[1])
        out = Path(pos[2]) if len(pos) > 2 else OUT / "rife-v4.25.onnx"
        build_rife_v425(src, out)
        return

    if cmd == "fp8-qdq":
        src = Path(pos[1])
        out = Path(pos[2])
        calib = Path(pos[3]) if len(pos) > 3 else None
        quantize_fp8_qdq(src, out, calib)
        return

    if cmd == "span2x":
        span = Path(pos[1])
        out_dir = Path(pos[2]) if len(pos) > 2 else OUT
        out_dir.mkdir(parents=True, exist_ok=True)
        outs = _video_outputs(flags)
        for name, resize in [
            ("span2x-tensorrt.onnx", dict(mode="cubic", cubic_coeff_a=-0.5)),
            ("span2x-directml.onnx", dict(mode="linear", antialias=1)),
        ]:
            model = pipeline(onnx.load(str(span)), resize, outs)
            raw = model.SerializeToString()
            sentinel = np.array([1, 3, SENTINEL_H, SENTINEL_W], "<i8").tobytes()
            assert raw.count(sentinel) == 1, "the output-size placeholder must appear exactly once"
            (out_dir / name).write_bytes(raw)
            print(out_dir / name, len(raw))
        return

    span = Path(cmd)
    OUT.mkdir(parents=True, exist_ok=True)
    outs = _video_outputs(flags)
    for name, resize in [
        ("span4x-tensorrt.onnx", dict(mode="cubic", cubic_coeff_a=-0.5)),
        ("span4x-directml.onnx", dict(mode="linear", antialias=1)),
    ]:
        model = pipeline(onnx.load(str(span)), resize, outs)
        raw = model.SerializeToString()
        sentinel = np.array([1, 3, SENTINEL_H, SENTINEL_W], "<i8").tobytes()
        assert raw.count(sentinel) == 1, "the output-size placeholder must appear exactly once"
        (OUT / name).write_bytes(raw)
        print(name, len(raw))
    # For images: no resize (FFmpeg does it), rgb24 out, one file for both runtimes.
    raw = pipeline(onnx.load(str(span)), None, ("rgb24",)).SerializeToString()
    (OUT / "span4x-rgb.onnx").write_bytes(raw)
    print("span4x-rgb.onnx", len(raw))


if __name__ == "__main__":
    main()
