# Experiment: <one line naming the change>

Copy this file to `reports/experiment-<name>.md` and fill in everything above the results section **before** the change goes live. The weekly report then checks the pass rule instead of searching for a good number. Demo account only; none of this is financial advice.

## Hypothesis

What is expected to be different, and why the data so far suggests it. One or two sentences. Example: "Bounce entry on the real-market pairs raises the 1m win rate, because the next tick reverses 61–66% of the time on those feeds."

## The exact setting under test

- Setting / flag: (e.g. `--bounce-entry 3000 --bounce-miss skip`, or *Trade frequency → Balanced*)
- Everything else held at: (timeframe, level, payout filter, stake, multiplier, pairs, auto mode)
- Build: (commit hash)
- Comparison: (the same data replayed, or the same period live, with the setting off)

## Pass rule

Written down before the run, and not changed after:

- Minimum trades on this one setting: (at least 300; fewer can't separate an edge from luck)
- Flat result per trade (`At a flat stake` in the History tab, or `flat` in `replay --all`): must be above (e.g. 0), with the 95% bootstrap interval clear of (e.g. 0)
- Holdout must agree: the last 30% of the time (or the second half of the live period) shows the same sign as the first part
- Multiple testing: how many settings or configurations were tried to arrive at this one (`replay --all` prints the count); the result must beat what that many tries reach on no-edge data

## Start date and data

- Start: (date, computer's clock)
- Planned end: (date, or "after N trades")
- Data: (which pairs, which tick logs or decision logs, `replay --all` command line with `--seed`)

## Results

Fill in when the run ends. Keep the numbers, including the ones that failed.

| | trades | won | flat per trade | 95% interval | P&L fixed stake | P&L with multiplier |
|---|---|---|---|---|---|---|
| all | | | | | | |
| first 70% | | | | | | |
| holdout 30% | | | | | | |

- Pass or fail against the rule above:
- Configurations tried, and the best's percentile against no-edge data:
- What changed in the data that wasn't expected:
- Decision: (keep the setting on, turn it off, or run longer)
