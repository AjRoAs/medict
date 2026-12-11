"""Fetch a small Spanish MLS test subset as 16 kHz mono WAVs with references.

Writes <out>/utt/*.wav + <out>/refs.tsv (one utterance per line) and
<out>/long/{clip30,clip120}.wav + <out>/long_refs.tsv (concatenated
utterances, for timing longer inputs).

usage: python -I fetch_mls.py <out dir> [count]
"""

import json
import subprocess
import sys
import urllib.request
from pathlib import Path

API = (
    "https://datasets-server.huggingface.co/rows?dataset=facebook/multilingual_librispeech"
    "&config=spanish&split=test&offset={offset}&length={length}"
)


def rows(count):
    out = []
    offset = 0
    while len(out) < count:
        with urllib.request.urlopen(API.format(offset=offset, length=min(100, count - len(out)))) as r:
            page = json.load(r)
        if not page["rows"]:
            break
        out.extend(x["row"] for x in page["rows"])
        offset += len(page["rows"])
    return out[:count]


def to_wav(src, dst):
    subprocess.run(
        ["ffmpeg", "-loglevel", "error", "-y", "-i", str(src), "-ac", "1", "-ar", "16000",
         "-sample_fmt", "s16", str(dst)],
        check=True,
    )


def concat(wavs, dst):
    listing = dst.with_suffix(".txt")
    listing.write_text("".join(f"file '{w.resolve().as_posix()}'\n" for w in wavs), encoding="utf-8")
    subprocess.run(
        ["ffmpeg", "-loglevel", "error", "-y", "-f", "concat", "-safe", "0", "-i", str(listing),
         "-c", "copy", str(dst)],
        check=True,
    )
    listing.unlink()


def main():
    out = Path(sys.argv[1])
    count = int(sys.argv[2]) if len(sys.argv) > 2 else 70
    (out / "raw").mkdir(parents=True, exist_ok=True)
    (out / "utt").mkdir(exist_ok=True)
    (out / "long").mkdir(exist_ok=True)

    items = []
    for row in rows(count):
        audio = row["audio"][0] if isinstance(row["audio"], list) else row["audio"]
        uid = row["id"]
        raw = out / "raw" / f"{uid}.ogg"
        if not raw.exists():
            urllib.request.urlretrieve(audio["src"], raw)
        wav = out / "utt" / f"{uid}.wav"
        to_wav(raw, wav)
        items.append((uid, float(row["audio_duration"]), row["transcript"].strip(), wav))

    with open(out / "refs.tsv", "w", encoding="utf-8") as f:
        for uid, dur, text, _ in items:
            f.write(f"{uid}\t{dur:.2f}\t{text}\n")

    with open(out / "long_refs.tsv", "w", encoding="utf-8") as f:
        for name, target in (("clip30", 30.0), ("clip120", 120.0)):
            chosen, total = [], 0.0
            for item in items:
                if total >= target:
                    break
                chosen.append(item)
                total += item[1]
            concat([i[3] for i in chosen], out / "long" / f"{name}.wav")
            f.write(f"{name}\t{total:.2f}\t{' '.join(i[2] for i in chosen)}\n")

    total = sum(i[1] for i in items)
    print(f"{len(items)} utterances, {total / 60:.1f} min")


if __name__ == "__main__":
    main()
