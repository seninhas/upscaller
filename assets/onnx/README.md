# AI models

## Natural style: SPAN

`span4x-tensorrt.onnx` and `span4x-directml.onnx` contain the model
**4xNomosUni_span_multijpg** by Philip Hofmann (Phhofm), licensed under
[CC BY 4.0](https://creativecommons.org/licenses/by/4.0/), from
<https://github.com/Phhofm/models/releases/tag/4xNomosUni_span_multijpg>. It is a SPAN
network (Wan et al., 2024) trained for 4x upscaling of photos with JPEG damage.

Changes: the fp16 ONNX release is wrapped in steps before and after it (rgb24 in; resize to
the output size and BT.709 YUV out), so a whole frame is processed on the graphics card. The
two files differ only in the resize filter. `span4x-rgb.onnx`, for pictures, has no resize
and gives RGB (rounded and clipped to 0–255) instead of YUV, which would lose levels.
`scripts/build_onnx_models.py` makes all three from the original file.

## Sharp style: Real-ESRGAN x4plus

`realesrgan-x4plus.onnx` contains **RealESRGAN_x4plus** from
<https://github.com/xinntao/Real-ESRGAN> (release v0.1.0). It is an RRDBNet trained on
blurred, noisy and compressed images, so it sharpens soft video where SPAN stays faithful.

Copyright (c) 2021, Xintao Wang. All rights reserved. Used under the BSD 3-Clause License:

> Redistribution and use in source and binary forms, with or without modification, are
> permitted provided that the following conditions are met: 1. Redistributions of source code
> must retain the above copyright notice, this list of conditions and the following
> disclaimer. 2. Redistributions in binary form must reproduce the above copyright notice,
> this list of conditions and the following disclaimer in the documentation and/or other
> materials provided with the distribution. 3. Neither the name of the copyright holder nor the
> names of its contributors may be used to endorse or promote products derived from this
> software without specific prior written permission.
>
> THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND ANY EXPRESS
> OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF
> MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE
> COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL,
> EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE
> GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND
> ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING
> NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED
> OF THE POSSIBILITY OF SUCH DAMAGE.

Changes: the weights were converted to fp16 ONNX (with no PyTorch involved) and wrapped like
SPAN's, except that there is no resize inside: the output is 4x the input, and FFmpeg resizes
it, so one file serves TensorRT-RTX and DirectML. It has two outputs, YUV for video and RGB
for pictures; the app asks for the one it needs.
`scripts/build_onnx_models.py x4plus RealESRGAN_x4plus.pth realesrgan-x4plus.onnx` makes it.
