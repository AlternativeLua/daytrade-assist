#!/usr/bin/env python3
"""Summarises the app's trade history for a review: win rates against
break-even, flat-stake results, runs at the multiplied stake, how often paper
and Pocket Option disagree, late orders, orders without a paper trade, results
per build, time spent at each payout, and the settings in use.

    python3 scripts/analyze_trades.py [--days 7] [--data-dir PATH]

Only live Pocket Option trades are counted (not the simulated DEMO pairs).
Standard library only.

Clocks: `time` in journal.jsonl and pocket-option-orders.jsonl is Pocket
Option's feed clock, which runs ahead of this computer's clock (2 h when last
measured). Session ids and the `t` of decision-log rows use the computer
clock, and so does an order's real send time, `int(requestId) // 100` in ms.
Everything below is printed on the computer's clock: feed times are shifted by
the offset measured from the orders, or by 2 h when there are none to measure.
"""
import argparse
import collections
import datetime
import json
import os
import statistics
import subprocess
import sys
import time

DEFAULT_DIR = {
    "darwin": "~/Library/Application Support/Daytrade Assist",
    "win32": os.path.join(os.environ.get("APPDATA", ""), "Daytrade Assist"),
}.get(sys.platform, "~/.local/share/Daytrade Assist")
ASSUMED_OFFSET_MS = 2 * 3600 * 1000
REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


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


def load_logs(logs, prefix):
    rows = []
    for name in sorted(os.listdir(logs)) if os.path.isdir(logs) else []:
        if name.startswith(prefix):
            rows.extend(load(os.path.join(logs, name)))
    return rows


def stamp(ms):
    return datetime.datetime.fromtimestamp(ms / 1000)


def day(ms):
    return stamp(ms).strftime("%Y-%m-%d")


def send_time(o):
    """When the order really left the app, by the computer's clock."""
    rid = str(o.get("requestId", ""))
    return int(rid) // 100 if rid.isdigit() and len(rid) > 12 else None


def feed_offset(orders):
    """How far the feed clock runs ahead of this computer's, rounded to 5 min."""
    diffs = [o["time"] - send_time(o) for o in orders if send_time(o)]
    if not diffs:
        return ASSUMED_OFFSET_MS, False
    return round(statistics.median(diffs) / 300_000) * 300_000, True


def flat(r):
    """Result per 1 staked, as if every stake were the same."""
    if r["outcome"] == "WIN":
        return r.get("payout") or (r["pnl"] / r["stake"] if r["stake"] else 0)
    return -1.0 if r["outcome"] == "LOSS" else 0.0


def line(label, rows):
    n = len(rows)
    if not n:
        return f"{label:30s} no trades"
    w = sum(r["outcome"] == "WIN" for r in rows)
    l = sum(r["outcome"] == "LOSS" for r in rows)
    be = sum(1 / (1 + (r.get("payout") or 0.85)) for r in rows) / n
    pnl = sum(r["pnl"] for r in rows)
    staked = sum(r["stake"] for r in rows)
    f = sum(flat(r) for r in rows) / n
    rate = w / (w + l) if w + l else 0
    return (f"{label:30s} n={n:5d}  won {rate*100:5.1f}%  break-even {be*100:4.1f}%  "
            f"flat {f*100:+6.1f}%/trade  P&L {pnl:+10.2f}  staked {staked:10.0f}")


def table(title, rows, key, top=None, order=None):
    print(f"\n## {title}")
    groups = collections.defaultdict(list)
    for r in rows:
        groups[key(r)].append(r)
    if top:
        keys = sorted(groups, key=lambda k: -len(groups[k]))[:top]
    elif order:
        keys = [k for k in order if k in groups]
    else:
        keys = sorted(groups, key=str)
    for k in keys:
        print(line(str(k), groups[k]))


def builds():
    """Commits of this repository, newest first: (unix ms, short hash, subject)."""
    try:
        out = subprocess.run(["git", "-C", REPO, "log", "--format=%h%x09%ct%x09%s"], capture_output=True, text=True, check=True).stdout
    except (OSError, subprocess.CalledProcessError):
        return []
    rows = []
    for l in out.splitlines():
        h, ct, subject = l.split("\t", 2)
        rows.append((int(ct) * 1000, h, subject))
    return rows


def build_of(session_ms, commits):
    for ct, h, subject in commits:
        if ct <= session_ms:
            return f"{h} {subject[:34]}"
    return "before the first commit"


def payout_bucket(p):
    if p is None:
        return "unknown"
    pct = p * 100
    return "92%+" if pct >= 92 - 1e-9 else "90–91%" if pct >= 90 - 1e-9 else "85–89%" if pct >= 85 - 1e-9 else "under 85%"


PAYOUT_ORDER = ["92%+", "90–91%", "85–89%", "under 85%", "unknown"]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--days", type=float, default=7)
    ap.add_argument("--data-dir", default=os.path.expanduser(DEFAULT_DIR))
    a = ap.parse_args()
    since = (time.time() - a.days * 86400) * 1000
    logs = os.path.join(a.data_dir, "logs")

    all_orders = load(os.path.join(a.data_dir, "pocket-option-orders.jsonl"))
    offset, measured = feed_offset(all_orders)
    print(f"# Trades since {day(since)} ({a.days:g} days), data in {a.data_dir}")
    print(f"All times are this computer's clock. The feed clock runs {offset / 3600000:+.2f} h from it"
          + (" (measured from the orders' request ids)." if measured else " (assumed: no orders to measure it from)."))
    for r in load(os.path.join(a.data_dir, "journal.jsonl")):
        r["time"] -= offset
    journal = [r for r in load(os.path.join(a.data_dir, "journal.jsonl"))
               if r.get("source") == "feed" and r["time"] - offset >= since]
    for r in journal:
        r["time"] -= offset
    orders = [o for o in all_orders if o["time"] - offset >= since]
    for o in orders:
        o["time"] -= offset
    journal.sort(key=lambda r: r["time"])
    orders.sort(key=lambda o: o["time"])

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
    table("By payout the trade was priced at", journal, lambda r: payout_bucket(r.get("payout")), order=PAYOUT_ORDER)

    commits = builds()
    if commits:
        table("By build (the commit in place when the session started)", journal, lambda r: build_of(r.get("session", 0), commits))
    else:
        print("\n## By build: git log not available, skipped")

    # Runs of losses at the multiplied stake, as the app sized them.
    print("\n## Runs that reached the last multiplier step")
    top = max((r.get("step", 0) for r in journal), default=0)
    deep = [r for r in journal if top and r.get("step", 0) == top]
    for r in deep:
        verb = "won" if r["outcome"] == "WIN" else "lost" if r["outcome"] == "LOSS" else "tied"
        print(f"{stamp(r['time']):%Y-%m-%d %H:%M}  {r['asset']:12s} {verb} {r['stake']:.2f} at step {r['step']}  ({r['pnl']:+.2f})")
    if not deep:
        print("none")
    else:
        won = sum(r["outcome"] == "WIN" for r in deep)
        print(f"{len(deep)} runs reached step {top}: {won} won, {len(deep) - won} lost or tied")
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
    po_settled = [r for r in journal if r.get("poOutcome")]
    dropped = [r for r in journal if r.get("dropped")]
    if po_settled:
        differ = sum(1 for r in po_settled if r.get("poExit") is not None and r["poExit"] != r["exit"])
        print(f"{len(po_settled)} paper trades settled on Pocket Option's result ({differ} where its close price differed from the candle's), "
              f"{len(journal) - len(po_settled)} on the candle close")
    if dropped:
        print(f"{len(dropped)} dropped trades booked from their order's result: {sum(r['pnl'] for r in dropped):+.2f}")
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
        print(f"  {stamp(r['time']):%m-%d %H:%M} {r['asset']} {r['side']} {r['stake']:g}: "
              f"paper {r['outcome']} vs Pocket Option {o['status']} {o.get('error') or ''}")
    unmatched = [o for i, o in enumerate(orders) if i not in used and o["status"] in ("won", "lost", "tie")]
    print(f"settled orders with no matching paper trade: {len(unmatched)}  (Pocket Option profit {sum(o.get('profit') or 0 for o in unmatched):+.2f})")
    for o in unmatched[:15]:
        print(f"  {stamp(o['time']):%m-%d %H:%M} {o['asset']} {o['side']} {o['amount']:g}: {o['status']} {o.get('profit') or 0:+.2f}")
    paid = [(o.get("payout"), o["profit"] / o["amount"]) for o in orders if o["status"] == "won" and o["amount"]]
    priced = [p for p, _ in paid if p is not None]
    if paid:
        print(f"Pocket Option paid {sum(x for _, x in paid) / len(paid) * 100:.1f}% on average on wins"
              + (f"; the paper priced them at {sum(priced) / len(priced) * 100:.1f}%" if priced else ""))
    # Lateness by the real send time against the candle's start on the computer's clock.
    lateness = []
    for o in orders:
        sent = send_time(o)
        if sent is None or not o.get("expiry"):
            continue
        period = o["expiry"] * 1000
        candle_start = (o["time"] + offset) - (o["time"] + offset) % period - offset
        lateness.append((sent - candle_start, o))
    if lateness:
        ms = sorted(x for x, _ in lateness)
        late = [(x, o) for x, o in lateness if x > 5000]
        print(f"orders sent into their candle (send time from the request id): median {ms[len(ms) // 2] / 1000:.2f} s, "
              f"p99 {ms[min(len(ms) - 1, int(len(ms) * 0.99))] / 1000:.2f} s, max {ms[-1] / 1000:.2f} s; more than 5 s late: {len(late)}")
        for x, o in late[:10]:
            print(f"  {stamp(o['time']):%m-%d %H:%M} {o['asset']} {o['amount']:g}: {x / 1000:.1f} s into the candle")
    else:
        print("orders sent into their candle: no request ids to measure from")

    # Time spent at each payout, from the asset-table log.
    print("\n## Time at each payout (traded pairs, from logs/payouts-*.jsonl)")
    payouts = load_logs(logs, "payouts-")
    traded = sorted({r["asset"] for r in journal})
    if not payouts:
        print("no payouts log yet (written by builds from November 2026 on)")
    else:
        by_asset = collections.defaultdict(list)
        for p in payouts:
            if p.get("asset") in traded and p.get("t", 0) >= since:
                by_asset[p["asset"]].append((p["t"], p.get("payout"), p.get("open")))
        end = max(p.get("t", 0) for p in payouts)
        hours = collections.Counter()
        for asset, rows in by_asset.items():
            rows.sort()
            for (t, payout, is_open), nxt in zip(rows, rows[1:] + [(end, None, None)]):
                hours[payout_bucket(payout) if is_open else "closed"] += (nxt[0] - t) / 3600000
        if not hours:
            print("no payout rows for the traded pairs in this period")
        for k in PAYOUT_ORDER + ["closed"]:
            if hours.get(k):
                print(f"{k:12s} {hours[k]:7.1f} h")

    # Settings in use, from the decision logs.
    print("\n## Settings changes")
    prev = None
    for r in load_logs(logs, "decisions-"):
        st = r.get("status") if r.get("type") == "status" else None
        if not st or r.get("t", 0) < since:
            continue
        k = tuple(st.get(x) for x in ("frequency", "mode", "stake", "stakePct", "mult", "steps", "auto"))
        if k != prev:
            print(f"{stamp(r['t']):%Y-%m-%d %H:%M}  frequency={k[0]} mode={k[1]} "
                  f"stake={k[2]} stakePct={k[3]} mult={k[4]} steps={k[5]} auto={k[6]}")
            prev = k


if __name__ == "__main__":
    main()
