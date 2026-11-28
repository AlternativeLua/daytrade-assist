//! Training that keeps going for every pair and timeframe, and is saved
//! between sessions.
//!
//! Each pair has a learner per timeframe that scores every rule on every
//! candle, whether or not that pair is on screen. What they have learned is
//! written to `training.txt` in the data folder and merged back in on the next
//! start, so it survives restarts and outlives the tick logs, which only keep
//! about a week.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::Path;

use crate::candle::{Aggregator, Candle};
use crate::feed::Tick;
use crate::strategy::{BASES, BUCKETS, Buckets, EXPERTS, Engine, Params, Record, RuleScore, Signal, Track};

/// Timeframes every pair learns, matching the app's timeframe buttons.
pub const TIMEFRAMES_MS: [i64; 6] = [15_000, 30_000, 60_000, 120_000, 300_000, 900_000];

const HEADER_V1: &str = "# daytrade-assist training v1";
const HEADER: &str = "# daytrade-assist training v2";

/// What one learner knew after the candle at `slot` closed.
#[derive(Clone, Copy, Debug)]
pub struct Saved {
    pub slot: i64,
    pub candles: u64,
    pub records: [Record; EXPERTS],
    /// The engine's own picks; `None` in training saved before it was kept.
    pub track: Option<Record>,
    /// Each rule's votes split in two; `None` in training saved before the split proof (v1).
    pub halves: Option<[[Record; EXPERTS]; 2]>,
    /// The calibration panel; `None` in v1 training.
    pub buckets: Option<Buckets>,
    /// Candles that closed where they opened.
    pub ties: u32,
}

/// One pair's rules on one timeframe.
pub struct Learner {
    pub agg: Aggregator,
    pub engine: Engine,
    /// Saved training to merge in once the ticks reach the candle it was saved at.
    pending: Option<Saved>,
    last_slot: Option<i64>,
    /// What the engine said when its last candle closed, for the scanner.
    last_sig: Option<Signal>,
}

impl Learner {
    pub fn new(period_ms: i64, params: Params, breakeven: f64, saved: Option<Saved>) -> Self {
        Self {
            agg: Aggregator::new(period_ms),
            engine: Engine::new(params, breakeven),
            pending: saved,
            last_slot: None,
            last_sig: None,
        }
    }

    /// Feeds one tick; returns the candle and signal when a candle closes.
    #[inline]
    pub fn push(&mut self, tick: Tick) -> Option<(Candle, Signal)> {
        let closed = self.agg.push(tick)?;
        // The saved candle isn't in the ticks (trimmed or never logged): merge before going past it.
        if self.pending.is_some_and(|s| closed.slot > s.slot) {
            self.merge();
        }
        let sig = self.engine.on_close(&closed);
        // The saved state already includes this candle, so it replaces what the replay learned.
        if self.pending.is_some_and(|s| closed.slot == s.slot) {
            self.merge();
        }
        self.last_slot = Some(closed.slot);
        self.last_sig = Some(sig);
        Some((closed, sig))
    }

    /// The last candle that closed and what the engine said about the one after it.
    pub fn last(&self) -> Option<(i64, Signal)> {
        self.last_slot.zip(self.last_sig)
    }

    /// Keeps whichever has learned from more candles: the saved training, or
    /// what replaying the buffered ticks learned (more, when older history arrived).
    fn merge(&mut self) {
        if let Some(s) = self.pending.take() {
            if s.candles >= self.engine.candles() {
                self.engine.restore(s.records, s.candles, s.track, s.halves, s.buckets);
                self.engine.set_ties(s.ties);
            }
        }
    }

    /// What to save, or to start a rebuilt learner from.
    pub fn snapshot(&self) -> Option<Saved> {
        if self.pending.is_some() {
            return self.pending;
        }
        let slot = self.last_slot?;
        Some(Saved {
            slot,
            candles: self.engine.candles(),
            records: *self.engine.records(),
            track: Some(self.engine.track_record()),
            halves: Some(*self.engine.halves()),
            buckets: Some(*self.engine.buckets()),
            ties: self.engine.ties(),
        })
    }

    /// Candles that closed where they opened, counting saved training not merged in yet.
    pub fn ties(&self) -> u32 {
        self.pending.map_or(self.engine.ties(), |s| if s.candles >= self.engine.candles() { s.ties } else { self.engine.ties() })
    }

    pub fn candles(&self) -> u64 {
        self.pending.map_or(self.engine.candles(), |s| s.candles.max(self.engine.candles()))
    }

    /// The best rule so far and the engine's own track record, counting
    /// saved training not merged in yet.
    pub fn standing(&self) -> (Option<RuleScore>, Track, bool) {
        let mut e = self.engine;
        if let Some(s) = self.pending.filter(|s| s.candles >= e.candles()) {
            e.restore(s.records, s.candles, s.track, s.halves, s.buckets);
        }
        (e.strongest(), e.track(), e.proven())
    }
}

pub type Store = HashMap<(String, i64), Saved>;

/// Reads saved training. A missing file, or one written for a different set of
/// rules, gives an empty store. A v1 file (before the split proof) is
/// migrated: each rule's record is copied into both halves.
pub fn load(path: &Path) -> Store {
    let mut store = Store::new();
    let Ok(file) = File::open(path) else { return store };
    let mut lines = BufReader::new(file).lines().map_while(Result::ok);
    let first = lines.next().unwrap_or_default();
    let v1 = first == format!("{HEADER_V1} {}", BASES.join("|"));
    if first != header() && !v1 {
        eprintln!("{}: saved for a different set of rules, starting training afresh", path.display());
        return store;
    }
    if v1 {
        eprintln!(
            "{}: training saved before the split-sample proof; each rule's record is copied into both halves, which then diverge as new votes come in",
            path.display()
        );
    }
    for line in lines {
        if let Some((key, saved)) = if v1 { parse_v1(&line) } else { parse(&line) } {
            store.insert(key, saved);
        }
    }
    store
}

/// Writes the whole store, replacing the file only once it is complete.
pub fn save(path: &Path, store: &Store) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let mut w = BufWriter::new(File::create(&tmp)?);
    writeln!(w, "{}", header())?;
    let mut keys: Vec<_> = store.keys().collect();
    keys.sort();
    for key in keys {
        let s = &store[key];
        write!(w, "{}\t{}\t{}\t{}", key.0, key.1, s.slot, s.candles)?;
        let halves = s.halves.unwrap_or([s.records, s.records]);
        for (i, r) in s.records.iter().enumerate() {
            write!(w, "\t{}", fields(&[*r, halves[0][i], halves[1][i]]))?;
        }
        let track = s.track.unwrap_or_default();
        write!(w, "\t{}", fields(&[track]))?;
        let b = s.buckets.unwrap_or_default();
        let all: Vec<Record> = b.claimed.iter().chain(&b.track).copied().collect();
        write!(w, "\t{}\t{}", fields(&all), s.ties)?;
        writeln!(w)?;
    }
    w.flush()?;
    drop(w);
    fs::rename(&tmp, path)
}

/// Names the rules, so training saved for a different set is never misread.
fn header() -> String {
    format!("{HEADER} {}", BASES.join("|"))
}

/// Records as `w n wins total` groups, space-separated.
fn fields(records: &[Record]) -> String {
    records
        .iter()
        .map(|r| format!("{} {} {} {}", r.recent_wins(), r.weight(), r.wins, r.total))
        .collect::<Vec<_>>()
        .join(" ")
}

/// v2: `asset  period_ms  slot  candles  (whole half-a half-b) × EXPERTS  track  buckets  ties`,
/// tab-separated, each record `w n wins total`. The buckets and ties fields are optional.
fn parse(line: &str) -> Option<((String, i64), Saved)> {
    let mut f = line.split('\t');
    let asset = f.next().filter(|a| !a.is_empty())?.to_owned();
    let period_ms = f.next()?.parse().ok()?;
    let slot = f.next()?.parse().ok()?;
    let candles = f.next()?.parse().ok()?;
    let mut records = [Record::default(); EXPERTS];
    let mut halves = [[Record::default(); EXPERTS]; 2];
    for i in 0..EXPERTS {
        let r = parse_records(f.next()?, 3)?;
        records[i] = r[0];
        halves[0][i] = r[1];
        halves[1][i] = r[2];
    }
    let track = parse_records(f.next()?, 1)?[0];
    let buckets = match f.next() {
        Some(field) => {
            let r = parse_records(field, 2 * BUCKETS)?;
            let mut b = Buckets::default();
            b.claimed.copy_from_slice(&r[..BUCKETS]);
            b.track.copy_from_slice(&r[BUCKETS..]);
            Some(b)
        }
        None => None,
    };
    let ties = match f.next() {
        Some(field) => field.trim().parse().ok()?,
        None => 0,
    };
    let saved = Saved { slot, candles, records, track: Some(track), halves: Some(halves), buckets, ties };
    f.next().is_none().then_some(((asset, period_ms), saved))
}

/// v1: `asset  period_ms  slot  candles  (w n wins total) × EXPERTS  [track]`, tab-separated.
/// The track record came last, so training saved before it existed still loads.
fn parse_v1(line: &str) -> Option<((String, i64), Saved)> {
    let mut f = line.split('\t');
    let asset = f.next().filter(|a| !a.is_empty())?.to_owned();
    let period_ms = f.next()?.parse().ok()?;
    let slot = f.next()?.parse().ok()?;
    let candles = f.next()?.parse().ok()?;
    let mut records = [Record::default(); EXPERTS];
    for r in &mut records {
        *r = parse_records(f.next()?, 1)?[0];
    }
    let track = match f.next() {
        Some(field) => Some(parse_records(field, 1)?[0]),
        None => None,
    };
    let saved = Saved { slot, candles, records, track, halves: None, buckets: None, ties: 0 };
    f.next().is_none().then_some(((asset, period_ms), saved))
}

/// Exactly `n` records of `w n wins total`, space-separated.
fn parse_records(field: &str, n: usize) -> Option<Vec<Record>> {
    let mut v = field.split(' ');
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let w: f64 = v.next()?.parse().ok()?;
        let n: f64 = v.next()?.parse().ok()?;
        if !(w.is_finite() && n.is_finite() && (0.0..=n).contains(&w)) {
            return None;
        }
        out.push(Record::from_parts(w, n, v.next()?.parse().ok()?, v.next()?.parse().ok()?));
    }
    v.next().is_none().then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A random walk with one tick per second; the same second always has the same price.
    fn ticks(from_s: i64, to_s: i64) -> Vec<Tick> {
        let mut price = 1.0;
        let mut rng = 0x2545_F491_4F6C_DD1Du64;
        let mut out = Vec::new();
        for s in 0..to_s {
            rng = rng.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            price *= 1.0 + ((rng >> 11) as f64 / (1u64 << 53) as f64 - 0.5) * 2e-4;
            if s >= from_s {
                out.push(Tick { ts_ms: s * 1000, price });
            }
        }
        out
    }

    fn learn(l: &mut Learner, ticks: &[Tick]) {
        for &t in ticks {
            l.push(t);
        }
    }

    fn fresh(saved: Option<Saved>) -> Learner {
        Learner::new(15_000, Params::default(), 0.54, saved)
    }

    #[test]
    fn resuming_from_saved_training_matches_never_stopping() {
        let all = ticks(0, 6000);
        let mut straight = fresh(None);
        learn(&mut straight, &all);

        // First session saw the first half; the log then lost everything before 2000 s.
        let mut first = fresh(None);
        learn(&mut first, &all[..3000]);
        let saved = first.snapshot().unwrap();
        let mut resumed = fresh(Some(saved));
        learn(&mut resumed, &all[2000..]);

        // Indicators restart from fewer candles, so a vote can rarely differ; the records must not drift.
        assert_eq!(resumed.engine.candles(), straight.engine.candles());
        for (a, b) in resumed.engine.records().iter().zip(straight.engine.records()) {
            assert!(a.total.abs_diff(b.total) <= 2, "{a:?} vs {b:?}");
            assert!((a.weight() - b.weight()).abs() < 2.0, "{a:?} vs {b:?}");
        }
    }

    #[test]
    fn older_history_is_learned_when_it_adds_more_than_was_saved() {
        let mut first = fresh(None);
        learn(&mut first, &ticks(3000, 3600));
        let saved = first.snapshot().unwrap();
        // Chart history now reaches back much further than the saved training.
        let mut rebuilt = fresh(Some(saved));
        learn(&mut rebuilt, &ticks(0, 3600));
        assert!(rebuilt.engine.candles() > saved.candles);
    }

    #[test]
    fn unapplied_training_is_kept() {
        let mut first = fresh(None);
        learn(&mut first, &ticks(0, 3000));
        let saved = first.snapshot().unwrap();
        let idle = fresh(Some(saved));
        assert_eq!(idle.snapshot().unwrap().candles, saved.candles);
        assert_eq!(idle.candles(), saved.candles);
    }

    #[test]
    fn round_trips_through_the_file() {
        // Raw win rates qualify rules more readily, so the track record and the panel get picks to save.
        let mut l = Learner::new(15_000, Params { z: 0.0, ..Params::default() }, 0.52, None);
        learn(&mut l, &ticks(0, 6000));
        let mut store = Store::new();
        store.insert(("EURUSD_otc".into(), 15_000), l.snapshot().unwrap());
        let dir = std::env::temp_dir().join(format!("da-training-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("training.txt");
        save(&path, &store).unwrap();
        let back = load(&path);
        let _ = fs::remove_dir_all(&dir);
        let (a, b) = (&store[&("EURUSD_otc".into(), 15_000)], &back[&("EURUSD_otc".into(), 15_000)]);
        assert_eq!((a.slot, a.candles), (b.slot, b.candles));
        assert!(a.track.unwrap().total > 0);
        let same = |x: &Record, y: &Record| assert_eq!((x.recent_wins(), x.weight(), x.wins, x.total), (y.recent_wins(), y.weight(), y.wins, y.total));
        for (x, y) in a.records.iter().chain(&a.track).zip(b.records.iter().chain(&b.track)) {
            same(x, y);
        }
        let (ha, hb) = (a.halves.unwrap(), b.halves.unwrap());
        assert!(ha[0][0].total > 0 && ha[1][0].total > 0);
        for h in 0..2 {
            for i in 0..EXPERTS {
                same(&ha[h][i], &hb[h][i]);
            }
        }
        let (ba, bb) = (a.buckets.unwrap(), b.buckets.unwrap());
        assert!(ba.claimed.iter().map(|r| r.total).sum::<u32>() > 0);
        for (x, y) in ba.claimed.iter().chain(&ba.track).zip(bb.claimed.iter().chain(&bb.track)) {
            same(x, y);
        }
    }

    #[test]
    fn loads_training_saved_before_the_track_record() {
        let rule = "\t1 2 1 2".repeat(EXPERTS);
        let (_, old) = parse_v1(&format!("EURUSD_otc\t60000\t5\t9{rule}")).unwrap();
        assert!(old.track.is_none() && old.halves.is_none() && old.buckets.is_none());
        let (_, new) = parse_v1(&format!("EURUSD_otc\t60000\t5\t9{rule}\t3 4 3 4")).unwrap();
        assert_eq!(new.track.unwrap().total, 4);
        assert!(parse_v1(&format!("EURUSD_otc\t60000\t5\t9{rule}\t3 4 3 4\t1 1 1 1")).is_none());
    }

    #[test]
    fn migrates_a_v1_file_into_both_halves() {
        let dir = std::env::temp_dir().join(format!("da-training-v1-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("training.txt");
        let rule = "\t3 5 3 5".repeat(EXPERTS);
        fs::write(&path, format!("# daytrade-assist training v1 {}\nEURUSD_otc\t60000\t5\t9{rule}\t3 4 3 4\n", BASES.join("|"))).unwrap();
        let store = load(&path);
        let s = &store[&("EURUSD_otc".into(), 60_000)];
        assert!(s.halves.is_none());
        let mut e = Engine::new(Params::default(), 0.52);
        e.restore(s.records, s.candles, s.track, s.halves, s.buckets);
        assert_eq!((e.halves()[0][0].total, e.halves()[1][0].total), (5, 5));
        // Saved again, it is a v2 file with explicit halves.
        save(&path, &store).unwrap();
        assert!(fs::read_to_string(&path).unwrap().starts_with(HEADER));
        assert!(load(&path)[&("EURUSD_otc".into(), 60_000)].halves.is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ignores_files_for_other_rules_and_bad_lines() {
        assert!(parse("EURUSD\t60000\t1\t2\t0.5 1 1 1").is_none());
        assert!(parse_v1("EURUSD\t60000\t1\t2\t0.5 1 1 1").is_none());
        let dir = std::env::temp_dir().join(format!("da-training-old-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("training.txt");
        fs::write(&path, "# daytrade-assist training v1 some|other|rules\n").unwrap();
        assert!(load(&path).is_empty());
        fs::write(&path, "# daytrade-assist training v2 some|other|rules\n").unwrap();
        assert!(load(&path).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
