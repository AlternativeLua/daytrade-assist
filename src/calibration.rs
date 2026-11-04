//! Null-model calibration: what the engine's confidence reaches by luck.
//!
//! The best of 24 rules always looks good, and on a feed with no pattern the
//! Wilson lower bound of the luckiest rule sits well above break-even much of
//! the time. Rather than guess a `z`, the engine is run over seeded random
//! walks (no edge, matched to each pair's tick spacing and volatility) and the
//! 99th percentile of what it claims there becomes the bar a rule and the
//! track record must clear live. On noise it then trades about 1% of candles;
//! a real pattern still clears the bar easily.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Mutex;

use crate::candle::Aggregator;
use crate::feed::{Feed, SimFeed, SimParams, Tick, now_ms};
use crate::strategy::{Engine, Frequency, Params};

pub const FILE: &str = "calibration.txt";
const HEADER: &str = "# daytrade-assist calibration v1";
/// Ticks per candle the null walks use at most; more only costs time.
const MAX_TICKS_PER_CANDLE: i64 = 20;
/// The track record is sampled from this many effective picks, the smallest any level trades at.
const TRACK_SAMPLE_FROM: f64 = 20.0;
pub const QUANTILE: f64 = 0.99;
/// Break-even the null engines pick against (a 92% payout), which decides which picks enter the track record.
const NULL_BREAKEVEN: f64 = 1.0 / 1.92;
/// Instant runs end at this fixed time, so a seed gives the same walk on every run.
const FIXED_START_MS: i64 = 1_800_000_000_000;

/// A pair's tick profile, so its null walks look like its feed.
#[derive(Clone, Debug, PartialEq)]
pub struct TickStats {
    pub pair: String,
    /// Median gap between ticks.
    pub step_ms: i64,
    /// Volatility per minute, as the sim takes it.
    pub vol: f64,
    pub price: f64,
}

impl TickStats {
    /// The profile every pair without a tick log falls back to: one tick a second, like Pocket Option.
    pub fn default_profile() -> Self {
        Self { pair: "*".into(), step_ms: 1000, vol: 0.0002, price: 1.0 }
    }

    /// Measured from a pair's recent ticks (the last 50,000).
    pub fn of(pair: &str, ticks: &[Tick]) -> Option<Self> {
        let tail = &ticks[ticks.len().saturating_sub(50_000)..];
        let mut gaps: Vec<i64> = tail.windows(2).map(|w| w[1].ts_ms - w[0].ts_ms).filter(|g| (1..60_000).contains(g)).collect();
        if gaps.len() < 100 {
            return None;
        }
        gaps.sort_unstable();
        let step_ms = gaps[gaps.len() / 2].clamp(100, 10_000);
        let rets: Vec<f64> = tail.windows(2).filter(|w| w[0].price > 0.0 && w[1].price > 0.0).map(|w| (w[1].price / w[0].price).ln()).collect();
        let mean = rets.iter().sum::<f64>() / rets.len() as f64;
        let var = rets.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / rets.len() as f64;
        let vol = (var.sqrt() * (60_000.0 / step_ms as f64).sqrt()).max(1e-6);
        Some(Self { pair: pair.to_owned(), step_ms, vol, price: tail.last()?.price })
    }
}

/// The calibrated bars: per pair (or `*` for every pair without its own
/// row), timeframe and `z`, the quantile of the best rule's lower bound and
/// of the track record's lower bound on random walks.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Calibration {
    rows: HashMap<(String, i64, i64), Row>,
    pub at_ms: i64,
    pub runs: u32,
    pub candles: u32,
    pub signature: String,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Row {
    pub rule: f64,
    pub track: f64,
    pub samples: u64,
}

/// The settings a calibration is only valid for.
pub fn signature(p: &Params) -> String {
    format!(
        "half-life {} min-samples {} track-half-life {} split-proof {} quantile {}",
        p.half_life, p.min_samples, p.track_half_life, p.split_proof, QUANTILE
    )
    // The predictor is left out on purpose: the bars are measured on the rules and reused
    // by the logistic predictor as its margin over break-even.
}

fn zkey(z: f64) -> i64 {
    (z * 100.0).round() as i64
}

impl Calibration {
    /// Pairs with rows of their own.
    pub fn pairs(&self) -> usize {
        let mut names: Vec<&str> = self.rows.keys().map(|(p, _, _)| p.as_str()).filter(|p| *p != "*").collect();
        names.sort_unstable();
        names.dedup();
        names.len()
    }

    /// The bars for a pair and timeframe at `z`: the pair's own row, or the
    /// `*` row; the nearest `z` on file.
    pub fn get(&self, pair: &str, period_ms: i64, z: f64) -> Option<Row> {
        let zk = zkey(z);
        for key in [pair, "*"] {
            let nearest = self
                .rows
                .iter()
                .filter(|((p, tf, _), _)| p == key && *tf == period_ms)
                .min_by_key(|((_, _, rz), _)| (rz - zk).abs());
            if let Some((_, row)) = nearest {
                return Some(*row);
            }
        }
        None
    }

    pub fn rows(&self) -> Vec<((String, i64, f64), Row)> {
        let mut out: Vec<_> = self.rows.iter().map(|((p, tf, z), r)| ((p.clone(), *tf, *z as f64 / 100.0), *r)).collect();
        out.sort_by(|a, b| a.0.1.cmp(&b.0.1).then(a.0.0.cmp(&b.0.0)).then(a.0.2.total_cmp(&b.0.2)));
        out
    }

    /// Reads a calibration made with these settings; says why when it can't be used.
    pub fn load(path: &Path, p: &Params) -> Result<Self, String> {
        let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut lines = text.lines();
        let first = lines.next().unwrap_or_default();
        let want = format!("{HEADER} {}", signature(p));
        if first != want {
            return Err(format!("{}: made with other settings ({first}), run calibrate again", path.display()));
        }
        let mut cal = Self { signature: signature(p), ..Self::default() };
        if let Some(meta) = lines.next() {
            let mut f = meta.trim_start_matches('#').split_whitespace();
            while let Some(k) = f.next() {
                let v = f.next().and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
                match k {
                    "at" => cal.at_ms = v,
                    "runs" => cal.runs = v as u32,
                    "candles" => cal.candles = v as u32,
                    _ => {}
                }
            }
        }
        for line in lines {
            let f: Vec<&str> = line.split('\t').collect();
            if f.len() < 5 || line.starts_with('#') {
                continue;
            }
            let (Ok(tf), Ok(z), Ok(rule), Ok(track)) = (f[0].parse::<i64>(), f[2].parse::<f64>(), f[3].parse::<f64>(), f[4].parse::<f64>()) else {
                continue;
            };
            let samples = f.get(5).and_then(|s| s.parse().ok()).unwrap_or(0);
            cal.rows.insert((f[1].to_owned(), tf, zkey(z)), Row { rule, track, samples });
        }
        if cal.rows.is_empty() {
            return Err(format!("{}: no rows", path.display()));
        }
        Ok(cal)
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let mut s = format!("{HEADER} {}\n# at {} runs {} candles {}\n", self.signature, self.at_ms, self.runs, self.candles);
        s.push_str("# period_ms\tpair\tz\trule_q\ttrack_q\tsamples\n");
        for ((pair, tf, z), r) in self.rows() {
            s.push_str(&format!("{tf}\t{pair}\t{z}\t{:.4}\t{:.4}\t{}\n", r.rule, r.track, r.samples));
        }
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, s)?;
        fs::rename(tmp, path)
    }
}

/// The `z` values the trade frequency levels use, so each has its own bar.
fn levels_z() -> Vec<f64> {
    let mut zs: Vec<f64> = Frequency::ALL.iter().flat_map(|f| [f.levels().0, f.levels().1]).collect();
    zs.sort_by(f64::total_cmp);
    zs.dedup();
    zs
}

fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x0100_0000_01b3))
}

/// Runs `runs` random walks of `candles` candles for one pair profile and
/// timeframe, and returns the quantile of the best rule's lower bound and of
/// the track record's lower bound at each `z`.
fn calibrate_one(p: &Params, profile: &TickStats, period_ms: i64, runs: u32, candles: u32, seed: u64) -> Vec<(f64, Row)> {
    let zs = levels_z();
    let step_ms = profile.step_ms.max(period_ms / MAX_TICKS_PER_CANDLE).max(100);
    let minutes = (((candles as i64 + 1) * period_ms + 59_999) / 60_000) as u64 + 1;
    let mut rule_samples: Vec<Vec<f32>> = vec![Vec::new(); zs.len()];
    let mut track_samples: Vec<Vec<f32>> = vec![Vec::new(); zs.len()];
    for run in 0..runs {
        let sim = SimParams {
            seed: seed ^ fnv(&profile.pair) ^ (period_ms as u64).wrapping_mul(0x9E37_79B9) ^ (run as u64).wrapping_mul(0x5851_F42D_4C95_7F2D),
            price: profile.price,
            prefill: 0,
            minutes,
            step_ms,
            vol: profile.vol,
            revert: 0.0,
            realtime: false,
            start_ms: FIXED_START_MS,
        };
        let mut feed = SimFeed::new(&sim);
        let mut agg = Aggregator::new(period_ms);
        let mut engines: Vec<Engine> = zs.iter().map(|&z| Engine::new(Params { z, track_z: z, ..*p }, NULL_BREAKEVEN)).collect();
        let mut n = 0;
        while let Some(t) = feed.next_tick() {
            let Some(c) = agg.push(t) else { continue };
            for (k, e) in engines.iter_mut().enumerate() {
                let sig = e.on_close(&c);
                if sig.learning.is_some() {
                    continue;
                }
                if let Some(b) = sig.best {
                    rule_samples[k].push(b.lower as f32);
                }
                if sig.track.n >= TRACK_SAMPLE_FROM {
                    track_samples[k].push(sig.track.lower as f32);
                }
            }
            n += 1;
            if n >= candles {
                break;
            }
        }
    }
    let q = |v: &mut Vec<f32>| -> f64 {
        if v.is_empty() {
            return 0.0;
        }
        v.sort_unstable_by(f32::total_cmp);
        v[((v.len() as f64 * QUANTILE) as usize).min(v.len() - 1)] as f64
    };
    zs.iter()
        .enumerate()
        .map(|(k, &z)| {
            let samples = rule_samples[k].len() as u64;
            (z, Row { rule: q(&mut rule_samples[k]), track: q(&mut track_samples[k]), samples })
        })
        .collect()
}

/// Calibrates every profile on every timeframe, across the machine's cores.
/// `progress` is told about each finished pair and timeframe.
pub fn run(
    p: &Params,
    profiles: &[TickStats],
    periods: &[i64],
    runs: u32,
    candles: u32,
    seed: u64,
    progress: impl Fn(String) + Sync,
) -> Calibration {
    let items: Vec<(&TickStats, i64)> = profiles.iter().flat_map(|pr| periods.iter().map(move |&tf| (pr, tf))).collect();
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(items.len().max(1));
    let next = Mutex::new(0usize);
    let results: Mutex<Vec<((String, i64, i64), Row)>> = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let i = {
                        let mut n = next.lock().unwrap();
                        let i = *n;
                        *n += 1;
                        i
                    };
                    let Some(&(profile, tf)) = items.get(i) else { break };
                    let rows = calibrate_one(p, profile, tf, runs, candles, seed);
                    let text = rows
                        .iter()
                        .map(|(z, r)| format!("z {z}: rule {:.3} track {:.3}", r.rule, r.track))
                        .collect::<Vec<_>>()
                        .join(", ");
                    progress(format!("{} {}: {text} ({} samples)", profile.pair, crate::session::tf_label(tf), rows.first().map_or(0, |r| r.1.samples)));
                    let mut out = results.lock().unwrap();
                    for (z, row) in rows {
                        out.push(((profile.pair.clone(), tf, zkey(z)), row));
                    }
                }
            });
        }
    });
    Calibration {
        rows: results.into_inner().unwrap().into_iter().collect(),
        at_ms: now_ms(),
        runs,
        candles,
        signature: signature(p),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::candle::Candle;

    fn walk(seed: u64, revert: f64, candles: u32) -> Vec<Candle> {
        let sim = SimParams {
            seed,
            price: 1.0,
            prefill: 0,
            minutes: candles as u64 + 2,
            step_ms: 3000,
            vol: 0.0002,
            revert,
            realtime: false,
            start_ms: FIXED_START_MS,
        };
        let mut feed = SimFeed::new(&sim);
        let mut agg = Aggregator::new(60_000);
        let mut out = Vec::new();
        while let Some(t) = feed.next_tick() {
            if let Some(c) = agg.push(t) {
                out.push(c);
                if out.len() as u32 >= candles {
                    break;
                }
            }
        }
        out
    }

    /// Share of candles traded, after learning, by an engine at `level` with or without the calibration.
    fn traded_share(cal: Option<&Calibration>, level: Frequency, revert: f64, candles: u32, seeds: std::ops::Range<u64>) -> f64 {
        let p = level.apply(Params::default());
        let (mut traded, mut total) = (0u64, 0u64);
        for seed in seeds {
            let mut e = Engine::new(p, NULL_BREAKEVEN);
            if let Some(c) = cal {
                let rule = c.get("*", 60_000, p.z).unwrap().rule;
                let track = c.get("*", 60_000, p.track_z).unwrap().track;
                e.set_calibration(rule, track);
            }
            for c in walk(seed, revert, candles) {
                let sig = e.on_close(&c);
                if sig.learning.is_none() {
                    total += 1;
                    traded += sig.side.is_some() as u64;
                }
            }
        }
        traded as f64 / total as f64
    }

    #[test]
    fn calibrated_engine_rarely_trades_noise_but_still_trades_a_pattern() {
        let p = Params::default();
        let cal = run(&p, &[TickStats::default_profile()], &[60_000], 40, 3000, 7, |_| {});
        let row = cal.get("*", 60_000, 1.0).unwrap();
        // The luckiest rule's lower bound sits well above break-even on noise; the track record's
        // lower bound (its picks are the lucky rules' picks) hovers around it, so its bar may stay at break-even.
        assert!(row.rule > NULL_BREAKEVEN + 0.02 && row.rule < 0.62, "{row:?}");
        assert!(row.track > 0.45 && row.track < 0.65, "{row:?}");
        assert!(cal.get("EURUSD_otc", 60_000, 0.0).is_some(), "falls back to the * row");
        // Fresh random walks: the three gated levels trade well under 1% of candles; the level with
        // only the rule bar sits at its 99th percentile by construction, so it gets a little slack.
        let mut report = String::new();
        for level in [Frequency::Careful, Frequency::Balanced, Frequency::Active] {
            let share = traded_share(Some(&cal), level, 0.0, 3000, 1000..1030);
            report += &format!("{level:?} noise {:.2}%  ", share * 100.0);
            assert!(share < 0.01, "{level:?} traded {:.2}% of noise", share * 100.0);
        }
        let unchecked = traded_share(Some(&cal), Frequency::Unchecked, 0.0, 3000, 1000..1030);
        report += &format!("Unchecked noise {:.2}%  ", unchecked * 100.0);
        assert!(unchecked < 0.02, "unchecked traded {:.2}% of noise", unchecked * 100.0);
        // Without the calibration, the looser levels trade noise far more.
        let before = traded_share(None, Frequency::Unchecked, 0.0, 3000, 1000..1030);
        report += &format!("(uncalibrated {:.2}%)  ", before * 100.0);
        assert!(before > unchecked * 3.0);
        // A real pattern (true ≈ 60%) still trades most candles at the levels that judge rules by
        // their lower bound, once it is proven (a stricter bar takes more candles, so the walks
        // are a day long). The levels that use the raw win rate get a much higher bar, because the
        // raw rate of the luckiest of 24 rules reaches further by luck, so a marginal 60% pattern
        // only clears it part of the time.
        for ((pair, tf, z), r) in cal.rows() {
            report += &format!("[{pair} {tf} z{z}: rule {:.3} track {:.3}] ", r.rule, r.track);
        }
        let mut shares = Vec::new();
        for level in Frequency::ALL {
            let share = traded_share(Some(&cal), level, 0.3, 8000, 2000..2004);
            report += &format!("{level:?} pattern {:.0}%  ", share * 100.0);
            shares.push((level, share));
        }
        eprintln!("{report}");
        for (level, share) in shares {
            let floor = if level.levels().0 > 0.0 { 0.5 } else { 0.15 };
            assert!(share > floor, "{level:?} traded {:.0}% of a 60% pattern: {report}", share * 100.0);
        }
    }

    #[test]
    fn file_round_trip_and_settings_check() {
        let p = Params::default();
        let cal = run(&p, &[TickStats::default_profile(), TickStats { pair: "EURUSD_otc".into(), step_ms: 500, vol: 0.0003, price: 1.1 }], &[15_000], 2, 200, 1, |_| {});
        assert_eq!(cal.pairs(), 1);
        let dir = std::env::temp_dir().join(format!("da-cal-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE);
        cal.save(&path).unwrap();
        let back = Calibration::load(&path, &p).unwrap();
        for ((pair, tf, z), row) in cal.rows() {
            let b = back.get(&pair, tf, z).unwrap();
            assert!((b.rule - row.rule).abs() < 1e-4 && (b.track - row.track).abs() < 1e-4 && b.samples == row.samples);
        }
        assert_eq!((back.runs, back.candles), (2, 200));
        assert!(Calibration::load(&path, &Params { half_life: 100.0, ..p }).unwrap_err().contains("other settings"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tick_stats_match_the_feed() {
        let ticks: Vec<Tick> = (0..5000).map(|i| Tick { ts_ms: i * 500, price: 1.1 + (i % 7) as f64 * 1e-5 }).collect();
        let s = TickStats::of("X", &ticks).unwrap();
        assert_eq!((s.step_ms, s.price), (500, ticks[4999].price));
        assert!(s.vol > 0.0);
        assert!(TickStats::of("Y", &ticks[..50]).is_none());
    }
}
