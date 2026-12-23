"""Upscaler's own node: doubles a clip's frame rate, streaming it through FFmpeg.

ComfyUI's nodes hold a whole clip in memory and save it with a slow encoder. This one uses the
same model but reads frames from one FFmpeg and writes them to another. What to run is in a
file that Upscaler puts next to this one: a prompt can only name that file.
"""

import ctypes
import json
import os
import queue
import subprocess
import threading

import numpy as np
import torch
from tqdm import tqdm

from comfy import model_management

HERE = os.path.dirname(os.path.abspath(__file__))


def stop_with(pid):
    """Ends this ComfyUI when the program that started it is gone, however it went."""
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.OpenProcess.restype = ctypes.c_void_p
    kernel.WaitForSingleObject.argtypes = [ctypes.c_void_p, ctypes.c_uint32]
    program = kernel.OpenProcess(0x00100000, False, pid)  # SYNCHRONIZE
    if program:
        kernel.WaitForSingleObject(program, 0xFFFFFFFF)
        os._exit(0)


if os.name == "nt" and os.environ.get("UPSCALER_PID", "").isdigit():
    threading.Thread(target=stop_with, args=(int(os.environ["UPSCALER_PID"]),), daemon=True).start()


def look(frame):
    """A quarter-size picture (0 to 100), and how much of it has each of 512 colours."""
    small = torch.nn.functional.avg_pool2d(frame.float(), 4)[0]
    r, g, b = (small.clamp(0, 1) * 7.999).long()
    colours = torch.bincount((r * 64 + g * 8 + b).flatten(), minlength=512).float()
    return small * 100.0, colours / colours.sum()


def compare(a, b):
    """How much two pictures differ, place by place (0 to 100) and in their colours (0 to 1)."""
    return torch.stack([(a[0] - b[0]).abs().mean((1, 2)).max(), (a[1] - b[1]).abs().sum() / 2]).tolist()


def is_cut(moves, moved, colours):
    """Whether another scene began. Fast movement changes every place but hardly the colours;
    a cut within one scene changes them less, but jumps out from the movement before it."""
    return colours > 0.4 or (colours > 0.2 and min(moves, abs(moves - moved)) > 15.0)


class UpscalerSmooth:
    @classmethod
    def INPUT_TYPES(cls):
        return {"required": {"interp_model": ("INTERP_MODEL",), "job": ("STRING", {"default": ""}), "run": ("FLOAT", {"default": 0.0, "min": 0.0, "max": 1e18})}}

    RETURN_TYPES = ()
    FUNCTION = "smooth"
    OUTPUT_NODE = True
    CATEGORY = "video"

    def smooth(self, interp_model, job, run):
        if not job.isalnum():
            raise ValueError("not a job of Upscaler's")
        with open(os.path.join(HERE, job + ".json"), encoding="utf-8") as f:
            todo = json.load(f)
        width, height, count, deep = todo["width"], todo["height"], todo["count"], todo["deep"]
        kind, top = (np.uint16, 65535.0) if deep else (np.uint8, 255.0)
        size = width * height * 3 * (2 if deep else 1)

        model = interp_model.model
        device, dtype = interp_model.load_device, interp_model.model_dtype()
        model_management.load_models_gpu([interp_model], memory_required=model.memory_used_forward((1, height, width, 3), dtype))
        align = getattr(model, "pad_align", 1)
        pad = (0, -width % align, 0, -height % align)

        def upload(raw):
            flat = np.frombuffer(raw, dtype=kind).reshape(1, height, width, 3)
            t = torch.from_numpy(flat.astype(np.int32) if deep else flat)
            t = t.to(device).permute(0, 3, 1, 2).to(torch.float32) / top
            return t, torch.nn.functional.pad(t, pad, mode="replicate").to(dtype)

        def download(t):
            t = (t[0, :, :height, :width].float().clamp(0, 1) * top).round()
            t = t.permute(1, 2, 0).to(torch.int32 if deep else torch.uint8).cpu().numpy()
            return t.astype(np.uint16).tobytes() if deep else t.tobytes()

        flags = getattr(subprocess, "CREATE_NO_WINDOW", 0)
        errors = os.path.join(HERE, job + ".log")
        with open(errors, "wb") as log:
            dec = subprocess.Popen(todo["decode"], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=log, cwd=todo["folder"], creationflags=flags, bufsize=0)
            enc = subprocess.Popen(todo["encode"], stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=log, cwd=todo["folder"], creationflags=flags, bufsize=0)
        frames, made = queue.Queue(4), queue.Queue(8)
        failed = []

        def read():
            try:
                while True:
                    raw = bytearray(size)
                    view, got = memoryview(raw), 0
                    while got < size:
                        n = dec.stdout.readinto(view[got:])
                        if not n:
                            break
                        got += n
                    if got < size:
                        break
                    frames.put(raw)
            finally:
                frames.put(None)

        def write():
            while (raw := made.get()) is not None:
                if failed:
                    continue
                try:
                    view = memoryview(raw)
                    while view:
                        view = view[enc.stdin.write(view):]
                except OSError as e:
                    failed.append(e)

        threads = [threading.Thread(target=read, daemon=True), threading.Thread(target=write, daemon=True)]
        for t in threads:
            t.start()
        n = 0
        try:
            raw = frames.get()
            now = upload(raw) if raw else None
            features = model.extract_features(now[1]) if raw else None
            seen, moved = look(now[0]) if raw else None, 0.0
            with tqdm(total=count, desc="Smoothing", mininterval=0.3) as bar:
                while raw is not None and n < count and not failed:
                    model_management.throw_exception_if_processing_interrupted()
                    made.put(raw)
                    following = frames.get()
                    middle = raw
                    if following is not None:
                        after = upload(following)
                        after_features = model.extract_features(after[1])
                        after_seen = look(after[0])
                        moves, colours = compare(after_seen, seen)
                        # Nothing moved, or another scene began: the frame is shown twice.
                        if moves > 0.0 and not is_cut(moves, moved, colours):
                            cache = {"img0": features, "img1": after_features}
                            middle = download(model(now[1], after[1], timestep=0.5, cache=cache))
                        now, features, seen, moved = after, after_features, after_seen, moves
                    made.put(middle)
                    raw = following
                    n += 1
                    bar.update(1)
            unread = raw is None and dec.wait() != 0
        except BaseException:
            enc.kill()
            raise
        finally:
            dec.kill()
            dec.wait()
            while threads[0].is_alive():
                try:
                    frames.get(timeout=0.1)
                except queue.Empty:
                    pass
            made.put(None)
            threads[1].join()
            try:
                enc.stdin.close()
            except OSError:
                pass
            enc.wait()
        if unread or failed or enc.returncode != 0:
            with open(errors, encoding="utf-8", errors="replace") as log:
                raise RuntimeError(f"FFmpeg couldn't {'read' if unread else 'save'} the video: " + log.read()[-800:])
        return {"ui": {"videos": [{"filename": str(n), "subfolder": "", "type": "output"}]}}


NODE_CLASS_MAPPINGS = {"UpscalerSmooth": UpscalerSmooth}
