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
- **Minimum payout for multiplied steps**, `--chain-min-payout` / *Multiplied steps need*. Default **0.90**. This is a change to live trading at the default: after a loss, a signal on a pair paying under 90% is skipped while the run stays open (`inRun` true and `canTrade` false in the status rows, and the candle row says `traded: false`). Base trades still need only `--min-payout` (85%). Expect fewer multiplied trades on pairs paying 85–89%, and runs that wait longer for a pair at 90%+.
- **Any pair may take the multiplied step**, `--chain-pair stay|any` / *After a loss, trade*. Default **any**: `heldOn` in the status rows is now null unless `stay` is chosen. Expect multiplied steps on a different pair from the loss, which October's data favoured (57.1% on 22 trades vs 46.5% on 306, far from proof).
- **Daily loss caps**, `--daily-loss-limit <amount>` and `--chain-loss-limit <n>` / *Daily caps*, both default 0 (off). When reached, the app pauses itself (`paused` true, `dailyStop` true, `stopReason` names the cap and the day's figure), resumes at local midnight or on Continue. The day's P&L and chains lost are in `run.txt` (two new columns) and in the status rows (`dayPnl`, `dayChainsLost`). Real-money trading switches off with the pause, as Pause does.
- The local day comes from `localtime_r` on macOS/Linux and `GetLocalTime` on Windows (`src/clock.rs`), no crate.

What to look for in the next weekly report:

- Trades at step ≥ 1 with `payout` under 0.90: there should be none from this build on.
- How long runs wait between a loss and the next multiplied step (candle rows with `inRun: true, traded: false`), against the week before.
- Whether multiplied steps on a different pair from the loss win more than on the same pair, now that there are many of them.
- Any `dailyStop` pause, and whether the user set a limit at all.
