# Experiment: the real-market pairs, with and without bounce entry

Pre-registered on 4 Nov 2026, before any of the data below exists. Demo account only; none of this is financial advice. Everything is prepared so the only thing left is to open the tabs; the app logs ticks on its own.

## Hypothesis

Pocket Option's real-market feeds (names without `_otc`) are the only ones with structure in the 4 Nov analysis: the next tick reverses 61–66% of the time and the variance ratio is 0.57–0.76 at 30 s–5 min, where every OTC pair sits at 1.00. If that mean reversion reaches the candle level, the engine's fade rules win more than break-even on 1m or 5m candles there, and entering on a tick against the trade (bounce entry) adds a few points on top, because the entry then sits on the better side of the bid-ask bounce. The 5 h of ticks from 29 Oct moved the 1m result up 4–8 points with bounce entry, on 115–149 trades, which proves nothing yet.

## The exact setting under test

- Pairs: EURUSD, EURGBP, EURCHF, GBPUSD, USDJPY (the real-market ones, not `_otc`).
- When: weekdays 09:00–21:00 local, for one week (five trading days).
- How: open each pair in Pocket Option (one tab each, or the multi-chart layout) with the app running and **trading off** (*Pocket Option → Signals only*, Pause pressed, or simply no demo trading switched on). The app saves every tick to `ticks/<pair>.csv` and every candle to the decision logs; nothing is placed.
- Then replay, from the data folder, the same four commands (the `--seed` keeps them reproducible):

```
daytrade-assist replay --all --tf 1m,5m --no-calibration --no-split-proof --out real-plain.csv
daytrade-assist replay --all --tf 1m,5m --no-calibration --no-split-proof --bounce-entry --out real-bounce.csv
daytrade-assist replay --all --tf 1m,5m --out real-cal.csv
daytrade-assist replay --all --tf 1m,5m --bounce-entry --out real-cal-bounce.csv
```

  The data folder's `ticks/` must then hold only the real pairs' logs for the week (copy the five `.csv` files into a folder of their own and pass it with `--data-dir`, so the OTC logs don't join in).
- Settings under test: entry at the candle close vs bounce entry (skip on a miss); as a second comparison, break-even bars vs the calibrated bars.
- Held fixed: 92% payout assumption in the replay (check the real payouts in `logs/payouts-*.jsonl`; EURGBP paid 85–88% when seen, so recompute the flat result at the real payout if it differs), $10 stake, ×2.1 up to 4 steps (the multiplier doesn't change the flat result), all four levels.
- Build: the commit of `reports/changes-2026-11.md` Phase 5.
- Comparison: the same ticks replayed with and without `--bounce-entry`; the holdout split inside each run.

## Pass rule

Written before the run:

- At least **300 trades on one configuration** (one timeframe, one level, one entry setting). Fewer: the week is extended, not judged.
- The **flat result per trade above zero**, with the 95% bootstrap interval clear of zero, on that configuration.
- **Both halves of the week agree**: the first 70% and the holdout 30% both above zero.
- Multiple testing: 2 timeframes × 4 levels × 2 entry settings × 2 bar settings = 32 configurations. `replay --all` prints where the best sits against the best of that many on no-edge data; it has to be above the 95th percentile.
- Ties: real pairs tie 4–7% of 1m candles. Ties are refunded and count as 0 in the flat result; report the tie rate alongside.
- Payout: only count the result at the payouts Pocket Option actually offered for these pairs during the week (from the payouts log). If they paid under 85% most of the time, the whole thing is moot whatever the win rate.

## Start date and data

- Start: (fill in: the first weekday the tabs are opened)
- Planned end: five trading days later
- Data: `ticks/EURUSD.csv`, `ticks/EURGBP.csv`, `ticks/EURCHF.csv`, `ticks/GBPUSD.csv`, `ticks/USDJPY.csv` for those dates; `logs/decisions-*.jsonl` and `logs/payouts-*.jsonl` for the same dates

## Results

Fill in when the week ends. Keep the numbers, including the ones that fail.

| configuration | trades | won | ties | flat per trade | 95% interval | first 70% | holdout 30% |
|---|---|---|---|---|---|---|---|
| 1m, best level, at the close | | | | | | | |
| 1m, best level, bounce entry | | | | | | | |
| 5m, best level, at the close | | | | | | | |
| 5m, best level, bounce entry | | | | | | | |
| the same with calibrated bars | | | | | | | |

- Pass or fail against the rule above:
- Configurations tried, and the best's percentile against no-edge data:
- Payouts seen on these pairs during the week, and the share of the time each was open:
- What changed in the data that wasn't expected:
- Decision: (switch bounce entry on for the real pairs and trade them on demo; or drop the real-pair idea; or run a second week)
