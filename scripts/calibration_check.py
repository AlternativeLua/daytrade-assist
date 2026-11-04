#!/usr/bin/env python3
"""Is the engine's confidence worth anything? Scores every logged candle's
best pick against the next candle on the same pair and timeframe, traded or
not, and prints the realised hit rate by what the engine claimed at the time:
the best rule's claimed win rate, its lower bound, the track record's rate,
the reason for holding, and each base signal followed on its own.

    python3 scripts/calibration_check.py [--days 30] [--data-dir PATH] [--tf 60] [--demo]

Run it after any strategy change. On a feed with no pattern every row should
sit near 50%; a well-calibrated engine shows the realised rate rising with the
claimed one. Standard library only.
"""
import argparse
import collections
import math
import os
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from analyze_trades import DEFAULT_DIR, load_logs  # noqa: E402

BASES = ["last-candle", "streak-3", "last-10s", "rsi2", "rsi14", "band-2σ", "band-1σ", "stoch",
         "ema-trend", "wick", "trend-pullback", "close-in-range"]


class Tally:
    def __init__(self):
        self.hits = self.n = self.ties = 0

    def add(self, hit, tie):
        if tie:
            self.ties += 1
        else:
            self.n += 1
            self.hits += hit

    def line(self, label):
        if not self.n:
            return f"{label:36s} no picks"
        p = self.hits / self.n
        err = 1.96 * math.sqrt(p * (1 - p) / self.n)
        return f"{label:36s} n={self.n:6d}  hit {p*100:5.1f}% ±{err*100:3.1f}  ties {self.ties}"


def bucket(x, width):
    if x is None:
        return None
    lo = math.floor(x / width) * width
    return f"{lo:.2f}–{lo + width:.2f}"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--days", type=float, default=30)
    ap.add_argument("--data-dir", default=os.path.expanduser(DEFAULT_DIR))
    ap.add_argument("--tf", type=int, default=0, help="only this timeframe in seconds (default: all)")
    ap.add_argument("--demo", action="store_true", help="include the simulated DEMO pairs")
    a = ap.parse_args()
    since = (time.time() - a.days * 86400) * 1000

    rows = [r for r in load_logs(os.path.join(a.data_dir, "logs"), "decisions-")
            if r.get("type") == "candle" and r.get("t", 0) >= since and (a.demo or not str(r.get("asset", "")).startswith("DEMO:"))
            and (not a.tf or r.get("tf") == a.tf)]
    series = collections.defaultdict(dict)
    for r in rows:
        series[(r["asset"], r["tf"])][r["t"]] = r  # the last row for a candle wins

    tables = collections.OrderedDict((k, collections.defaultdict(Tally)) for k in (
        "best rule's claimed rate", "best rule's lower bound", "track record's rate", "hold reason",
        "traded", "base signal followed"))
    pairs = 0
    for (asset, tf), by_t in series.items():
        for t, r in sorted(by_t.items()):
            nxt = by_t.get(t + tf * 1000)
            if nxt is None:
                continue
            pairs += 1
            up = nxt["c"] > nxt["o"]
            tie = nxt["c"] == nxt["o"]
            sig = r.get("signal") or {}
            best = sig.get("best")
            if best:
                hit = (best["side"] == "CALL") == up
                tables["best rule's claimed rate"][bucket(best.get("rate"), 0.02)].add(hit, tie)
                tables["best rule's lower bound"][bucket(best.get("lower"), 0.02)].add(hit, tie)
                track = (sig.get("track") or {}).get("rate")
                tables["track record's rate"][bucket(track, 0.04)].add(hit, tie)
                tables["hold reason"]["TRADE" if sig.get("side") else str(sig.get("hold"))].add(hit, tie)
                tables["traded"]["actually traded" if r.get("traded") else "not traded"].add(hit, tie)
            for i, b in enumerate(r.get("bases") or []):
                if b and i < len(BASES):
                    tables["base signal followed"][BASES[i]].add((b > 0) == up, tie)

    print(f"# Calibration check: {pairs} consecutive candle pairs on {len(series)} pair/timeframe series since "
          f"{time.strftime('%Y-%m-%d', time.localtime(since / 1000))}, data in {a.data_dir}")
    print("Each best pick is scored on the candle after it, traded or not. 'hit' is the share of decided candles the pick was right about.")
    for title, groups in tables.items():
        print(f"\n## By {title}")
        keys = sorted(groups, key=lambda k: (k is None, str(k)))
        for k in keys:
            print(groups[k].line(str(k)))
    if pairs < 500:
        print("\nUnder 500 candle pairs: the rows above are mostly noise.")


if __name__ == "__main__":
    main()
