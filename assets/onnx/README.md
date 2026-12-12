# AI model

`span4x-tensorrt.onnx` and `span4x-directml.onnx` contain the model
**4xNomosUni_span_multijpg** by Philip Hofmann (Phhofm), licensed under
[CC BY 4.0](https://creativecommons.org/licenses/by/4.0/), from
<https://github.com/Phhofm/models/releases/tag/4xNomosUni_span_multijpg>. It is a SPAN
network (Wan et al., 2024) trained for 4x upscaling of photos with JPEG damage.

Changes: the fp16 ONNX release is wrapped in steps before and after it (rgb24 in; resize to
the output size and BT.709 YUV out), so a whole frame is processed on the graphics card. The
two files differ only in the resize filter. `scripts/build_onnx_models.py` makes them from
the original file.
