"""A stand-in for ComfyUI, to test Cubiculum from start to end without a graphics card.

    python scripts/fake_comfyui.py <folder> <ffmpeg.exe>

makes <folder>/ComfyUI and <folder>/models (empty files with the right names). Point `comfyui`
and `comfyui_models` in upscaler.toml at them, or set UPSCALER_FAKE_COMFY=<folder> for the tests
that use it.

It answers like ComfyUI, but every picture is one grey and every clip gets brighter by one step a
frame, starting at the brightness of the picture it was given. So a repeated, missing or wrong
frame shows in the numbers. What it was asked for is in <folder>/ComfyUI/log.jsonl.
"""

import json
import os
import subprocess
import sys
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HERE = os.path.dirname(os.path.abspath(__file__))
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


def setup(folder, ffmpeg):
    root = os.path.join(folder, "ComfyUI")
    os.makedirs(root, exist_ok=True)
    with open(__file__, encoding="utf-8") as me, open(os.path.join(root, "main.py"), "w", encoding="utf-8") as to:
        to.write(me.read())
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
        with open(os.path.join(HERE, "ffmpeg.txt"), encoding="utf-8") as f:
            self.ffmpeg = f.read()
        self.done = {}
        self.pictures = 0

    def grey(self, name):
        args = ["-v", "error", "-i", os.path.join(self.input, name), "-vf", "crop=2:2:iw/2:ih/2,format=rgb24", "-frames:v", "1", "-f", "rawvideo", "-"]
        return subprocess.run([self.ffmpeg, *args], capture_output=True, check=True).stdout[0]

    def run(self, workflow):
        nodes = [(key, n["class_type"], n["inputs"]) for key, n in workflow.items()]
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
        source = f"color=black:s={size[0]}x{size[1]}:r=16,format=gbrp,geq=r={start}+N:g={start}+N:b={start}+N"
        how = ["-pix_fmt", "rgb24"] if picture else ["-pix_fmt", "yuv420p", "-c:v", "libx264", "-crf", "5"]
        subprocess.run([self.ffmpeg, "-v", "error", "-y", "-f", "lavfi", "-i", source, "-frames:v", str(frames), *how, os.path.join(self.output, name)], check=True)
        texts = [v for _, _, i in nodes for k, v in i.items() if k in ("text", "prompt") and isinstance(v, str)]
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
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self):
            if self.path == "/system_stats":
                self.say({"system": {"comfyui_version": "stand-in"}})
            elif self.path == "/queue":
                self.say({"queue_running": [], "queue_pending": []})
            elif self.path.startswith("/history/"):
                key = self.path.rsplit("/", 1)[1]
                self.say({key: comfy.done[key]} if key in comfy.done else {})
            else:
                self.say({}, 404)

        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))) or b"{}")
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
    elif len(sys.argv) == 3:
        setup(sys.argv[1], sys.argv[2])
    else:
        sys.exit(__doc__)
