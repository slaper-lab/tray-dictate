import sys

import librosa
import numpy as np
import soundfile as sf
import torch
from voicefixer import VoiceFixer

source, output = sys.argv[1:]
audio, rate = librosa.load(source, sr=44100, mono=True)
torch.set_num_threads(4)
model = VoiceFixer()
window = 30 * rate  # Match VoiceFixer's internal segmentation.
with sf.SoundFile(output, "w", samplerate=rate, channels=1, subtype="PCM_16") as wave:
    for start in range(0, len(audio), window):
        segment = audio[start : start + window]
        length = len(segment)
        # Reflect-padding in the STFT also needs context on a short final segment.
        if length < rate:
            segment = np.pad(segment, (0, rate - length))
        fixed = np.asarray(model.restore_inmem(segment, cuda=False, mode=1)).reshape(-1)
        if not fixed.size or not np.isfinite(fixed).all():
            raise RuntimeError("VoiceFixer returned invalid audio.")
        wave.write(fixed[:length])
