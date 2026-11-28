# Changes, November 2026

What each phase of the 4 Nov implementation changes in the data and the app's behaviour, so the weekly report knows what to expect. Demo account only; none of this is financial advice. The multiplier (×2.1, up to 4 steps) stays throughout.

## Phase 1: bookkeeping and logging gaps (4 Nov)

What changed:

- **A dropped trade's order still counts.** When a pair stops streaming and its paper trade is dropped (two candles and ten seconds without prices), the order behind it is kept until Pocket Option reports its result. That result then sets the multiplier step, and its profit or loss is booked into the paper account. The journal row for it has `dropped: true`, `source: "feed"`, `exit` = Pocket Option's close price, `pnl` = Pocket Option's profit. Before, the result was ignored: the step stayed where it was and the money never reached the paper account (two cases on 10-29, +$497.72 missing).
- **Paper settles on Pocket Option's result.** A mirrored paper trade is held open after its candle closes until the order's result arrives (up to 5 s), and settles with Pocket Option's outcome, priced at the trade's own payout. Journal rows gain `poExit` (Pocket Option's close price) and `poOutcome`; `exit` stays the candle close. With no result in 5 s, the candle close settles it as before, and `poExit`/`poOutcome` are null. Orders of trades settled this way can no longer disagree with the paper trade. A signal that arrives while a result is due is deferred, as before.
- **Every pair's candles are logged in auto mode.** `logs/decisions-*.jsonl` now has `candle` rows for every pair auto mode may trade on the traded timeframe (including the pair on screen, whose row now carries `traded`/`entry` for auto mode's trades), and for other streaming pairs whenever a candle has a signal, a candidate rule or a held run. Row shape unchanged. Expect many more candle rows per day: one per streaming pair per candle on the traded timeframe.
- **The multiplier step survives a restart.** `run.txt` in the data folder holds the step, the run's base amount and the pair the run is held on; a restart carries on from it, and the account card says *Resumed run at step N*. Reset P&L ends it; `--fresh-run` starts at step 0. Default: resume.
- **Asset table logged.** `logs/payouts-YYYY-MM-DD.jsonl` gets a row (`t`, `asset`, `payout`, `open`, `kind`) for every asset whose payout or open flag changed since the last table.
- **Housekeeping runs on a timer** (once a second even without ticks): held trades settle at the deadline, stalled trades are dropped and logs flush even when no pair is streaming.
- `scripts/analyze_trades.py`: one clock (computer's; feed offset measured from request ids), last-step runs won or lost, lateness from `int(requestId) // 100`, unmatched orders, results per build, trades by payout bucket and hours per payout bucket from the payouts log.
- `scripts/calibration_check.py`: realised hit rate of every candle's best pick by claimed rate, lower bound, track-record rate, hold reason, traded or not, and each base signal.

Settings and defaults: `--fresh-run` (off). No trading default changed.

What to look for in the next weekly report:

- No settled order without a matching paper trade; the "disagree" count in `analyze_trades.py` should be zero for trades with `poOutcome` set.
- Rows with `dropped: true`, if any pair stalled mid-trade, and whether the step followed them.
- `Resumed run` in the logs' status rows (`resumedStep`) after any restart mid-run.
- Candle rows for the pairs auto mode traded, so held runs and skipped signals can be measured.

Baseline from `calibration_check.py --days 30` on the logs to 30 Oct (2,484 candle pairs, 1 m): claimed 0.52–0.56 hits 49.8–51.3 %, 0.58–0.62 hits 45.7–46.5 %, lower bound 0.56–0.60 hits 47.5–47.7 %, "unproven" 41.6 %, actually traded 43.1 % (n 51). Every base signal 48.3–52.5 %.

## Phase 2: risk features that work with the multiplier (4 Nov)

What changed (all settings, no trading default changed except where stated):

- **Chain-sized base stake**, `--chain-risk <pct>` / *Stake → % of balance per chain*. Base = balance × pct / 100 ÷ chain cost (Σ mult^k over the steps, 36.2191 at ×2.1 with 4 steps), at least 1, to the cent. Status rows carry `chainRisk` and `chainMult`; the account card shows the base and the full-chain cost. Default off (the fixed stake stays the default). Journal rows don't change; `stake` is what was staked.
- **Minimum payout for multiplied steps**, `--chain-min-payout` / *Multiplied steps need*. Default **0.90**. This is a change to live trading at the default: after a loss, a signal on a pair paying under 90% is skipped while another streaming pair pays 90%+ (`inRun` true and `canTrade` false in the status rows, and the candle row says `traded: false`), so the better-paying pair takes the step. When no pair pays enough, including with a single pair on screen, the run ends and the trade goes in at the base amount (`step: 0` on the journal row, right after a loss). Base trades still need only `--min-payout` (85%). Expect no multiplied trades on pairs paying 85–89%, and multiplied steps moving to the 90%+ pairs. (Corrected on 4 Nov: the first version skipped the signal in every case, which left a single pair under 90% unable to trade again after one loss.)
- **Any pair may take the multiplied step**, `--chain-pair stay|any` / *After a loss, trade*. Default **any**: `heldOn` in the status rows is now null unless `stay` is chosen. Expect multiplied steps on a different pair from the loss, which October's data favoured (57.1% on 22 trades vs 46.5% on 306, far from proof).
- **Daily loss caps**, `--daily-loss-limit <amount>` and `--chain-loss-limit <n>` / *Daily caps*, both default 0 (off). When reached, the app pauses itself (`paused` true, `dailyStop` true, `stopReason` names the cap and the day's figure), resumes at local midnight or on Continue. The day's P&L and chains lost are in `run.txt` (two new columns) and in the status rows (`dayPnl`, `dayChainsLost`). Real-money trading switches off with the pause, as Pause does.
- The local day comes from `localtime_r` on macOS/Linux and `GetLocalTime` on Windows (`src/clock.rs`), no crate.

What to look for in the next weekly report:

- Trades at step ≥ 1 with `payout` under 0.90: there should be none from this build on.
- How long runs wait between a loss and the next multiplied step (candle rows with `inRun: true, traded: false`), against the week before.
- Whether multiplied steps on a different pair from the loss win more than on the same pair, now that there are many of them.
- Any `dailyStop` pause, and whether the user set a limit at all.

## Phase 3: calibrate when not to trade (4 Nov)

What changed (these change live trading at the defaults; `--no-calibration` and `--no-split-proof` restore the old behaviour):

- **Null-model calibration.** `daytrade-assist calibrate [--runs 200] [--candles 3000] [--data-dir]` runs the engine over seeded random walks matched to every saved pair's tick spacing and volatility (plus a default profile `*`), on all six timeframes, and writes the 99th percentile of the best rule's lower bound and of the track record's lower bound, at z 0 and z 1 (the levels' values), to `calibration.txt`. Live, each engine's bar is max(break-even + margin, that quantile), per quantity, and `signal.need` / `signal.trackNeed` in the candle rows say what the bar was. The app calibrates by itself two minutes after it opens when there is no usable file, and again when the file is over a week old (checked hourly). The file is tied to the settings it was made with (half-life, min-samples, track-half-life, split proof) and ignored, with a note in the Training tab, when they differ.
- **Split-sample proof.** Each rule's votes alternate between two halves; a rule qualifies only when both halves' lower bounds beat the bar as well. `training.txt` is now v2 (whole record, half A, half B per rule, then the track record, then the calibration panel); a v1 file is migrated on load by copying each record into both halves, with a note on stderr. Default on; `--no-split-proof` turns it off.
- **Calibration panel.** The engine keeps 10 buckets of (hits, picks) by the best pick's claimed rate (0.50–0.52 … 0.68+) and 10 by the track record's rate (under 0.40 … 0.72+), decayed with the track half-life, scored on every candle traded or not. Shown in the Training tab for the selected pair and timeframe, saved in `training.txt`, and written to every candle row as `signal.cal` (`[bucket edge, hits, picks, recent hits, recent picks]`). Candle rows grow by about 600 bytes.

Calibration on the saved ticks (19 profiles, 200 walks × 3,000 candles, 589,400 samples each, 4.8 s wall):

| timeframe | best rule's lower bound, z 1 | best rule's raw rate, z 0 | track record's lower bound, z 1 | track record's raw rate, z 0 |
|---|---|---|---|---|
| 1m, default profile | 0.563 | 0.617 | 0.543 | 0.565 |
| 1m, per pair (18) | 0.558–0.565 | 0.611–0.618 | 0.519–0.556 | 0.556–0.571 |
| 5m, per pair | 0.557–0.565 | 0.609–0.617 | 0.519–0.565 | 0.558–0.567 |

The bars barely depend on the pair, so the pair profiles mostly confirm the default. Break-even at 92% is 0.521: calibration raises the rule bar by about 4 points at z 1 and 10 points at z 0.

Effect, measured in the unit test (`calibration::tests`), fresh random walks at 1m, every level: 0.00% of candles traded (the split proof on top of the 99th-percentile bar takes it well under the 1% the bar alone would give; uncalibrated, the loosest level traded 1.75%). On a simulated 60% pattern (reversion 0.3, 8,000 candles): Careful 72%, Balanced 70%, No track record check 73%, **Active 24%**. The raw win rate the Active level judges rules by reaches further by luck than the lower bound, so its calibrated bar (0.617) is higher than a 60% rule can reliably clear within the sample. This is a real finding about raw-rate selection, not a bug: under calibration, Active is the strictest level on patterns. The README says so.

Before/after on the live decision logs (`scripts/calibration_check.py`): the "before" table is the Phase 1 baseline above (claimed 0.58–0.62 hits 45.7–46.5%, traded picks 43.1%). The "after" table needs the app to run with this build for a few thousand candles; the panel in the Training tab shows the same buckets live. The replay before/after is in the Phase 4 entry.

What to look for in the next weekly report:

- Far fewer trades at every level: on the OTC feed the bot should trade close to 0% of candles. Count candle rows with `traded: true` against all candle rows, and `signal.need` (should be about 0.56 at Careful/Balanced, 0.62 at Active).
- `status` rows with `trackZ` and the `Not calibrated` / `Calibrated` text in the Training tab; `calibration.txt` in the data folder, under a week old.
- The claimed-vs-realised buckets (`signal.cal` on the last candle row of each pair): on this feed every bucket should still sit near 50%; a calibrated engine shows the realised rate rising with the claimed one.
- Any trade whose `signal.best.lower` is below `signal.need`: there should be none.

## Phase 4: experiment harness (4 Nov)

What changed (tooling only; nothing traded live changes):

- **`daytrade-assist replay --all`** replays every `ticks/*.csv` through the engine on every timeframe and trade frequency level with no live gating, from a fresh engine per pair, and writes one CSV row per trade (`pair, tf, level, time, side, rule, claimed, lower, track, step, outcome, pnl, flat, holdout`). Per configuration it prints trades, win rate, flat result per trade with a 95% bootstrap interval (1,000 resamples, fixed `--seed`), the same for the first 70% and the last 30% of each pair's time (`--holdout`), and the P&L with and without the multiplier. The last lines give the number of configurations tried and the best one, judged by standard errors above a coin flip, against the best of that many on no-edge data (every decided trade redrawn as a coin flip, 1,000 rounds). It uses `calibration.txt` from the data folder when present; `--no-calibration --no-split-proof` replays the engine as it was before Phase 3. Output is byte-identical between runs (tested).
- **`reports/TEMPLATE-experiment.md`**: hypothesis, the exact setting, the pass rule (300+ trades on one setting, flat result above the threshold with the interval clear of it, holdout agrees, multiple-testing count), start date, results. The README's weekly-report notes say every strategy change gets one before it goes live.

Replay of the saved ticks (18 pairs, 25–30 Oct, 92% payout, $10, ×2.1 up to 4 steps), before and after Phase 3:

| configuration | before: trades | won | flat/trade [95%] | holdout 30% | after: trades | won | flat/trade |
|---|---|---|---|---|---|---|---|
| 15s Careful | 99 | 40.8% | −21.4% [−38.9, −1.1] | 34 trades, −15.3% | 0 | | |
| 15s Active | 3,583 | 49.3% | −5.2% [−8.2, −2.0] | 1,754, −3.4% | 23 | 43.5% | −16.5% |
| 30s Active | 1,905 | 50.1% | −3.8% [−8.1, +0.5] | 357, −9.8% | 0 | | |
| 1m Careful | 148 | 46.9% | −9.7% [−24.7, +6.5] | 33, −21.3% | 0 | | |
| 1m Balanced | 839 | 49.4% | −5.0% [−11.3, +1.4] | 301, −5.2% | 0 | | |
| 1m Active | 1,686 | 51.0% | −2.0% [−6.3, +2.6] | 481, −1.8% | 0 | | |
| 1m No track record check | 1,863 | 49.3% | −5.2% [−9.2, −1.1] | 686, −8.2% | 2 | 0% | −100% |
| 5m Active | 407 | 54.8% | +5.2% [−3.7, +14.7] | 358, +5.7% | 0 | | |
| 5m No track record check | 516 | 53.2% | +2.2% [−6.5, +10.6] | 418, +3.2% | 2 | 0% | |
| all 24 configurations | 23,192 trades | | | | 93 trades | 37% | −23% |

Before: 23 configurations with trades; the best (5m Active, +5.2% over 407 trades) is 1.9 standard errors above a coin flip, and the best of 23 configurations on no-edge data reaches 1.9 half the time (53rd percentile): what luck gives with this many tries. This is the same 5m hint as in the 2 Nov report, now with its multiple-testing context. After: 8 configurations with any trades, 93 trades in all across 18 pairs and 24 configurations, i.e. the calibrated engine trades about 0.1% of candles on these feeds, which is the "do not trade" answer the data called for. The 93 that remain lost (37% won), as 93 trades picked from noise would.

What to look for in the next weekly report: the live trade count against the replay's (a fresh engine per pair is stricter than one with weeks of training, so live should sit somewhat above 0.1% of candles but far below October's 0.7–15%); and that every experiment file under `reports/` was written before its run.

## Phase 5: real-market pairs and payout-first selection (4 Nov)

What changed:

- **Payout-first auto mode**, `--auto-pick payout|first` / *Auto picks*, default **payout**: when several pairs signal in the same candle, auto mode waits 0.4 s after the first signal for the other pairs' closes and trades the highest-paying one, entering at that pair's latest price. Before, the first pair to close got it. Expect auto trades to open about 0.4 s later than before (`analyze_trades.py` prints the send time into the candle) and to sit on the pairs with the best payout. A deferred signal (one waiting for the last order's result) is also replaced by a higher-paying pair's in the same candle.
- **Bounce entry**, `--bounce-entry [ms]` and `--bounce-miss skip|place` / *Entry*, default **off**: after a signal, the trade waits for the first tick against its direction inside the entry window and enters there; on a miss it is skipped or entered on the last tick before the wait ran out. Journal rows and order rows gain `entryWait` (ms after the candle close) and `bounced`. `replay --all --bounce-entry [--bounce-miss place]` replays it; the CSV gains `wait` and `bounced` columns.
- **Real-market pairs**: nothing in the flow treated them differently; `isOpen` from the asset table already gates them to market hours. The engine now counts ties (candles closing where they opened), saved with the training (`training.txt` gains a trailing `ties` field) and shown in the Training tab as a tag next to pairs over 3% and in every cell's tooltip. Training rows in the UI carry `ties`.

Replay of the saved real-pair ticks (EURUSD, EURGBP, EURCHF, AUDCAD, about 5 h each on 29 Oct; 1m and 5m; 92% payout, $10), the engine as it was before Phase 3 (no calibration, no split proof) since the calibrated engine makes no trades on 5 h of data:

| configuration | entry | trades | won | flat/trade [95%] | first 70% | holdout 30% |
|---|---|---|---|---|---|---|
| 1m Active | at the close | 149 | 50.7% | −2.4% [−17.1, +13.0] | 74, −7.7% | 75, +2.9% |
| 1m Active | bounce, skip on a miss | 127 (all bounced) | 53.0% | +1.6% [−14.3, +18.2] | 70, +0.3% | 57, +3.2% |
| 1m Active | bounce, place on a miss | 149 (127 bounced) | 51.5% | −1.1% [−15.2, +13.6] | 74, −3.8% | 75, +1.6% |
| 1m No track record check | at the close | 140 | 46.3% | −10.7% [−26.4, +5.1] | 97, −9.9% | 43, −12.5% |
| 1m No track record check | bounce, skip | 115 (all bounced) | 50.5% | −2.9% [−19.5, +13.7] | 87, −2.7% | 28, −3.4% |
| 5m, any level | | 0 | | | | |

Bounce entry moved the 1m result up by 4–8 points per trade on every level, which is the direction the tick-level finding predicts, but the best configuration (1m Active with bounce, +1.6%) is 0.7 standard errors above a coin flip, at the 33rd percentile of what the best of 3 configurations reaches on no-edge data. **Five hours on four pairs is far too little to say anything**: the intervals are ±15 points wide and there were no 5m trades at all. With calibration on, none of these configurations trade. The week of real-pair ticks in `reports/experiment-real-pairs.md` is what would settle it; its pass rule is 300+ trades per setting with the flat result above zero on both halves.

What to look for in the next weekly report: `entryWait` on auto trades (about 400 ms more than before), whether the highest-paying pair took the trade when two closed together (candle rows of the same slot), and, once the real-pair week starts, the tie rate and the open hours of each real pair in the payouts log.

## Phase 6: one regularised predictor, behind a flag (4 Nov)

What changed: `--predictor logistic` (default `rules`, the engine as before). An online logistic regression on the 12 base signals plus candle body and range as z-scores (15 weights with a bias), SGD with L2 shrinkage (`--lr` 0.05, `--l2` 0.001 as `Params`), trading when its probability clears the rule bar (break-even plus the margin, or the calibrated bar), still gated by the track record. `Engine` stays `Copy` and allocation-free; the model learns alongside the rules on every candle, so switching the flag costs nothing. Its pick is named `model logistic` in the journal and candle rows. Weights aren't in `training.txt`; they relearn from the saved ticks at start.

Tests: the unit test learns the alternating feed (fades the last candle, 190+ of 200 later candles called right) and trades under 2% of noise candles with a calibrated bar; `sim --revert 0.3 --predictor logistic` trades 44% of candles once learned.

Harness (`replay --all --tf 1m,5m --predictor logistic`), the saved OTC ticks (18 pairs, 92% payout):

| configuration | bars | trades | won | flat/trade [95%] | first 70% | holdout 30% |
|---|---|---|---|---|---|---|
| 1m Careful | break-even, no split proof | 439 | 53.0% | +1.7% [−7.2, +10.7] | 392, +2.9% | 47, −8.0% |
| 1m Active | break-even, no split proof | 1,831 | 51.2% | −1.7% [−6.3, +2.6] | 1,320, +0.4% | 511, −7.1% |
| 5m Active | break-even, no split proof | 521 | 48.8% | −6.2% [−14.5, +1.7] | 132, −15.6% | 389, −3.0% |
| 1m Careful | calibrated | 262 | 55.2% | +5.9% [−5.4, +17.6] | 222, +8.1% | 40, −6.3% |
| 1m Active | calibrated | 427 | 53.4% | +2.6% [−6.7, +11.2] | 331, +5.3% | 96, −6.9% |

Best of 8 configurations (break-even bars): the 51st percentile of what luck gives. Best of 7 (calibrated): the 91st percentile, still below the 95th that would mean anything, and every holdout is negative. On the 5 h of real-pair ticks: 1m Active 60 trades, 45.8% won, −11.9%; calibrated, 14–107 trades, 31–48% won. **Decision: the rules stay the default.** The predictor meets the "implement behind the flag, test on `--revert 0.3`, and stop" branch of the plan, since the real-pair week's data doesn't exist yet. Re-run the two harness commands above on that week's ticks before considering it further.

Also in this commit: the Phase 2 chain-payout correction (see the Phase 2 entry).

## Scanner and best-chance picking (27 Nov)

What changed: a **Scanner** tab ranks the streaming pairs paying `--scan-payout` (default 90%) or more for the next candle on the selected timeframe. `--auto-pick best` trades, of the pairs signalling in the same candle, the one with the highest score instead of the highest payout. The score is `p × (1 + payout) − 1`, with `p` the lower of the voting rule's lower bound and the track record's lower bound (the rule's alone while the pair has no picks). `--auto-scan` (UI: *Pairs traded → Auto: best of the scanned pairs*) turns on auto mode over every open pair paying the scan payout, ignoring the ticked list, with `--auto-pick best`. Defaults are unchanged: nothing trades differently until one of these is chosen.

What it does not change: which signals qualify. Every bar (calibration, split proof, track record, minimum payout, chain payout) is as before; this only chooses among pairs that already signal, and limits which pairs auto mode looks at.

What to look for in the next weekly report: `autoPick` and `autoScan` in the status rows of the decision log; when `best` is on, whether the pair traded in a slot was the one with the higher lower bounds among the candle rows of that slot, and whether trades picked that way won more often than the other signals of the same slot did (they should not on a random walk).
