import sys
import wave

import numpy as np
import sherpa_onnx

model, input_file, output_file = sys.argv[1:]
with wave.open(input_file, "rb") as source:
    rate = source.getframerate()
    samples = np.frombuffer(source.readframes(source.getnframes()), dtype="<i2").astype(np.float32)
    samples /= 32768

config = sherpa_onnx.OfflineSpeechDenoiserConfig(
    model=sherpa_onnx.OfflineSpeechDenoiserModelConfig(
        gtcrn=sherpa_onnx.OfflineSpeechDenoiserGtcrnModelConfig(model=model),
        num_threads=2,
    )
)
denoiser = sherpa_onnx.OfflineSpeechDenoiser(config)
result = denoiser(samples, rate)
clean = np.asarray(result.samples)
if not clean.size or not np.isfinite(clean).all():
    raise RuntimeError("GTCRN returned invalid audio.")
with wave.open(output_file, "wb") as output:
    output.setparams((1, 2, result.sample_rate, 0, "NONE", "not compressed"))
    output.writeframes((clean.clip(-1, 1) * 32767).round().astype("<i2").tobytes())
