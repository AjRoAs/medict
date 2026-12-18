"""Summarize Medict debug timings without printing log lines or paths."""

import argparse
import math
import re
from statistics import median


TIMINGS = {
    "Stop to transcript": (r"Dictation stop to transcript: (\d+) ms", 1),
    "Preview formatting": (r"Dictation formatting: (\d+) us", 1000),
    "Stop to successful paste return": (
        r"Dictation stop to paste return: (\d+) ms, success=true", 1
    ),
}


def summarize(lines):
    patterns = [(name, re.compile(pattern), scale)
                for name, (pattern, scale) in TIMINGS.items()]
    samples = {name: [] for name in TIMINGS}
    for line in lines:
        for name, pattern, scale in patterns:
            if match := pattern.search(line):
                samples[name].append(int(match[1]) / scale)
                break
    for name, values in samples.items():
        if values:
            values.sort()
            p95 = values[math.ceil(len(values) * 0.95) - 1]
            yield f"{name}: n={len(values)}, median={median(values):.3f} ms, p95={p95:.3f} ms"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("log", type=argparse.FileType("r", encoding="utf-8", errors="replace"))
    with parser.parse_args().log as log:
        for summary in summarize(log):
            print(summary)
