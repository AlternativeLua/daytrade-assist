# Daytrade Assist

A desktop app that gives a CALL/PUT signal for the next candle of an OTC currency pair, reading live prices from Pocket Option. It keeps a binary-option-style paper account (fixed stake, fixed payout, one-candle expiry) so you can see whether the signals beat the break-even rate, and can place those trades on your Pocket Option demo account; real money only behind two confirmations. It is an experiment in how well an AI can build a trading bot, not advice.

## Run the app

**Windows 10/11:** download `DaytradeAssist-windows-x64.zip` from [Releases](../../releases), unzip it and run `Daytrade Assist.exe`. The app is unsigned, so SmartScreen may warn you: click **More info → Run anyway**. The window uses the WebView2 runtime that ships with Windows 10 and 11.

**macOS:** download `DaytradeAssist-macos-arm64.zip` from Releases, or build it yourself:

```
./scripts/bundle-macos.sh          # builds "dist/Daytrade Assist.app"
open "dist/Daytrade Assist.app"    # or drag it into /Applications
```

**From source (any OS):** `cargo run --release` with no arguments opens the same app window.

- **Pair:** the dropdown at the top left lists Pocket Option pairs that are live, saved pairs with no live prices, and four simulated `DEMO` pairs so you can try the app before connecting.
- **Timeframe:** 15s, 30s, 1m, 2m, 5m or 15m. This sets both the candle size and the trade expiry. Switching retrains from that pair's saved ticks in well under a second.
- **History tab:** every live trade, across sessions. You can filter by pair, timeframe, feed and period. **At a flat stake** (and the *Flat* column by day and by pair) shows what the trades made per 1 staked, as if every stake were the same. The multiplier changes how much is staked, not whether picks win, so judge strategy changes by this figure, and only after a few hundred trades. Below 300 trades the tile says so.

The app keeps its data in `~/Library/Application Support/Daytrade Assist` on macOS, or `%APPDATA%\Daytrade Assist` on Windows:
- `ticks/`: one log per pair, used for training on the next start.
- `training.txt`: what every pair has learned on every timeframe, carried over between sessions.
- `calibration.txt`: the bars rules must clear, measured on random walks (see *Calibration* under *How it decides*).
- `journal.jsonl`: trade history.
- `run.txt`: the run of losses in progress, so a restart carries on at the same multiplier step.
- `logs/`: decision logs, and a log of every change in Pocket Option's asset table.
- The browser extension: `pocket-option-bridge/` for Chromium browsers, and `pocket-option-bridge-firefox/` plus `pocket-option-bridge-firefox.xpi` for Firefox-based browsers.

Replacing the app with a newer version keeps all of it.

## Connect Pocket Option

Pocket Option has no public API. Instead, a small browser extension reads the price stream that your logged-in Pocket Option tab already receives, and forwards it to the app on `127.0.0.1:8787`. It never sees your password. It only sends anything to Pocket Option if you turn on demo-account trading (see below).

The app's **Connect Pocket Option** button walks you through these steps, with **Show folder** shortcuts.

**Chrome, Edge, Brave, Opera:**
1. Open `chrome://extensions` (or `edge://extensions`) and turn on **Developer mode**.
2. Click **Load unpacked** and choose the `pocket-option-bridge` folder in the data folder.

**Firefox, Zen, LibreWolf, Floorp, Waterfox** (Firefox 128 or newer):
- *To keep it installed* (Zen, LibreWolf, Floorp, Waterfox, Firefox Developer Edition or Nightly):
  1. In `about:config`, set `xpinstall.signatures.required` to `false`.
  2. In `about:addons`, click ⚙ → **Install Add-on From File…** and choose `pocket-option-bridge-firefox.xpi`. Allow the permissions it asks for.
- *Regular Firefox* only keeps Mozilla-signed add-ons. Load it for the session instead: `about:debugging#/runtime/this-firefox` → **Load Temporary Add-on…** → `pocket-option-bridge-firefox/manifest.json`. It's removed when Firefox restarts.
- If no prices arrive, go to `about:addons` → *Daytrade Assist bridge* → **Permissions** and turn everything on.

**Then:** open Pocket Option (the demo account is fine) and pick an OTC pair. The pair shows up in the app within a few seconds, together with the chart history Pocket Option loads, which the app trains on straight away.

Each pair you open in Pocket Option is added to the list. The extension's badge shows **ON** while prices are reaching the app.

The extension reads socket.io `updateStream` frames (`[["EURUSD_otc", <unix seconds>, <price>], …]`) and `history` arrays. These formats come from open-source Pocket Option clients and may change without notice. Pocket Option doesn't support third-party tools, so check its terms before using one.

## Training on several pairs

Every pair that sends prices learns all six timeframes at once, whether or not it's the pair on screen. Pocket Option only streams the pairs you have open, so open several (one per tab, or Pocket Option's multi-chart layout) to train them side by side.

The **Training** tab shows each pair and timeframe: candles learned, and how much of the bot's own track record there is proven (see *How it decides*). Green cells beat that pair's break-even and are traded. Orange cells have a rule that looks good, but the bot's picks there aren't winning enough, so it stands aside. Click a cell to select it.

What has been learned is saved to `training.txt` every minute, after chart history arrives, and when the app closes. On the next start it is merged with the saved tick logs, so learning carries on from where it stopped, even for history older than the week of ticks the logs keep. Demo pairs are simulated afresh each start, so their training isn't saved.

## Auto mode

**Pairs traded → Auto: any streaming pair** (or `--auto`) trades whichever pair has a qualified signal on the selected timeframe, not just the pair on screen. It trades pairs of the same kind as the selected one: Pocket Option pairs, or demo pairs.

- **Auto pairs → choose…** limits it to the pairs you tick. With none ticked it trades any pair.
- One trade at a time. When several pairs signal in the same candle, the highest-paying one gets it (**Auto picks → Highest payout first**, `--auto-pick payout`, the default): the app waits 0.4 s after the first signal for the other pairs' candles to close, which Pocket Option sends in the same frames, then enters at the chosen pair's latest price. *First pair to signal* (`--auto-pick first`) trades the first candle to close, as before. So the multiplier after a loss, Pause and the real-money loss limit work as before.
- After a loss, the multiplied step goes to whichever pair signals next (**After a loss, trade → Any pair that signals**, `--chain-pair any`, the default). *The pair that lost* (`--chain-pair stay`) waits for that pair's next signal instead; if it stops streaming, falls below the payout a multiplied step needs or is taken off the list, the run carries on with whichever pair signals next. October's trades gave no reason to wait: multiplied steps on the pair that lost won 46.5% (306 trades), and waiting stretched some chains over hours.
- Each pair is held to its own payout: it must pay at least the minimum payout, and its rule must beat that payout's break-even.
- Orders go to Pocket Option as usual, through the tab streaming that pair.
- Switching the chart doesn't reset the auto account or close its trade.
- If the open trade's pair stops sending prices, the paper trade is dropped after two candles and ten seconds. The order behind it is still running on Pocket Option: when its result arrives, it sets the multiplier and its profit or loss is booked into the account, journaled with `dropped: true`. Until then a real-money order counts as lost toward the loss limit.

## Scanner

The **Scanner** tab ranks the pairs that pay 90% or more (**Scan pairs paying at least**, `--scan-payout`) for the next candle on the selected timeframe, so you don't have to pick pairs by hand. The line at the top names the best one: the pair, CALL or PUT, and the candle it is for.

- **Next candle:** the rule voting on that candle and how often its recent votes were right. It is coloured when the pair has a signal the bot would trade, and grey while it stands aside (the Status column says why).
- **Win rate:** how often the bot's own picks on that pair and timeframe were right, traded or not.
- **Worth:** the expected profit per 1 staked at the pair's payout, if the next candle is won as often as the lower of those two win rates' lower bounds. Pairs are ranked by it, signals first. Lower bounds are used so that a short lucky record doesn't outrank a long steady one.
- **Pairs traded → Auto: best of the scanned pairs** (or `--auto-scan`) trades the top signal of each candle: auto mode on every open pair paying the scan payout instead of a ticked list, with **Auto picks → Best chance first** (`--auto-pick best`).

The percentages say how often past picks were right. They are not a forecast: on a feed with no pattern every pair sits near 50%, and the one that ranks first got there by luck. Pocket Option only streams prices for the pairs you have open, so a pair has to be open there to be ranked; the ones that pay enough but aren't open are listed at the bottom.

## Running overnight

**Sleep → Stay awake, screen stays on** (or `--keep-awake`) stops the computer sleeping while the app is open. On macOS it holds the same power assertions as `caffeinate` (`pmset -g assertions` lists them), which also stops App Nap from slowing the app down. *Stay awake, screen can turn off* saves power, but the browser streaming Pocket Option may then be throttled, so the screen-on option is the safer choice overnight. An **AWAKE** pill shows while it's on.

On a laptop, keep the lid open and the charger plugged in, because closing the lid still sleeps it. Keep the Pocket Option tab open and logged in. Real-money trading still turns itself off on restart and at the loss limit, so check it before leaving it unattended.

## Placing trades on Pocket Option

By default the app only shows signals and keeps its own paper account. The **Pocket Option** setting in the account card changes that:

- **Place trades on demo account:** every live paper trade on a Pocket Option pair becomes an order on your demo account, with the same direction and amount (including the multiplier after a loss). Its expiry is one candle of the selected timeframe.
- **Place trades with REAL money:** the same, but on your real-money account. Turning it on takes two confirmations:
  1. Read the risks, set a loss limit and tick that you understand.
  2. Type `REAL`.

  The server also refuses the switch unless it carries the confirmation, so a stray click or another web page can't turn it on.

  Real-money trading turns itself off when you restart the app, when you press Pause, or when trades placed with real money have lost the loss limit (`--loss-limit`, default 100). That limit is measured on the matching paper trades. While it's on, a red banner stays at the top of the window.

How orders are placed:
- The extension sends Pocket Option's own `openOrder` message, the same one the site's Buy buttons send, through your open Pocket Option tab.
- It only sends an order on a connection whose login matches the order's account: demo orders on a demo login, real orders on a real-money login. A mismatch is refused and shown in the app, never guessed.
- An order the extension hasn't picked up within 3 seconds is dropped, never placed late.
- Pocket Option's result settles the paper trade, not the app's candle close. Its entry and exit can be a tick away from the app's candle, so the two disagreed on about 3% of trades when each kept its own result. Now the paper trade is held open until Pocket Option's result arrives, up to 5 seconds after its candle closes, and settles the way Pocket Option paid it: the multiplier follows, and the journal row keeps both prices (`exit` is the candle close, `poExit` and `poOutcome` are Pocket Option's). With no result 5 seconds after the candle closes, the candle close settles it. A signal that arrives while the result is due waits for it (up to 5 seconds into the candle on 1m) and is skipped if it doesn't come in time.
- An order that is never placed (refused by Pocket Option, no tab streaming the pair, or not picked up in time) isn't booked as a paper trade. Any run of losses ends there, because the multiplied stake meant to recover it never went in. When Pocket Option refuses an amount as too big (`IncorrectMaxAmount`), later runs end before reaching that amount.
- A candle whose closing price arrives late (prices stalled for a while) isn't traded: the trade has to open within the first tenth of the candle, between 1 and 5 seconds. Otherwise Pocket Option would run a full expiry from the late entry while the paper trade got only the rest of the candle.
- Each order records the payout the paper trade was priced at, next to what Pocket Option paid, in `pocket-option-orders.jsonl`.

**Bounce entry** (`--bounce-entry [ms]`, *Entry* in the account card, off by default) is an experiment for the real-market pairs, whose next tick reverses 61–66% of the time: after a signal at the candle close, the trade waits inside the entry window for the first tick that moves against its direction (a down-tick for a CALL) and enters there. If none comes within the wait (default: the entry window, 1–5 s), *else skip* drops the trade and *else enter at the window's end* (`--bounce-miss place`) enters on the last tick before the wait ran out. Every journal and order row records `entryWait` (ms after the candle close) and `bounced`, so the effect can be measured; `replay --all --bounce-entry` replays it on saved ticks.

**Pause / Continue** (top right) stops all new trades: paper, demo and real. Signals and learning keep running.

The **Pocket Option trades** tab shows each order's account, status (sent, open, won, lost or rejected) and the profit Pocket Option reports. These can differ slightly from the paper trades because of entry timing.

## Real-market pairs

Pairs without `_otc` in the name (`EURUSD`, `EURGBP`, …) are Pocket Option's real-market feeds. They flow through the bridge, the payout filter, the auto list, training and the journal like OTC pairs: open them in Pocket Option and they stream. Two differences matter. They are only open during market hours, which the asset table reports, so outside them they show as *closed* and are not traded. And their prices tick in smaller steps, so far more candles close where they opened: 4–7% ties at 1m against under 1.5% on OTC. A tie is refunded on Pocket Option and not scored here; the Training tab shows the tie rate next to a pair when it is over 3%, and in each cell's tooltip. The analysis of 4 Nov 2026 (`reports/analysis-2026-11-04.md`) found the only structure in any feed on these pairs, at the tick level; `reports/experiment-real-pairs.md` is the plan for testing it.

## Decision logs

Each live candle is appended to `logs/decisions-YYYY-MM-DD.jsonl` in the data folder. Each line records the candle's prices, all 12 base signals, the chosen rule and its record, whether it traded, and the payout, mode and stake settings at the time. Settlements, Pocket Option order results and every settings change are logged there too. Besides the pair on screen, every pair auto mode may trade is logged on the traded timeframe, and other streaming pairs log the candles with a signal or a candidate rule, so the pairs auto mode actually trades can be reviewed. Every change in Pocket Option's asset table goes to `logs/payouts-YYYY-MM-DD.jsonl` (`t`, `asset`, `payout`, `open`), which is how a weekly report measures time spent at each payout. **Open decision logs folder** in the account card shows the folder. These logs are what's needed to review and refine the strategy later: share the folder, or point Claude at it.

Two scripts read them (standard-library Python, no packages needed):

```
python3 scripts/analyze_trades.py --days 7       # trades vs break-even, runs, paper vs Pocket Option, builds, payouts, settings
python3 scripts/calibration_check.py --days 30   # claimed confidence vs realised hit rate, candle by candle
```

`analyze_trades.py` prints everything on this computer's clock: Pocket Option's feed clock runs about 2 hours ahead, and the script measures the offset from the orders' request ids. `calibration_check.py` is the first thing to run after any strategy change: on a feed with no pattern every row sits near 50%, and a calibrated engine shows the realised rate rising with the claimed one.

### Replaying everything

```
daytrade-assist replay --all                                  # every saved pair, all six timeframes, all four levels
daytrade-assist replay --all --tf 1m,5m --frequency careful,active --out /tmp/r.csv
daytrade-assist replay --all --no-calibration --no-split-proof  # the engine as it was before November 2026
```

`replay --all` runs every `ticks/*.csv` in the data folder through the engine with no live gating (no payout filter, no entry window, no pause), from a fresh engine per pair, and writes one CSV row per trade: pair, timeframe, level, time, side, rule, its claimed rate and lower bound, the track record's rate, the multiplier step, outcome, P&L and the flat result. For each configuration (timeframe × level) it prints the trades, win rate and flat result per trade with a 95% bootstrap interval, the same for the first 70% of each pair's time and for the last 30% (the holdout, `--holdout`), and the P&L with and without the multiplier. The last lines say how many configurations were tried and where the best one sits against what that many tries reach on no-edge data (every decided trade redrawn as a coin flip, 1,000 rounds): a best configuration at the 60th percentile of that is luck. The same ticks and settings give byte-identical output, so a result can be reproduced.

### Weekly report notes

Every strategy change gets a pre-registered experiment before it goes live: copy `reports/TEMPLATE-experiment.md`, write down the hypothesis, the exact setting, the pass rule (at least 300 trades on one setting, a flat result above the threshold with the bootstrap interval clear of it, and a holdout that agrees) and the start date, then fill in the results when the run ends. The weekly report checks the pass rule; it doesn't go looking for a good number. `reports/changes-2026-11.md` lists what each build changed in the data.

## Payouts and stake sizing

**Payout filter.** The bridge also reads Pocket Option's asset table, so the app knows each pair's live payout and whether it's open. Only pairs paying **85% or more** are traded (`--min-payout`). Below that, signals still show but no trade is placed. The **Payouts** tab lists every OTC currency pair by current payout. Pocket Option only streams prices for pairs you open, so open a high-payout pair there to trade it. Each trade is priced at the payout it opened with.

**Balance** (*Balance* in the account card). Either a paper balance you type in (`--balance`, default 1000), or **Sync with Pocket Option**: the account then follows the balance Pocket Option reports. That's the demo account's balance when trades go to demo or nowhere, and the real account's in real-money mode. % stakes and the check that a stake is affordable then use your actual balance. The bridge (0.6.0 or newer) reads the balance when the Pocket Option tab loads and after each trade, so reload the tab if it shows *Waiting for your balance*.

**Reset P&L** (top right of the account card) starts the account over at the paper balance, or at your Pocket Option balance when synced. P&L, the win/loss count, the session's trades and the multiplier after a loss go back to zero. The History tab, training and the real-money loss limit's count are kept, and an open trade still settles into the new account.

**Stake as a % of the balance** (`--stake-pct`, *Stake → % of balance* in the app). Each run of trades starts at that % of the paper balance, at least 1. A multiplied stake after a loss scales the run's first stake, not the lower balance. With *Sync with Pocket Option* it's a % of your Pocket Option balance; otherwise of the paper balance.

**Stake as a % of the balance per chain** (`--chain-risk`, *Stake → % of balance per chain* in the app). The base amount is that share of the balance divided by what a full run of losses costs (the sum of the multiplier's powers over every step: 36.2× the base at ×2.1 with 4 losses), so a whole chain costs about that share of the balance, whatever the multiplier settings:

| balance | chain risk | base amount | full chain (5 losses) |
|---|---|---|---|
| 10,000 | 10% | 27.61 | 1,000 |
| 10,000 | 2% | 5.52 | 200 |
| 1,000 | 10% | 2.76 | 100 |

At least 1, to the cent. The account card shows the base and the full-chain cost. Picking *% of balance* or a fixed amount turns it off. Default: off.

**Amount and multiplier after a loss** (`--stake`, `--martingale` default 4, `--martingale-mult` default 2.1). After a loss the next amount is multiplied by 2.1, up to 4 losses in a row (10 → 21 → 44.10 → 92.61 → 194.48). A win, a fifth loss in a row, or a multiplied amount the paper balance can't cover goes back to the base amount. You can change all three in the app's account card, or set *After a loss* to keep the same amount.

At an 85% payout, 2.1× recovers the earlier losses if the win comes within 3 losses. Five losses in a row cost 36.2× the base amount.

**Minimum payout for multiplied steps** (`--chain-min-payout`, default 90%, *Multiplied steps need* in the app). At ×2.1 a win only repays the chain's earlier losses if the payout is high enough for its step:

| win at step | payout needed to repay the chain |
|---|---|
| 1 | 47.6% |
| 2 | 70.3% |
| 3 | 81.1% |
| 4 | 86.2% |

Below 86.2% a win at the last step no longer repays the chain, so the chain's one job fails. A multiplied step is therefore only placed on a pair paying at least this setting. While a run is open and another streaming pair pays that much, a signal on a pair paying less is skipped (the account card says so) and the better-paying pair takes the step. When no pair pays enough, including with a single pair on screen, the run ends and the trade goes in at the base amount: on a pair paying 85–89% the multiplier never engages, which is the point. Base trades still only need the minimum payout above.

**Daily loss caps** (`--daily-loss-limit` and `--chain-loss-limit`, both default 0 = off, *Daily caps* in the app). When the day's paper P&L reaches the loss limit, or that many full runs of losses have been lost in the day, trading pauses the way **Pause** does, with the reason in the banner. The day is this computer's calendar day. Trading resumes at local midnight, or when you press **Continue**. The day's figures are kept in `run.txt`, so a restart on the same day keeps counting.

A run of losses survives a restart. The step, the run's base amount and the pair it is held on are saved to `run.txt` in the data folder whenever they change, and the next start carries on from there: the account card says *Resumed run at step N* until the run moves on. **Reset P&L** ends the run, and `--fresh-run` starts at the base amount without one.

What multiplying does and doesn't do (6 simulated runs × 20,000 candles each, $10 base stake, ×2):

| feed | payout | doubling | win rate | return per $ staked | worst drawdown | runs that lost 90%+ of $1,000 |
|---|---|---|---|---|---|---|
| no edge | 92% | off | 49.6% | −4.9% | 796 | 0/6 |
| no edge | 92% | ×2, 4 times | 49.6% | −4.3% | 2,402 | 3/6 |
| weak edge | 85% | off | 55.4% | +2.5% | 624 | 0/6 |
| weak edge | 85% | ×2, 4 times | 55.4% | +3.3% | 3,318 | 0/6 |
| real edge | 92% | off | 56.5% | +8.5% | 364 | 0/6 |
| real edge | 92% | ×2, 4 times | 56.5% | +7.8% | 3,098 | 0/6 |

Doubling never changes the win rate, and it barely changes the return per dollar staked. What it does is stake more after losses, which multiplies the drawdowns about 5 times. At an 85% payout, a win only recovers the earlier losses if it comes within 2 losses. Five losses in a row cost 31× the base stake.

**Trade frequency** (*Trade frequency* in the app, remembered between sessions) sets how sure the bot must be before it trades. It sets the rules' confidence (`--z`) and the track record check (`--track-z`, `--track-min`, see *How it decides*) together:

| level | rules | track record | 1m on the saved Pocket Option ticks ($10, 88%) |
|---|---|---|---|
| Careful (default) | lower bound beats break-even | lower bound beats break-even, 40+ picks | 0.7% of candles, 43.8% won, −$1.77 a trade |
| Balanced | lower bound | win rate beats break-even, 20+ picks | 5.9% of candles, 51.2% won, −$0.38 a trade |
| Active | win rate beats break-even | win rate, 20+ picks | 15% of candles, 52.2% won, −$0.18 a trade |
| No track record check | lower bound | — | 16% of candles, 49.5% won, −$0.69 a trade |

On 15s and 2m Careful made no trades, and every looser level lost money there. On 30s Balanced came closest, at −$0.07 a trade. These figures rest on few trades, so they're noisy, and no level reached break-even on these feeds.

## How it decides

OTC prices come from each broker's own price generator, and the generators aren't public, so no fixed indicator recipe can be trusted to carry over. The bot learns from the feed it is given instead:

1. Each closed candle feeds 12 base signals: last candle colour, 3-candle streak, the move in the last sixth of the candle, RSI(2), RSI(14), Bollinger ±2σ and ±1σ, stochastic(5,3), EMA 9/21 trend, wick rejection, trend pullback, and where the close sits in the candle's range.
2. Each base signal is a pair of rules: **follow** (trade in its direction) and **fade** (trade against it), 24 rules in total. The feed decides which direction works.
3. Every vote from every rule is scored against the next candle, whether it was traded or not. Recent votes count more (`--half-life`, 400 votes by default).
4. A rule only qualifies while the lower confidence bound of its win rate (Wilson, `--z`) is above the bar: the pair's break-even rate at its current payout (54.1% at 85%, 52.1% at 92%), or the calibrated bar below when that is higher. Its votes also alternate between two halves, and both halves have to clear the bar on their own (`--no-split-proof` turns this off): a lucky streak rarely survives both.
5. **Track record.** The best of 24 rules always looks better than it is, because whichever rule got lucky lately rises to the top. On a feed with no lasting pattern that is usually a trend-follower riding the last move, so the bot would jump on a trend just as it ran out. To catch this, the bot scores its own picks on the next candle, traded or not, with a shorter memory (`--track-half-life`, 300 picks). That record is out of sample, because each pick is made before its candle is known. A qualifying rule is only traded once the bot has made at least 40 picks (`--track-min`) and the lower bound of their win rate is above break-even. When a trend breaks or the market turns choppy, the record drops and the bot stands aside. It resumes by itself when its picks win again. `--track-min 0` turns this off.

Each pair and timeframe is learned separately. The decision takes about 250 ns. Logging, the UI and the bridge all run on other threads, after the decision is made.

### Calibration: what luck reaches

The best of 24 rules always looks good. On a random walk, the luckiest rule's lower bound (z 1) sits above break-even much of the time, and its raw win rate (z 0) further still. So instead of a fixed `z`, the app measures what the rules reach by luck and puts the bar there:

```
daytrade-assist calibrate                 # 200 random walks × 3,000 candles per pair and timeframe
daytrade-assist calibrate --runs 50       # quicker and rougher
```

For every pair with a tick log (matching its tick spacing and volatility), plus a default profile for pairs without one, it runs the engine over seeded random walks on all six timeframes and records, at every candle, the best rule's lower bound and the track record's lower bound at each trade frequency level's `z`. The 99th percentile of each goes to `calibration.txt` in the data folder. Live, a rule's lower bound then has to beat the higher of break-even and that quantile, and so does the track record's. On noise the engine trades about 1% of candles or less; a real pattern still clears the bar, though it takes longer to prove.

The app does this by itself: two minutes after it opens, and again whenever the file is over a week old, it calibrates in the background (a few seconds on a laptop: 19 pairs took 5 seconds) and the Training tab says when it last did. Without a file it behaves as before (break-even is the bar) and the Training tab says *Not calibrated, run calibrate*. `--no-calibration` keeps break-even as the bar. The file is only used while the settings it was made with (`--half-life`, `--min-samples`, `--track-half-life`, the split proof) are the same.

What the bars come out at on the default profile (one tick a second), 1m candles:

| statistic | z | bar (99th percentile on noise) | break-even at 92% |
|---|---|---|---|
| best rule's lower bound | 1 | 0.563 | 0.521 |
| best rule's raw win rate | 0 | 0.616 | 0.521 |
| track record's lower bound | 1 | 0.515 (break-even stays the bar) | 0.521 |
| track record's raw win rate | 0 | 0.569 | 0.521 |

The raw win rate reaches further by luck than the lower bound, so under calibration the *Active* level (which judges rules by their raw rate) gets the highest bar and trades a marginal pattern less than *Careful*, not more: on a simulated 60% pattern Careful trades 72% of candles, Balanced 70%, No track record check 73%, Active 24%. The levels then differ mainly in how much track record they ask for.

### One regularised predictor (experiment)

`--predictor logistic` replaces the best-of-24 pick with one online logistic regression on the 12 base signals plus the candle's body and range as z-scores: 15 weights, updated by stochastic gradient descent with L2 shrinkage on every decided candle (`--lr`, default 0.05; `--l2`, default 0.001). It trades when the predicted probability clears the same bar as a rule's lower bound (break-even plus the margin, or the calibrated bar), and the track record still gates it. One model with 15 weights overfits far less than picking the best of 24 independent records, and it outputs a probability that the claimed-vs-realised panel can check. Its weights aren't saved between sessions; they relearn from the saved ticks on each start. The Rules tab keeps scoring the rules alongside.

Replayed on the saved ticks (`replay --all --predictor logistic`), it is no better than the rules: on the OTC pairs the in-sample gains vanish on the holdout (1m Careful, calibrated: +8.1% per trade on the first 70%, −6.3% on the last 30%; the best of 7 configurations sits at the 91st percentile of what luck gives), and on the 5 h of real-pair ticks it lost. So the rules stay the default. The flag is there for the real-pair week.

**Claimed vs realised.** The Training tab also shows, for the selected pair and timeframe, every best pick scored on the next candle (traded or not), filed by the win rate the rule claimed at the time and by the track record's rate at the time. On a feed with no pattern every row sits near 50% whatever was claimed. These buckets are saved with the training and written to the decision logs' candle rows (`signal.cal`), with the bars in force (`signal.need`, `signal.trackNeed`).

### Calibration (simulated, 6 seeds × 20,000 candles, z = 1, fixed stake)

| feed | candles traded | win rate | per $1 staked | without the track record |
|---|---|---|---|---|
| random walk (no edge) | 0% | — | 0 | 0.4% traded, −0.18 |
| weak reversal (true ≈53%, below break-even) | 0.3% | 50.6% | −0.06 | 10.5% traded, −0.013 |
| reversal 0.2 (true ≈56%) | 46% | 56.4% | +0.044 | 80% traded, +0.051 |
| reversal 0.3 (true ≈60%) | 94% | 59.9% | +0.108 | 98% traded, +0.107 |
| momentum 0.2 | 49% | 56.6% | +0.048 | 81% traded, +0.052 |

On noise and on edges too small to pay, it now almost never trades. On a strong pattern it trades nearly every candle. The cost is a marginal edge (56%): it trades about half as often there, because its own record takes longer to prove itself. Lower `--z` (e.g. 0 or 0.5) for more signals at the cost of more noise trades.

### What the real Pocket Option data showed (October 2026)

Replaying the saved tick logs (8 OTC pairs, about 7,000 one-minute candles) through the app, with a fixed $10 stake at an 88% payout:

| timeframe | without the track record | with it |
|---|---|---|
| 15s | 1,496 trades, 50.9% won, −$634 | no trades |
| 30s | 746 trades, 48.9% won, −$598 | 73 trades, 47.9% won, −$72 |
| 1m | 709 trades, 49.6% won, −$472 | 32 trades, 43.8% won, −$57 |
| 2m | 409 trades, 48.9% won, −$330 | no trades |

The 568 trades the app had already placed on these pairs won 48.6%. Their rules had claimed recent win rates of 56–62%, and the rules claiming 60% or more won only 45%. None of the 12 base signals predicted the next candle better than about 51% on any timeframe, and neither did streaks or trend strength. So far these OTC feeds behave like a coin flip, and the right decision has mostly been not to trade. The track record exists so that the bot reaches that conclusion by itself, and starts trading again if a pattern shows up.

Whether a real OTC feed has any pattern is an open question, and the answer can differ by broker, pair, timeframe and day. Paper trade for a few thousand candles before trusting anything, and don't read much into fewer than a few hundred trades.

## Command line

```
daytrade-assist pocket --tf 30s                     # bridge + web UI + terminal output
daytrade-assist sim --revert 0.2 --tf 1m            # instant backtest on simulated ticks
daytrade-assist replay ticks.csv --asset EURUSD_otc --tf 15s
daytrade-assist replay --all --tf 1m,5m --out results.csv   # batch replay of every saved pair, see "Replaying everything"
daytrade-assist tcp 127.0.0.1:7000 --ui             # push `asset,timestamp,price` lines from anything
daytrade-assist app --fresh-run                     # don't carry on the last session's run of losses
daytrade-assist calibrate                           # measure what the rules reach by luck, per saved pair
daytrade-assist --help
```

Tick lines are `price`, `timestamp,price` or `asset,timestamp,price` (unix seconds or ms). `cargo build --release --no-default-features` builds without the native window; the app then opens in your browser.

`cargo test` runs the unit tests plus end-to-end tests that start the real binary and talk to it the way the browser bridge and the UI do. CI runs them on Windows, macOS and Linux.
