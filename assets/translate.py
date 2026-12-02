from pathlib import Path
import sys

import ctranslate2
import sentencepiece

root, source, target, input_file, output_file = sys.argv[1:]
sp = sentencepiece.SentencePieceProcessor(model_file=str(Path(root) / "sentencepiece.bpe.model"))
translator = ctranslate2.Translator(root, device="cpu", compute_type="int8", intra_threads=4)
separator = "" if target in {"ja", "zh", "th", "lo", "km", "my"} else " "
output = []
for line in Path(input_file).read_text(encoding="utf-8").split("\n"):
    pieces = sp.encode(line, out_type=str)
    chunks = []
    while pieces:
        end = min(240, len(pieces))
        if end < len(pieces):
            end = next((i for i in range(end, end - 30, -1) if pieces[i].startswith("▁")), end)
        chunks.append([f"__{source}__", *pieces[:end], "</s>"])
        pieces = pieces[end:]
    translations = translator.translate_batch(
        chunks, target_prefix=[[f"__{target}__"]] * len(chunks), beam_size=3,
        max_decoding_length=500,
    ) if chunks else []
    output.append(separator.join(sp.decode(result.hypotheses[0][1:]) for result in translations))
Path(output_file).write_text("\n".join(output), encoding="utf-8")
