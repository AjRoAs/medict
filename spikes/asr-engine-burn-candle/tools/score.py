"""Score bench JSON lines: WER vs references, engine-vs-engine diff, RTF, RAM.

usage: python -I score.py <refs.tsv> <long_refs.tsv> <results dir>
Each *.jsonl in <results dir> is one engine run (bench-* stdout).
"""

import json
import re
import statistics
import sys
import unicodedata
from pathlib import Path


def norm(text):
    # Same normalisation for every engine: lowercase, no punctuation; accents kept.
    text = unicodedata.normalize("NFC", text.lower())
    text = re.sub(r"[^\w\s]", " ", text)
    return text.split()


def edits(ref, hyp):
    prev = list(range(len(hyp) + 1))
    for i, r in enumerate(ref, 1):
        cur = [i] + [0] * len(hyp)
        for j, h in enumerate(hyp, 1):
            cur[j] = min(prev[j] + 1, cur[j - 1] + 1, prev[j - 1] + (r != h))
        prev = cur
    return prev[-1]


def wer(pairs):
    errs = sum(edits(norm(r), norm(h)) for r, h in pairs)
    words = sum(len(norm(r)) for r, _ in pairs)
    return 100.0 * errs / max(words, 1)


def load_refs(path):
    refs = {}
    for line in Path(path).read_text(encoding="utf-8").splitlines():
        if line.strip():
            uid, _dur, text = line.split("\t", 2)
            refs[uid] = text
    return refs


def main():
    refs = load_refs(sys.argv[1])
    refs.update(load_refs(sys.argv[2]))
    engines = {}
    for f in sorted(Path(sys.argv[3]).glob("*.jsonl")):
        runs, summaries = [], []
        for line in f.read_text(encoding="utf-8").splitlines():
            if not line.startswith("{"):
                continue
            rec = json.loads(line)
            if rec["kind"] == "run":
                runs.append(rec)
            else:
                summaries.append(rec)
        if runs:
            engines[f.stem] = (runs, summaries)

    hyps = {}
    rows = []
    for name, (runs, summaries) in engines.items():
        last = {}
        for r in runs:
            last[r["clip"]] = r["text"]  # all runs give the same text; keep one
        hyps[name] = last
        utt = [r for r in runs if r["clip"] not in ("clip30", "clip120")]
        warm_utt = [r for r in utt if r["run"] > 0] or utt[1:]
        audio = sum(r["audio_s"] for r in warm_utt)
        wall = sum(r["wall_s"] for r in warm_utt)
        cold = runs[0]["wall_s"]
        longs = {}
        for clip in ("clip30", "clip120"):
            c = [r for r in runs if r["clip"] == clip]
            if c:
                warm = [r["rtf"] for r in c if r["run"] > 0] or [c[0]["rtf"]]
                longs[clip] = (c[0]["rtf"], statistics.median(warm))
        pairs = [(refs[c], t) for c, t in last.items() if c in refs and c not in ("clip30", "clip120")]
        rows.append({
            "engine": name,
            "wer": wer(pairs) if pairs else None,
            "utt_rtf_warm": wall / audio if audio else None,
            "cold_first_s": cold,
            "long": longs,
            # First process = utterances, second = long clips.
            "load_s": summaries[0]["load_s"] if summaries else None,
            "peak_utt_mb": summaries[0]["peak_rss_mb"] if summaries else None,
            "peak_long_mb": summaries[1]["peak_rss_mb"] if len(summaries) > 1 else None,
        })

    print(f"{'engine':34} {'WER%':>6} {'RTF utt':>8} {'RTF 30s':>8} {'RTF 120s':>9} {'1st run s':>9} {'load s':>7} {'peakMB utt':>10} {'peakMB long':>11}")
    for r in rows:
        l30 = r["long"].get("clip30", (None, None))[1]
        l120 = r["long"].get("clip120", (None, None))[1]
        fmt = lambda v, w, p: f"{v:>{w}.{p}f}" if isinstance(v, (int, float)) else f"{'-':>{w}}"
        print(f"{r['engine']:34} {fmt(r['wer'], 6, 2)} {fmt(r['utt_rtf_warm'], 8, 3)} {fmt(l30, 8, 3)} "
              f"{fmt(l120, 9, 3)} {fmt(r['cold_first_s'], 9, 2)} {fmt(r['load_s'], 7, 2)} {fmt(r['peak_utt_mb'], 10, 0)} {fmt(r['peak_long_mb'], 11, 0)}")

    names = list(hyps)
    if len(names) > 1:
        print("\nEngine-vs-engine WER% (row as reference), utterances only:")
        print(" " * 34 + "".join(f"{n[:14]:>15}" for n in names))
        for a in names:
            line = f"{a:34}"
            for b in names:
                common = [c for c in hyps[a] if c in hyps[b] and c not in ("clip30", "clip120")]
                line += f"{wer([(hyps[a][c], hyps[b][c]) for c in common]):>15.2f}" if common else f"{'-':>15}"
            print(line)


if __name__ == "__main__":
    main()
