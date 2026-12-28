"""A stand-in for ComfyUI, to test Cubiculum from start to end without a graphics card.

    python scripts/fake_comfyui.py <folder> [ffmpeg.exe]

makes <folder>/ComfyUI and <folder>/models (empty files with the right names). Point `comfyui`
and `comfyui_models` in upscaler.toml at them, or set UPSCALER_FAKE_COMFY=<folder> for the tests
that use it.

It answers like ComfyUI 0.43.0, tracks `/free` (`unload_models`, `free_memory`) and `loaded_models`
in `GET /system_stats`, and supports deterministic fault injection for crash-recovery and OOM tests:
- `UPSCALER_FAKE_COMFY_OOM_ONCE=1` (or `__SIMULATE_OOM_ONCE__` / `__SIMULATE_OOM__` in prompt text)
  simulates a PyTorch/CUDA `OutOfMemoryError` in `/history/{id}`.
- `UPSCALER_FAKE_COMFY_CRASH_ONCE=1` (or `__SIMULATE_CRASH__` in prompt text) abruptly terminates
  the first server process (`os._exit(1)`) so automatic respawn can be verified.

Every picture is one grey and every clip gets brighter by one step a frame, starting at the
brightness of the picture it was given. What it was asked for is in <folder>/ComfyUI/log.jsonl.
"""

import json
import os
import struct
import subprocess
import sys
import uuid
import zlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HERE = os.path.dirname(os.path.abspath(__file__))
COMFYUI_VERSION = "0.43.0"
MODELS = [
    "diffusion_models/qwen_image_2.1_int8_convrot.safetensors",
    "diffusion_models/wan2.2_i2v_high_noise_14B_fp8_scaled.safetensors",
    "diffusion_models/wan2.2_i2v_low_noise_14B_fp8_scaled.safetensors",
    "diffusion_models/wan2.2_fun_vace_high_noise_14B_fp8_scaled.safetensors",
    "diffusion_models/wan2.2_fun_vace_low_noise_14B_fp8_scaled.safetensors",
    "text_encoders/qwen3vl_8b_int8_convrot.safetensors",
    "text_encoders/umt5_xxl_fp8_e4m3fn_scaled.safetensors",
    "vae/qwen_image_2.1_vae_bf16.safetensors",
    "vae/wan_2.1_vae.safetensors",
    "loras/wan2.2_i2v_lightx2v_4steps_lora_v1_high_noise.safetensors",
    "loras/wan2.2_i2v_lightx2v_4steps_lora_v1_low_noise.safetensors",
]


def tiny_png(grey):
    def chunk(tag, data):
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)

    ihdr = struct.pack(">IIBBBBB", 2, 2, 8, 2, 0, 0, 0)
    row = b"\x00" + bytes([grey, grey, grey]) * 2
    idat = zlib.compress(row * 2)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", idat) + chunk(b"IEND", b"")


def setup(folder, ffmpeg=""):
    root = os.path.join(folder, "ComfyUI")
    os.makedirs(root, exist_ok=True)
    with open(__file__, encoding="utf-8") as me, open(os.path.join(root, "main.py"), "w", encoding="utf-8") as to:
        to.write(me.read())
    if ffmpeg:
        with open(os.path.join(root, "ffmpeg.txt"), "w", encoding="utf-8") as f:
            f.write(os.path.abspath(ffmpeg))
    if not os.path.exists(os.path.join(root, ".venv")):
        subprocess.run([sys.executable, "-m", "venv", "--without-pip", os.path.join(root, ".venv")], check=True)
    for name in MODELS:
        file = os.path.join(folder, "models", name)
        os.makedirs(os.path.dirname(file), exist_ok=True)
        with open(file, "wb") as f:
            f.write((2).to_bytes(8, "little") + b"{}")


class Comfy:
    def __init__(self, given):
        value = lambda name: given[given.index(name) + 1]
        self.port, self.input, self.output = int(value("--port")), value("--input-directory"), value("--output-directory")
        ffmpeg_file = os.path.join(HERE, "ffmpeg.txt")
        self.ffmpeg = open(ffmpeg_file, encoding="utf-8").read().strip() if os.path.isfile(ffmpeg_file) else ""
        self.done = {}
        self.pictures = 0
        self.free_count = 0
        self.unload_count = 0
        self.free_memory_count = 0
        self.loaded_models = []
        self.oom_once = os.environ.get("UPSCALER_FAKE_COMFY_OOM_ONCE") == "1"
        self.crash_once_marker = os.path.join(HERE, ".crashed_once")
        self.oom_once_marker = os.path.join(HERE, ".oom_once")

    def note_loaded_models(self, nodes):
        found = []
        for _, kind, inputs in nodes:
            for key in ("unet_name", "ckpt_name", "clip_name", "vae_name", "model_name"):
                val = inputs.get(key)
                if isinstance(val, str) and val not in self.loaded_models and val not in found:
                    found.append(val)
        if not found and "mock_model.safetensors" not in self.loaded_models:
            found.append("mock_model.safetensors")
        self.loaded_models.extend(found)

    def free(self, body):
        unload = bool(body.get("unload_models"))
        free_mem = bool(body.get("free_memory"))
        self.free_count += 1
        if unload:
            self.unload_count += 1
            self.loaded_models.clear()
        if free_mem:
            self.free_memory_count += 1

    def should_crash(self, texts):
        if any("__SIMULATE_CRASH__" in t for t in texts):
            return True
        if os.environ.get("UPSCALER_FAKE_COMFY_CRASH_ONCE") == "1" and not os.path.exists(self.crash_once_marker):
            with open(self.crash_once_marker, "w", encoding="utf-8") as f:
                f.write("1")
            return True
        return False

    def should_oom(self, texts):
        if any("__SIMULATE_OOM__" in t for t in texts):
            return True
        if any("__SIMULATE_OOM_ONCE__" in t for t in texts) and not os.path.exists(self.oom_once_marker):
            with open(self.oom_once_marker, "w", encoding="utf-8") as f:
                f.write("1")
            return True
        if self.oom_once and not os.path.exists(self.oom_once_marker):
            self.oom_once = False
            with open(self.oom_once_marker, "w", encoding="utf-8") as f:
                f.write("1")
            return True
        return False

    def grey(self, name):
        if not self.ffmpeg or not os.path.isfile(self.ffmpeg):
            return 20
        args = ["-v", "error", "-i", os.path.join(self.input, name), "-vf", "crop=2:2:iw/2:ih/2,format=rgb24", "-frames:v", "1", "-f", "rawvideo", "-"]
        return subprocess.run([self.ffmpeg, *args], capture_output=True, check=True).stdout[0]

    def run(self, workflow):
        nodes = [(key, n["class_type"], n["inputs"]) for key, n in workflow.items()]
        texts = [v for _, _, i in nodes for k, v in i.items() if k in ("text", "prompt") and isinstance(v, str)]
        self.note_loaded_models(nodes)
        if self.should_crash(texts):
            os._exit(1)
        if self.should_oom(texts):
            return {
                "outputs": {},
                "status": {
                    "status_str": "error",
                    "messages": [
                        ["execution_start", {}],
                        [
                            "execution_error",
                            {
                                "node_type": "KSampler",
                                "exception_type": "torch.OutOfMemoryError",
                                "exception_message": "CUDA out of memory. Tried to allocate 2.50 GiB (GPU 0; 15.92 GiB total capacity; cudaMallocAsync)",
                                "traceback": [
                                    '  File "C:\\ComfyUI\\execution.py", line 328, in execute\n',
                                    '  File "C:\\ComfyUI\\nodes.py", line 1542, in sample\n',
                                ],
                            },
                        ],
                    ],
                },
            }
        text_node = next((key for key, kind, _ in nodes if kind in ("ShowText", "PreviewTextNode")), None)
        if text_node is not None and not any(kind.startswith("Save") for _, kind, _ in nodes):
            reply_text = texts[0] if texts else "ok"
            return {"outputs": {text_node: {"text": [reply_text]}}, "status": {"status_str": "success", "messages": []}}
        given = [i["image"] for _, kind, i in nodes if kind == "LoadImage"]
        save, saves = next((key, kind) for key, kind, _ in nodes if kind.startswith("Save"))
        picture = saves == "SaveImage"
        start = self.grey(given[0]) if given else 20
        if picture:
            # No two are the same: the gallery knows works by their contents.
            self.pictures += 1
            start = 20 + self.pictures * 7 % 100
        size = next(((i["width"], i["height"]) for _, _, i in nodes if isinstance(i.get("width"), int) and isinstance(i.get("height"), int)), (832, 480))
        frames = 1 if picture else next(i["length"] for _, _, i in nodes if isinstance(i.get("length"), int))
        name = uuid.uuid4().hex + (".png" if picture else ".mp4")
        out_path = os.path.join(self.output, name)
        if picture and (not self.ffmpeg or not os.path.isfile(self.ffmpeg)):
            with open(out_path, "wb") as f:
                f.write(tiny_png(start))
        else:
            source = f"color=black:s={size[0]}x{size[1]}:r=16,format=gbrp,geq=r={start}+N:g={start}+N:b={start}+N"
            how = ["-pix_fmt", "rgb24"] if picture else ["-pix_fmt", "yuv420p", "-c:v", "libx264", "-crf", "5"]
            subprocess.run([self.ffmpeg, "-v", "error", "-y", "-f", "lavfi", "-i", source, "-frames:v", str(frames), *how, out_path], check=True)
        with open(os.path.join(HERE, "log.jsonl"), "a", encoding="utf-8") as log:
            log.write(json.dumps({"saves": saves, "size": size, "frames": frames, "start": start, "pictures": len(given), "texts": texts}) + "\n")
        return {"outputs": {save: {"images": [{"filename": name, "subfolder": "", "type": "output"}]}}, "status": {"status_str": "success", "messages": []}}


def serve(comfy):
    class Answers(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def say(self, what, code=200):
            body = json.dumps(what).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self):
            if self.path == "/system_stats":
                self.say(
                    {
                        "system": {
                            "comfyui_version": COMFYUI_VERSION,
                            "free_count": comfy.free_count,
                            "unload_count": comfy.unload_count,
                            "free_memory_count": comfy.free_memory_count,
                            "loaded_models": list(comfy.loaded_models),
                        }
                    }
                )
            elif self.path == "/queue":
                self.say({"queue_running": [], "queue_pending": []})
            elif self.path.startswith("/history/"):
                key = self.path.rsplit("/", 1)[1]
                self.say({key: comfy.done[key]} if key in comfy.done else {})
            else:
                self.say({}, 404)

        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))) or b"{}")
            if self.path == "/free":
                comfy.free(body)
                return self.say({})
            if self.path != "/prompt":
                return self.say({})
            key = uuid.uuid4().hex
            try:
                comfy.done[key] = comfy.run(body["prompt"])
            except Exception as e:  # noqa: BLE001 - the app shows it, as it does ComfyUI's
                return self.say({"error": repr(e)}, 400)
            self.say({"prompt_id": key, "number": 1, "node_errors": {}})

    ThreadingHTTPServer(("127.0.0.1", comfy.port), Answers).serve_forever()


if __name__ == "__main__":
    if "--port" in sys.argv:
        serve(Comfy(sys.argv))
    elif len(sys.argv) in (2, 3):
        setup(sys.argv[1], sys.argv[2] if len(sys.argv) == 3 else "")
    else:
        sys.exit(__doc__)
