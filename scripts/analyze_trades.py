#!/usr/bin/env python3
"""Summarises the app's trade history for a review: win rates against
break-even, flat-stake results, losing runs at the multiplied stake, how often
paper and Pocket Option disagree, and the settings in use.

    python3 scripts/analyze_trades.py [--days 7] [--data-dir PATH]

Only live Pocket Option trades are counted (not the simulated DEMO pairs).
"""
import argparse
import collections
import datetime
import json
import os
import sys
import time

DEFAULT_DIR = {
    "darwin": "~/Library/Application Support/Daytrade Assist",
    "win32": os.path.join(os.environ.get("APPDATA", ""), "Daytrade Assist"),
}.get(sys.platform, "~/.local/share/Daytrade Assist")


def load(path):
    if not os.path.exists(path):
        return []
    rows = []
    with open(path) as f:
        for line in f:
            try:
                rows.append(json.loads(line))
            except ValueError:
                pass
    return rows


def day(ms):
    return datetime.datetime.fromtimestamp(ms / 1000).strftime("%Y-%m-%d")


def flat(r):
    """Result per 1 staked, as if every stake were the same."""
    if r["outcome"] == "WIN":
        return r.get("payout") or (r["pnl"] / r["stake"] if r["stake"] else 0)
    return -1.0 if r["outcome"] == "LOSS" else 0.0


def line(label, rows):
    n = len(rows)
    if not n:
        return f"{label:28s} no trades"
    w = sum(r["outcome"] == "WIN" for r in rows)
    l = sum(r["outcome"] == "LOSS" for r in rows)
    be = sum(1 / (1 + (r.get("payout") or 0.85)) for r in rows) / n
    pnl = sum(r["pnl"] for r in rows)
    staked = sum(r["stake"] for r in rows)
    f = sum(flat(r) for r in rows) / n
    rate = w / (w + l) if w + l else 0
    return (f"{label:28s} n={n:5d}  won {rate*100:5.1f}%  break-even {be*100:4.1f}%  "
            f"flat {f*100:+6.1f}%/trade  P&L {pnl:+10.2f}  staked {staked:10.0f}")


def table(title, rows, key, top=None):
    print(f"\n## {title}")
    groups = collections.defaultdict(list)
    for r in rows:
        groups[key(r)].append(r)
    keys = sorted(groups, key=lambda k: -len(groups[k]))
    for k in keys[:top] if top else sorted(keys, key=str):
        print(line(str(k), groups[k]))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--days", type=float, default=7)
    ap.add_argument("--data-dir", default=os.path.expanduser(DEFAULT_DIR))
    a = ap.parse_args()
    since = (time.time() - a.days * 86400) * 1000

    journal = [r for r in load(os.path.join(a.data_dir, "journal.jsonl"))
               if r.get("source") == "feed" and r["time"] >= since]
    orders = [o for o in load(os.path.join(a.data_dir, "pocket-option-orders.jsonl")) if o["time"] >= since]
    journal.sort(key=lambda r: r["time"])

    print(f"# Trades since {day(since)} ({a.days:g} days), data in {a.data_dir}")
    print(line("ALL", journal))
    if len(journal) < 300:
        print(f"Only {len(journal)} trades: too few to tell a real edge from luck.")

    table("By day", journal, lambda r: day(r["time"]))
    table("By pair", journal, lambda r: r["asset"])
    table("By timeframe (s)", journal, lambda r: r["tf"])
    table("By rule (top 15)", journal, lambda r: r.get("rule"), top=15)
    table("By the rule's claimed win rate", journal, lambda r: f"{round(r.get('rate', 0) * 50) / 50:.2f}")
    table("By side", journal, lambda r: r["side"])
    table("By multiplier step", journal, lambda r: r.get("step", "?"))

    # Runs of losses at the multiplied stake, as the app sized them.
    print("\n## Runs that reached the last multiplier step")
    top = max((r.get("step", 0) for r in journal), default=0)
    deep = [r for r in journal if top and r["outcome"] == "LOSS" and r.get("step", 0) == top]
    for r in deep:
        print(f"{datetime.datetime.fromtimestamp(r['time'] / 1000):%Y-%m-%d %H:%M}  {r['asset']}  lost {r['stake']:.2f} at step {r['step']}")
    if not deep:
        print("none")
    # Each trade at the stake its run started with, i.e. with the multiplier off.
    base, unmultiplied = None, 0.0
    for r in journal:
        if r.get("step", 0) == 0 or base is None:
            base = r["stake"]
        unmultiplied += flat(r) * base
    if journal:
        print(f"P&L at each run's base stake (multiplier off): {unmultiplied:+.2f}  vs actual {sum(r['pnl'] for r in journal):+.2f}")

    # Paper against Pocket Option.
    print("\n## Paper vs Pocket Option")
    status = collections.Counter(o["status"] for o in orders)
    print("orders:", dict(status), f" Pocket Option profit {sum(o.get('profit') or 0 for o in orders):+.2f}")
    used, agree, disagree = set(), 0, []
    for r in journal:
        for i, o in enumerate(orders):
            if i in used or o["asset"] != r["asset"] or o["side"] != r["side"] or abs(o["amount"] - r["stake"]) > 0.02 \
                    or abs(o["time"] - r["time"]) > 70_000:
                continue
            used.add(i)
            po = {"won": "WIN", "lost": "LOSS", "tie": "TIE"}.get(o["status"])
            if po is None:
                disagree.append((r, o))
            elif po == r["outcome"]:
                agree += 1
            else:
                disagree.append((r, o))
            break
    print(f"matched {agree + len(disagree)} of {len(journal)} paper trades; {len(disagree)} disagree")
    for r, o in disagree[:15]:
        print(f"  {datetime.datetime.fromtimestamp(r['time'] / 1000):%m-%d %H:%M} {r['asset']} {r['side']} {r['stake']:g}: "
              f"paper {r['outcome']} vs Pocket Option {o['status']} {o.get('error') or ''}")
    paid = [(o.get("payout"), o["profit"] / o["amount"]) for o in orders if o["status"] == "won" and o["amount"]]
    priced = [p for p, _ in paid if p is not None]
    if paid:
        print(f"Pocket Option paid {sum(x for _, x in paid) / len(paid) * 100:.1f}% on average on wins"
              + (f"; the paper priced them at {sum(priced) / len(priced) * 100:.1f}%" if priced else ""))
    late = [o for o in orders if o["time"] % (o["expiry"] * 1000) > 5000]
    print(f"orders sent more than 5 s into their candle: {len(late)}")

    # Settings in use, from the decision logs.
    print("\n## Settings changes")
    prev = None
    logs = os.path.join(a.data_dir, "logs")
    for name in sorted(os.listdir(logs)) if os.path.isdir(logs) else []:
        for r in load(os.path.join(logs, name)):
            st = r.get("status") if r.get("type") == "status" else None
            if not st or r.get("t", 0) < since:
                continue
            k = tuple(st.get(x) for x in ("frequency", "mode", "stake", "stakePct", "mult", "steps", "auto"))
            if k != prev:
                print(f"{datetime.datetime.fromtimestamp(r['t'] / 1000):%Y-%m-%d %H:%M}  frequency={k[0]} mode={k[1]} "
                      f"stake={k[2]} stakePct={k[3]} mult={k[4]} steps={k[5]} auto={k[6]}")
                prev = k


if __name__ == "__main__":
    main()
