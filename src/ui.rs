//! Local web UI and bridge endpoint. A hub thread owns all UI state and streams
//! it to browsers over server-sent events, so the trading loop's only cost is a
//! channel send made after each decision.

use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use crate::candle::Candle;
use crate::feed::{AssetCache, Input, OrderResult, Registry, SettingsChange, Tick, TradeMode, now_ms, parse_line};
use crate::latency::Histogram;
use crate::paper::{ChainPair, Outcome, Settlement, Trade};
use crate::power::Awake;
use crate::strategy::{BUCKETS, Buckets, EXPERTS, Frequency, Hold, Pick, Record, RuleScore, Side, Signal, Track, claimed_bucket_edge, expert_name, track_bucket_edge};

const INDEX: &str = include_str!("../ui/index.html");
const MAX_CANDLES: usize = 3000;
const MAX_JOURNAL: usize = 50_000;
/// A batch with more events than this is sent as one snapshot instead.
const SNAPSHOT_AFTER: usize = 200;
const MAX_BODY: usize = 32 << 20;
/// An order not picked up by the bridge within this long is dropped, never placed late.
const ORDER_TTL_MS: i64 = 3_000;
const MAX_ORDERS: usize = 500;
/// The UI must send this exact text to switch real-money trading on.
pub const REAL_MONEY_CONFIRMATION: &str = "I accept the risk of losing real money";

pub struct UiConfig {
    pub addr: String,
    pub journal: Option<String>,
    pub extension_dir: Option<String>,
    pub firefox_dir: Option<String>,
    pub firefox_xpi: Option<String>,
    pub stake: f64,
    pub payout: f64,
    pub balance: f64,
    pub z: f64,
    pub min_samples: f64,
    pub track_min: f64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    /// Learning from buffered ticks after an asset or timeframe switch.
    History,
    Live,
    Ended,
}

#[derive(Clone, Debug)]
pub struct AssetInfo {
    pub name: String,
    pub ticks: usize,
    pub first_ts: i64,
    pub last_ts: i64,
    pub last_price: f64,
    /// When its last tick arrived, by this computer's clock; 0 if none this session.
    pub seen_ms: i64,
}

/// How far one asset has trained on one timeframe.
#[derive(Clone, Debug)]
pub struct TrainingRow {
    pub asset: String,
    pub period_ms: i64,
    pub candles: u64,
    pub best: Option<RuleScore>,
    /// The engine's own picks on this pair and timeframe.
    pub track: Track,
    /// Whether that track record beats its bar, so the pair would be traded.
    pub proven: bool,
    /// What a rule's lower bound and the track record's lower bound must beat here.
    pub need: f64,
    pub track_need: f64,
    /// Candles that closed where they opened (refunded, not scored): common on real-market pairs.
    pub ties: u32,
}

/// One streaming pair the scanner covers, with what the engine says about its next candle.
#[derive(Clone, Debug)]
pub struct ScanRow {
    pub asset: String,
    pub payout: f64,
    /// The side it would trade the next candle on; `None` while it holds.
    pub side: Option<Side>,
    /// The rule voting on the next candle, traded or not.
    pub pick: Option<Pick>,
    pub hold: Option<Hold>,
    /// The engine's own picks on this pair and timeframe.
    pub track: Track,
    pub proven: bool,
    /// `session::scan_score` of the pick.
    pub score: Option<f64>,
    /// Start of the candle the pick is for, on the feed's clock; `None` until this pair's next candle closes.
    pub for_ms: Option<i64>,
    pub candles: u64,
}

pub enum Event {
    Phase(Phase),
    Active {
        asset: String,
        period_ms: i64,
    },
    Assets(Vec<AssetInfo>),
    Replayed {
        total_candles: usize,
        candles: Vec<Candle>,
        records: [Record; EXPERTS],
        wins: u32,
        losses: u32,
        ties: u32,
        pnl: f64,
    },
    Forming {
        candle: Candle,
        ts_ms: i64,
    },
    Closed {
        candle: Candle,
        sig: Signal,
        /// Entry price and the slot of the candle the trade runs over.
        entry: Option<(f64, i64)>,
        ns: u64,
        records: [Record; EXPERTS],
        /// Whether to write its decision-log row here (auto mode logs it with the trade decision instead).
        log: bool,
        buckets: Buckets,
    },
    Preview {
        slot: i64,
        sig: Signal,
    },
    /// A candle closed on a pair or timeframe other than the one on screen,
    /// for the decision log only. `entry` is set when auto mode traded it.
    BackgroundClosed {
        asset: String,
        period_ms: i64,
        candle: Candle,
        sig: Signal,
        entry: Option<f64>,
        ns: u64,
        buckets: Buckets,
    },
    Settled {
        s: Settlement,
        rule: Option<Pick>,
        balance: f64,
        asset: String,
        period_ms: i64,
    },
    /// A paper trade opened by auto mode, on any pair; `None` when an open
    /// trade was dropped because its pair stopped sending prices.
    Opened(Option<(String, i64, Trade, Option<Pick>)>),
    Training {
        rows: Vec<TrainingRow>,
        saved_at: Option<i64>,
        file: Option<String>,
        /// The calibration in use, or why there is none.
        calibration: String,
    },
    Status(Status),
    /// The streaming pairs paying `min_payout` or more, ranked for the next candle on `period_ms`.
    Scan {
        period_ms: i64,
        min_payout: f64,
        rows: Vec<ScanRow>,
    },
    /// The paper account started over at this balance.
    AccountReset { balance: f64 },
    OrderSent(OrderSent),
}

/// An order handed to the bridge for the Pocket Option demo account.
#[derive(Clone, Debug)]
pub struct OrderSent {
    pub account: TradeMode,
    pub request_id: String,
    pub asset: String,
    pub call: bool,
    pub amount: f64,
    pub expiry_secs: i64,
    /// The payout the paper trade was priced at, to compare with what Pocket Option pays.
    pub payout: f64,
    pub time_ms: i64,
    /// How long after the candle close it entered, and whether on a tick against it (bounce entry).
    pub wait_ms: i64,
    pub bounced: bool,
}

/// Orders waiting for the bridge, which long-polls `/bridge/orders`.
#[derive(Default)]
pub struct OrderQueue {
    q: Mutex<VecDeque<(i64, String)>>,
    cv: Condvar,
}

impl OrderQueue {
    fn push(&self, line: String) {
        self.q.lock().unwrap().push_back((now_ms(), line));
        self.cv.notify_all();
    }

    /// Waits up to `timeout` for orders. Returns the fresh ones, and the
    /// request ids of any that went stale and were dropped.
    fn take(&self, timeout: Duration) -> (Vec<String>, Vec<String>) {
        let q = self.q.lock().unwrap();
        let (mut q, _) = self.cv.wait_timeout_while(q, timeout, |q| q.is_empty()).unwrap();
        let fresh = now_ms() - ORDER_TTL_MS;
        let (ok, stale): (Vec<_>, Vec<_>) = q.drain(..).partition(|(t, _)| *t >= fresh);
        let id = |line: String| line.split(',').nth(1).unwrap_or_default().to_owned();
        (ok.into_iter().map(|(_, line)| line).collect(), stale.into_iter().map(|(_, line)| id(line)).collect())
    }
}

/// Trading conditions for the active pair: payout gate and stake sizing.
#[derive(Clone, Debug)]
pub struct Status {
    pub mode: TradeMode,
    pub paused: bool,
    pub loss_limit: f64,
    pub real_pnl: f64,
    pub stop_reason: Option<String>,
    pub stake: f64,
    /// 0 when stakes are a fixed amount.
    pub stake_pct: f64,
    /// What the next run of trades starts at.
    pub base_amount: f64,
    /// % of the balance a full run of losses may cost; 0 when stakes aren't sized that way.
    pub chain_risk: f64,
    /// What a full run of losses costs, as a multiple of the base amount.
    pub chain_mult: f64,
    pub chain_min_payout: f64,
    pub chain_pair: ChainPair,
    /// Whether the next trade continues a run of losses at a multiplied stake.
    pub in_run: bool,
    pub daily_loss_limit: f64,
    pub chain_loss_limit: u32,
    pub day_pnl: f64,
    pub day_chains_lost: u32,
    /// Paused by a daily cap.
    pub daily_stop: bool,
    /// In auto mode, which of the pairs signalling in the same candle gets the trade.
    pub auto_pick: crate::session::AutoPick,
    /// Payout a pair must pay to be scanned, and whether auto mode trades the scanned pairs.
    pub scan_payout: f64,
    pub auto_scan: bool,
    /// Bounce entry: 0 off, -1 the entry window, else ms.
    pub bounce_wait_ms: i64,
    pub bounce_miss: crate::session::BounceMiss,
    pub payout: Option<f64>,
    pub open: bool,
    pub can_trade: bool,
    pub min_payout: f64,
    pub next_stake: f64,
    /// Whether the paper balance covers the next stake.
    pub can_afford: bool,
    pub step: u32,
    /// The step a run of losses was resumed at from the last session, until it moves on.
    pub resumed_step: Option<u32>,
    pub steps: u32,
    pub mult: f64,
    pub z: f64,
    pub track_z: f64,
    pub track_min: f64,
    /// The trade frequency level the settings match, if any.
    pub frequency: Option<Frequency>,
    pub awake: Awake,
    /// Whether the system agreed to stay awake.
    pub awake_ok: bool,
    pub auto: bool,
    /// Pairs auto mode can trade right now: streaming, open and paying enough.
    pub auto_pairs: usize,
    /// In auto mode, the pair a run of losses is being continued on.
    pub held_on: Option<String>,
    /// Pairs auto mode may trade; empty means every pair.
    pub auto_list: Vec<String>,
    pub balance: f64,
    pub start_balance: f64,
    /// Whether the balance follows the Pocket Option account.
    pub sync: bool,
    /// Latest balances the bridge saw on Pocket Option.
    pub po_demo: Option<f64>,
    pub po_real: Option<f64>,
}

/// A real order on the Pocket Option demo account, from sending to settling.
struct PoOrder {
    account: TradeMode,
    request_id: String,
    time_ms: i64,
    asset: String,
    call: bool,
    amount: f64,
    expiry_secs: i64,
    payout: f64,
    wait_ms: i64,
    bounced: bool,
    status: &'static str,
    deal_id: String,
    open_price: Option<f64>,
    close_price: Option<f64>,
    profit: Option<f64>,
    error: String,
}

impl PoOrder {
    fn json(&self) -> String {
        let opt = |x: Option<f64>| x.map_or("null".into(), num);
        format!(
            r#"{{"account":"{}","requestId":"{}","time":{},"asset":"{}","side":"{}","amount":{},"expiry":{},"payout":{},"entryWait":{},"bounced":{},"status":"{}","dealId":"{}","openPrice":{},"closePrice":{},"profit":{},"error":"{}"}}"#,
            self.account.name(),
            escape(&self.request_id),
            self.time_ms,
            escape(&self.asset),
            if self.call { "CALL" } else { "PUT" },
            num(self.amount),
            self.expiry_secs,
            num(self.payout),
            self.wait_ms,
            self.bounced,
            self.status,
            escape(&self.deal_id),
            opt(self.open_price),
            opt(self.close_price),
            opt(self.profit),
            escape(&self.error),
        )
    }
}

/// Every live candle's inputs and decision, settlements, order results and
/// setting changes, one JSON object per line in a file per UTC day. Meant for
/// reviewing and refining the strategy later.
struct DecisionLog {
    dir: std::path::PathBuf,
    /// File name prefix: `decisions` or `payouts`.
    prefix: &'static str,
    day: i64,
    file: Option<io::BufWriter<File>>,
}

impl DecisionLog {
    fn write(&mut self, ts_ms: i64, line: &str) {
        let day = ts_ms.div_euclid(86_400_000);
        if self.file.is_none() || day != self.day {
            self.day = day;
            let _ = std::fs::create_dir_all(&self.dir);
            let path = self.dir.join(format!("{}-{}.jsonl", self.prefix, ymd(day)));
            self.file = OpenOptions::new().create(true).append(true).open(path).ok().map(io::BufWriter::new);
        }
        if let Some(f) = &mut self.file {
            let _ = writeln!(f, "{line}").and_then(|_| f.flush());
        }
    }
}

/// Days since 1970-01-01 as `YYYY-MM-DD` (proleptic Gregorian).
fn ymd(days: i64) -> String {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + (m <= 2) as i64;
    format!("{y:04}-{m:02}-{d:02}")
}

fn logs_dir(journal: &Option<String>) -> Option<std::path::PathBuf> {
    journal.as_ref().map(|j| std::path::Path::new(j).with_file_name("logs"))
}

/// One row of the broker's asset table.
struct MarketRow {
    asset: String,
    name: String,
    kind: String,
    payout: f64,
    open: bool,
}

enum Msg {
    Event(Box<Event>),
    Client(TcpStream),
    Bridge(usize),
    Market(Vec<MarketRow>),
    /// Order results reported by the bridge: `opened|failed|closed,...` rows.
    OrderResults(Vec<Vec<String>>),
    /// What the extension sees, one JSON report per page or background script.
    Diag(Vec<String>),
}

#[derive(Clone)]
pub struct Ui {
    tx: Sender<Msg>,
    orders: Arc<OrderQueue>,
}

struct Shared {
    addr: String,
    registry: Arc<Registry>,
    input: SyncSender<Input>,
    hub: Sender<Msg>,
    orders: Arc<OrderQueue>,
    extension_dir: Option<String>,
    firefox_dir: Option<String>,
    logs_dir: Option<std::path::PathBuf>,
}

impl Ui {
    pub fn start(cfg: UiConfig, registry: Arc<Registry>, input: SyncSender<Input>) -> io::Result<Self> {
        let listener = TcpListener::bind(&cfg.addr)?;
        let (tx, rx) = mpsc::channel();
        let orders = Arc::new(OrderQueue::default());
        let shared = Arc::new(Shared {
            addr: cfg.addr.clone(),
            registry,
            input,
            hub: tx.clone(),
            orders: orders.clone(),
            extension_dir: cfg.extension_dir.clone(),
            firefox_dir: cfg.firefox_dir.clone(),
            logs_dir: logs_dir(&cfg.journal),
        });
        let hub = Hub::new(cfg)?;
        thread::Builder::new().name("ui-hub".into()).spawn(move || hub.run(rx))?;
        thread::Builder::new()
            .name("ui-http".into())
            .spawn(move || serve(listener, shared))?;
        Ok(Self { tx, orders })
    }

    #[inline]
    pub fn send(&self, e: Event) {
        let _ = self.tx.send(Msg::Event(Box::new(e)));
    }

    /// Hands an order to the bridge and shows it in the UI.
    pub fn place_order(&self, o: OrderSent) {
        self.orders.push(format!(
            "order,{},{},{},{},{},{}",
            o.request_id,
            o.asset,
            if o.call { "call" } else { "put" },
            o.amount,
            o.expiry_secs,
            o.account.name()
        ));
        self.send(Event::OrderSent(o));
    }
}

/// The engine's view of a bridge row: `failed,requestId,error…` or
/// `closed,requestId,dealId,profit,closePrice`. Other rows don't change what it does.
fn order_result(row: &[String]) -> Option<Input> {
    let request_id = row.get(1).filter(|id| !id.is_empty())?.clone();
    let result = match row.first()?.as_str() {
        "failed" => OrderResult::Failed { too_big: row[2.min(row.len())..].iter().any(|e| e.contains("IncorrectMaxAmount")) },
        "closed" => OrderResult::Closed {
            profit: row.get(3)?.parse::<f64>().ok().filter(|p| p.is_finite())?,
            close_price: row.get(4).and_then(|p| p.parse::<f64>().ok()).filter(|p| p.is_finite() && *p > 0.0),
        },
        _ => return None,
    };
    Some(Input::OrderResult { request_id, result })
}

fn serve(listener: TcpListener, shared: Arc<Shared>) {
    for stream in listener.incoming().flatten() {
        let shared = shared.clone();
        thread::spawn(move || {
            let _ = handle(stream, &shared);
        });
    }
}

struct Request {
    method: String,
    path: String,
    origin: Option<String>,
    body: Vec<u8>,
}

fn read_request(stream: &TcpStream) -> io::Result<Request> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let path = parts.next().unwrap_or("/").split('?').next().unwrap_or("/").to_owned();
    let mut len = 0usize;
    let mut origin = None;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? <= 2 {
            break;
        }
        if let Some((k, v)) = header.split_once(':') {
            let v = v.trim();
            match k.trim().to_ascii_lowercase().as_str() {
                "content-length" => len = v.parse().unwrap_or(0),
                "origin" => origin = Some(v.to_owned()),
                _ => {}
            }
        }
    }
    if len > MAX_BODY {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "body too large"));
    }
    let mut body = vec![0; len];
    reader.read_exact(&mut body)?;
    Ok(Request {
        method,
        path,
        origin,
        body,
    })
}

fn respond(stream: &mut TcpStream, status: &str, kind: &str, body: &str) -> io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn handle(mut stream: TcpStream, shared: &Shared) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_nodelay(true)?;
    let req = read_request(&stream)?;
    // Bridge requests come from the extension; UI requests from this page only.
    // Anything else (another website poking localhost) is refused.
    let from_extension = req
        .origin
        .as_deref()
        .is_none_or(|o| o.starts_with("chrome-extension://") || o.starts_with("moz-extension://"));
    let from_ui = req.origin.as_deref().is_none_or(|o| {
        let host = o.trim_start_matches("http://");
        host == shared.addr || host.replace("localhost", "127.0.0.1") == shared.addr
    });

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/" | "/index.html") => respond(&mut stream, "200 OK", "text/html; charset=utf-8", INDEX),
        ("GET", "/events") => {
            stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nConnection: keep-alive\r\n\r\n",
            )?;
            stream.set_write_timeout(Some(Duration::from_secs(2)))?;
            let _ = shared.hub.send(Msg::Client(stream));
            Ok(())
        }
        ("POST", "/ingest") if from_extension => {
            let body = String::from_utf8_lossy(&req.body);
            if body.starts_with("assets") {
                let n = ingest_assets(&body, shared);
                return respond(&mut stream, "200 OK", "text/plain", &n.to_string());
            }
            if body.starts_with("balance") {
                for line in body.lines().skip(1) {
                    let Some((demo, balance)) = line.split_once(',') else { continue };
                    if let Ok(balance) = balance.trim().parse::<f64>() {
                        if balance.is_finite() && balance >= 0.0 {
                            let _ = shared.input.send(Input::Balance { demo: demo.trim() == "1", balance });
                        }
                    }
                }
                return respond(&mut stream, "200 OK", "text/plain", "ok");
            }
            if body.starts_with("diag") {
                let reports = body.lines().skip(1).map(|l| l.chars().take(4000).collect()).collect();
                let _ = shared.hub.send(Msg::Diag(reports));
                return respond(&mut stream, "200 OK", "text/plain", "ok");
            }
            if body.starts_with("orders") {
                let rows: Vec<Vec<String>> = body
                    .lines()
                    .skip(1)
                    .map(|l| l.split(',').map(|f| f.trim().to_owned()).collect())
                    .collect();
                for row in &rows {
                    if let Some(input) = order_result(row) {
                        let _ = shared.input.send(input);
                    }
                }
                let _ = shared.hub.send(Msg::OrderResults(rows));
                return respond(&mut stream, "200 OK", "text/plain", "ok");
            }
            let n = ingest(&body, shared);
            let _ = shared.hub.send(Msg::Bridge(n));
            respond(&mut stream, "200 OK", "text/plain", &n.to_string())
        }
        ("POST", "/api/select") if from_ui => {
            let form = parse_form(&String::from_utf8_lossy(&req.body));
            let asset = form.get("asset").and_then(|a| shared.registry.find(a));
            let period_ms = form.get("tf").and_then(|t| t.parse::<i64>().ok()).map(|s| s * 1000);
            match (asset, period_ms) {
                (Some(asset), Some(period_ms)) if (1_000..=86_400_000).contains(&period_ms) => {
                    let _ = shared.input.send(Input::Select { asset, period_ms });
                    respond(&mut stream, "200 OK", "text/plain", "ok")
                }
                _ => respond(&mut stream, "400 Bad Request", "text/plain", "unknown asset or timeframe"),
            }
        }
        ("GET", "/bridge/orders") if from_extension => {
            let (orders, stale) = shared.orders.take(Duration::from_secs(20));
            if !stale.is_empty() {
                let why = "the bridge didn't pick it up within 3 seconds".to_owned();
                let rows = stale.into_iter().map(|id| vec!["failed".to_owned(), id, why.clone()]).collect::<Vec<_>>();
                for row in &rows {
                    if let Some(input) = order_result(row) {
                        let _ = shared.input.send(input);
                    }
                }
                let _ = shared.hub.send(Msg::OrderResults(rows));
            }
            if orders.is_empty() {
                stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
            } else {
                respond(&mut stream, "200 OK", "text/plain", &orders.join("\n"))
            }
        }
        ("POST", "/api/settings") if from_ui => {
            let form = parse_form(&String::from_utf8_lossy(&req.body));
            let num = |k: &str| form.get(k).and_then(|v| v.parse::<f64>().ok()).filter(|x| x.is_finite());
            let change = SettingsChange {
                martingale_steps: form.get("martingale").and_then(|v| v.parse::<u32>().ok()).filter(|n| *n <= 8),
                martingale_mult: num("mult").filter(|m| (1.0..=5.0).contains(m)),
                z: num("z").filter(|z| (0.0..=4.0).contains(z)),
                frequency: form.get("frequency").and_then(|f| Frequency::parse(f)),
                stake: num("stake").filter(|s| *s >= 1.0 && *s <= 1_000_000.0),
                stake_pct: num("stakePct").filter(|p| (0.0..=100.0).contains(p)),
                chain_risk: num("chainRisk").filter(|p| (0.0..=100.0).contains(p)),
                chain_min_payout: num("chainMinPayout").map(|p| if p > 1.0 { p / 100.0 } else { p }).filter(|p| (0.0..=1.0).contains(p)),
                chain_pair: form.get("chainPair").and_then(|v| ChainPair::parse(v)),
                daily_loss_limit: num("dailyLossLimit").filter(|l| *l >= 0.0),
                chain_loss_limit: form.get("chainLossLimit").and_then(|v| v.parse::<u32>().ok()).filter(|n| *n <= 1000),
                auto_pick: form.get("autoPick").and_then(|v| crate::session::AutoPick::parse(v)),
                bounce_wait_ms: form.get("bounceWaitMs").and_then(|v| v.parse::<i64>().ok()).filter(|n| (-1..=60_000).contains(n)),
                bounce_miss: form.get("bounceMiss").and_then(|v| crate::session::BounceMiss::parse(v)),
                mode: match form.get("mode").map(String::as_str) {
                    Some("off") => Some(TradeMode::Off),
                    Some("demo") => Some(TradeMode::Demo),
                    // Real money needs the confirmation text the UI only sends after two prompts.
                    Some("real") if form.get("confirm").is_some_and(|c| c == REAL_MONEY_CONFIRMATION) => Some(TradeMode::Real),
                    Some("real") => return respond(&mut stream, "403 Forbidden", "text/plain", "real-money trading needs confirmation"),
                    _ => None,
                },
                paused: form.get("paused").map(|v| v == "1"),
                loss_limit: num("lossLimit").filter(|l| *l > 0.0),
                awake: form.get("awake").and_then(|v| Awake::parse(v)),
                auto: form.get("auto").map(|v| v == "1"),
                balance: num("balance").filter(|b| *b >= 1.0 && *b <= 100_000_000.0),
                sync: form.get("sync").map(|v| v == "1"),
                reset_pnl: form.get("resetPnl").is_some_and(|v| v == "1"),
                auto_list: form.get("autoList").map(|v| {
                    v.split(',').map(str::trim).filter(|a| !a.is_empty()).take(500).map(str::to_owned).collect()
                }),
                scan_payout: num("scanPayout").map(|p| if p > 1.0 { p / 100.0 } else { p }).filter(|p| (0.0..=1.0).contains(p)),
                auto_scan: form.get("autoScan").map(|v| v == "1"),
            };
            let _ = shared.input.send(Input::Settings(change));
            respond(&mut stream, "200 OK", "text/plain", "ok")
        }
        ("POST", "/api/reveal-logs") if from_ui => {
            if let Some(dir) = &shared.logs_dir {
                let _ = std::fs::create_dir_all(dir);
                reveal(&dir.to_string_lossy());
            }
            respond(&mut stream, "200 OK", "text/plain", "ok")
        }
        ("POST", "/api/reveal-extension") if from_ui => {
            let firefox = parse_form(&String::from_utf8_lossy(&req.body)).get("browser").is_some_and(|b| b == "firefox");
            if let Some(dir) = if firefox { &shared.firefox_dir } else { &shared.extension_dir } {
                reveal(dir);
            }
            respond(&mut stream, "200 OK", "text/plain", "ok")
        }
        _ => respond(&mut stream, "404 Not Found", "text/plain", ""),
    }
}

/// Body: a `stream` or `history` line, then `asset,timestamp,price` lines.
/// Stream ticks go to the engine as live ticks, history as per-asset backfills.
fn ingest(body: &str, shared: &Shared) -> usize {
    let mut lines = body.lines();
    let history = lines.next().is_some_and(|l| l.trim() == "history");
    let mut cache = AssetCache::new(shared.registry.clone());
    let mut backfills: HashMap<u16, Vec<Tick>> = HashMap::new();
    let mut n = 0;
    for line in lines {
        let Some(l) = parse_line(line) else { continue };
        let Some(asset) = l.asset else { continue };
        let id = cache.id(asset);
        n += 1;
        if history {
            backfills.entry(id).or_default().push(l.tick);
        } else if shared.input.send(Input::Tick(id, l.tick)).is_err() {
            break;
        }
    }
    for (id, ticks) in backfills {
        let _ = shared.input.send(Input::Backfill { asset: id, ticks, save: true });
    }
    n
}

/// Body: `assets`, then `asset,payout%,open,kind,name` lines from the broker's
/// asset table. Payouts go to the engine; the table goes to the UI.
fn ingest_assets(body: &str, shared: &Shared) -> usize {
    let mut cache = AssetCache::new(shared.registry.clone());
    let mut rows = Vec::new();
    let mut payouts = Vec::new();
    for line in body.lines().skip(1) {
        let mut f = line.splitn(5, ',');
        let (Some(asset), Some(payout), Some(open), Some(kind)) = (f.next(), f.next(), f.next(), f.next()) else {
            continue;
        };
        let Ok(payout) = payout.trim().parse::<f64>() else { continue };
        let asset = asset.trim();
        if asset.is_empty() || !(0.0..=1000.0).contains(&payout) {
            continue;
        }
        let payout = payout / 100.0;
        let open = open.trim() == "1";
        payouts.push((cache.id(asset), payout, open));
        rows.push(MarketRow {
            asset: asset.to_owned(),
            name: f.next().unwrap_or(asset).trim().to_owned(),
            kind: kind.trim().to_owned(),
            payout,
            open,
        });
    }
    let n = rows.len();
    let _ = shared.input.send(Input::Payouts(payouts));
    let _ = shared.hub.send(Msg::Market(rows));
    let _ = shared.hub.send(Msg::Bridge(0));
    n
}

fn parse_form(body: &str) -> HashMap<String, String> {
    body.split('&')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (url_decode(k), url_decode(v)))
        .collect()
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                match std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(b) => {
                        out.push(b);
                        i += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn reveal(dir: &str) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(dir).spawn();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("explorer").arg(dir).spawn();
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
}

struct Hub {
    cfg: UiConfig,
    session: i64,
    phase: Phase,
    asset: String,
    period_ms: i64,
    assets: String,
    candles: VecDeque<Candle>,
    forming: Option<(Candle, i64)>,
    signal: String,
    open: String,
    preview: String,
    trades: Vec<String>,
    backtest: String,
    journal: VecDeque<String>,
    journal_file: Option<File>,
    rules: String,
    status: String,
    auto: bool,
    training: String,
    scan: String,
    market: String,
    po_orders: VecDeque<PoOrder>,
    po_saved: VecDeque<String>,
    po_file: Option<File>,
    log: Option<DecisionLog>,
    /// Every change in the broker's asset table, so time spent at each payout can be measured.
    payout_log: Option<DecisionLog>,
    /// The last payout and open flag logged per asset.
    last_payouts: HashMap<String, (f64, bool)>,
    /// Latest extension report per page (keyed by its URL), with when it arrived.
    diag: Vec<(String, i64, String)>,
    balance: f64,
    signals: u32,
    lat: Histogram,
    bridge_last: i64,
    bridge_ticks: u64,
    bridge_sent: i64,
    clients: Vec<TcpStream>,
}

impl Hub {
    fn new(cfg: UiConfig) -> io::Result<Self> {
        let mut journal = VecDeque::new();
        let mut journal_file = None;
        let mut po_saved = VecDeque::new();
        let mut po_file = None;
        let log = logs_dir(&cfg.journal).map(|dir| DecisionLog { dir, prefix: "decisions", day: 0, file: None });
        let payout_log = logs_dir(&cfg.journal).map(|dir| DecisionLog { dir, prefix: "payouts", day: 0, file: None });
        if let Some(path) = &cfg.journal {
            let path = std::path::Path::new(path).with_file_name("pocket-option-orders.jsonl");
            if let Ok(f) = File::open(&path) {
                for line in BufReader::new(f).lines().map_while(Result::ok) {
                    if line.starts_with('{') {
                        if po_saved.len() == MAX_ORDERS {
                            po_saved.pop_front();
                        }
                        po_saved.push_back(line);
                    }
                }
            }
            po_file = OpenOptions::new().create(true).append(true).open(path).ok();
        }
        if let Some(path) = &cfg.journal {
            if let Ok(f) = File::open(path) {
                for line in BufReader::new(f).lines().map_while(Result::ok) {
                    if line.starts_with('{') {
                        if journal.len() == MAX_JOURNAL {
                            journal.pop_front();
                        }
                        journal.push_back(line);
                    }
                }
            }
            let f = OpenOptions::new().create(true).append(true).open(path);
            journal_file = Some(f.map_err(|e| io::Error::new(e.kind(), format!("{path}: {e}")))?);
        }
        Ok(Self {
            balance: cfg.balance,
            cfg,
            session: now_ms(),
            phase: Phase::History,
            asset: String::new(),
            period_ms: 60_000,
            assets: "[]".into(),
            candles: VecDeque::with_capacity(MAX_CANDLES),
            forming: None,
            signal: "null".into(),
            open: "null".into(),
            preview: "null".into(),
            trades: Vec::new(),
            backtest: "null".into(),
            journal,
            journal_file,
            rules: "[]".into(),
            status: "null".into(),
            auto: false,
            training: "null".into(),
            market: "[]".into(),
            scan: "null".into(),
            po_orders: VecDeque::new(),
            po_saved,
            po_file,
            log,
            payout_log,
            last_payouts: HashMap::new(),
            diag: Vec::new(),
            signals: 0,
            lat: Histogram::default(),
            bridge_last: 0,
            bridge_ticks: 0,
            bridge_sent: 0,
            clients: Vec::new(),
        })
    }

    fn run(mut self, rx: Receiver<Msg>) {
        while let Ok(first) = rx.recv() {
            let mut out = Vec::new();
            let mut forming = None;
            let mut events = 0usize;
            let mut next = Some(first);
            while let Some(msg) = next.take() {
                match msg {
                    Msg::Client(stream) => self.add_client(stream),
                    Msg::Diag(reports) => {
                        for report in reports {
                            let key = report.split(r#""url":""#).nth(1).and_then(|r| r.split('"').next()).unwrap_or("").to_owned();
                            self.diag.retain(|(k, _, _)| *k != key);
                            self.diag.push((key, now_ms(), report));
                            if self.diag.len() > 20 {
                                self.diag.remove(0);
                            }
                        }
                        out.push(format!(r#"{{"type":"diag","diag":{}}}"#, self.diag_json()));
                    }
                    Msg::OrderResults(rows) => {
                        if self.apply_order_results(rows) {
                            out.push(format!(r#"{{"type":"orders","orders":{}}}"#, self.orders_json()));
                        }
                    }
                    Msg::Market(rows) => {
                        self.log_payouts(&rows);
                        self.market = market_json(rows);
                        out.push(format!(r#"{{"type":"market","market":{}}}"#, self.market));
                    }
                    Msg::Bridge(n) => {
                        self.bridge_last = now_ms();
                        self.bridge_ticks += n as u64;
                        if self.bridge_last - self.bridge_sent >= 1000 {
                            self.bridge_sent = self.bridge_last;
                            out.push(format!(r#"{{"type":"bridge","bridge":{}}}"#, self.bridge_json()));
                        }
                    }
                    Msg::Event(e) => {
                        events += 1;
                        if !matches!(*e, Event::Forming { .. } | Event::Preview { .. } | Event::Assets(_)) {
                            forming = None;
                        }
                        if let Some(json) = self.apply(*e) {
                            if json.starts_with(r#"{"type":"forming""#) {
                                forming = Some(json);
                            } else if events <= SNAPSHOT_AFTER {
                                out.push(json);
                            }
                        }
                    }
                }
                if events >= 20_000 {
                    break;
                }
                next = rx.try_recv().ok();
            }
            if events > SNAPSHOT_AFTER {
                out.clear();
                out.push(self.snapshot());
            } else if let Some(f) = forming {
                out.push(f);
            }
            self.broadcast(&out);
        }
    }

    fn add_client(&mut self, mut stream: TcpStream) {
        let snap = self.snapshot();
        if write!(stream, "data: {snap}\n\n").and_then(|_| stream.flush()).is_ok() {
            self.clients.push(stream);
        }
    }

    fn broadcast(&mut self, msgs: &[String]) {
        if msgs.is_empty() || self.clients.is_empty() {
            return;
        }
        let mut payload = String::new();
        for m in msgs {
            let _ = write!(payload, "data: {m}\n\n");
        }
        self.clients
            .retain_mut(|c| c.write_all(payload.as_bytes()).and_then(|_| c.flush()).is_ok());
    }

    fn candle_json(&self, c: &Candle) -> String {
        format!(
            "[{},{},{},{},{}]",
            c.slot * self.period_ms / 1000,
            num(c.open),
            num(c.high),
            num(c.low),
            num(c.close)
        )
    }

    fn apply(&mut self, e: Event) -> Option<String> {
        match e {
            Event::Phase(phase) => {
                self.phase = phase;
                if phase == Phase::History {
                    self.candles.clear();
                    self.forming = None;
                    self.signal = "null".into();
                    self.preview = "null".into();
                    self.backtest = "null".into();
                }
                // Auto mode's account carries on across pairs; switching the chart doesn't reset it.
                if phase != Phase::Ended && !self.auto {
                    self.trades.clear();
                    self.open = "null".into();
                    self.balance = self.cfg.balance;
                    self.signals = 0;
                    self.lat = Histogram::default();
                }
                Some(self.snapshot())
            }
            Event::AccountReset { balance } => {
                self.trades.clear();
                self.balance = balance;
                if let Some(log) = &mut self.log {
                    log.write(now_ms(), &format!(r#"{{"type":"reset","t":{},"balance":{}}}"#, now_ms(), num(balance)));
                }
                Some(self.snapshot())
            }
            Event::Active { asset, period_ms } => {
                self.asset = asset;
                self.period_ms = period_ms;
                None
            }
            Event::Assets(list) => {
                let mut s = String::from("[");
                for (i, a) in list.iter().enumerate() {
                    if i > 0 {
                        s.push(',');
                    }
                    let _ = write!(
                        s,
                        r#"{{"name":"{}","ticks":{},"first":{},"last":{},"price":{},"seen":{}}}"#,
                        escape(&a.name),
                        a.ticks,
                        a.first_ts,
                        a.last_ts,
                        num(a.last_price),
                        a.seen_ms
                    );
                }
                s.push(']');
                if s == self.assets {
                    return None;
                }
                self.assets = s;
                Some(format!(r#"{{"type":"assets","assets":{}}}"#, self.assets))
            }
            Event::Replayed {
                total_candles,
                candles,
                records,
                wins,
                losses,
                ties,
                pnl,
            } => {
                self.candles = candles.iter().copied().collect();
                self.rules = rules_json(&records);
                self.backtest = format!(
                    r#"{{"wins":{wins},"losses":{losses},"ties":{ties},"pnl":{},"candles":{}}}"#,
                    num(pnl),
                    total_candles
                );
                None
            }
            Event::Forming { candle, ts_ms } => {
                self.forming = Some((candle, ts_ms));
                Some(format!(r#"{{"type":"forming","c":{},"ts":{ts_ms}}}"#, self.candle_json(&candle)))
            }
            Event::Closed {
                candle,
                sig,
                entry,
                ns,
                records,
                log,
                buckets,
            } => {
                if self.candles.len() == MAX_CANDLES {
                    self.candles.pop_front();
                }
                self.candles.push_back(candle);
                if self.forming.is_some_and(|(f, _)| f.slot <= candle.slot) {
                    self.forming = None;
                }
                self.lat.record(Duration::from_nanos(ns));
                self.signals += sig.side.is_some() as u32;
                self.signal = signal_json_for(&sig, candle.slot, self.period_ms, Some(&buckets));
                if log {
                    let (asset, period_ms) = (self.asset.clone(), self.period_ms);
                    self.log_candle(&asset, period_ms, &candle, &sig, entry.map(|(p, _)| p), ns, Some(&buckets));
                }
                self.preview = "null".into();
                if let (Some((price, slot)), Some(side), Some(pick)) = (entry, sig.side, sig.best) {
                    self.open = format!(
                        r#"{{"asset":"{}","time":{},"side":"{}","entry":{},"rule":"{}","rate":{}}}"#,
                        escape(&self.asset),
                        slot * self.period_ms,
                        side_name(side),
                        num(price),
                        rule_name(pick.expert),
                        num(pick.rate),
                    );
                }
                self.rules = rules_json(&records);
                Some(format!(
                    r#"{{"type":"closed","c":{},"signal":{},"open":{},"rules":{},"stats":{}}}"#,
                    self.candle_json(&candle),
                    self.signal,
                    self.open,
                    self.rules,
                    self.stats_json(),
                ))
            }
            Event::OrderSent(o) => {
                if self.po_orders.len() == MAX_ORDERS {
                    self.po_orders.pop_front();
                }
                self.po_orders.push_back(PoOrder {
                    account: o.account,
                    request_id: o.request_id,
                    time_ms: o.time_ms,
                    asset: o.asset,
                    call: o.call,
                    amount: o.amount,
                    expiry_secs: o.expiry_secs,
                    payout: o.payout,
                    wait_ms: o.wait_ms,
                    bounced: o.bounced,
                    status: "sent",
                    deal_id: String::new(),
                    open_price: None,
                    close_price: None,
                    profit: None,
                    error: String::new(),
                });
                Some(format!(r#"{{"type":"orders","orders":{}}}"#, self.orders_json()))
            }
            Event::Opened(trade) => {
                self.open = trade.as_ref().map_or("null".into(), |(asset, period_ms, t, pick)| {
                    format!(
                        r#"{{"asset":"{}","tf":{},"time":{},"side":"{}","entry":{},"stake":{},"rule":{},"rate":{}}}"#,
                        escape(asset),
                        period_ms / 1000,
                        t.expiry_slot * period_ms,
                        side_name(t.side),
                        num(t.entry),
                        num(t.stake),
                        pick.map_or("null".into(), |p| format!("\"{}\"", rule_name(p.expert))),
                        pick.map_or("null".into(), |p| num(p.rate)),
                    )
                });
                if let Some(log) = &mut self.log {
                    let kind = if trade.is_some() { "open" } else { "dropped" };
                    log.write(now_ms(), &format!(r#"{{"type":"{kind}","t":{},"trade":{}}}"#, now_ms(), self.open));
                }
                Some(format!(r#"{{"type":"open","open":{}}}"#, self.open))
            }
            Event::Training { rows, saved_at, file, calibration } => {
                let mut s = String::new();
                let _ = write!(
                    s,
                    r#"{{"savedAt":{},"file":{},"calibration":"{}","rows":["#,
                    saved_at.map_or("null".into(), |t| t.to_string()),
                    file.map_or("null".into(), |f| format!("\"{}\"", escape(&f))),
                    escape(&calibration),
                );
                join(
                    &mut s,
                    rows.iter().map(|r| {
                        let best = r.best.map_or("null".into(), |b| {
                            format!(
                                r#"{{"rule":"{}","rate":{},"lower":{},"n":{}}}"#,
                                rule_name(b.expert),
                                num(b.rate),
                                num(b.lower),
                                num(b.n)
                            )
                        });
                        format!(
                            r#"{{"asset":"{}","tf":{},"candles":{},"best":{best},"track":{},"proven":{},"need":{},"trackNeed":{},"ties":{}}}"#,
                            escape(&r.asset),
                            r.period_ms / 1000,
                            r.candles,
                            track_json(&r.track),
                            r.proven,
                            num(r.need),
                            num(r.track_need),
                            r.ties
                        )
                    }),
                );
                s.push_str("]}");
                if s == self.training {
                    return None;
                }
                self.training = s;
                Some(format!(r#"{{"type":"training","training":{}}}"#, self.training))
            }
            Event::Scan { period_ms, min_payout, rows } => {
                let mut s = format!(r#"{{"tf":{},"minPayout":{},"rows":["#, period_ms / 1000, num(min_payout));
                join(
                    &mut s,
                    rows.iter().map(|r| {
                        let pick = r.pick.map_or("null".into(), |b| {
                            format!(
                                r#"{{"rule":"{}","side":"{}","rate":{},"lower":{},"n":{}}}"#,
                                rule_name(b.expert),
                                side_name(b.side),
                                num(b.rate),
                                num(b.lower),
                                num(b.n)
                            )
                        });
                        format!(
                            r#"{{"asset":"{}","payout":{},"side":{},"pick":{pick},"hold":{},"track":{},"proven":{},"score":{},"forTime":{},"candles":{}}}"#,
                            escape(&r.asset),
                            num(r.payout),
                            r.side.map_or("null".into(), |s| format!("\"{}\"", side_name(s))),
                            r.hold.map_or("null".into(), |h| format!("\"{}\"", h.name())),
                            track_json(&r.track),
                            r.proven,
                            r.score.map_or("null".into(), num),
                            r.for_ms.map_or("null".into(), |t| t.to_string()),
                            r.candles
                        )
                    }),
                );
                s.push_str("]}");
                if s == self.scan {
                    return None;
                }
                self.scan = s;
                Some(format!(r#"{{"type":"scan","scan":{}}}"#, self.scan))
            }
            Event::Status(st) => {
                let previous = std::mem::take(&mut self.status);
                self.auto = st.auto;
                self.status = format!(
                    r#"{{"mode":"{}","paused":{},"lossLimit":{},"realPnl":{},"stopReason":{},"stake":{},"stakePct":{},"baseAmount":{},"chainRisk":{},"chainMult":{},"chainMinPayout":{},"chainPair":"{}","inRun":{},"dailyLossLimit":{},"chainLossLimit":{},"dayPnl":{},"dayChainsLost":{},"dailyStop":{},"autoPick":"{}","scanPayout":{},"autoScan":{},"bounceWaitMs":{},"bounceMiss":"{}","payout":{},"open":{},"canTrade":{},"minPayout":{},"nextStake":{},"canAfford":{},"step":{},"resumedStep":{},"steps":{},"mult":{},"z":{},"trackZ":{},"trackMin":{},"frequency":{},"awake":"{}","awakeOk":{},"auto":{},"autoPairs":{},"heldOn":{},"autoList":[{}],"balance":{},"startBalance":{},"sync":{},"poDemo":{},"poReal":{}}}"#,
                    st.mode.name(),
                    st.paused,
                    num(st.loss_limit),
                    num(st.real_pnl),
                    st.stop_reason.as_deref().map_or("null".into(), |r| format!("\"{}\"", escape(r))),
                    num(st.stake),
                    num(st.stake_pct),
                    num(st.base_amount),
                    num(st.chain_risk),
                    num(st.chain_mult),
                    num(st.chain_min_payout),
                    st.chain_pair.name(),
                    st.in_run,
                    num(st.daily_loss_limit),
                    st.chain_loss_limit,
                    num(st.day_pnl),
                    st.day_chains_lost,
                    st.daily_stop,
                    st.auto_pick.name(),
                    num(st.scan_payout),
                    st.auto_scan,
                    st.bounce_wait_ms,
                    st.bounce_miss.name(),
                    st.payout.map_or("null".into(), num),
                    st.open,
                    st.can_trade,
                    num(st.min_payout),
                    num(st.next_stake),
                    st.can_afford,
                    st.step,
                    st.resumed_step.map_or("null".into(), |s| s.to_string()),
                    st.steps,
                    num(st.mult),
                    num(st.z),
                    num(st.track_z),
                    num(st.track_min),
                    st.frequency.map_or("null".into(), |f| format!("\"{}\"", f.name())),
                    st.awake.name(),
                    st.awake_ok,
                    st.auto,
                    st.auto_pairs,
                    st.held_on.as_deref().map_or("null".into(), |a| format!("\"{}\"", escape(a))),
                    st.auto_list.iter().map(|a| format!("\"{}\"", escape(a))).collect::<Vec<_>>().join(","),
                    num(st.balance),
                    num(st.start_balance),
                    st.sync,
                    st.po_demo.map_or("null".into(), num),
                    st.po_real.map_or("null".into(), num),
                );
                self.balance = st.balance;
                if self.status != previous {
                    if let Some(log) = &mut self.log {
                        log.write(now_ms(), &format!(r#"{{"type":"status","t":{},"status":{}}}"#, now_ms(), self.status));
                    }
                }
                Some(format!(r#"{{"type":"status","status":{}}}"#, self.status))
            }
            Event::Preview { slot, sig } => {
                self.preview = format!(r#"{{"slot":{slot},"signal":{}}}"#, self.signal_json(&sig, slot, self.period_ms));
                Some(format!(r#"{{"type":"preview","preview":{}}}"#, self.preview))
            }
            Event::BackgroundClosed { asset, period_ms, candle, sig, entry, ns, buckets } => {
                self.log_candle(&asset, period_ms, &candle, &sig, entry, ns, Some(&buckets));
                None
            }
            Event::Settled {
                s,
                rule,
                balance,
                asset,
                period_ms,
            } => {
                self.balance = balance;
                self.open = "null".into();
                let trade = self.trade_json(&s, rule, &asset, period_ms);
                self.trades.push(trade.clone());
                if let Some(log) = &mut self.log {
                    log.write(now_ms(), &format!(r#"{{"type":"settle","trade":{trade}}}"#));
                }
                let journaled = self.phase == Phase::Live && self.journal_file.is_some();
                if journaled {
                    if let Some(f) = &mut self.journal_file {
                        let _ = writeln!(f, "{trade}").and_then(|_| f.flush());
                    }
                    if self.journal.len() == MAX_JOURNAL {
                        self.journal.pop_front();
                    }
                    self.journal.push_back(trade.clone());
                }
                Some(format!(
                    r#"{{"type":"settled","trade":{trade},"journaled":{journaled},"stats":{}}}"#,
                    self.stats_json()
                ))
            }
        }
    }

    /// One decision-log row per closed candle: the candle, every base signal,
    /// the chosen rule and its record, whether it traded, and the settings at the time.
    fn log_candle(&mut self, asset: &str, period_ms: i64, candle: &Candle, sig: &Signal, entry: Option<f64>, ns: u64, buckets: Option<&Buckets>) {
        let Some(log) = &mut self.log else { return };
        let t = candle.slot * period_ms;
        let bases: Vec<String> = sig.bases.iter().map(i8::to_string).collect();
        let signal = if period_ms == self.period_ms && asset == self.asset { self.signal.clone() } else { String::new() };
        let line = format!(
            r#"{{"type":"candle","t":{t},"asset":"{}","tf":{},"o":{},"h":{},"l":{},"c":{},"ticks":{},"signal":{},"bases":[{}],"traded":{},"entry":{},"ns":{ns},"status":{}}}"#,
            escape(asset),
            period_ms / 1000,
            num(candle.open),
            num(candle.high),
            num(candle.low),
            num(candle.close),
            candle.ticks,
            if signal.is_empty() { signal_json_for(sig, candle.slot, period_ms, buckets) } else { signal },
            bases.join(","),
            entry.is_some(),
            entry.map_or("null".into(), num),
            self.status,
        );
        log.write(t, &line);
    }

    /// Appends the rows of the asset table that changed since the last one.
    fn log_payouts(&mut self, rows: &[MarketRow]) {
        let Some(log) = &mut self.payout_log else { return };
        let t = now_ms();
        for r in rows {
            let v = (r.payout, r.open);
            if self.last_payouts.get(&r.asset) == Some(&v) {
                continue;
            }
            self.last_payouts.insert(r.asset.clone(), v);
            log.write(
                t,
                &format!(
                    r#"{{"t":{t},"asset":"{}","payout":{},"open":{},"kind":"{}"}}"#,
                    escape(&r.asset),
                    num(r.payout),
                    r.open,
                    escape(&r.kind)
                ),
            );
        }
    }

    fn signal_json(&self, sig: &Signal, slot: i64, period_ms: i64) -> String {
        signal_json_for(sig, slot, period_ms, None)
    }
}

/// The calibration panel: per bucket `[wins, picks, recent wins, recent picks]`.
fn buckets_json(b: &Buckets) -> String {
    let list = |recs: &[Record; BUCKETS], edge: fn(usize) -> f64| {
        let mut s = String::from("[");
        join(
            &mut s,
            recs.iter().enumerate().map(|(i, r)| format!("[{},{},{},{:.2},{:.2}]", num(edge(i)), r.wins, r.total, r.recent_wins(), r.weight())),
        );
        s.push(']');
        s
    };
    format!(r#"{{"claimed":{},"track":{}}}"#, list(&b.claimed, claimed_bucket_edge), list(&b.track, track_bucket_edge))
}

fn signal_json_for(sig: &Signal, slot: i64, period_ms: i64, buckets: Option<&Buckets>) -> String {
    {
        let side = sig.side.map_or("null".into(), |s| format!("\"{}\"", side_name(s)));
        let best = sig.best.map_or("null".into(), |b| {
            format!(
                r#"{{"rule":"{}","side":"{}","rate":{},"lower":{},"n":{}}}"#,
                rule_name(b.expert),
                side_name(b.side),
                num(b.rate),
                num(b.lower),
                num(b.n)
            )
        });
        format!(
            r#"{{"time":{},"side":{side},"hold":{},"track":{},"best":{best},"voting":{},"learning":{},"rsi":{},"z":{},"need":{},"trackNeed":{},"cal":{}}}"#,
            slot * period_ms,
            sig.hold.map_or("null".into(), |h| format!("\"{}\"", h.name())),
            track_json(&sig.track),
            sig.voting,
            sig.learning.map_or("null".into(), num),
            num(sig.rsi),
            num(sig.z),
            num(sig.need),
            num(sig.track_need),
            buckets.map_or("null".into(), buckets_json),
        )
    }
}

fn outcome_name(o: Outcome) -> &'static str {
    match o {
        Outcome::Win => "WIN",
        Outcome::Loss => "LOSS",
        Outcome::Tie => "TIE",
    }
}

impl Hub {
    fn trade_json(&self, s: &Settlement, rule: Option<Pick>, asset: &str, period_ms: i64) -> String {
        let outcome = outcome_name(s.outcome);
        format!(
            r#"{{"session":{},"asset":"{}","tf":{},"source":"{}","time":{},"side":"{}","entry":{},"exit":{},"outcome":"{outcome}","pnl":{},"stake":{},"step":{},"payout":{},"rule":{},"rate":{},"poExit":{},"poOutcome":{},"dropped":{},"entryWait":{},"bounced":{}}}"#,
            self.session,
            escape(asset),
            period_ms / 1000,
            if asset.starts_with("DEMO:") { "demo" } else { "feed" },
            s.trade.expiry_slot * period_ms,
            side_name(s.trade.side),
            num(s.trade.entry),
            num(s.exit),
            num(s.pnl),
            num(s.trade.stake),
            s.trade.step,
            num(s.trade.payout),
            rule.map_or("null".into(), |p| format!("\"{}\"", rule_name(p.expert))),
            rule.map_or("null".into(), |p| num(p.rate)),
            s.po_exit.map_or("null".into(), num),
            s.po_outcome.map_or("null".into(), |o| format!("\"{}\"", outcome_name(o))),
            s.dropped,
            s.trade.wait_ms,
            s.trade.bounced,
        )
    }

    /// Rows: `opened,requestId,dealId,openPrice`, `failed,requestId,error…`,
    /// `closed,requestId,dealId,profit,closePrice`. Unknown orders are ignored.
    fn apply_order_results(&mut self, rows: Vec<Vec<String>>) -> bool {
        let mut changed = false;
        for row in rows {
            let field = |i: usize| row.get(i).map(String::as_str).unwrap_or("");
            let price = |i: usize| field(i).parse::<f64>().ok().filter(|x| x.is_finite());
            let Some(o) = self.po_orders.iter_mut().find(|o| {
                (!field(1).is_empty() && o.request_id == field(1)) || (!field(2).is_empty() && o.deal_id == field(2))
            }) else {
                continue;
            };
            match field(0) {
                "opened" => {
                    o.status = "open";
                    o.deal_id = field(2).to_owned();
                    o.open_price = price(3);
                }
                "failed" => {
                    o.status = "failed";
                    o.error = row[2.min(row.len())..].join(", ");
                }
                "closed" => {
                    let profit = price(3);
                    o.status = match profit {
                        Some(p) if p > 0.0 => "won",
                        Some(p) if p < 0.0 => "lost",
                        _ => "tie",
                    };
                    if !field(2).is_empty() {
                        o.deal_id = field(2).to_owned();
                    }
                    o.profit = profit;
                    o.close_price = price(4);
                }
                _ => continue,
            }
            changed = true;
            if matches!(o.status, "failed" | "won" | "lost" | "tie") {
                let line = o.json();
                if let Some(log) = &mut self.log {
                    log.write(now_ms(), &format!(r#"{{"type":"order","order":{line}}}"#));
                }
                if let Some(f) = &mut self.po_file {
                    let _ = writeln!(f, "{line}").and_then(|_| f.flush());
                }
                if self.po_saved.len() == MAX_ORDERS {
                    self.po_saved.pop_front();
                }
                self.po_saved.push_back(line);
            }
        }
        changed
    }

    /// Reports are passed through as strings; the page parses them.
    fn diag_json(&self) -> String {
        let mut s = String::from("[");
        join(&mut s, self.diag.iter().map(|(_, t, r)| format!(r#"{{"t":{t},"report":"{}"}}"#, escape(r))));
        s.push(']');
        s
    }

    /// Settled orders from earlier sessions, then this session's.
    fn orders_json(&self) -> String {
        let mut s = String::from("[");
        let current: Vec<String> = self.po_orders.iter().map(PoOrder::json).collect();
        let ids: std::collections::HashSet<&str> = self.po_orders.iter().map(|o| o.request_id.as_str()).collect();
        let earlier = self
            .po_saved
            .iter()
            .filter(|l| !ids.iter().any(|id| l.contains(&format!(r#""requestId":"{id}""#))));
        join(&mut s, earlier.cloned().chain(current));
        s.push(']');
        s
    }

    fn stats_json(&self) -> String {
        format!(
            r#"{{"balance":{},"signals":{},"candles":{},"p50":{},"p99":{},"max":{}}}"#,
            num(self.balance),
            self.signals,
            self.lat.count(),
            self.lat.quantile_ns(0.5),
            self.lat.quantile_ns(0.99),
            self.lat.max_ns(),
        )
    }

    fn bridge_json(&self) -> String {
        format!(r#"{{"last":{},"ticks":{}}}"#, self.bridge_last, self.bridge_ticks)
    }

    fn snapshot(&self) -> String {
        let c = &self.cfg;
        let mut s = String::with_capacity(64 * (self.candles.len() + self.journal.len()) + 4096);
        let opt = |v: &Option<String>| v.as_deref().map_or("null".into(), |p| format!("\"{}\"", escape(p)));
        let _ = write!(
            s,
            r#"{{"type":"snapshot","config":{{"stake":{},"payout":{},"balance":{},"z":{},"minSamples":{},"trackMin":{},"journal":{},"extensionDir":{},"firefoxDir":{},"firefoxXpi":{},"session":{}}},"phase":"{}","asset":"{}","tf":{},"assets":{},"bridge":{},"backtest":{},"status":{},"market":{},"scan":{},"orders":{},"diag":{},"candles":["#,
            num(c.stake),
            num(c.payout),
            num(c.balance),
            num(c.z),
            num(c.min_samples),
            num(c.track_min),
            opt(&c.journal),
            opt(&c.extension_dir),
            opt(&c.firefox_dir),
            opt(&c.firefox_xpi),
            self.session,
            phase_name(self.phase),
            escape(&self.asset),
            self.period_ms / 1000,
            self.assets,
            self.bridge_json(),
            self.backtest,
            self.status,
            self.market,
            self.scan,
            self.orders_json(),
            self.diag_json(),
        );
        join(&mut s, self.candles.iter().map(|c| self.candle_json(c)));
        let forming = self
            .forming
            .map_or("null".into(), |(f, ts)| format!(r#"{{"c":{},"ts":{ts}}}"#, self.candle_json(&f)));
        let _ = write!(s, r#"],"forming":{forming},"trades":["#);
        join(&mut s, self.trades.iter().cloned());
        s.push_str(r#"],"journal":["#);
        join(&mut s, self.journal.iter().cloned());
        let _ = write!(
            s,
            r#"],"signal":{},"open":{},"preview":{},"rules":{},"training":{},"stats":{}}}"#,
            self.signal,
            self.open,
            self.preview,
            self.rules,
            self.training,
            self.stats_json()
        );
        s
    }
}

fn join(s: &mut String, items: impl Iterator<Item = String>) {
    for (i, item) in items.enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&item);
    }
}

fn num(x: f64) -> String {
    if x.is_finite() { format!("{x}") } else { "null".into() }
}

fn escape(s: &str) -> String {
    s.chars()
        .flat_map(|c| match c {
            '"' => vec!['\\', '"'],
            '\\' => vec!['\\', '\\'],
            c if (c as u32) < 0x20 => vec![' '],
            c => vec![c],
        })
        .collect()
}

fn phase_name(p: Phase) -> &'static str {
    match p {
        Phase::History => "history",
        Phase::Live => "live",
        Phase::Ended => "ended",
    }
}

fn side_name(side: Side) -> &'static str {
    match side {
        Side::Call => "CALL",
        Side::Put => "PUT",
    }
}

fn rule_name(expert: usize) -> String {
    let (verb, base) = expert_name(expert);
    format!("{verb} {base}")
}

/// Currency pairs only, best payout first.
fn market_json(mut rows: Vec<MarketRow>) -> String {
    rows.retain(|r| r.kind.eq_ignore_ascii_case("currency"));
    rows.sort_by(|a, b| b.payout.total_cmp(&a.payout).then_with(|| a.asset.cmp(&b.asset)));
    let mut s = String::from("[");
    for (i, r) in rows.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        let _ = write!(
            s,
            r#"{{"asset":"{}","name":"{}","payout":{},"open":{}}}"#,
            escape(&r.asset),
            escape(&r.name),
            num(r.payout),
            r.open
        );
    }
    s.push(']');
    s
}

fn track_json(t: &Track) -> String {
    format!(
        r#"{{"rate":{},"lower":{},"n":{},"wins":{},"total":{}}}"#,
        num(t.rate),
        num(t.lower),
        num(t.n),
        t.wins,
        t.total
    )
}

fn rules_json(records: &[Record; EXPERTS]) -> String {
    let mut s = String::from("[");
    for (i, r) in records.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        let _ = write!(
            s,
            r#"{{"name":"{}","wins":{},"total":{},"w":{},"n":{}}}"#,
            rule_name(i),
            r.wins,
            r.total,
            num(r.recent_wins()),
            num(r.weight()),
        );
    }
    s.push(']');
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(ymd(0), "1970-01-01");
        assert_eq!(ymd(20_750), "2026-10-24");
        assert_eq!(ymd(11_016), "2000-02-29");
    }

    #[test]
    fn decodes_forms() {
        let f = parse_form("asset=DEMO%3AEURUSD&tf=60");
        assert_eq!(f["asset"], "DEMO:EURUSD");
        assert_eq!(f["tf"], "60");
        assert_eq!(url_decode("a+b%2"), "a b%2");
    }
}
