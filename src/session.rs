use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Stdout, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};

use crate::Config;
use crate::calibration::{self, Calibration, TickStats};
use crate::candle::{Candle, MIN_PERIOD_MS};
use crate::clock;
use crate::feed::{AssetId, Input, OrderResult, Registry, Tick, TradeMode};
use crate::latency::{Histogram, Ns};
use crate::paper::{ChainPair, Martingale, Outcome, Paper, Settlement, Trade};
use crate::power::{Awake, KeepAwake};
use crate::strategy::{EXPERTS, Engine, Frequency, Hold, Params, Pick, Side, Signal, Track, expert_name};
use crate::feed::now_ms;
use crate::training::{self, Learner, Store, TIMEFRAMES_MS};
use crate::ui::{AssetInfo, Event, OrderSent, Phase, ScanRow, Status, TrainingRow, Ui};

/// About a week of ticks at Pocket Option's ~1 tick per second.
pub const MAX_TICKS: usize = 600_000;
const MAX_REPLAY_CANDLES: usize = 3_000;
const TRAINING_PUSH_SECS: u64 = 5;
const TRAINING_SAVE_SECS: u64 = 60;
/// The selected pair counts as stopped after this long without prices.
const STOPPED_MS: i64 = 30_000;
/// Pairs that sent prices this recently count as streaming.
const STREAMING_MS: i64 = 10_000;
/// How long after its candle closes to hold a mirrored paper trade open for
/// Pocket Option's result, before the candle close settles it instead.
const RESULT_WAIT_MS: i64 = 5_000;
/// Orders of dropped trades kept until their result arrives.
const MAX_DROPPED: usize = 10;
/// How often to see whether the calibration needs redoing, and how old it may get.
const CALIBRATION_CHECK_SECS: u64 = 3600;
const CALIBRATION_MAX_AGE_SECS: u64 = 7 * 86_400;
/// The first check comes this soon after the start, once the tick logs are in.
const CALIBRATION_FIRST_CHECK_SECS: u64 = 120;

/// How far into a candle a trade may still open. A candle whose closing tick
/// comes later than this (prices stalled) is skipped: Pocket Option would
/// time a whole expiry from the late entry while the paper trade got the rest
/// of the candle, so the two would be different trades.
pub fn entry_window_ms(period_ms: i64) -> i64 {
    (period_ms / 10).clamp(1_000, 5_000)
}

/// How long auto mode waits for the other pairs' candles to close before it
/// picks the highest-paying signal. Pocket Option sends every pair's ticks in
/// the same frames, so the closes of one candle arrive within a fraction of a second.
const AUTO_PICK_GRACE_MS: u64 = 400;

/// In auto mode, which of the pairs that signal in the same candle gets the trade.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoPick {
    /// The highest-paying one, after a short wait for the other pairs' closes.
    Payout,
    /// The one with the highest `scan_score`, after the same wait.
    Best,
    /// The first whose candle closes.
    First,
}

/// What a pick is worth for ranking pairs against each other: the expected
/// profit per 1 staked at the pair's payout, if the next candle is won as often
/// as the weaker of two lower bounds says. Those are the rule voting on that
/// candle and the engine's own picks on that pair and timeframe (left out
/// while it has none). Lower bounds, so a short lucky record doesn't outrank
/// a long steady one.
pub fn scan_score(pick: &Pick, track: &Track, payout: f64) -> f64 {
    let p = if track.total == 0 { pick.lower } else { pick.lower.min(track.lower) };
    p * (1.0 + payout) - 1.0
}

impl AutoPick {
    pub fn name(self) -> &'static str {
        match self {
            AutoPick::Payout => "payout",
            AutoPick::Best => "best",
            AutoPick::First => "first",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "payout" => Some(AutoPick::Payout),
            "best" => Some(AutoPick::Best),
            "first" => Some(AutoPick::First),
            _ => None,
        }
    }
}

/// With a bounce entry, what happens when no tick against the trade comes in time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BounceMiss {
    Skip,
    /// Enter at the end of the wait anyway.
    Place,
}

impl BounceMiss {
    pub fn name(self) -> &'static str {
        match self {
            BounceMiss::Skip => "skip",
            BounceMiss::Place => "place",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "skip" => Some(BounceMiss::Skip),
            "place" => Some(BounceMiss::Place),
            _ => None,
        }
    }
}

/// A signal waiting the grace period for the other pairs that close in the same candle.
#[derive(Clone, Copy)]
struct Candidate {
    id: AssetId,
    period_ms: i64,
    side: Side,
    best: Option<Pick>,
    slot: i64,
    payout: f64,
    /// What the pick is ranked on: the payout, or the scan score.
    rank: f64,
    /// Its candle and decision, logged once the pick is made so the row says whether it traded.
    candle: Candle,
    sig: Signal,
    log: bool,
}

/// A signal waiting for a tick against its direction before it enters.
#[derive(Clone, Copy)]
struct Bounce {
    id: AssetId,
    period_ms: i64,
    side: Side,
    best: Option<Pick>,
    slot: i64,
    /// The tick that closed the signal's candle.
    from: Tick,
    last_price: f64,
    /// Deadline on the feed clock, and on this computer's for when no tick comes.
    until_ts: i64,
    until: Instant,
}

fn late_entry(ts_ms: i64, period_ms: i64) -> bool {
    ts_ms.rem_euclid(period_ms) > entry_window_ms(period_ms)
}

/// A trade mirrored to Pocket Option. Its result there, not the paper one,
/// settles the trade and sets the multiplier for the next one, because that's
/// what the account was paid. The two can differ by a tick at entry or exit.
struct Mirrored {
    request_id: String,
    on: (AssetId, i64),
    trade: Trade,
    stake: f64,
    /// Placed with real money, so its result counts toward the loss limit.
    real: bool,
    /// Pocket Option's outcome and close price, once they are in.
    result: Option<(Outcome, Option<f64>)>,
    /// The candle close the paper trade is being held at while the result is due.
    candle_close: Option<f64>,
    /// Once the candle has closed: after this the candle close settles the
    /// trade, so a missing result can't stop trading.
    until_ms: i64,
    /// The paper trade was dropped (its prices stopped). The order is still
    /// running on Pocket Option, and its result is booked when it arrives.
    dropped: bool,
}

/// The run of losses in progress, kept in the data folder so a restart
/// carries on at the same multiplier step instead of silently starting over.
#[derive(Clone, Debug, PartialEq)]
pub struct RunState {
    pub step: u32,
    /// Base amount the run started at.
    pub base: f64,
    /// Pair and timeframe the run is held on, for auto mode.
    pub on: Option<(String, i64)>,
    /// The local day the counters below are for, as days since 1970-01-01.
    pub day: i64,
    /// Paper P&L of that day, for the daily loss cap.
    pub day_pnl: f64,
    /// Full runs of losses that day, for the chain loss cap.
    pub day_chains_lost: u32,
}

impl RunState {
    /// `step  base  asset  period_ms  day  day_pnl  chains_lost`, tab-separated;
    /// asset and period are empty when no pair holds the run.
    pub fn load(path: &Path) -> Option<Self> {
        let text = fs::read_to_string(path).ok()?;
        let mut f = text.trim_end().split('\t');
        let step = f.next()?.trim().parse().ok()?;
        let base = f.next()?.trim().parse::<f64>().ok().filter(|b| b.is_finite() && *b >= 0.0)?;
        let on = match (f.next(), f.next()) {
            (Some(asset), Some(tf)) if !asset.is_empty() => Some((asset.to_owned(), tf.trim().parse().ok()?)),
            _ => None,
        };
        let mut num = |default: f64| f.next().and_then(|v| v.trim().parse::<f64>().ok()).filter(|x| x.is_finite()).unwrap_or(default);
        let day = num(0.0) as i64;
        let day_pnl = num(0.0);
        let day_chains_lost = num(0.0).max(0.0) as u32;
        Some(Self { step, base, on, day, day_pnl, day_chains_lost })
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let (asset, tf) = self.on.as_ref().map_or((String::new(), String::new()), |(a, tf)| (a.clone(), tf.to_string()));
        fs::write(
            path,
            format!("{}\t{}\t{asset}\t{tf}\t{}\t{}\t{}\n", self.step, self.base, self.day, self.day_pnl, self.day_chains_lost),
        )
    }
}

fn outcome_of(profit: f64) -> Outcome {
    if profit > 0.0 {
        Outcome::Win
    } else if profit < 0.0 {
        Outcome::Loss
    } else {
        Outcome::Tie
    }
}

/// A signal that came while the last order's result was still due. It opens
/// when the result arrives, if that's still early enough in the candle.
#[derive(Clone, Copy)]
struct Deferred {
    id: AssetId,
    period_ms: i64,
    side: Side,
    best: Option<Pick>,
    slot: i64,
    /// What it was ranked on against the other pairs of its candle.
    rank: f64,
}

pub fn is_demo(name: &str) -> bool {
    name.starts_with("DEMO:")
}

struct Series {
    name: String,
    ticks: VecDeque<Tick>,
    /// Opened on first use, so assets that never tick get no file.
    log: Option<BufWriter<File>>,
    log_checked: bool,
    /// When the last tick arrived, by this computer's clock. Feed timestamps
    /// can't be used for this: Pocket Option's run hours off the local clock.
    seen_ms: i64,
    /// One per timeframe in `Session::periods`, learning whether or not this asset is selected.
    learners: Vec<Learner>,
}

impl Series {
    fn append_log(&mut self, cfg: &Config, ticks: &[Tick]) -> io::Result<()> {
        if !self.log_checked {
            self.log_checked = true;
            self.log = cfg.data_dir.as_ref().filter(|_| !is_demo(&self.name)).and_then(|dir| {
                let path = dir.join("ticks").join(log_file_name(&self.name));
                OpenOptions::new().create(true).append(true).open(path).ok().map(BufWriter::new)
            });
        }
        if let Some(log) = &mut self.log {
            for t in ticks {
                writeln!(log, "{},{},{}", self.name, t.ts_ms, t.price)?;
            }
        }
        Ok(())
    }
}

/// The engine thread: buffers every asset's ticks, trains every asset on every
/// timeframe, and runs the candle → rules → paper-trade pipeline for the one
/// selected asset and timeframe.
pub struct Session {
    cfg: &'static Config,
    p: Printer,
    out: BufWriter<Stdout>,
    registry: Arc<Registry>,
    series: Vec<Series>,
    active: Option<AssetId>,
    switched_to_real: bool,
    /// The selected asset and timeframe. It duplicates that asset's background
    /// learner, plus the paper account and UI updates.
    learner: Learner,
    paper: Paper,
    close_lat: Histogram,
    tick_lat: Histogram,
    previewed_slot: i64,
    learning: bool,
    signals: u32,
    open_pick: Option<Pick>,
    pub ui: Option<Ui>,
    last_forming_push: Option<Instant>,
    last_housekeeping: Instant,
    record: Option<BufWriter<File>>,
    quiet: bool,
    live: bool,
    replay_candles: Vec<Candle>,
    /// Latest payout and open flag per asset, as reported by the feed.
    payouts: HashMap<AssetId, (f64, bool)>,
    martingale: Martingale,
    /// Payout a pair must pay for a multiplied step to be placed on it.
    chain_min_payout: f64,
    /// Which pair takes the multiplied step after a loss in auto mode.
    chain_pair: ChainPair,
    /// Paper losses in a local day after which trading pauses until midnight; 0 is off.
    daily_loss_limit: f64,
    /// Full runs of losses in a local day after which trading pauses until midnight; 0 is off.
    chain_loss_limit: u32,
    /// The local day the counters below are for.
    day: i64,
    day_pnl: f64,
    day_chains_lost: u32,
    /// Paused by a daily cap, so midnight or Continue resumes it.
    daily_stop: bool,
    /// Strategy settings, with the trade frequency the UI last chose.
    params: Params,
    /// Where the chosen trade frequency is kept between sessions.
    frequency_path: Option<PathBuf>,
    stake: f64,
    stake_pct: f64,
    /// Whether live paper trades are also placed on Pocket Option, and on which account.
    mode: TradeMode,
    /// No new trades of any kind while paused; learning and signals continue.
    paused: bool,
    loss_limit: f64,
    /// Profit and loss of trades mirrored to the real account since it was turned on.
    real_pnl: f64,
    open_mirror: TradeMode,
    stop_reason: Option<String>,
    order_seq: u64,
    /// Timeframes every asset learns.
    periods: Vec<i64>,
    /// Training saved in earlier sessions, updated each time it is saved again.
    store: Store,
    training_path: Option<PathBuf>,
    saved_at: Option<i64>,
    last_save: Instant,
    last_training_push: Instant,
    awake: Awake,
    awake_guard: Option<KeepAwake>,
    /// Trade any streaming pair on the selected timeframe, not just the selected pair.
    auto: bool,
    /// Asset and timeframe of the open paper trade.
    trade_on: Option<(AssetId, i64)>,
    /// Where the last loss happened. In auto mode the multiplied trade that
    /// follows stays on that pair rather than going to another one.
    run_on: Option<(AssetId, i64)>,
    /// Pairs auto mode may trade; empty means every pair.
    auto_list: Vec<String>,
    /// Payout a pair must pay to be scanned.
    scan_payout: f64,
    /// Auto mode trades the scanned pairs (open and paying `scan_payout`) instead of the list.
    auto_scan: bool,
    /// The count of pairs auto mode could trade that the UI was last told.
    shown_auto_pairs: usize,
    /// Starting balance for a fresh paper account.
    balance: f64,
    /// Follow the Pocket Option balance of the account trades go to.
    sync: bool,
    /// Latest Pocket Option balances: real, demo. Kept on disk, because
    /// Pocket Option only reports them when its tab loads or after a trade.
    po_balance: [Option<f64>; 2],
    balance_path: Option<PathBuf>,
    /// The Pocket Option order behind the latest trade, until its result is in.
    mirrored: Option<Mirrored>,
    /// Orders whose paper trade was dropped, still waiting for their result.
    dropped: Vec<Mirrored>,
    deferred: Option<Deferred>,
    /// Where the run of losses in progress is kept between sessions.
    run_path: Option<PathBuf>,
    /// A run saved by the last session, applied once the live account exists.
    pending_run: Option<RunState>,
    saved_run: Option<RunState>,
    /// The step the run was resumed at, shown until the run moves on.
    resumed_step: Option<u32>,
    /// Decision time of the selected pair's last candle close, for its log row in auto mode.
    last_close_ns: u64,
    /// The bars rules must clear, from calibration.txt, when it matches the settings.
    calibration: Option<Calibration>,
    calibration_path: Option<PathBuf>,
    /// Why the file couldn't be used, for the Training tab.
    calibration_note: Option<String>,
    calibrating: bool,
    last_calibration_check: Instant,
    /// For sending results from background work (calibration) back to this thread.
    pub tx: Option<SyncSender<Input>>,
    auto_pick: AutoPick,
    /// Signals of the current candle waiting for the grace period, highest payout first.
    candidates: Vec<Candidate>,
    candidates_until: Option<Instant>,
    /// Bounce entry: 0 off, -1 the entry window, else the longest wait in ms.
    bounce_wait_ms: i64,
    bounce_miss: BounceMiss,
    bounce: Option<Bounce>,
}

impl Session {
    pub fn new(cfg: &'static Config, registry: Arc<Registry>) -> io::Result<Self> {
        let martingale = Martingale {
            steps: cfg.martingale_steps,
            mult: cfg.martingale_mult,
        };
        let mut paper = Paper::new(cfg.balance, cfg.stake, cfg.payout, martingale);
        paper.stake_pct = cfg.stake_pct;
        paper.chain_risk = cfg.chain_risk;
        let record = match &cfg.record {
            Some(path) => Some(BufWriter::new(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .map_err(|e| io::Error::new(e.kind(), format!("{path}: {e}")))?,
            )),
            None => None,
        };
        let training_path = cfg.data_dir.as_ref().map(|d| d.join("training.txt"));
        let balance_path = cfg.data_dir.as_ref().map(|d| d.join("pocket-option-balance.txt"));
        let frequency_path = cfg.data_dir.as_ref().map(|d| d.join("trade-frequency.txt"));
        let run_path = cfg.data_dir.as_ref().map(|d| d.join("run.txt"));
        let saved_run = run_path.as_deref().filter(|_| !cfg.fresh_run).and_then(RunState::load);
        let (day, _) = clock::local_day();
        // The day's losses carry over a restart on the same day; the step waits for the live account.
        let today = saved_run.as_ref().filter(|r| r.day == day);
        let (day_pnl, day_chains_lost) = today.map_or((0.0, 0), |r| (r.day_pnl, r.day_chains_lost));
        let pending_run = saved_run.filter(|r| r.step > 0);

        let saved_frequency = frequency_path
            .as_deref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| Frequency::parse(&s));
        let params = saved_frequency.map_or(cfg.params, |f| f.apply(cfg.params));
        let calibration_path = cfg.data_dir.as_ref().map(|d| d.join(calibration::FILE));
        let (calibration, calibration_note) = match calibration_path.as_deref().filter(|p| !cfg.no_calibration && p.exists()).map(|p| Calibration::load(p, &params)) {
            Some(Ok(c)) => (Some(c), None),
            Some(Err(e)) => {
                eprintln!("{e}");
                (None, Some(e))
            }
            None => (None, None),
        };
        let po_balance = balance_path.as_deref().map_or([None, None], load_balances);
        let store = training_path.as_deref().map(training::load).unwrap_or_default();
        let mut periods = TIMEFRAMES_MS.to_vec();
        if !periods.contains(&cfg.period_ms.max(MIN_PERIOD_MS)) {
            periods.push(cfg.period_ms.max(MIN_PERIOD_MS));
        }
        Ok(Self {
            cfg,
            p: Printer {
                cfg,
                period_ms: cfg.period_ms,
            },
            out: BufWriter::new(io::stdout()),
            registry,
            series: Vec::new(),
            active: None,
            switched_to_real: false,
            learner: Learner::new(cfg.period_ms, params, paper.breakeven(), None),
            paper,
            close_lat: Histogram::default(),
            tick_lat: Histogram::default(),
            previewed_slot: i64::MIN,
            learning: true,
            signals: 0,
            open_pick: None,
            ui: None,
            last_forming_push: None,
            last_housekeeping: Instant::now(),
            record,
            quiet: cfg.quiet,
            live: true,
            replay_candles: Vec::new(),
            payouts: HashMap::new(),
            martingale,
            chain_min_payout: cfg.chain_min_payout,
            chain_pair: cfg.chain_pair,
            daily_loss_limit: cfg.daily_loss_limit,
            chain_loss_limit: cfg.chain_loss_limit,
            day,
            day_pnl,
            day_chains_lost,
            daily_stop: false,
            params,
            frequency_path,
            stake: cfg.stake,
            stake_pct: cfg.stake_pct,
            mode: TradeMode::Off,
            paused: false,
            loss_limit: cfg.loss_limit,
            real_pnl: 0.0,
            open_mirror: TradeMode::Off,
            stop_reason: None,
            order_seq: 0,
            periods,
            store,
            training_path,
            saved_at: None,
            last_save: Instant::now(),
            last_training_push: Instant::now(),
            awake: Awake::Off,
            awake_guard: None,
            auto: cfg.auto,
            trade_on: None,
            run_on: None,
            auto_list: Vec::new(),
            balance: cfg.balance,
            sync: false,
            po_balance,
            balance_path,
            mirrored: None,
            dropped: Vec::new(),
            deferred: None,
            run_path,
            pending_run,
            saved_run: None,
            resumed_step: None,
            last_close_ns: 0,
            calibration,
            calibration_path,
            calibration_note,
            calibrating: false,
            last_calibration_check: Instant::now() - Duration::from_secs(CALIBRATION_CHECK_SECS - CALIBRATION_FIRST_CHECK_SECS),
            tx: None,
            auto_pick: cfg.auto_pick,
            scan_payout: cfg.scan_payout,
            auto_scan: cfg.auto_scan,
            shown_auto_pairs: 0,
            candidates: Vec::new(),
            candidates_until: None,
            bounce_wait_ms: cfg.bounce_wait_ms,
            bounce_miss: cfg.bounce_miss,
            bounce: None,
        })
    }

    /// The bars for a pair and timeframe at the current trade frequency: the
    /// calibrated quantiles, or 0 (break-even) without a calibration.
    fn bars(&self, name: &str, period_ms: i64) -> (f64, f64) {
        match &self.calibration {
            Some(cal) => (
                cal.get(name, period_ms, self.params.z).map_or(0.0, |r| r.rule),
                cal.get(name, period_ms, self.params.track_z).map_or(0.0, |r| r.track),
            ),
            None => (0.0, 0.0),
        }
    }

    /// Sets every engine's bars, after the calibration or the trade frequency changed.
    fn apply_calibration(&mut self) {
        for i in 0..self.series.len() {
            let name = self.series[i].name.clone();
            for j in 0..self.series[i].learners.len() {
                let (rule, track) = self.bars(&name, self.series[i].learners[j].agg.period_ms());
                self.series[i].learners[j].engine.set_calibration(rule, track);
            }
        }
        if let Some(id) = self.active {
            let (rule, track) = self.bars(&self.series[id as usize].name.clone(), self.learner.agg.period_ms());
            self.learner.engine.set_calibration(rule, track);
        }
    }

    /// Calibrates in the background when there is no usable calibration or it
    /// is over a week old, looking once an hour.
    fn maybe_calibrate(&mut self) {
        if self.cfg.no_calibration || self.calibrating || self.last_calibration_check.elapsed().as_secs() < CALIBRATION_CHECK_SECS {
            return;
        }
        self.last_calibration_check = Instant::now();
        let (Some(path), Some(tx)) = (&self.calibration_path, &self.tx) else { return };
        let age = fs::metadata(path).and_then(|m| m.modified()).ok().and_then(|m| m.elapsed().ok());
        if self.calibration.is_some() && age.is_some_and(|a| a.as_secs() < CALIBRATION_MAX_AGE_SECS) {
            return;
        }
        let mut profiles = vec![TickStats::default_profile()];
        for s in self.series.iter().filter(|s| !is_demo(&s.name)) {
            let recent: Vec<Tick> = s.ticks.iter().rev().take(50_000).rev().copied().collect();
            if let Some(p) = TickStats::of(&s.name, &recent) {
                profiles.push(p);
            }
        }
        let (params, periods, tx) = (self.params, self.periods.clone(), tx.clone());
        let (runs, candles) = (self.cfg.calibration_runs, self.cfg.calibration_candles);
        let spawned = std::thread::Builder::new().name("calibrate".into()).spawn(move || {
            let cal = calibration::run(&params, &profiles, &periods, runs, candles, 1, |_| {});
            let _ = tx.send(Input::Calibrated(Box::new(cal)));
        });
        self.calibrating = spawned.is_ok();
        self.push_training();
    }

    /// The calibration in use, or why there is none, for the Training tab.
    fn calibration_text(&self) -> String {
        if self.cfg.no_calibration {
            return "Calibration off (--no-calibration): a rule needs only beat break-even".into();
        }
        let again = if self.calibrating { "; recalibrating in the background" } else { "" };
        match &self.calibration {
            Some(c) => {
                let age = (now_ms() - c.at_ms).max(0) / 3_600_000;
                let when = if age < 1 { "under an hour ago".to_owned() } else if age < 48 { format!("{age} h ago") } else { format!("{} days ago", age / 24) };
                format!("Calibrated {when}: {} random walks × {} candles per timeframe, {} pairs with their own profile{again}", c.runs, c.candles, c.pairs())
            }
            None if self.calibrating => "Not calibrated yet: calibrating in the background, which takes a few seconds".into(),
            None => format!(
                "Not calibrated, run calibrate{}. The app starts one in the background a few minutes after it opens",
                self.calibration_note.as_deref().map_or(String::new(), |n| format!(" ({n})"))
            ),
        }
    }

    /// Consumes inputs until every finite source is done (forever if there are none).
    pub fn run(&mut self, rx: Receiver<Input>, finite_sources: usize) -> io::Result<()> {
        if !self.quiet {
            self.p.header(&mut self.out)?;
        }
        // On this thread: on Windows only the thread that asked can let the computer sleep again.
        self.set_awake(self.cfg.awake);
        let mut done = 0;
        loop {
            let now = Instant::now();
            let wait = [self.candidates_until, self.bounce.map(|b| b.until)]
                .into_iter()
                .flatten()
                .map(|u| u.saturating_duration_since(now))
                .fold(Duration::from_secs(1), Duration::min);
            let input = match rx.recv_timeout(wait) {
                Ok(input) => input,
                // Nothing arrived: pending picks and bounces time out, held trades still settle,
                // stalled ones are dropped, logs flush.
                Err(RecvTimeoutError::Timeout) => {
                    self.flush_candidates(false);
                    self.bounce_timeout();
                    if self.last_housekeeping.elapsed().as_millis() >= 1000 {
                        self.housekeeping()?;
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            };
            match input {
                Input::Tick(id, t) => {
                    self.on_input_tick(id, t)?;
                    self.flush_candidates(false);
                }
                Input::Backfill { asset, ticks, save } => self.backfill(asset, ticks, save)?,
                Input::Select { asset, period_ms } => self.select(asset, period_ms)?,
                Input::Payouts(list) => {
                    for (id, payout, open) in list {
                        self.payouts.insert(id, (payout, open));
                    }
                    self.apply_payout();
                }
                Input::Settings(change) => {
                    if let Some(steps) = change.martingale_steps {
                        self.martingale.steps = steps;
                    }
                    if let Some(mult) = change.martingale_mult {
                        self.martingale.mult = mult;
                    }
                    self.paper.set_martingale(self.martingale);
                    if change.z.is_some() || change.frequency.is_some() {
                        if let Some(f) = change.frequency {
                            self.params = f.apply(self.params);
                            if let Some(path) = &self.frequency_path {
                                let _ = std::fs::write(path, f.name());
                            }
                        }
                        if let Some(z) = change.z {
                            self.params.z = z;
                        }
                        let p = self.params;
                        self.learner.engine.set_frequency(&p);
                        for l in self.series.iter_mut().flat_map(|s| &mut s.learners) {
                            l.engine.set_frequency(&p);
                        }
                        // The bars depend on z, so they follow the level.
                        self.apply_calibration();
                        self.push_training();
                    }
                    if let Some(stake) = change.stake {
                        self.stake = stake;
                        self.paper.base_stake = stake;
                    }
                    if let Some(pct) = change.stake_pct {
                        self.stake_pct = pct;
                        self.paper.stake_pct = pct;
                        if pct > 0.0 {
                            self.paper.chain_risk = 0.0;
                        }
                    }
                    if let Some(risk) = change.chain_risk {
                        self.paper.chain_risk = risk;
                        if risk > 0.0 {
                            self.stake_pct = 0.0;
                            self.paper.stake_pct = 0.0;
                        }
                    }
                    if let Some(p) = change.chain_min_payout {
                        self.chain_min_payout = p;
                    }
                    if let Some(c) = change.chain_pair {
                        self.chain_pair = c;
                    }
                    if let Some(l) = change.daily_loss_limit {
                        self.daily_loss_limit = l;
                    }
                    if let Some(n) = change.chain_loss_limit {
                        self.chain_loss_limit = n;
                    }
                    if let Some(pick) = change.auto_pick {
                        self.auto_pick = pick;
                    }
                    if let Some(ms) = change.bounce_wait_ms {
                        self.bounce_wait_ms = ms;
                        if ms == 0 {
                            self.bounce = None;
                        }
                    }
                    if let Some(miss) = change.bounce_miss {
                        self.bounce_miss = miss;
                    }
                    if let Some(limit) = change.loss_limit {
                        self.loss_limit = limit;
                    }
                    if let Some(mode) = change.mode {
                        if mode == TradeMode::Real && self.mode != TradeMode::Real {
                            self.real_pnl = 0.0;
                        }
                        let account_changed = (mode == TradeMode::Real) != (self.mode == TradeMode::Real);
                        self.mode = mode;
                        self.stop_reason = None;
                        if account_changed {
                            self.apply_sync(true);
                        }
                    }
                    if let Some(balance) = change.balance {
                        self.balance = balance;
                        self.sync = false;
                        self.paper.set_balance(balance, true);
                    }
                    if let Some(sync) = change.sync {
                        self.sync = sync;
                        self.apply_sync(true);
                    }
                    if let Some(paused) = change.paused {
                        self.paused = paused;
                        // Continue after a daily cap resumes the day; the cap counts on.
                        if !paused && self.daily_stop {
                            self.daily_stop = false;
                            self.stop_reason = None;
                        }
                    }
                    if let Some(awake) = change.awake {
                        self.set_awake(awake);
                    }
                    if let Some(auto) = change.auto {
                        self.auto = auto;
                    }
                    if let Some(list) = change.auto_list {
                        self.auto_list = list;
                    }
                    if let Some(p) = change.scan_payout {
                        self.scan_payout = p;
                    }
                    if let Some(on) = change.auto_scan {
                        self.auto_scan = on;
                    }
                    if change.reset_pnl {
                        self.reset_pnl();
                    }
                    self.push_status();
                }
                Input::Balance { demo, balance } => {
                    self.po_balance[demo as usize] = Some(balance);
                    if let Some(path) = &self.balance_path {
                        let line = |b: Option<f64>| b.map_or(String::new(), |b| b.to_string());
                        let _ = std::fs::write(path, format!("{}\n{}\n", line(self.po_balance[0]), line(self.po_balance[1])));
                    }
                    self.apply_sync(false);
                    self.push_status();
                }
                Input::OrderResult { request_id, result } => self.on_order_result(&request_id, result),
                Input::Calibrated(cal) => {
                    self.calibrating = false;
                    if let Some(path) = &self.calibration_path {
                        if let Err(e) = cal.save(path) {
                            eprintln!("couldn't save the calibration to {}: {e}", path.display());
                        }
                    }
                    self.calibration = Some(*cal);
                    self.calibration_note = None;
                    self.apply_calibration();
                    self.push_training();
                }
                Input::Flush(done) => {
                    self.save_training();
                    self.save_run();
                    self.flush_logs()?;
                    let _ = done.send(());
                }
                Input::SourceDone => {
                    done += 1;
                    if finite_sources > 0 && done >= finite_sources {
                        break;
                    }
                }
            }
        }
        self.summary("summary")?;
        self.save_training();
        self.flush_logs()?;
        self.out.flush()?;
        self.phase(Phase::Ended);
        Ok(())
    }

    fn ensure_series(&mut self, id: AssetId) {
        if self.series.len() > id as usize {
            return;
        }
        while self.series.len() <= id as usize {
            let name = self.registry.name(self.series.len() as AssetId);
            let learners = self.periods.iter().map(|&p| self.new_learner(&name, p)).collect();
            self.series.push(Series {
                name,
                ticks: VecDeque::new(),
                log: None,
                log_checked: false,
                seen_ms: 0,
                learners,
            });
        }
        self.push_assets();
    }

    fn params(&self) -> Params {
        self.params
    }

    /// A learner starting from whatever was saved for this asset and timeframe.
    fn new_learner(&self, name: &str, period_ms: i64) -> Learner {
        let saved = self.store.get(&(name.to_owned(), period_ms)).copied();
        let mut l = Learner::new(period_ms, self.params(), self.breakeven_for(name), saved);
        let (rule, track) = self.bars(name, period_ms);
        l.engine.set_calibration(rule, track);
        l
    }

    fn breakeven_for(&self, name: &str) -> f64 {
        let payout = self.registry.find(name).and_then(|id| self.payouts.get(&id)).map_or(self.cfg.payout, |p| p.0);
        1.0 / (1.0 + payout)
    }

    /// Adds a timeframe that every asset learns from now on, starting from its buffered ticks.
    fn ensure_period(&mut self, period_ms: i64) {
        if self.periods.contains(&period_ms) {
            return;
        }
        self.periods.push(period_ms);
        for i in 0..self.series.len() {
            let mut l = self.new_learner(&self.series[i].name, period_ms);
            for &t in &self.series[i].ticks {
                l.push(t);
            }
            self.series[i].learners.push(l);
        }
    }

    /// Relearns every timeframe of an asset from its buffered ticks, after older
    /// ticks arrived. Each keeps its earlier training where that knows more.
    fn rebuild_learners(&mut self, id: AssetId) {
        let (params, breakeven) = (self.params(), self.breakeven_for(&self.series[id as usize].name));
        let bars: Vec<(f64, f64)> = self.series[id as usize].learners.iter().map(|l| self.bars(&self.series[id as usize].name, l.agg.period_ms())).collect();
        let s = &mut self.series[id as usize];
        for (l, (rule, track)) in s.learners.iter_mut().zip(bars) {
            let mut fresh = Learner::new(l.agg.period_ms(), params, breakeven, l.snapshot());
            fresh.engine.set_calibration(rule, track);
            for &t in &s.ticks {
                fresh.push(t);
            }
            *l = fresh;
        }
    }

    /// Writes every asset's training to the data folder. Demo pairs are
    /// simulated afresh each start, so theirs isn't kept.
    fn save_training(&mut self) {
        self.last_save = Instant::now();
        let Some(path) = self.training_path.clone() else { return };
        for s in self.series.iter().filter(|s| !is_demo(&s.name)) {
            for l in &s.learners {
                if let Some(snap) = l.snapshot() {
                    self.store.insert((s.name.clone(), l.agg.period_ms()), snap);
                }
            }
        }
        if self.store.is_empty() {
            return;
        }
        match training::save(&path, &self.store) {
            Ok(()) => self.saved_at = Some(now_ms()),
            Err(e) => eprintln!("couldn't save training to {}: {e}", path.display()),
        }
        self.push_training();
    }

    fn push_training(&mut self) {
        self.last_training_push = Instant::now();
        let Some(ui) = &self.ui else { return };
        let rows = self
            .series
            .iter()
            .filter(|s| !s.ticks.is_empty())
            .flat_map(|s| {
                s.learners.iter().map(|l| {
                    let (best, track, proven) = l.standing();
                    let (need, track_need) = l.engine.thresholds();
                    TrainingRow {
                        asset: s.name.clone(),
                        period_ms: l.agg.period_ms(),
                        candles: l.candles(),
                        best,
                        track,
                        proven,
                        need,
                        track_need,
                        ties: l.ties(),
                    }
                })
            })
            .collect();
        ui.send(Event::Training {
            rows,
            saved_at: self.saved_at,
            file: self.training_path.as_ref().map(|p| p.to_string_lossy().into_owned()),
            calibration: self.calibration_text(),
        });
    }

    fn set_awake(&mut self, awake: Awake) {
        if awake == self.awake && (awake == Awake::Off || self.awake_guard.is_some()) {
            return;
        }
        // Release first: on Windows the new state replaces the old one anyway.
        self.awake_guard = None;
        self.awake_guard = KeepAwake::start(awake);
        self.awake = awake;
        if awake != Awake::Off && self.awake_guard.is_none() {
            eprintln!("couldn't keep this computer awake: the system refused");
        }
    }

    #[inline]
    fn on_input_tick(&mut self, id: AssetId, t: Tick) -> io::Result<()> {
        self.ensure_series(id);
        if self.series[id as usize].ticks.back().is_some_and(|b| t.ts_ms < b.ts_ms) {
            return Ok(());
        }
        self.maybe_auto_select(id)?;
        // A bounce entry waiting on this pair is decided by the tick before the tick is decided on,
        // so a wait that ends with a new candle is over before that candle's signal.
        if self.bounce.is_some_and(|b| b.id == id) {
            self.check_bounce(t);
        }
        if self.active == Some(id) {
            self.on_tick(t)?;
        }

        // Bookkeeping after the decision, so none of it delays a signal.
        let s = &mut self.series[id as usize];
        if s.ticks.len() == MAX_TICKS {
            s.ticks.pop_front();
        }
        s.ticks.push_back(t);
        s.seen_ms = now_ms();
        let mut closes = Vec::new();
        for l in &mut s.learners {
            if let Some((closed, sig)) = l.push(t) {
                closes.push((l.agg.period_ms(), closed, sig));
            }
        }
        s.append_log(self.cfg, &[t])?;
        if let Some(r) = &mut self.record {
            writeln!(r, "{},{},{}", s.name, t.ts_ms, t.price)?;
        }
        let first = s.ticks.len() == 1;
        for (period_ms, closed, sig) in closes {
            self.background_close(id, t, period_ms, &closed, &sig)?;
        }
        if first || self.last_housekeeping.elapsed().as_millis() >= 1000 {
            self.housekeeping()?;
        }
        Ok(())
    }

    /// Bookkeeping that runs about once a second, after any decision: overdue
    /// results, stalled trades, pair following, log flushing and training saves.
    fn housekeeping(&mut self) -> io::Result<()> {
        self.last_housekeeping = Instant::now();
        self.roll_day();
        self.maybe_calibrate();
        self.result_overdue();
        self.drop_stale_trade();
        self.follow_streaming()?;
        self.flush_logs()?;
        self.push_assets();
        self.push_scan();
        // Pairs start and stop streaming without anything else changing, and the status line counts them.
        if self.auto && self.live && self.ui.is_some() && self.auto_pairs() != self.shown_auto_pairs {
            self.push_status();
        }
        if self.last_save.elapsed().as_secs() >= TRAINING_SAVE_SECS {
            self.save_training();
        } else if self.last_training_push.elapsed().as_secs() >= TRAINING_PUSH_SECS {
            self.push_training();
        }
        Ok(())
    }

    /// A background learner's candle closed. Settles the open trade if it is on
    /// this asset and timeframe and the selected pipeline isn't the one running
    /// it; in auto mode, opens a trade here if nothing is open.
    fn background_close(&mut self, id: AssetId, t: Tick, period_ms: i64, closed: &Candle, sig: &Signal) -> io::Result<()> {
        let traded_tf = period_ms == self.learner.agg.period_ms();
        let selected = self.active == Some(id) && traded_tf;
        if self.trade_on == Some((id, period_ms)) && (self.auto || !selected) {
            let rule = self.open_pick;
            if let Some(s) = self.settle(closed) {
                self.open_pick = None;
                self.report_settled(s, rule, (id, period_ms));
            }
        }

        let mut opened = false;
        let mut offered = false;
        let held = self.held_run() == Some((id, period_ms));
        let log = self.live
            && traded_tf
            && if selected { self.auto } else { (self.auto && self.auto_allows(id) && self.same_kind(id)) || sig.side.is_some() || sig.best.is_some() || held };
        if self.auto && !self.paused && traded_tf {
            if self.mirrored.is_some() {
                self.result_overdue();
            }
            if let Some(side) = sig.side {
                if self.auto_may_trade(id, period_ms) && !(self.live && late_entry(t.ts_ms, period_ms)) {
                    let rank = self.pick_rank(id, sig);
                    if self.live && self.awaiting_result() {
                        // The first pair to signal in a candle gets it, or the better ranked when picking by payout or score.
                        let slot = t.ts_ms.div_euclid(period_ms);
                        let better = self.auto_pick != AutoPick::First && self.deferred.is_some_and(|d| d.slot == slot && rank > d.rank);
                        if self.deferred.is_none_or(|d| d.slot != slot) || better {
                            self.deferred = Some(Deferred { id, period_ms, side, best: sig.best, slot, rank });
                        }
                    } else if self.paper.open.is_none() && self.bounce.is_none() {
                        if self.auto_pick != AutoPick::First && self.live {
                            let payout = self.payout_of(id).map_or(0.0, |(p, _)| p);
                            self.offer(Candidate { id, period_ms, side, best: sig.best, slot: t.ts_ms.div_euclid(period_ms), payout, rank, candle: *closed, sig: *sig, log });
                            offered = true;
                        } else {
                            opened = self.enter(id, period_ms, side, sig.best, t);
                        }
                    }
                }
            }
        }

        // The decision log: the pair on screen logs through `on_tick`, except in
        // auto mode, where this is where its trades are decided. Other pairs on
        // the traded timeframe log every candle while auto mode may trade them,
        // and otherwise the candles with something to review. A candidate's row
        // waits for the pick, so it can say whether it traded.
        if log && !offered {
            self.log_background(id, period_ms, closed, sig, opened.then_some(t.price), selected);
        }
        Ok(())
    }

    /// Writes a candle row for a pair other than the one `on_tick` logs.
    fn log_background(&self, id: AssetId, period_ms: i64, closed: &Candle, sig: &Signal, entry: Option<f64>, selected: bool) {
        let Some(ui) = &self.ui else { return };
        let buckets = self.series[id as usize]
            .learners
            .iter()
            .find(|l| l.agg.period_ms() == period_ms)
            .map_or_else(crate::strategy::Buckets::default, |l| *l.engine.buckets());
        ui.send(Event::BackgroundClosed {
            asset: self.series[id as usize].name.clone(),
            period_ms,
            candle: *closed,
            sig: *sig,
            entry,
            ns: if selected { self.last_close_ns } else { 0 },
            buckets,
        });
    }

    /// Whether the pair is the same kind as the one on screen: a live feed, or a simulated demo pair.
    fn same_kind(&self, id: AssetId) -> bool {
        let demo = is_demo(&self.series[id as usize].name);
        self.active.is_some_and(|a| is_demo(&self.series[a as usize].name) == demo)
    }

    /// Whether auto mode may open a trade on this pair now: it's on the list,
    /// holds the current run of losses if there is one, is the same kind of
    /// pair as the one on screen (live feed or simulated demo), and is open
    /// and paying enough.
    fn auto_may_trade(&self, id: AssetId, period_ms: i64) -> bool {
        self.auto_allows(id) && self.held_run().is_none_or(|run| run == (id, period_ms)) && self.same_kind(id) && self.tradeable(id)
    }

    /// Opens a trade now, or holds it for a bounce entry when that is on.
    fn enter(&mut self, id: AssetId, period_ms: i64, side: Side, best: Option<Pick>, t: Tick) -> bool {
        if self.bounce_wait_ms == 0 || !self.live {
            return self.open_on(id, period_ms, side, best, t, 0, false);
        }
        let window = entry_window_ms(period_ms);
        let wait = if self.bounce_wait_ms < 0 { window } else { self.bounce_wait_ms.min(window) };
        let into = t.ts_ms.rem_euclid(period_ms);
        self.bounce = Some(Bounce {
            id,
            period_ms,
            side,
            best,
            slot: t.ts_ms.div_euclid(period_ms),
            from: t,
            last_price: t.price,
            until_ts: t.ts_ms - into + wait,
            until: Instant::now() + Duration::from_millis((wait - into).max(0) as u64),
        });
        false
    }

    /// A tick of the pair a bounce entry is waiting on: against the trade, it enters here.
    fn check_bounce(&mut self, t: Tick) {
        let Some(b) = self.bounce else { return };
        let against = match b.side {
            Side::Call => t.price < b.last_price,
            Side::Put => t.price > b.last_price,
        };
        // The wait ends first: a tick after the deadline can't be the entry, however it moves.
        if t.ts_ms >= b.until_ts {
            self.bounce_missed(Some(t));
        } else if against {
            self.bounce = None;
            self.open_on(b.id, b.period_ms, b.side, b.best, t, t.ts_ms - b.from.ts_ms, true);
        } else if let Some(b) = &mut self.bounce {
            b.last_price = t.price;
        }
    }

    /// The wait ran out on this computer's clock without a tick deciding it.
    fn bounce_timeout(&mut self) {
        if self.bounce.is_some_and(|b| Instant::now() >= b.until) {
            self.bounce_missed(None);
        }
    }

    /// No tick against the trade came in time: skip it, or enter at the end of
    /// the wait, on the tick that ended it or the last one before it, inside
    /// the signal's candle.
    fn bounce_missed(&mut self, t: Option<Tick>) {
        let Some(b) = self.bounce.take() else { return };
        if self.bounce_miss == BounceMiss::Place {
            let last = self.series.get(b.id as usize).and_then(|s| s.ticks.back().copied());
            let at = [t, last].into_iter().flatten().find(|t| t.ts_ms.div_euclid(b.period_ms) == b.slot && !late_entry(t.ts_ms, b.period_ms));
            if let Some(t) = at {
                self.open_on(b.id, b.period_ms, b.side, b.best, t, t.ts_ms - b.from.ts_ms, false);
                return;
            }
        }
        self.push_status();
    }

    /// What a signal is ranked on against the others of its candle: the pair's
    /// payout, or the scan score when picking the best chance.
    fn pick_rank(&self, id: AssetId, sig: &Signal) -> f64 {
        let payout = self.payout_of(id).map_or(0.0, |(p, _)| p);
        match (self.auto_pick, sig.best) {
            (AutoPick::Best, Some(b)) => scan_score(&b, &sig.track, payout),
            (AutoPick::Best, None) => -1.0,
            _ => payout,
        }
    }

    /// Keeps a signal for the grace period, so the best ranked of the pairs closing
    /// in the same candle gets the trade.
    fn offer(&mut self, c: Candidate) {
        if self.candidates.first().is_some_and(|f| f.slot != c.slot || f.period_ms != c.period_ms) {
            self.candidates.clear();
            self.candidates_until = None;
        }
        if self.candidates.iter().any(|x| x.id == c.id) {
            return;
        }
        self.candidates.push(c);
        if self.candidates_until.is_none() {
            self.candidates_until = Some(Instant::now() + Duration::from_millis(AUTO_PICK_GRACE_MS));
        }
    }

    /// Once the grace period is over (or `now`), trades the best candidate if it still may.
    fn flush_candidates(&mut self, now: bool) {
        let Some(until) = self.candidates_until else { return };
        if !now && Instant::now() < until {
            return;
        }
        self.candidates_until = None;
        let candidates = std::mem::take(&mut self.candidates);
        let Some(c) = candidates.iter().copied().max_by(|a, b| a.rank.total_cmp(&b.rank).then(a.payout.total_cmp(&b.payout))) else { return };
        let mut entry = None;
        if let Some(t) = self.series.get(c.id as usize).and_then(|s| s.ticks.back().copied()) {
            let may = self.auto
                && !self.paused
                && self.paper.open.is_none()
                && self.bounce.is_none()
                && c.period_ms == self.learner.agg.period_ms()
                && self.auto_may_trade(c.id, c.period_ms)
                && t.ts_ms.div_euclid(c.period_ms) == c.slot
                && !late_entry(t.ts_ms, c.period_ms);
            if may && self.awaiting_result() {
                self.deferred = Some(Deferred { id: c.id, period_ms: c.period_ms, side: c.side, best: c.best, slot: c.slot, rank: c.rank });
            } else if may && self.enter(c.id, c.period_ms, c.side, c.best, t) {
                entry = Some(t.price);
            }
        }
        for x in &candidates {
            if x.log {
                let selected = self.active == Some(x.id);
                self.log_background(x.id, x.period_ms, &x.candle, &x.sig, entry.filter(|_| x.id == c.id), selected);
            }
        }
    }

    /// Opens a paper trade on `id` at its own payout, mirrors it to Pocket
    /// Option when that's on, and shows it. `wait_ms` is how long after the
    /// candle close it enters, and `bounced` whether on a tick against it.
    fn open_on(&mut self, id: AssetId, period_ms: i64, side: Side, best: Option<Pick>, t: Tick, wait_ms: i64, bounced: bool) -> bool {
        let Some((payout, _)) = self.payout_of(id) else { return false };
        self.end_run_if_underpaid(payout);
        self.paper.payout = payout;
        let opened = self.paper.open(side, t.price, t.ts_ms.div_euclid(period_ms));
        self.paper.payout = self.payout_or_default();
        if let Some(tr) = &mut self.paper.open {
            if opened {
                tr.wait_ms = wait_ms;
                tr.bounced = bounced;
            }
        }
        let Some(trade) = self.paper.open.filter(|_| opened) else { return false };
        self.trade_on = Some((id, period_ms));
        self.open_pick = best;
        self.place_order(id, trade, period_ms, t.ts_ms);
        if let Some(ui) = &self.ui {
            ui.send(Event::Opened(Some((self.series[id as usize].name.clone(), period_ms, trade, best))));
        }
        self.push_status();
        true
    }

    /// Whether the last trade's candle has closed but Pocket Option's result
    /// is still due, so the trade is held open and the next stake isn't known
    /// yet. Past the deadline the candle close settles it.
    fn awaiting_result(&self) -> bool {
        self.mirrored.as_ref().is_some_and(|m| m.result.is_none() && m.candle_close.is_some() && now_ms() < m.until_ms)
    }

    /// Pocket Option's result for an order. It settles the paper trade, so a
    /// loss there multiplies the next stake and a win resets it, whatever the
    /// candle said. An order that was never placed isn't a trade: its paper
    /// trade is dropped and the run of losses ends, since the multiplied stake
    /// it was meant to recover with never went in. The result of an order
    /// whose paper trade was dropped is booked when it arrives.
    fn on_order_result(&mut self, request_id: &str, result: OrderResult) {
        if let Some(i) = self.dropped.iter().position(|m| m.request_id == request_id) {
            let m = self.dropped.remove(i);
            if let OrderResult::Closed { profit, close_price } = result {
                self.book_dropped(m, profit, close_price);
            }
            return;
        }
        let Some(m) = self.mirrored.as_mut().filter(|m| m.request_id == request_id) else { return };
        match result {
            OrderResult::Failed { too_big } => {
                if too_big {
                    self.paper.stake_cap = self.paper.stake_cap.min(m.stake);
                }
                self.mirrored = None;
                if self.paper.void().is_some() {
                    self.trade_on = None;
                    self.open_pick = None;
                    self.open_mirror = TradeMode::Off;
                    if let Some(ui) = &self.ui {
                        ui.send(Event::Opened(None));
                    }
                }
                self.paper.step = 0;
                self.run_on = None;
                self.open_deferred();
            }
            OrderResult::Closed { profit, close_price } => {
                let outcome = outcome_of(profit);
                match m.candle_close {
                    // The candle hasn't closed yet: the trade settles this way when it does.
                    None => {
                        m.result = Some((outcome, close_price));
                        return;
                    }
                    Some(exit) => {
                        let on = m.on;
                        let rule = self.open_pick.take();
                        match self.settle_now(exit, Some((outcome, close_price))) {
                            Some(s) => self.report_settled(s, rule, on),
                            None => self.mirrored = None,
                        }
                        self.open_deferred();
                    }
                }
            }
        }
        self.push_status();
    }

    /// Books the result of an order whose paper trade was dropped: the
    /// multiplier step follows it, its profit goes into the account, and it
    /// is journaled as an order-only settlement.
    fn book_dropped(&mut self, m: Mirrored, profit: f64, close_price: Option<f64>) {
        let outcome = outcome_of(profit);
        let s = self.paper.book(m.trade, close_price.unwrap_or(m.trade.entry), outcome, profit);
        if m.real {
            // The drop counted the stake as lost; count what Pocket Option paid instead.
            self.real_pnl += m.trade.stake;
            self.count_real(profit);
        }
        self.run_on = (self.paper.step > 0).then_some(m.on);
        self.count_day(&s);
        self.report_settled(s, None, m.on);
        self.open_deferred();
    }

    /// Settles a trade held for Pocket Option's result on its candle close
    /// once the result is overdue, so a missing result can't stop trading.
    fn result_overdue(&mut self) {
        let Some(m) = &self.mirrored else { return };
        let (Some(exit), None) = (m.candle_close, m.result) else { return };
        if now_ms() < m.until_ms {
            return;
        }
        let on = m.on;
        let rule = self.open_pick.take();
        match self.settle_now(exit, None) {
            Some(s) => self.report_settled(s, rule, on),
            None => self.mirrored = None,
        }
        self.open_deferred();
    }

    /// Opens the signal held back while waiting for a result, if its candle
    /// has only just started and nothing has changed that rules it out.
    fn open_deferred(&mut self) {
        let Some(d) = self.deferred.take() else { return };
        let Some(t) = self.series.get(d.id as usize).and_then(|s| s.ticks.back().copied()) else { return };
        let fresh = t.ts_ms.div_euclid(d.period_ms) == d.slot && !late_entry(t.ts_ms, d.period_ms);
        let allowed = if self.auto { self.auto_may_trade(d.id, d.period_ms) } else { self.active == Some(d.id) && self.can_trade() };
        if fresh && allowed && !self.paused && self.paper.open.is_none() && self.bounce.is_none() && d.period_ms == self.learner.agg.period_ms() {
            self.enter(d.id, d.period_ms, d.side, d.best, t);
        }
    }

    /// Settles the open trade on `closed` once it has expired: Pocket
    /// Option's way when its result is in, and on the candle close when there
    /// is no order behind it. While the result is still due, the trade is
    /// held open for it (up to `RESULT_WAIT_MS`) and nothing settles yet.
    fn settle(&mut self, closed: &Candle) -> Option<Settlement> {
        self.paper.open.filter(|t| closed.slot >= t.expiry_slot)?;
        let mut po = None;
        if let Some(m) = self.mirrored.as_mut().filter(|m| Some(m.on) == self.trade_on) {
            match m.result {
                Some(r) => po = Some(r),
                None if m.candle_close.is_none() => {
                    m.candle_close = Some(closed.close);
                    m.until_ms = now_ms() + RESULT_WAIT_MS;
                    return None;
                }
                None if now_ms() < m.until_ms => return None,
                None => {}
            }
        }
        self.settle_now(closed.close, po)
    }

    /// Settles the open trade at the candle close `exit`, with Pocket Option's
    /// outcome when that decided it, moves the run of losses on and counts
    /// the result toward the real-money loss limit.
    fn settle_now(&mut self, exit: f64, po: Option<(Outcome, Option<f64>)>) -> Option<Settlement> {
        let s = match po {
            Some((outcome, po_exit)) => self.paper.settle_as(exit, outcome, po_exit),
            None => self.paper.settle_at(exit),
        }?;
        if self.mirrored.as_ref().is_some_and(|m| Some(m.on) == self.trade_on) {
            self.mirrored = None;
        }
        self.resumed_step = None;
        self.run_on = if self.paper.step > 0 { self.trade_on } else { None };
        self.trade_on = None;
        if std::mem::replace(&mut self.open_mirror, TradeMode::Off) == TradeMode::Real {
            self.count_real(s.pnl);
        }
        // History replays trade on paper for the backtest figure; only live trades count toward the day.
        if self.live {
            self.count_day(&s);
        }
        Some(s)
    }

    /// Counts a settlement toward the day's loss caps, and pauses trading
    /// for the rest of the local day when one is reached, the way Pause does.
    fn count_day(&mut self, s: &Settlement) {
        self.roll_day();
        self.day_pnl += s.pnl;
        if s.outcome == Outcome::Loss && self.martingale.steps > 0 && s.trade.step >= self.martingale.steps {
            self.day_chains_lost += 1;
        }
        if self.paused {
            return;
        }
        let reason = if self.daily_loss_limit > 0.0 && self.day_pnl <= -self.daily_loss_limit {
            Some(format!(
                "paused by the daily loss limit: lost {:.2} today, the limit is {:.2}. Trading resumes at midnight, or press Continue",
                -self.day_pnl, self.daily_loss_limit
            ))
        } else if self.chain_loss_limit > 0 && self.day_chains_lost >= self.chain_loss_limit {
            Some(format!(
                "paused by the chain loss limit: {} full run{} of losses today, the limit is {}. Trading resumes at midnight, or press Continue",
                self.day_chains_lost,
                if self.day_chains_lost == 1 { "" } else { "s" },
                self.chain_loss_limit
            ))
        } else {
            None
        };
        if let Some(reason) = reason {
            self.paused = true;
            self.daily_stop = true;
            self.stop_reason = Some(reason);
            if self.mode == TradeMode::Real {
                self.mode = TradeMode::Off;
            }
        }
    }

    /// Starts the day's counters over at local midnight, and resumes trading
    /// a daily cap paused.
    fn roll_day(&mut self) {
        let (day, _) = clock::local_day();
        if day == self.day {
            return;
        }
        self.day = day;
        self.day_pnl = 0.0;
        self.day_chains_lost = 0;
        if self.daily_stop {
            self.daily_stop = false;
            self.paused = false;
            self.stop_reason = None;
            self.push_status();
        }
    }

    /// Shows, journals and prints a settlement.
    fn report_settled(&mut self, s: Settlement, rule: Option<Pick>, on: (AssetId, i64)) {
        if let Some(ui) = &self.ui {
            ui.send(Event::Settled {
                s,
                rule,
                balance: self.paper.balance,
                asset: self.series[on.0 as usize].name.clone(),
                period_ms: on.1,
            });
        }
        if !self.quiet {
            let _ = self.p.settlement(&mut self.out, &s, &self.paper).and_then(|_| self.out.flush());
        }
        self.push_status();
    }

    fn count_real(&mut self, pnl: f64) {
        self.real_pnl += pnl;
        if self.mode == TradeMode::Real && self.real_pnl <= -self.loss_limit {
            self.mode = TradeMode::Off;
            self.stop_reason = Some(format!(
                "real trading stopped: lost {:.2}, the loss limit is {:.2}",
                -self.real_pnl, self.loss_limit
            ));
        }
    }

    /// The pair a run of losses is held on, while it can still be traded
    /// there: same timeframe, still streaming, open and paying enough.
    /// Otherwise the multiplied stake goes to whichever pair signals next.
    fn held_run(&self) -> Option<(AssetId, i64)> {
        if self.chain_pair == ChainPair::Any {
            return None;
        }
        let (id, period_ms) = self.run_on.filter(|_| self.paper.in_run())?;
        let streaming = now_ms() - self.series[id as usize].seen_ms < 2 * period_ms + 10_000;
        let ok = period_ms == self.learner.agg.period_ms() && streaming && self.tradeable(id) && self.auto_allows(id);
        ok.then_some((id, period_ms))
    }

    /// Whether auto mode may trade the pair at all: one the scanner covers when
    /// it trades the scanned pairs, otherwise one on the list (all pairs when the list is empty).
    fn auto_allows(&self, id: AssetId) -> bool {
        if self.auto_scan {
            return self.scanned(id);
        }
        self.auto_list.is_empty() || self.auto_list.contains(&self.series[id as usize].name)
    }

    /// Open and paying at least the scan payout.
    fn scanned(&self, id: AssetId) -> bool {
        self.payout_of(id).is_some_and(|(p, open)| open && p + 1e-9 >= self.scan_payout)
    }

    /// Ranks the streaming pairs that pay the scan payout by what the engine
    /// says about their next candle on the selected timeframe, best first.
    fn scan_rows(&self) -> Vec<ScanRow> {
        let Some(active) = self.active else { return Vec::new() };
        let period_ms = self.learner.agg.period_ms();
        let demo = is_demo(&self.series[active as usize].name);
        let now = now_ms();
        let mut rows: Vec<ScanRow> = (0..self.series.len() as AssetId)
            .filter_map(|id| {
                let s = &self.series[id as usize];
                if is_demo(&s.name) != demo || now - s.seen_ms >= STREAMING_MS || !self.scanned(id) {
                    return None;
                }
                let l = s.learners.iter().find(|l| l.agg.period_ms() == period_ms)?;
                let payout = self.payout_of(id)?.0;
                let (_, track, proven) = l.standing();
                // Only a signal for the candle now forming counts: after a gap the last one is for a candle long gone.
                let forming = s.ticks.back()?.ts_ms.div_euclid(period_ms);
                let sig = l.last().filter(|(slot, _)| slot + 1 == forming).map(|(_, sig)| sig);
                let pick = sig.and_then(|g| g.best);
                Some(ScanRow {
                    asset: s.name.clone(),
                    payout,
                    side: sig.and_then(|g| g.side),
                    pick,
                    hold: sig.and_then(|g| g.hold),
                    track,
                    proven,
                    score: pick.map(|b| scan_score(&b, &track, payout)),
                    for_ms: sig.map(|_| forming * period_ms),
                    candles: l.candles(),
                })
            })
            .collect();
        rows.sort_by(|a, b| {
            let key = |r: &ScanRow| (r.side.is_some(), r.score.unwrap_or(f64::NEG_INFINITY), r.payout);
            let (a, b) = (key(a), key(b));
            b.0.cmp(&a.0).then(b.1.total_cmp(&a.1)).then(b.2.total_cmp(&a.2))
        });
        rows
    }

    fn push_scan(&self) {
        let Some(ui) = &self.ui else { return };
        if !self.live {
            return;
        }
        ui.send(Event::Scan { period_ms: self.learner.agg.period_ms(), min_payout: self.scan_payout, rows: self.scan_rows() });
    }

    /// Drops the open trade once its pair has sent no prices for two candles,
    /// so one stalled pair can't block auto mode all night. A real-money order
    /// behind it counts as lost toward the loss limit.
    fn drop_stale_trade(&mut self) {
        let (Some((id, period_ms)), Some(trade)) = (self.trade_on, self.paper.open) else { return };
        if now_ms() - self.series[id as usize].seen_ms < 2 * period_ms + 10_000 {
            return;
        }
        self.paper.void();
        self.trade_on = None;
        self.open_pick = None;
        // The order behind it is still running on Pocket Option: its result
        // still sets the multiplier, and is booked when it arrives.
        if let Some(mut m) = self.mirrored.take_if(|m| m.on == (id, period_ms)) {
            m.dropped = true;
            if self.dropped.len() >= MAX_DROPPED {
                self.dropped.remove(0);
            }
            self.dropped.push(m);
        }
        if std::mem::replace(&mut self.open_mirror, TradeMode::Off) == TradeMode::Real {
            self.count_real(-trade.stake);
        }
        if let Some(ui) = &self.ui {
            ui.send(Event::Opened(None));
        }
        self.push_status();
    }

    /// Pocket Option only streams the pairs open there. When the selected pair
    /// stops while others keep streaming (its chart was closed or swapped), the
    /// app moves to the streaming pair with the best payout instead of freezing.
    fn follow_streaming(&mut self) -> io::Result<()> {
        let Some(active) = self.active else { return Ok(()) };
        let now = now_ms();
        let s = &self.series[active as usize];
        if self.cfg.asset.is_some() || is_demo(&s.name) || now - s.seen_ms < STOPPED_MS {
            return Ok(());
        }
        let payout = |id: AssetId| self.payout_of(id).map_or(0.0, |(p, open)| if open { p } else { 0.0 });
        let next = (0..self.series.len() as AssetId)
            .filter(|&i| !is_demo(&self.series[i as usize].name) && now - self.series[i as usize].seen_ms < STREAMING_MS)
            .max_by(|&a, &b| payout(a).total_cmp(&payout(b)));
        match next {
            Some(id) => self.select(id, self.learner.agg.period_ms()),
            None => Ok(()),
        }
    }

    /// Mirrors a paper trade to Pocket Option when that's switched on.
    fn place_order(&mut self, id: AssetId, trade: Trade, period_ms: i64, time_ms: i64) {
        self.mirrored = None;
        let asset = &self.series[id as usize].name;
        let Some(ui) = &self.ui else { return };
        if self.mode == TradeMode::Off || is_demo(asset) {
            return;
        }
        self.order_seq += 1;
        self.open_mirror = self.mode;
        let request_id = (now_ms() * 100 + (self.order_seq % 100) as i64).to_string();
        let amount = (trade.stake * 100.0).round() / 100.0;
        self.mirrored = Some(Mirrored {
            request_id: request_id.clone(),
            on: (id, period_ms),
            trade,
            stake: amount,
            real: self.mode == TradeMode::Real,
            result: None,
            candle_close: None,
            until_ms: i64::MAX,
            dropped: false,
        });
        ui.place_order(OrderSent {
            account: self.mode,
            request_id,
            asset: asset.clone(),
            call: trade.side == Side::Call,
            amount,
            expiry_secs: period_ms / 1000,
            payout: trade.payout,
            time_ms,
            wait_ms: trade.wait_ms,
            bounced: trade.bounced,
        });
    }

    /// Picks the first asset that ticks (or `--asset`), and moves off a demo
    /// asset the first time a real one appears.
    fn maybe_auto_select(&mut self, id: AssetId) -> io::Result<()> {
        let name = &self.series[id as usize].name;
        let demo = is_demo(name);
        let wanted = self.cfg.asset.as_deref().is_none_or(|want| want == name);
        match self.active {
            None if wanted => {
                self.switched_to_real |= !demo;
                self.select(id, self.learner.agg.period_ms())
            }
            Some(cur) if cur != id && !self.switched_to_real && is_demo(&self.series[cur as usize].name) && !demo => {
                self.switched_to_real = true;
                self.select(id, self.learner.agg.period_ms())
            }
            _ => Ok(()),
        }
    }

    /// Prepends ticks older than anything buffered; retrains if the asset is active.
    fn backfill(&mut self, id: AssetId, mut ticks: Vec<Tick>, save: bool) -> io::Result<()> {
        self.ensure_series(id);
        let s = &mut self.series[id as usize];
        let first = s.ticks.front().map(|t| t.ts_ms);
        ticks.retain(|t| first.is_none_or(|f| t.ts_ms < f) && t.price > 0.0 && t.price.is_finite());
        ticks.sort_by_key(|t| t.ts_ms);
        ticks.dedup_by_key(|t| t.ts_ms);
        if ticks.is_empty() {
            return Ok(());
        }
        if save {
            s.append_log(self.cfg, &ticks)?;
        }
        for &t in ticks.iter().rev() {
            s.ticks.push_front(t);
        }
        while s.ticks.len() > MAX_TICKS {
            s.ticks.pop_front();
        }
        self.rebuild_learners(id);
        self.push_assets();
        if self.active == Some(id) {
            self.select(id, self.learner.agg.period_ms())?;
        }
        // Chart history from the bridge is a burst of new learning, worth keeping straight away.
        if save {
            self.save_training();
        } else {
            self.push_training();
        }
        Ok(())
    }

    /// Switches asset and/or timeframe: the asset's buffered ticks are replayed
    /// (without trading) for the chart and to warm up the indicators, the
    /// training it has built up so far is merged in, then a fresh paper account goes live.
    fn select(&mut self, id: AssetId, period_ms: i64) -> io::Result<()> {
        self.ensure_series(id);
        let period_ms = period_ms.max(MIN_PERIOD_MS);
        self.ensure_period(period_ms);
        self.active = Some(id);
        self.p.period_ms = period_ms;
        let trained = self.series[id as usize]
            .learners
            .iter()
            .find(|l| l.agg.period_ms() == period_ms)
            .and_then(Learner::snapshot);
        let breakeven = 1.0 / (1.0 + self.payout_or_default());
        self.learner = Learner::new(period_ms, self.params(), breakeven, trained);
        let (rule, track) = self.bars(&self.series[id as usize].name.clone(), period_ms);
        self.learner.engine.set_calibration(rule, track);
        // Auto mode's account and open trade carry on; the replay gets an account of its own.
        let kept = if self.auto {
            let fresh = self.new_paper();
            Some((std::mem::replace(&mut self.paper, fresh), self.trade_on.take(), self.open_pick.take(), self.open_mirror, self.run_on))
        } else {
            None
        };
        self.reset_account();
        self.previewed_slot = i64::MIN;
        self.learning = true;
        self.last_forming_push = None;
        if let Some(ui) = &self.ui {
            ui.send(Event::Active {
                asset: self.series[id as usize].name.clone(),
                period_ms,
            });
        }
        self.phase(Phase::History);

        let ticks = std::mem::take(&mut self.series[id as usize].ticks);
        let (quiet, live) = (self.quiet, self.live);
        self.quiet = true;
        self.live = false;
        self.replay_candles.clear();
        let mut result = Ok(());
        for &t in &ticks {
            result = self.on_tick(t).map(|_| ());
            if result.is_err() {
                break;
            }
        }
        self.series[id as usize].ticks = ticks;
        self.quiet = quiet;
        self.live = live;
        result?;

        if !self.replay_candles.is_empty() && !self.quiet {
            let title = format!("{} {} — learned from history", self.series[id as usize].name, tf_label(period_ms));
            self.summary(&title)?;
            self.p.header(&mut self.out)?;
        }
        if let Some(ui) = &self.ui {
            let start = self.replay_candles.len().saturating_sub(MAX_REPLAY_CANDLES);
            ui.send(Event::Replayed {
                total_candles: self.replay_candles.len(),
                candles: self.replay_candles[start..].to_vec(),
                records: *self.learner.engine.records(),
                wins: self.paper.wins,
                losses: self.paper.losses,
                ties: self.paper.ties,
                pnl: self.paper.balance - self.paper.start_balance,
            });
        }
        self.replay_candles = Vec::new();
        self.reset_account();
        if let Some((paper, trade_on, pick, mirror, run_on)) = kept {
            self.paper = paper;
            self.trade_on = trade_on;
            self.open_pick = pick;
            self.open_mirror = mirror;
            self.run_on = run_on;
        }
        self.resume_run();
        self.phase(Phase::Live);
        self.push_assets();
        self.apply_payout();
        self.push_training();
        Ok(())
    }

    /// The active asset's payout and open flag, if they are known. Assets from
    /// sources without payout data (demo pairs, files, the CLI) use `--payout`.
    fn active_payout(&self) -> Option<(f64, bool)> {
        self.payout_of(self.active?)
    }

    fn payout_of(&self, id: AssetId) -> Option<(f64, bool)> {
        if let Some(&p) = self.payouts.get(&id) {
            return Some(p);
        }
        let demo = self.series.get(id as usize).is_some_and(|s| is_demo(&s.name));
        (!self.cfg.require_payout || demo).then_some((self.cfg.payout, true))
    }

    /// Open, and paying at least `--min-payout`. A multiplied step also needs
    /// `--chain-min-payout`, because below about 86% a win at the last step no
    /// longer repays the chain: while another streaming pair pays that much,
    /// this one waits; when none does, the run ends and the trade goes in at
    /// the base amount instead (see `end_run_if_underpaid`).
    fn tradeable(&self, id: AssetId) -> bool {
        let Some((p, open)) = self.payout_of(id) else { return false };
        if !open || p + 1e-9 < self.cfg.min_payout {
            return false;
        }
        !self.paper.in_run() || self.pays_chain(p) || !self.chain_payout_available()
    }

    fn pays_chain(&self, payout: f64) -> bool {
        payout + 1e-9 >= self.chain_min_payout.max(self.cfg.min_payout)
    }

    /// Whether some pair that may be traded now pays enough for a multiplied
    /// step: in auto mode any streaming pair on the list of the same kind as
    /// the one on screen, otherwise the pair on screen itself.
    fn chain_payout_available(&self) -> bool {
        let Some(active) = self.active else { return false };
        let pays = |id: AssetId| self.payout_of(id).is_some_and(|(p, open)| open && self.pays_chain(p));
        if !self.auto {
            return pays(active);
        }
        let now = now_ms();
        (0..self.series.len() as AssetId)
            .any(|i| self.same_kind(i) && now - self.series[i as usize].seen_ms < STREAMING_MS && self.auto_allows(i) && pays(i))
    }

    /// A trade on a pair paying under the chain payout ends the run of
    /// losses first, so it goes in at the base amount.
    fn end_run_if_underpaid(&mut self, payout: f64) {
        if self.paper.in_run() && !self.pays_chain(payout) {
            self.paper.end_run();
            self.run_on = None;
        }
    }

    /// Whether the selected pair may be traded now.
    fn can_trade(&self) -> bool {
        self.active.is_some_and(|id| self.tradeable(id))
    }

    fn payout_or_default(&self) -> f64 {
        self.active_payout().map_or(self.cfg.payout, |(p, _)| p)
    }

    /// Re-prices the engine and account for the active asset's payout, and
    /// stops trading while it is closed or pays less than `--min-payout`.
    fn apply_payout(&mut self) {
        let payout = self.payout_or_default();
        self.paper.payout = payout;
        self.learner.engine.set_breakeven(1.0 / (1.0 + payout));
        // Background learners decide auto mode's trades, so each needs its own pair's break-even.
        let breakevens: Vec<f64> = self.series.iter().map(|s| self.breakeven_for(&s.name)).collect();
        for (s, be) in self.series.iter_mut().zip(breakevens) {
            for l in &mut s.learners {
                l.engine.set_breakeven(be);
            }
        }
        self.push_status();
    }

    /// Carries on the run of losses saved by the last session, once the live
    /// account exists, so a restart doesn't reset the multiplier silently.
    fn resume_run(&mut self) {
        let Some(r) = self.pending_run.take() else { return };
        self.paper.resume(r.step, r.base);
        self.run_on = r.on.as_ref().map(|(name, tf)| (self.registry.id(name), *tf));
        if let Some((id, _)) = self.run_on {
            self.ensure_series(id);
        }
        self.resumed_step = Some(self.paper.step).filter(|s| *s > 0);
    }

    /// Writes the run of losses in progress whenever it changes.
    fn save_run(&mut self) {
        let Some(path) = &self.run_path else { return };
        let state = RunState {
            step: self.paper.step,
            base: self.paper.run_base(),
            on: self.run_on.and_then(|(id, tf)| self.series.get(id as usize).map(|s| (s.name.clone(), tf))),
            day: self.day,
            day_pnl: self.day_pnl,
            day_chains_lost: self.day_chains_lost,
        };
        if self.saved_run.as_ref() == Some(&state) {
            return;
        }
        match state.save(path) {
            Ok(()) => self.saved_run = Some(state),
            Err(e) => eprintln!("couldn't save the run to {}: {e}", path.display()),
        }
    }

    fn push_status(&mut self) {
        self.save_run();
        self.shown_auto_pairs = self.auto_pairs();
        if let Some(ui) = &self.ui {
            let known = self.active_payout();
            ui.send(Event::Status(Status {
                mode: self.mode,
                paused: self.paused,
                loss_limit: self.loss_limit,
                real_pnl: self.real_pnl,
                stop_reason: self.stop_reason.clone(),
                stake: self.stake,
                stake_pct: self.stake_pct,
                base_amount: self.paper.base_amount(),
                chain_risk: self.paper.chain_risk,
                chain_mult: self.paper.chain_cost(),
                chain_min_payout: self.chain_min_payout,
                chain_pair: self.chain_pair,
                in_run: self.paper.in_run(),
                daily_loss_limit: self.daily_loss_limit,
                chain_loss_limit: self.chain_loss_limit,
                day_pnl: self.day_pnl,
                day_chains_lost: self.day_chains_lost,
                daily_stop: self.daily_stop,
                auto_pick: self.auto_pick,
                scan_payout: self.scan_payout,
                auto_scan: self.auto_scan,
                bounce_wait_ms: self.bounce_wait_ms,
                bounce_miss: self.bounce_miss,
                payout: known.map(|(p, _)| p),
                open: known.is_some_and(|(_, open)| open),
                can_trade: self.can_trade(),
                min_payout: self.cfg.min_payout,
                next_stake: self.paper.next_stake(),
                can_afford: self.paper.can_afford(),
                step: self.paper.step,
                resumed_step: self.resumed_step,
                steps: self.martingale.steps,
                mult: self.martingale.mult,
                z: self.params.z,
                track_z: self.params.track_z,
                track_min: self.params.track_min,
                frequency: Frequency::of(&self.params),
                awake: self.awake,
                awake_ok: self.awake == Awake::Off || self.awake_guard.is_some(),
                auto: self.auto,
                auto_pairs: self.auto_pairs(),
                held_on: self.held_run().filter(|_| self.auto).map(|(id, _)| self.series[id as usize].name.clone()),
                auto_list: self.auto_list.clone(),
                balance: self.paper.balance,
                start_balance: self.paper.start_balance,
                sync: self.sync,
                po_demo: self.po_balance[1],
                po_real: self.po_balance[0],
            }));
        }
    }

    /// Pairs auto mode could trade now: the same kind as the selected one,
    /// streaming, open and paying enough.
    fn auto_pairs(&self) -> usize {
        let Some(active) = self.active else { return 0 };
        let demo = is_demo(&self.series[active as usize].name);
        let now = now_ms();
        (0..self.series.len() as AssetId)
            .filter(|&i| {
                let s = &self.series[i as usize];
                is_demo(&s.name) == demo && now - s.seen_ms < STREAMING_MS && self.tradeable(i) && self.auto_allows(i)
            })
            .count()
    }

    fn phase(&self, phase: Phase) {
        if let Some(ui) = &self.ui {
            ui.send(Event::Phase(phase));
        }
    }

    fn push_assets(&self) {
        if let Some(ui) = &self.ui {
            let assets = self
                .series
                .iter()
                .map(|s| AssetInfo {
                    name: s.name.clone(),
                    ticks: s.ticks.len(),
                    first_ts: s.ticks.front().map_or(0, |t| t.ts_ms),
                    last_ts: s.ticks.back().map_or(0, |t| t.ts_ms),
                    last_price: s.ticks.back().map_or(0.0, |t| t.price),
                    seen_ms: s.seen_ms,
                })
                .collect();
            ui.send(Event::Assets(assets));
        }
    }

    fn flush_logs(&mut self) -> io::Result<()> {
        for s in &mut self.series {
            if let Some(log) = &mut s.log {
                log.flush()?;
            }
        }
        if let Some(r) = &mut self.record {
            r.flush()?;
        }
        Ok(())
    }

    fn new_paper(&self) -> Paper {
        let balance = self.synced_balance().unwrap_or(self.balance);
        let mut paper = Paper::new(balance, self.stake, self.payout_or_default(), self.martingale);
        paper.stake_pct = self.stake_pct;
        paper.chain_risk = self.paper.chain_risk;
        paper
    }

    /// The Pocket Option balance to follow: real money's when trades go there,
    /// otherwise the demo account's.
    fn synced_balance(&self) -> Option<f64> {
        let demo = self.mode != TradeMode::Real;
        self.po_balance[demo as usize].filter(|_| self.sync)
    }

    /// Copies the Pocket Option balance into the account when syncing.
    /// `restart` makes it the new starting point for P&L.
    fn apply_sync(&mut self, restart: bool) {
        if let Some(balance) = self.synced_balance() {
            self.paper.set_balance(balance, restart);
        }
    }

    /// Starts the account's P&L over, at the Pocket Option balance when
    /// synced. The real-money loss limit keeps counting, so this can't be used
    /// to get round it.
    fn reset_pnl(&mut self) {
        let balance = self.synced_balance().unwrap_or(self.balance);
        self.paper.reset(balance);
        self.run_on = None;
        self.pending_run = None;
        self.resumed_step = None;
        if let Some(ui) = &self.ui {
            ui.send(Event::AccountReset { balance });
        }
    }

    /// Keeps what the engine has learned, starts a fresh account and stats.
    fn reset_account(&mut self) {
        self.candidates.clear();
        self.candidates_until = None;
        self.bounce = None;
        self.paper = self.new_paper();
        self.close_lat = Histogram::default();
        self.tick_lat = Histogram::default();
        self.signals = 0;
        self.open_pick = None;
        self.trade_on = None;
        self.run_on = None;
        self.open_mirror = TradeMode::Off;
    }

    /// Tick → candle → rules → decision, with no allocation, locking or I/O
    /// before the decision is made.
    #[inline]
    fn on_tick(&mut self, tick: Tick) -> io::Result<()> {
        let t0 = Instant::now();

        if let Some((closed, sig)) = self.learner.push(tick) {
            let period_ms = self.learner.agg.period_ms();
            // Live in auto mode, `background_close` runs the trades on every pair, this one included.
            let auto = self.live && self.auto;
            let mine = self.active.is_some_and(|id| self.trade_on == Some((id, period_ms)));
            if !auto && mine && self.mirrored.is_some() {
                self.result_overdue();
            }
            let settled = if !auto && mine { self.settle(&closed) } else { None };
            let settled_rule = settled.and_then(|_| self.open_pick.take());
            let new_slot = self.learner.agg.slot(tick.ts_ms);
            // Payout gating and pausing only apply live; history replays show what the rules would do.
            let allowed = !self.live || (self.can_trade() && !self.paused);
            let late = self.live && late_entry(tick.ts_ms, period_ms);
            let waiting = !auto && self.live && sig.side.is_some() && self.awaiting_result();
            // With a bounce entry on, the trade waits for a tick against it instead of opening here.
            let bouncing = self.live && self.bounce_wait_ms != 0 && !auto && allowed && !late && !waiting && self.paper.open.is_none() && self.bounce.is_none();
            if let (true, Some(side), Some(id)) = (bouncing, sig.side, self.active) {
                self.enter(id, period_ms, side, sig.best, tick);
            }
            if !bouncing && !auto && allowed && !late && !waiting && sig.side.is_some() && self.paper.open.is_none() {
                let payout = self.payout_or_default();
                self.end_run_if_underpaid(payout);
            }
            let opened = !bouncing && !auto && allowed && !late && !waiting && sig.side.is_some_and(|side| self.paper.open(side, tick.price, new_slot));
            if let (true, true, false, Some(side), Some(id)) = (waiting, allowed, late, sig.side, self.active) {
                self.deferred = Some(Deferred { id, period_ms, side, best: sig.best, slot: new_slot, rank: 0.0 });
            }
            if opened {
                self.trade_on = self.active.map(|id| (id, period_ms));
            }
            let dt = t0.elapsed();
            self.close_lat.record(dt);
            self.tick_lat.record(dt);
            self.last_close_ns = dt.as_nanos() as u64;
            self.learning = sig.learning.is_some();
            self.signals += sig.side.is_some() as u32;

            if !self.live {
                if self.ui.is_some() {
                    self.replay_candles.push(closed);
                }
                return Ok(());
            }
            if opened {
                self.open_pick = sig.best;
                if let (Some(trade), Some(id)) = (self.paper.open, self.active) {
                    self.place_order(id, trade, period_ms, tick.ts_ms);
                }
            }
            if self.ui.is_some() {
                if let (Some(s), Some(id)) = (settled, self.active) {
                    self.ui.as_ref().unwrap().send(Event::Settled {
                        s,
                        rule: settled_rule,
                        balance: self.paper.balance,
                        asset: self.series[id as usize].name.clone(),
                        period_ms,
                    });
                }
                if settled.is_some() || opened {
                    self.push_status();
                }
                let ui = self.ui.as_ref().unwrap();
                ui.send(Event::Closed {
                    candle: closed,
                    sig,
                    entry: opened.then_some((tick.price, new_slot)),
                    ns: dt.as_nanos() as u64,
                    records: *self.learner.engine.records(),
                    // In auto mode this pair's trades are decided in `background_close`, which logs it.
                    log: !auto,
                    buckets: *self.learner.engine.buckets(),
                });
            }
            if !self.quiet {
                if let Some(s) = settled {
                    self.p.settlement(&mut self.out, &s, &self.paper)?;
                }
                let skipped = if auto {
                    "auto mode trades from all pairs"
                } else if allowed && late {
                    "the candle closed late, too late to enter"
                } else if allowed && waiting {
                    "waiting for Pocket Option's result of the last trade"
                } else if !allowed && self.paused {
                    "paused"
                } else if allowed {
                    "insufficient balance"
                } else {
                    "payout below minimum or pair closed"
                };
                self.p.candle(&mut self.out, &closed, &sig, opened.then_some(tick.price), skipped, dt.as_nanos() as u64)?;
                self.out.flush()?;
            }
            return Ok(());
        }

        let show = self.live && (!self.quiet || self.ui.is_some());
        if self.cfg.heads_up && !self.learning && show && self.learner.agg.is_late(tick.ts_ms) {
            if let Some(forming) = self.learner.agg.current().copied() {
                if forming.slot != self.previewed_slot {
                    self.previewed_slot = forming.slot;
                    let sig = self.learner.engine.peek(&forming);
                    if sig.side.is_some() {
                        if let Some(ui) = &self.ui {
                            ui.send(Event::Preview { slot: forming.slot, sig });
                        }
                        if !self.quiet {
                            self.p.preview(&mut self.out, &forming, &sig)?;
                            self.out.flush()?;
                        }
                    }
                }
            }
        }
        self.tick_lat.record(t0.elapsed());
        if self.live {
            if let (Some(ui), Some(forming)) = (&self.ui, self.learner.agg.current()) {
                if self.last_forming_push.is_none_or(|t| t0.duration_since(t).as_millis() >= 100) {
                    self.last_forming_push = Some(t0);
                    ui.send(Event::Forming {
                        candle: *forming,
                        ts_ms: tick.ts_ms,
                    });
                }
            }
        }
        Ok(())
    }

    pub fn summary(&mut self, title: &str) -> io::Result<()> {
        self.p.summary(&mut self.out, title, &self.paper, self.signals, &self.close_lat, &self.tick_lat)?;
        self.p.leaderboard(&mut self.out, &self.learner.engine)
    }
}

/// The real and demo balances saved by an earlier session, one per line.
fn load_balances(path: &std::path::Path) -> [Option<f64>; 2] {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut lines = text.lines().map(|l| l.trim().parse::<f64>().ok().filter(|b| b.is_finite() && *b >= 0.0));
    [lines.next().flatten(), lines.next().flatten()]
}

/// Asset names become file names; anything unusual is replaced.
pub fn log_file_name(asset: &str) -> String {
    let safe: String = asset
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .collect();
    format!("{safe}.csv")
}

pub fn tf_label(period_ms: i64) -> String {
    let s = period_ms / 1000;
    if s % 3600 == 0 {
        format!("{}h", s / 3600)
    } else if s % 60 == 0 {
        format!("{}m", s / 60)
    } else {
        format!("{s}s")
    }
}

struct Printer {
    cfg: &'static Config,
    period_ms: i64,
}

impl Printer {
    fn paint(&self, code: &str, text: &str) -> String {
        if self.cfg.color { format!("\x1b[{code}m{text}\x1b[0m") } else { text.to_owned() }
    }

    fn time(&self, slot: i64) -> String {
        let secs = (slot * self.period_ms).div_euclid(1000).rem_euclid(86_400);
        if self.period_ms < 60_000 {
            format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
        } else {
            format!("{:02}:{:02}", secs / 3600, secs / 60 % 60)
        }
    }

    fn side_label(&self, side: Side) -> String {
        match side {
            Side::Call => self.paint("1;32", "CALL ▲"),
            Side::Put => self.paint("1;31", "PUT  ▼"),
        }
    }

    fn header(&self, out: &mut impl Write) -> io::Result<()> {
        writeln!(
            out,
            "{}",
            self.paint(
                "2",
                &format!(
                    "PAPER TRADING ONLY — signals are a statistical guess, not advice. {} candles, times are UTC.",
                    tf_label(self.period_ms)
                )
            )
        )
    }

    fn rule(&self, sig: &Signal) -> String {
        sig.best.map_or(String::new(), |b| {
            let (verb, base) = expert_name(b.expert);
            format!("{verb} {base} {:.1}% (≥{:.1}%, n {:.0})", b.rate * 100.0, b.lower * 100.0, b.n)
        })
    }

    fn candle(&self, out: &mut impl Write, c: &Candle, sig: &Signal, entry: Option<f64>, skipped: &str, ns: u64) -> io::Result<()> {
        let d = self.cfg.digits;
        write!(out, "{}  O {:.d$} H {:.d$} L {:.d$} C {:.d$}  ", self.time(c.slot), c.open, c.high, c.low, c.close)?;
        if let Some(n) = sig.learning {
            return writeln!(
                out,
                "learning the feed ({:.0}/{:.0} votes)  {}",
                n,
                self.cfg.params.min_samples,
                Ns(ns)
            );
        }
        write!(out, "rsi {:5.1}  z {:+5.2}  → ", sig.rsi, sig.z)?;
        match (sig.side, entry) {
            (Some(side), Some(entry)) => write!(
                out,
                "{}  {}  entry {entry:.d$} exp {}",
                self.side_label(side),
                self.rule(sig),
                self.time(c.slot + 2),
            )?,
            (Some(side), None) => write!(out, "{} (skipped: {skipped})", self.side_label(side))?,
            (None, _) => {
                let why = match sig.hold {
                    Some(Hold::Conflict) => "rules disagree".to_owned(),
                    Some(Hold::Proving) => format!("proving its picks ({:.0} so far)", sig.track.n),
                    Some(Hold::Unproven) => format!(
                        "its picks win {:.1}% (≥{:.1}%), not enough",
                        sig.track.rate * 100.0,
                        sig.track.lower * 100.0
                    ),
                    _ => "no edge".to_owned(),
                };
                write!(out, "{}", self.paint("2", &format!("hold ({why})   best: {}", self.rule(sig))))?
            }
        }
        writeln!(out, "  {}", Ns(ns))
    }

    fn preview(&self, out: &mut impl Write, forming: &Candle, sig: &Signal) -> io::Result<()> {
        let side = sig.side.map_or(String::new(), |s| self.side_label(s));
        writeln!(
            out,
            "{}  {} {side} likely at {} if price holds near {:.d$}  [{}]",
            self.time(forming.slot),
            self.paint("33", "heads-up:"),
            self.time(forming.slot + 1),
            forming.close,
            self.rule(sig),
            d = self.cfg.digits,
        )
    }

    fn settlement(&self, out: &mut impl Write, s: &Settlement, paper: &Paper) -> io::Result<()> {
        let d = self.cfg.digits;
        let result = match s.outcome {
            Outcome::Win => self.paint("32", &format!("WIN  {:+.2}", s.pnl)),
            Outcome::Loss => self.paint("31", &format!("LOSS {:+.2}", s.pnl)),
            Outcome::Tie => self.paint("33", "TIE  +0.00"),
        };
        let side = if s.trade.side == Side::Call { "CALL" } else { "PUT " };
        writeln!(
            out,
            "       └ {side} {:.d$} → {:.d$}  stake {:.2}  {result}   balance {:.2}   {}W/{}L/{}T {:.1}%",
            s.trade.entry,
            s.exit,
            s.trade.stake,
            paper.balance,
            paper.wins,
            paper.losses,
            paper.ties,
            paper.win_rate() * 100.0,
        )
    }

    fn summary(
        &self,
        out: &mut impl Write,
        title: &str,
        paper: &Paper,
        signals: u32,
        close: &Histogram,
        tick: &Histogram,
    ) -> io::Result<()> {
        let pnl = paper.balance - paper.start_balance;
        let candles = close.count().max(1);
        writeln!(out, "\n── {title} {}", "─".repeat(48usize.saturating_sub(title.chars().count())))?;
        writeln!(
            out,
            "trades    {} on {} candles ({:.0}% of candles)   {}W / {}L / {}T{}",
            paper.wins + paper.losses + paper.ties,
            close.count(),
            signals as f64 * 100.0 / candles as f64,
            paper.wins,
            paper.losses,
            paper.ties,
            if paper.open.is_some() { "   (1 still open)" } else { "" },
        )?;
        writeln!(
            out,
            "win rate  {:.1}%   breakeven at {:.0}% payout: {:.1}%",
            paper.win_rate() * 100.0,
            paper.payout * 100.0,
            paper.breakeven() * 100.0,
        )?;
        writeln!(
            out,
            "balance   {:.2}   P&L {pnl:+.2}   max drawdown {:.2}",
            paper.balance, paper.max_drawdown
        )?;
        if paper.staked > 0.0 {
            let sizing = if paper.martingale.steps > 0 {
                format!("×{} after a loss, up to {} times", paper.martingale.mult, paper.martingale.steps)
            } else {
                "fixed".to_owned()
            };
            let base = if paper.stake_pct > 0.0 {
                format!("{}% of balance", paper.stake_pct)
            } else {
                format!("{:.2}", paper.base_stake)
            };
            writeln!(
                out,
                "stakes    base {base}, {sizing}   largest {:.2}   total staked {:.2}   return {:+.1}% of staked",
                paper.max_stake,
                paper.staked,
                pnl / paper.staked * 100.0,
            )?;
        }
        if close.count() > 0 {
            writeln!(
                out,
                "latency   candle close → decision: p50 ≤{}  p99 ≤{}  max {}",
                Ns(close.quantile_ns(0.5)),
                Ns(close.quantile_ns(0.99)),
                Ns(close.max_ns()),
            )?;
            writeln!(
                out,
                "          any tick:                p50 ≤{}  p99 ≤{}  max {}   ({} ticks)",
                Ns(tick.quantile_ns(0.5)),
                Ns(tick.quantile_ns(0.99)),
                Ns(tick.max_ns()),
                tick.count(),
            )?;
        }
        if paper.decided() < 100 {
            writeln!(out, "{}", self.paint("2", "note: under 100 trades, the win rate is mostly noise"))?;
        }
        Ok(())
    }

    fn leaderboard(&self, out: &mut impl Write, engine: &Engine) -> io::Result<()> {
        let mut rows: Vec<(usize, u32, u32)> = engine
            .records()
            .iter()
            .enumerate()
            .filter(|(_, r)| r.total >= 30)
            .map(|(i, r)| (i, r.wins, r.total))
            .collect();
        if rows.is_empty() {
            return Ok(());
        }
        rows.sort_by(|a, b| (b.1 as f64 / b.2 as f64).total_cmp(&(a.1 as f64 / a.2 as f64)));
        writeln!(out, "best rules on this feed (all votes, traded or not; best of {EXPERTS} looks good partly by luck):")?;
        for &(i, wins, total) in rows.iter().take(5) {
            let (verb, base) = expert_name(i);
            writeln!(
                out,
                "  {:<22} {:5.1}%  {total} votes",
                format!("{verb} {base}"),
                wins as f64 * 100.0 / total as f64
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_round_trips_through_its_file() {
        let dir = std::env::temp_dir().join(format!("da-run-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("run.txt");
        let held = RunState { step: 3, base: 12.5, on: Some(("EURUSD_otc".into(), 60_000)), day: 20_760, day_pnl: -312.5, day_chains_lost: 2 };
        held.save(&path).unwrap();
        assert_eq!(RunState::load(&path), Some(held));
        let free = RunState { step: 1, base: 100.0, on: None, day: 0, day_pnl: 0.0, day_chains_lost: 0 };
        free.save(&path).unwrap();
        assert_eq!(RunState::load(&path), Some(free.clone()));
        // A file from before the day counters still loads.
        fs::write(&path, "1\t100\t\t\n").unwrap();
        assert_eq!(RunState::load(&path), Some(free));
        fs::write(&path, "x\ty\n").unwrap();
        assert_eq!(RunState::load(&path), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_scan_score_prices_the_weaker_win_rate_at_the_payout() {
        let pick = |lower: f64| Pick { expert: 0, side: Side::Call, rate: lower + 0.05, lower, n: 100.0 };
        let track = |lower: f64, total: u32| Track { rate: lower + 0.05, lower, n: total as f64, wins: 0, total };
        // 60% at 92%: 0.6 × 1.92 − 1.
        assert!((scan_score(&pick(0.60), &track(0.70, 80), 0.92) - 0.152).abs() < 1e-9);
        // The track record counts when it is the weaker of the two, and not before it has picks.
        assert!((scan_score(&pick(0.70), &track(0.60, 80), 0.92) - 0.152).abs() < 1e-9);
        assert!((scan_score(&pick(0.60), &track(0.0, 0), 0.92) - 0.152).abs() < 1e-9);
        // A steadier pair at a lower payout outranks a shakier one at a higher payout.
        assert!(scan_score(&pick(0.62), &track(0.62, 80), 0.90) > scan_score(&pick(0.58), &track(0.58, 80), 0.95));
    }

    #[test]
    fn late_entries_are_skipped() {
        // One-minute candles: up to 5 s in. 15-second ones: 1.5 s. Short candles: 1 s.
        assert!(!late_entry(120_000 + 5_000, 60_000));
        assert!(late_entry(120_000 + 5_001, 60_000));
        assert!(late_entry(120_000 + 50_000, 60_000));
        assert!(!late_entry(30_000 + 1_500, 15_000));
        assert!(late_entry(30_000 + 1_600, 15_000));
        assert!(!late_entry(5_000 + 1_000, 5_000));
        assert!(late_entry(5_000 + 1_001, 5_000));
    }
}
