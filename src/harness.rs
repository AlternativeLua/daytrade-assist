//! Batch replay: every saved pair through the engine on every timeframe and
//! trade frequency level, with no live gating (no payout filter, no entry
//! window, no pause), so a strategy change is judged on the same data every
//! time. One CSV row per trade; per configuration a win rate, the flat result
//! per trade with a bootstrap interval, the same on the first part of each
//! pair's time and on the holdout at the end, the P&L with and without the
//! multiplier, and a check of the best configuration against what that many
//! tries would reach on no-edge data. The same ticks and settings give
//! byte-identical output.

use std::collections::BTreeMap;
use std::io::{self, Write};

use crate::calibration::Calibration;
use crate::candle::Aggregator;
use crate::feed::Tick;
use crate::paper::{Martingale, Outcome, Paper};
use crate::session::tf_label;
use crate::strategy::{Engine, Frequency, Params, Side, expert_name};

const BOOTSTRAPS: usize = 1000;
const PERMUTATIONS: usize = 1000;
/// Big enough that no stake is ever refused, so every signal trades.
const BALANCE: f64 = 1e12;

pub struct Settings {
    pub tfs: Vec<i64>,
    pub levels: Vec<Frequency>,
    pub payout: f64,
    pub stake: f64,
    /// Share of each pair's time kept as the holdout at the end.
    pub holdout: f64,
    pub martingale: Martingale,
    pub params: Params,
    pub calibration: Option<Calibration>,
    pub seed: u64,
    /// Bounce entry: the longest wait in ms (-1 for the entry window) and whether to place on a miss.
    pub bounce: Option<(i64, bool)>,
}

#[derive(Clone, Debug)]
pub struct TradeRow {
    pub pair: String,
    pub tf: i64,
    pub level: Frequency,
    pub time_ms: i64,
    pub side: Side,
    pub rule: String,
    pub claimed: f64,
    pub lower: f64,
    pub track: f64,
    pub step: u32,
    pub outcome: Outcome,
    /// With the multiplier, as the paper account staked it.
    pub pnl: f64,
    /// Per 1 staked: the payout on a win, -1 on a loss, 0 on a tie.
    pub flat: f64,
    pub holdout: bool,
    /// Ms after the candle close the trade entered, and whether on a tick against it.
    pub wait_ms: i64,
    pub bounced: bool,
}

/// A signal waiting for a tick against its direction.
struct Pending {
    side: Side,
    rule: String,
    claimed: f64,
    lower: f64,
    track: f64,
    from: Tick,
    /// The last tick seen, which a miss enters at when the deadline falls between ticks.
    last: Tick,
    until_ts: i64,
}

/// Replays one pair on one timeframe at one level.
fn replay_one(s: &Settings, pair: &str, ticks: &[Tick], tf: i64, level: Frequency) -> Vec<TradeRow> {
    let breakeven = 1.0 / (1.0 + s.payout);
    let p = level.apply(s.params);
    let mut engine = Engine::new(p, breakeven);
    if let Some(cal) = &s.calibration {
        let rule = cal.get(pair, tf, p.z).map_or(0.0, |r| r.rule);
        let track = cal.get(pair, tf, p.track_z).map_or(0.0, |r| r.track);
        engine.set_calibration(rule, track);
    }
    let mut agg = Aggregator::new(tf);
    let mut paper = Paper::new(BALANCE, s.stake, s.payout, s.martingale);
    let (t0, t1) = (ticks.first().map_or(0, |t| t.ts_ms), ticks.last().map_or(0, |t| t.ts_ms));
    let cut = t0 + ((t1 - t0) as f64 * (1.0 - s.holdout)) as i64;
    let mut out = Vec::new();
    let mut open: Option<(String, f64, f64, f64)> = None;
    let mut pending: Option<Pending> = None;
    let window = crate::session::entry_window_ms(tf);
    let wait = s.bounce.map(|(w, _)| if w < 0 { window } else { w.min(window) });
    for &t in ticks {
        // A bounce entry waiting for a tick against it enters there, or at the end of the wait.
        if let Some(pd) = &mut pending {
            let against = match pd.side {
                Side::Call => t.price < pd.last.price,
                Side::Put => t.price > pd.last.price,
            };
            let slot = agg.slot(pd.from.ts_ms);
            // The wait ends first: a tick after the deadline can't be the entry, however it moves.
            let timed_out = t.ts_ms >= pd.until_ts;
            if against || timed_out {
                let pd = pending.take().unwrap();
                // On a miss, the entry is the last tick before the deadline, inside the signal's candle.
                let against = against && !timed_out;
                let at = if against { Some(t) } else if s.bounce.is_some_and(|(_, place)| place) { Some(pd.last) } else { None };
                if let Some(at) = at.filter(|at| agg.slot(at.ts_ms) == slot) {
                    if paper.open.is_none() && paper.open(pd.side, at.price, slot) {
                        if let Some(tr) = &mut paper.open {
                            tr.wait_ms = at.ts_ms - pd.from.ts_ms;
                            tr.bounced = against;
                        }
                        open = Some((pd.rule, pd.claimed, pd.lower, pd.track));
                    }
                }
            } else {
                pd.last = t;
            }
        }
        let Some(closed) = agg.push(t) else { continue };
        if paper.open.is_some_and(|o| closed.slot >= o.expiry_slot) {
            if let (Some(st), Some((rule, claimed, lower, track))) = (paper.settle_at(closed.close), open.take()) {
                out.push(TradeRow {
                    pair: pair.to_owned(),
                    tf,
                    level,
                    time_ms: st.trade.expiry_slot * tf,
                    side: st.trade.side,
                    rule,
                    claimed,
                    lower,
                    track,
                    step: st.trade.step,
                    outcome: st.outcome,
                    pnl: st.pnl,
                    flat: match st.outcome {
                        Outcome::Win => st.trade.payout,
                        Outcome::Loss => -1.0,
                        Outcome::Tie => 0.0,
                    },
                    holdout: st.trade.expiry_slot * tf >= cut,
                    wait_ms: st.trade.wait_ms,
                    bounced: st.trade.bounced,
                });
            }
        }
        let sig = engine.on_close(&closed);
        if let (Some(side), Some(best)) = (sig.side, sig.best) {
            let (verb, base) = expert_name(best.expert);
            let rule = format!("{verb} {base}");
            if paper.open.is_some() || pending.is_some() {
                continue;
            }
            match wait {
                Some(w) => {
                    pending = Some(Pending {
                        side,
                        rule,
                        claimed: best.rate,
                        lower: best.lower,
                        track: sig.track.rate,
                        from: t,
                        last: t,
                        until_ts: t.ts_ms - t.ts_ms.rem_euclid(tf) + w,
                    })
                }
                None => {
                    if paper.open(side, t.price, agg.slot(t.ts_ms)) {
                        open = Some((rule, best.rate, best.lower, sig.track.rate));
                    }
                }
            }
        }
    }
    out
}

/// Every pair on every timeframe and level, in a fixed order.
pub fn run(s: &Settings, files: &[(String, Vec<Tick>)]) -> Vec<TradeRow> {
    let mut rows = Vec::new();
    for (pair, ticks) in files {
        for &tf in &s.tfs {
            for &level in &s.levels {
                rows.extend(replay_one(s, pair, ticks, tf, level));
            }
        }
    }
    rows
}

pub fn write_csv(rows: &[TradeRow], w: &mut impl Write) -> io::Result<()> {
    writeln!(w, "pair,tf,level,time,side,rule,claimed,lower,track,step,outcome,pnl,flat,holdout,wait,bounced")?;
    for r in rows {
        writeln!(
            w,
            "{},{},{},{},{},{},{:.4},{:.4},{:.4},{},{},{:.2},{:.4},{},{},{}",
            r.pair,
            r.tf / 1000,
            r.level.name(),
            r.time_ms,
            if r.side == Side::Call { "CALL" } else { "PUT" },
            r.rule,
            r.claimed,
            r.lower,
            r.track,
            r.step,
            match r.outcome {
                Outcome::Win => "WIN",
                Outcome::Loss => "LOSS",
                Outcome::Tie => "TIE",
            },
            r.pnl,
            r.flat,
            r.holdout as u8,
            r.wait_ms,
            r.bounced as u8,
        )?;
    }
    Ok(())
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn coin(&mut self) -> bool {
        self.next() & 1 == 1
    }
}

struct Stats {
    n: usize,
    wins: usize,
    losses: usize,
    flat: f64,
    lo: f64,
    hi: f64,
}

/// Mean flat result per trade with a 95% bootstrap interval (fixed seed).
fn stats(flats: &[f64], wins: usize, losses: usize, rng: &mut Rng) -> Stats {
    let n = flats.len();
    if n == 0 {
        return Stats { n, wins, losses, flat: 0.0, lo: 0.0, hi: 0.0 };
    }
    let mean = flats.iter().sum::<f64>() / n as f64;
    let mut means: Vec<f64> = (0..BOOTSTRAPS)
        .map(|_| (0..n).map(|_| flats[rng.below(n)]).sum::<f64>() / n as f64)
        .collect();
    means.sort_by(f64::total_cmp);
    Stats { n, wins, losses, flat: mean, lo: means[(BOOTSTRAPS as f64 * 0.025) as usize], hi: means[(BOOTSTRAPS as f64 * 0.975) as usize] }
}

fn ordinal(n: usize) -> String {
    let suffix = match (n % 10, n % 100) {
        (1, 11) | (2, 12) | (3, 13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

fn line(label: &str, st: &Stats) -> String {
    if st.n == 0 {
        return format!("{label}: no trades");
    }
    let rate = if st.wins + st.losses > 0 { st.wins as f64 / (st.wins + st.losses) as f64 } else { 0.0 };
    format!(
        "{label}: {} trades, {:.1}% won, flat {:+.1}% per trade [{:+.1}, {:+.1}]",
        st.n,
        rate * 100.0,
        st.flat * 100.0,
        st.lo * 100.0,
        st.hi * 100.0
    )
}

/// How far a configuration's flat result sits above a coin flip at this
/// payout, in standard errors, so that a 4-trade fluke and a 400-trade edge
/// are judged on the same footing.
fn z_score(flats: &[f64], payout: f64) -> f64 {
    let n = flats.len();
    if n == 0 {
        return f64::NEG_INFINITY;
    }
    let mu = (payout - 1.0) / 2.0;
    let sd = (payout + 1.0) / 2.0;
    flats.iter().map(|f| f - mu).sum::<f64>() / (sd * (n as f64).sqrt())
}

/// The report: per configuration, then the multiple-testing check. `pairs`
/// is how many tick logs were replayed.
pub fn report(s: &Settings, pairs: usize, rows: &[TradeRow], w: &mut impl Write) -> io::Result<()> {
    let mut rng = Rng(s.seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut by_config: BTreeMap<(i64, &str), Vec<&TradeRow>> = BTreeMap::new();
    for r in rows {
        by_config.entry((r.tf, r.level.name())).or_default().push(r);
    }
    let cal = s.calibration.as_ref().map_or("no calibration (break-even is the bar)".to_owned(), |c| format!("calibrated bars from {} runs × {} candles", c.runs, c.candles));
    let bounce = match s.bounce {
        Some((w, place)) => format!(", bounce entry (wait {}, {} on a miss)", if w < 0 { "the entry window".to_owned() } else { format!("{w} ms") }, if place { "place" } else { "skip" }),
        None => String::new(),
    };
    writeln!(
        w,
        "replay --all: {pairs} pairs ({} with trades), {} configurations (timeframe × level), payout {:.0}%, stake {:.2}, multiplier ×{} up to {} steps, split proof {}, {}{bounce}, holdout = last {:.0}% of each pair's time",
        rows.iter().map(|r| r.pair.as_str()).collect::<std::collections::BTreeSet<_>>().len(),
        s.tfs.len() * s.levels.len(),
        s.payout * 100.0,
        s.stake,
        s.martingale.mult,
        s.martingale.steps,
        if s.params.split_proof { "on" } else { "off" },
        cal,
        s.holdout * 100.0
    )?;
    writeln!(w, "flat = result per 1 staked (payout on a win, -1 on a loss); brackets are 95% bootstrap intervals of the mean ({BOOTSTRAPS} resamples)\n")?;

    let mut observed: Vec<((i64, &str), f64, usize, f64)> = Vec::new();
    for ((tf, level), trades) in &by_config {
        let flats: Vec<f64> = trades.iter().map(|r| r.flat).collect();
        let wins = trades.iter().filter(|r| r.outcome == Outcome::Win).count();
        let losses = trades.iter().filter(|r| r.outcome == Outcome::Loss).count();
        let all = stats(&flats, wins, losses, &mut rng);
        let part = |hold: bool| {
            let sel: Vec<&&TradeRow> = trades.iter().filter(|r| r.holdout == hold).collect();
            let f: Vec<f64> = sel.iter().map(|r| r.flat).collect();
            (f, sel.iter().filter(|r| r.outcome == Outcome::Win).count(), sel.iter().filter(|r| r.outcome == Outcome::Loss).count())
        };
        let (fi, wi, li) = part(false);
        let (fo, wo, lo) = part(true);
        let inside = stats(&fi, wi, li, &mut rng);
        let out = stats(&fo, wo, lo, &mut rng);
        let fixed: f64 = flats.iter().sum::<f64>() * s.stake;
        let multiplied: f64 = trades.iter().map(|r| r.pnl).sum();
        let (mut peak, mut eq, mut dd) = (0.0f64, 0.0f64, 0.0f64);
        for r in trades.iter() {
            eq += r.pnl;
            peak = peak.max(eq);
            dd = dd.max(peak - eq);
        }
        let candles_note = if all.n < 300 { "  (under 300 trades: mostly noise)" } else { "" };
        let bounced = trades.iter().filter(|r| r.bounced).count();
        let bounce_note = if s.bounce.is_some() { format!("  ({bounced} entered on a bounce)") } else { String::new() };
        writeln!(w, "{} {:<9} {}{candles_note}{bounce_note}", tf_label(*tf), level, line("all", &all))?;
        writeln!(w, "{:<13} {}", "", line(&format!("first {:.0}%", (1.0 - s.holdout) * 100.0), &inside))?;
        writeln!(w, "{:<13} {}", "", line(&format!("holdout {:.0}%", s.holdout * 100.0), &out))?;
        writeln!(
            w,
            "{:<13} P&L at a fixed {:.2} stake {:+.2}; with the multiplier {:+.2}, max drawdown {:.2}",
            "", s.stake, fixed, multiplied, dd
        )?;
        observed.push(((*tf, level), all.flat, all.n, z_score(&flats, s.payout)));
    }

    // Multiple testing: the best configuration, judged by how many standard errors its flat
    // result sits above a coin flip, against what the best of this many would reach on no-edge
    // data. Each round redraws every decided trade as a coin flip at this payout (ties stay
    // ties), scores every configuration the same way and keeps the best; the observed best is
    // placed in that distribution.
    let tried = observed.iter().filter(|(_, _, n, _)| *n > 0).count();
    if tried == 0 {
        return writeln!(w, "\nno trades in any configuration");
    }
    let best = observed.iter().filter(|(_, _, n, _)| *n > 0).max_by(|a, b| a.3.total_cmp(&b.3)).unwrap();
    let mut null_best: Vec<f64> = (0..PERMUTATIONS)
        .map(|_| {
            by_config
                .iter()
                .filter(|(_, t)| !t.is_empty())
                .map(|(_, trades)| {
                    let flats: Vec<f64> = trades
                        .iter()
                        .map(|r| if r.outcome == Outcome::Tie { 0.0 } else if rng.coin() { s.payout } else { -1.0 })
                        .collect();
                    z_score(&flats, s.payout)
                })
                .fold(f64::NEG_INFINITY, f64::max)
        })
        .collect();
    null_best.sort_by(f64::total_cmp);
    let below = null_best.iter().filter(|x| **x < best.3).count();
    let quantile = below as f64 / PERMUTATIONS as f64;
    writeln!(
        w,
        "\n{tried} configurations tried. Best: {} {} at {:+.1}% flat per trade over {} trades, {:.1} standard errors above a coin flip.",
        tf_label(best.0.0),
        best.0.1,
        best.1 * 100.0,
        best.2,
        best.3
    )?;
    writeln!(
        w,
        "On no-edge data (every decided trade a coin flip at this payout, {PERMUTATIONS} rounds), the best of {tried} configurations reaches {:.1} standard errors half the time and {:.1} one time in twenty. The observed best sits at the {} percentile of that: {}",
        null_best[PERMUTATIONS / 2],
        null_best[(PERMUTATIONS as f64 * 0.95) as usize],
        ordinal((quantile * 100.0).round() as usize),
        if quantile >= 0.95 { "better than luck usually gives with this many tries" } else { "what luck gives with this many tries" }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alternating(n: i64, start: i64) -> Vec<Tick> {
        // One-second candles that alternate colour: "fade last-candle" is always right.
        (0..n).flat_map(|k| {
            let close = if k % 2 == 0 { 1.0852 } else { 1.0848 };
            [Tick { ts_ms: (start + k) * 1000, price: 1.085 }, Tick { ts_ms: (start + k) * 1000 + 500, price: close }]
        }).collect()
    }

    fn settings() -> Settings {
        Settings {
            tfs: vec![1000],
            levels: vec![Frequency::Careful, Frequency::Active],
            payout: 0.92,
            stake: 10.0,
            holdout: 0.3,
            martingale: Martingale { steps: 4, mult: 2.1 },
            params: Params::default(),
            calibration: None,
            seed: 1,
            bounce: None,
        }
    }

    #[test]
    fn trades_a_pattern_and_reports_deterministically() {
        let files = vec![("A".to_owned(), alternating(1200, 1_700_000_000)), ("B".to_owned(), alternating(800, 1_700_100_000))];
        let s = settings();
        let rows = run(&s, &files);
        assert!(rows.len() > 500, "{}", rows.len());
        assert!(rows.iter().all(|r| r.outcome == Outcome::Win && r.flat == 0.92 && r.step == 0));
        let hold = rows.iter().filter(|r| r.holdout).count();
        assert!(hold > rows.len() / 5 && hold < rows.len() / 2, "{hold} of {}", rows.len());
        let mut csv1 = Vec::new();
        let mut csv2 = Vec::new();
        let mut rep1 = Vec::new();
        let mut rep2 = Vec::new();
        write_csv(&rows, &mut csv1).unwrap();
        write_csv(&run(&s, &files), &mut csv2).unwrap();
        report(&s, 2, &rows, &mut rep1).unwrap();
        report(&s, 2, &rows, &mut rep2).unwrap();
        assert_eq!(csv1, csv2);
        assert_eq!(rep1, rep2);
        let text = String::from_utf8(rep1).unwrap();
        assert!(text.contains("100.0% won") && text.contains("2 configurations tried") && text.contains("better than luck"), "{text}");
        assert!(String::from_utf8(csv1).unwrap().starts_with("pair,tf,level,time,side,rule,claimed,lower,track,step,outcome,pnl,flat,holdout,wait,bounced\nA,1,careful,"));
    }

    #[test]
    fn bounce_entry_waits_for_a_tick_against_the_trade() {
        // Alternating one-second candles with a tick in the middle that first goes with, then against the fade.
        let start = 1_700_000_000i64;
        let ticks: Vec<Tick> = (0..1200)
            .flat_map(|k| {
                let close = if k % 2 == 0 { 1.0852 } else { 1.0848 };
                [
                    Tick { ts_ms: (start + k) * 1000, price: 1.085 },
                    Tick { ts_ms: (start + k) * 1000 + 300, price: if k % 2 == 0 { 1.0849 } else { 1.0851 } },
                    Tick { ts_ms: (start + k) * 1000 + 600, price: close },
                ]
            })
            .collect();
        let files = vec![("A".to_owned(), ticks)];
        let mut s = settings();
        s.levels = vec![Frequency::Careful];
        let plain = run(&s, &files);
        s.bounce = Some((-1, false));
        let bounced = run(&s, &files);
        assert!(plain.len() > 400 && !plain.iter().any(|r| r.bounced));
        assert!(bounced.len() > 400, "{}", bounced.len());
        assert!(bounced.iter().all(|r| r.bounced && r.wait_ms > 0 && r.wait_ms < 1000), "{:?}", bounced.first());
        // Skipping on a miss: with no tick against it, nothing trades.
        let flat: Vec<Tick> = (0..1200).flat_map(|k| [Tick { ts_ms: (start + k) * 1000, price: 1.085 }, Tick { ts_ms: (start + k) * 1000 + 500, price: if k % 2 == 0 { 1.0852 } else { 1.0848 } }]).collect();
        let files = vec![("B".to_owned(), flat)];
        let skipped = run(&s, &files);
        s.bounce = Some((-1, true));
        let placed = run(&s, &files);
        assert!(skipped.is_empty() && placed.len() > 200 && placed.iter().all(|r| !r.bounced && r.wait_ms == 500), "{} {}", skipped.len(), placed.len());
    }

    #[test]
    fn z_scores_judge_small_and_large_samples_alike() {
        // Four wins out of four is two standard errors; 60% of 400 is four.
        assert!((z_score(&[0.92; 4], 0.92) - 2.0).abs() < 1e-9);
        let mixed: Vec<f64> = (0..400).map(|i| if i % 5 < 3 { 0.92 } else { -1.0 }).collect();
        assert!((z_score(&mixed, 0.92) - 4.0).abs() < 1e-9);
        assert_eq!(z_score(&[], 0.92), f64::NEG_INFINITY);
    }

    #[test]
    fn bootstrap_interval_covers_the_mean() {
        let mut rng = Rng(7);
        let flats: Vec<f64> = (0..400).map(|i| if i % 2 == 0 { 0.92 } else { -1.0 }).collect();
        let st = stats(&flats, 200, 200, &mut rng);
        assert!((st.flat - (-0.04)).abs() < 1e-9);
        assert!(st.lo < st.flat && st.flat < st.hi && st.hi - st.lo < 0.3, "{} {} {}", st.lo, st.flat, st.hi);
    }
}
