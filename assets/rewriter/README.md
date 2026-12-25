# What the prompt rewriter is told

`edit.txt` is the system prompt that Qwen-Image-2.1's prompt rewriter for edits was made to work
with, unchanged from ComfyUI's template `image_qwen_image_2_1_image_edit` in
https://github.com/Comfy-Org/workflow_templates (MIT, Copyright (c) 2023-present Comfy Org).
`src/rewrite.rs` uses it.

`clip.txt` was written for this project. It has the same model write out short requests for clips,
in the order the Wan 2.2 models follow best: the movement first, then the camera.
