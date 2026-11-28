//! Runs the real binary the way people and the browser bridge use it.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const BIN: &str = env!("CARGO_BIN_EXE_daytrade-assist");

struct Running(Child, PathBuf);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

/// A server started by hand (to be restarted later), killed when the test ends however it ends,
/// so a failing test never leaves one listening on a port a later test may pick.
struct Kill(Child);

impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A port of this test process's own: an ephemeral port handed back to the system can be
/// handed to another test starting at the same time, whose server then fails to bind and
/// whose requests reach the other test's server until that one exits.
fn free_addr() -> String {
    static NEXT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
    let base = 20_000 + (std::process::id() % 500) as u16 * 40;
    loop {
        let port = base + NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst) % 40;
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return format!("127.0.0.1:{port}");
        }
    }
}

/// Up to three tries, because with every test's server running at once a
/// connection can be reset or time out on this machine without anything
/// being wrong with the app; a dead server fails all three.
fn retrying<T>(what: &str, mut f: impl FnMut() -> std::io::Result<T>) -> T {
    let mut last = None;
    for _ in 0..3 {
        match f() {
            Ok(v) => return v,
            Err(e) => {
                last = Some(e);
                thread::sleep(Duration::from_millis(300));
            }
        }
    }
    panic!("{what}: {}", last.unwrap());
}

fn request(addr: &str, method: &str, path: &str, origin: Option<&str>, body: &str) -> String {
    retrying(&format!("{method} {path}"), || {
        let mut s = TcpStream::connect(addr)?;
        s.set_read_timeout(Some(Duration::from_secs(20)))?;
        let origin = origin.map_or(String::new(), |o| format!("Origin: {o}\r\n"));
        write!(
            s,
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{origin}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )?;
        let mut out = String::new();
        s.read_to_string(&mut out)?;
        Ok(out)
    })
}

/// The first server-sent event, which is always a full snapshot.
fn snapshot(addr: &str) -> String {
    retrying("GET /events", || {
        let mut s = TcpStream::connect(addr)?;
        s.set_read_timeout(Some(Duration::from_secs(20)))?;
        write!(s, "GET /events HTTP/1.1\r\nHost: {addr}\r\n\r\n")?;
        let mut reader = BufReader::new(s);
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                return Ok(String::new());
            }
            if let Some(data) = line.strip_prefix("data: ") {
                return Ok(data.to_owned());
            }
        }
    })
}

/// Every decision-log row written so far, across days.
fn decision_log(dir: &std::path::Path) -> String {
    let Ok(entries) = std::fs::read_dir(dir.join("logs")) else { return String::new() };
    let mut out = String::new();
    for e in entries.flatten() {
        if e.file_name().to_string_lossy().starts_with("decisions-") {
            out.push_str(&std::fs::read_to_string(e.path()).unwrap_or_default());
        }
    }
    out
}

fn wait_for(what: &str, mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < Duration::from_secs(20), "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn sim_backtest_prints_a_summary() {
    let out = Command::new(BIN)
        .args(["sim", "--minutes", "600", "--revert", "0.3", "--tf", "1m", "--quiet", "--no-color"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("summary") && text.contains("win rate"), "{text}");
}

#[test]
fn replay_reads_asset_lines_from_a_file() {
    let dir = std::env::temp_dir().join(format!("daytrade-replay-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("ticks.csv");
    let mut body = String::from("asset,timestamp,price\r\n");
    let mut p = 1.0;
    for i in 0..3600 {
        p += if i % 120 < 60 { 1e-5 } else { -1e-5 };
        body.push_str(&format!("EURUSD_otc,{},{p:.5}\r\n", 1_700_000_000 + i));
    }
    std::fs::write(&file, body).unwrap();
    let out = Command::new(BIN)
        .args(["replay", file.to_str().unwrap(), "--tf", "30s", "--quiet", "--no-color"])
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("on 120 candles"), "{out:?}");
}

#[test]
fn batch_replay_is_byte_identical_between_runs() {
    let dir = std::env::temp_dir().join(format!("daytrade-batch-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("ticks")).unwrap();
    // Two pairs: one alternates every 1 s candle (a pattern), one drifts up and down over two minutes.
    let mut a = String::new();
    let mut b = String::new();
    let mut p = 1.0;
    for i in 0..5400 {
        let close = if i % 2 == 0 { 1.0852 } else { 1.0848 };
        a.push_str(&format!("AAA_otc,{}.0,1.08500\nAAA_otc,{}.5,{close:.5}\n", 1_700_000_000 + i, 1_700_000_000 + i));
        p += if i % 120 < 60 { 1e-5 } else { -1e-5 };
        b.push_str(&format!("BBB_otc,{},{p:.5}\n", 1_700_000_000 + i));
    }
    std::fs::write(dir.join("ticks").join("AAA_otc.csv"), a).unwrap();
    std::fs::write(dir.join("ticks").join("BBB_otc.csv"), b).unwrap();
    let run = |n: u32| {
        let out = Command::new(BIN)
            .args(["replay", "--all", "--tf", "1s,30s", "--frequency", "careful,active", "--data-dir"])
            .arg(&dir)
            .arg("--out")
            .arg(dir.join(format!("results-{n}.csv")))
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        (String::from_utf8_lossy(&out.stdout).into_owned(), std::fs::read(dir.join(format!("results-{n}.csv"))).unwrap())
    };
    let (text1, csv1) = run(1);
    let (text2, csv2) = run(2);
    let _ = std::fs::remove_dir_all(&dir);
    // Only the last line names the output file, which this test varies.
    let body = |t: &str| t.trim_end().rsplit_once('\n').map(|(b, _)| b.to_owned()).unwrap_or_default();
    assert_eq!(body(&text1), body(&text2));
    assert_eq!(csv1, csv2);
    assert!(text1.contains("replay --all: 2 pairs (2 with trades), 4 configurations") && text1.contains("1s careful") && text1.contains("holdout 30%"), "{text1}");
    assert!(text1.contains("4 configurations tried") && text1.contains("trade rows written to"), "{text1}");
    let csv = String::from_utf8_lossy(&csv1);
    assert!(csv.starts_with("pair,tf,level,time,side,rule,claimed,lower,track,step,outcome,pnl,flat,holdout,wait,bounced\n"));
    assert!(csv.lines().any(|l| l.starts_with("AAA_otc,1,careful,") && l.contains(",fade last-candle,") && l.contains(",WIN,")), "{csv}");
}

#[test]
fn bridge_ticks_reach_the_ui() {
    let addr = free_addr();
    let dir = std::env::temp_dir().join(format!("daytrade-smoke-{}", std::process::id()));
    let child = Command::new(BIN)
        .args(["pocket", "--quiet", "--no-color", "--ui-addr", &addr, "--data-dir"])
        .arg(&dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _running = Running(child, dir.clone());
    wait_for("the UI server", || TcpStream::connect(&addr).is_ok());

    assert!(request(&addr, "GET", "/", None, "").contains("<title>Daytrade Assist</title>"));
    assert!(dir.join("pocket-option-bridge").join("manifest.json").exists());
    assert!(dir.join("pocket-option-bridge-firefox").join("manifest.json").exists());
    assert!(std::fs::read(dir.join("pocket-option-bridge-firefox.xpi")).unwrap().starts_with(b"PK\x03\x04"));

    // What the extension sends: chart history first, then live ticks.
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
    let mut history = String::from("history\n");
    for i in 0..3 * 3600 {
        let t = now - 3.0 * 3600.0 + i as f64;
        history.push_str(&format!("EURUSD_otc,{t:.3},{:.5}\n", 1.085 + (i % 97) as f64 * 1e-5));
    }
    let ext = Some("chrome-extension://smoke-test");
    assert!(request(&addr, "POST", "/ingest", ext, &history).starts_with("HTTP/1.1 200"));
    let live = format!("stream\nEURUSD_otc,{now:.3},1.08512\nGBPUSD_otc,{now:.3},1.25510\n");
    assert!(request(&addr, "POST", "/ingest", ext, &live).starts_with("HTTP/1.1 200"));

    // Other websites can't feed prices or change the selection.
    assert!(request(&addr, "POST", "/ingest", Some("https://example.com"), &live).starts_with("HTTP/1.1 404"));

    wait_for("EURUSD_otc to go live", || {
        let s = snapshot(&addr);
        s.contains(r#""asset":"EURUSD_otc""#) && s.contains(r#""phase":"live""#) && s.contains(r#""name":"GBPUSD_otc""#)
    });
    let s = snapshot(&addr);
    assert!(s.contains(r#""backtest":{"#), "{s}");

    let ui = Some(format!("http://{addr}"));
    let select = request(&addr, "POST", "/api/select", ui.as_deref(), "asset=EURUSD_otc&tf=15");
    assert!(select.starts_with("HTTP/1.1 200"), "{select}");
    wait_for("the 15s timeframe", || snapshot(&addr).contains(r#""tf":15,"#));

    // Payouts from the broker's asset table decide whether the pair is traded.
    let assets = "assets\nEURUSD_otc,92,1,currency,EUR/USD OTC\nGBPUSD_otc,70,1,currency,GBP/USD OTC\nAAPL_otc,95,1,stock,Apple OTC\n";
    assert!(request(&addr, "POST", "/ingest", ext, assets).starts_with("HTTP/1.1 200"));
    wait_for("EURUSD_otc to be tradeable at 92%", || {
        let s = snapshot(&addr);
        s.contains(r#""payout":0.92,"open":true,"canTrade":true"#) && s.contains(r#""asset":"GBPUSD_otc""#) && !s.contains("AAPL_otc")
    });
    let lowered = "assets\nEURUSD_otc,80,1,currency,EUR/USD OTC\n";
    assert!(request(&addr, "POST", "/ingest", ext, lowered).starts_with("HTTP/1.1 200"));
    wait_for("trading to stop at 80%", || snapshot(&addr).contains(r#""payout":0.8,"open":true,"canTrade":false"#));
    let settings = request(&addr, "POST", "/api/settings", ui.as_deref(), "martingale=0&z=1.5");
    assert!(settings.starts_with("HTTP/1.1 200"), "{settings}");
    wait_for("the new settings", || snapshot(&addr).contains(r#""steps":0,"mult":2.1,"z":1.5"#));

    // A trade frequency level sets the rules and the track record check together, and is remembered.
    let freq = request(&addr, "POST", "/api/settings", ui.as_deref(), "frequency=active");
    assert!(freq.starts_with("HTTP/1.1 200"), "{freq}");
    wait_for("the active level", || snapshot(&addr).contains(r#""z":0,"trackZ":0,"trackMin":20,"frequency":"active""#));
    assert_eq!(std::fs::read_to_string(dir.join("trade-frequency.txt")).unwrap(), "active");

    wait_for("the tick log", || {
        std::fs::read_to_string(dir.join("ticks").join("EURUSD_otc.csv")).is_ok_and(|s| s.lines().count() > 10_000)
    });
}

#[test]
fn autotrade_hands_orders_to_the_bridge() {
    let addr = free_addr();
    let dir = std::env::temp_dir().join(format!("daytrade-orders-{}", std::process::id()));
    let child = Command::new(BIN)
        .args(["pocket", "--quiet", "--no-color", "--ui-addr", &addr, "--data-dir"])
        .arg(&dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _running = Running(child, dir.clone());
    wait_for("the UI server", || TcpStream::connect(&addr).is_ok());
    let ext = Some("chrome-extension://smoke-test");
    let ui = format!("http://{addr}");
    let post = |path: &str, origin: Option<&str>, body: &str| {
        let r = request(&addr, "POST", path, origin, body);
        assert!(r.starts_with("HTTP/1.1 200"), "{path}: {r}");
    };

    // One-second candles that alternate colour every candle: "fade last-candle" is always right.
    let start = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64 - 600;
    let candle = |k: i64| {
        let close = if k % 2 == 0 { 1.0852 } else { 1.0848 };
        format!("EURUSD_otc,{k}.0,1.08500\nEURUSD_otc,{k}.5,{close:.5}\n")
    };
    post("/ingest", ext, "assets\nEURUSD_otc,92,1,currency,EUR/USD OTC\n");
    post("/ingest", ext, &format!("history\n{}", (start..start + 590).map(candle).collect::<String>()));
    post("/ingest", ext, &format!("stream\n{}", candle(start + 590)));
    wait_for("EURUSD_otc to go live", || snapshot(&addr).contains(r#""asset":"EURUSD_otc""#));
    post("/api/select", Some(&ui), "asset=EURUSD_otc&tf=1");
    post("/api/settings", Some(&ui), "mode=demo&stake=5&mult=2.1");
    wait_for("1s candles with demo trading on", || {
        let s = snapshot(&addr);
        s.contains(r#""tf":1,"#) && s.contains(r#""phase":"live""#) && s.contains(r#""mode":"demo""#) && s.contains(r#""stake":5,"#) && s.contains(r#""mult":2.1"#)
    });

    // The next candle close produces a signal, a paper trade and an order for the bridge.
    post("/ingest", ext, &format!("stream\n{}{}", candle(start + 591), candle(start + 592)));
    let orders = request(&addr, "GET", "/bridge/orders", ext, "");
    assert!(orders.starts_with("HTTP/1.1 200"), "{orders}");
    let line = orders.lines().last().unwrap().to_owned();
    let f: Vec<&str> = line.split(',').collect();
    assert_eq!((f[0], f[2], f[4], f[5], f[6]), ("order", "EURUSD_otc", "5", "1", "demo"), "{line}");
    assert!(f[3] == "call" || f[3] == "put", "{line}");

    // What the bridge reports back from Pocket Option.
    let req = f[1];
    post("/ingest", ext, &format!("orders\nopened,{req},deal-1,1.085\nclosed,{req},deal-1,4.6,1.0852\n"));
    wait_for("the settled order", || {
        let s = snapshot(&addr);
        s.contains(&format!(r#""requestId":"{req}""#)) && s.contains(r#""status":"won""#) && s.contains(r#""profit":4.6"#)
    });

    // A website can't pull orders.
    assert!(request(&addr, "GET", "/bridge/orders", Some("https://example.com"), "").starts_with("HTTP/1.1 404"));

    // Real money only with the confirmation text the UI sends after its two prompts.
    let refused = request(&addr, "POST", "/api/settings", Some(&ui), "mode=real");
    assert!(refused.starts_with("HTTP/1.1 403"), "{refused}");
    post(
        "/api/settings",
        Some(&ui),
        "mode=real&lossLimit=25&confirm=I+accept+the+risk+of+losing+real+money",
    );
    wait_for("real mode", || {
        let s = snapshot(&addr);
        s.contains(r#""mode":"real""#) && s.contains(r#""lossLimit":25"#)
    });

    // Paused: candles keep closing and being logged, but nothing is traded.
    post("/api/settings", Some(&ui), "paused=1&mode=off");
    wait_for("pause", || snapshot(&addr).contains(r#""mode":"off","paused":true"#));
    post("/ingest", ext, &format!("stream\n{}{}{}", candle(start + 593), candle(start + 594), candle(start + 595)));
    wait_for("the decision log", || {
        let log = decision_log(&dir);
        log.contains(r#""type":"candle""#)
            && log.contains(r#""type":"order""#)
            && log.contains(r#""bases":["#)
            && log.lines().any(|l| l.contains(r#""traded":false"#) && l.contains(r#""paused":true"#))
    });
    // The asset table is logged too, one row per change.
    let payouts = std::fs::read_dir(dir.join("logs"))
        .unwrap()
        .flatten()
        .find(|e| e.file_name().to_string_lossy().starts_with("payouts-"))
        .map(|e| std::fs::read_to_string(e.path()).unwrap())
        .unwrap_or_default();
    assert!(payouts.contains(r#""asset":"EURUSD_otc","payout":0.92,"open":true,"kind":"currency""#), "{payouts}");
    assert_eq!(payouts.lines().count(), 1, "{payouts}");
}

#[test]
fn training_is_saved_and_picked_up_next_time() {
    let addr = free_addr();
    let dir = std::env::temp_dir().join(format!("daytrade-training-{}", std::process::id()));
    let start = |dir: &PathBuf| {
        Command::new(BIN)
            .args(["pocket", "--quiet", "--no-color", "--ui-addr", &addr, "--data-dir"])
            .arg(dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    let ext = Some("chrome-extension://smoke-test");
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();

    let first = Kill(start(&dir));
    wait_for("the UI server", || TcpStream::connect(&addr).is_ok());
    let mut history = String::from("history\n");
    for i in 0..4 * 3600 {
        let t = now - 4.0 * 3600.0 + i as f64;
        history.push_str(&format!("EURUSD_otc,{t:.3},{:.5}\n", 1.085 + (i % 97) as f64 * 1e-5));
    }
    assert!(request(&addr, "POST", "/ingest", ext, &history).starts_with("HTTP/1.1 200"));
    let training = dir.join("training.txt");
    wait_for("training.txt", || {
        std::fs::read_to_string(&training).is_ok_and(|s| s.lines().filter(|l| l.starts_with("EURUSD_otc\t")).count() == 6)
    });
    drop(first);

    // The tick logs are gone; the saved training alone has to carry over.
    std::fs::remove_dir_all(dir.join("ticks")).unwrap();
    let second = start(&dir);
    let _running = Running(second, dir.clone());
    wait_for("the UI server again", || TcpStream::connect(&addr).is_ok());
    wait_for("the saved 1m training", || {
        let t = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        let _ = request(&addr, "POST", "/ingest", ext, &format!("stream\nEURUSD_otc,{t:.3},1.08512\n"));
        let s = snapshot(&addr);
        // About 240 one-minute candles were learned in the first run.
        s.split(r#""asset":"EURUSD_otc","tf":60,"candles":"#)
            .nth(1)
            .and_then(|r| r.split(',').next())
            .and_then(|n| n.parse::<u64>().ok())
            .is_some_and(|n| n >= 230)
    });
}

#[test]
fn auto_mode_trades_another_pair() {
    let addr = free_addr();
    let dir = std::env::temp_dir().join(format!("daytrade-auto-{}", std::process::id()));
    let child = Command::new(BIN)
        .args(["pocket", "--quiet", "--no-color", "--ui-addr", &addr, "--data-dir"])
        .arg(&dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _running = Running(child, dir.clone());
    wait_for("the UI server", || TcpStream::connect(&addr).is_ok());
    let ext = Some("chrome-extension://smoke-test");
    let ui = format!("http://{addr}");
    let post = |path: &str, origin: Option<&str>, body: &str| {
        let r = request(&addr, "POST", path, origin, body);
        assert!(r.starts_with("HTTP/1.1 200"), "{path}: {r}");
    };

    // Both pairs alternate colour every one-second candle.
    let start = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64 - 600;
    let close = |k: i64| if k % 2 == 0 { 1.0852 } else { 1.0848 };
    let candle = |asset: &str, k: i64| {
        let close = if k % 2 == 0 { 1.0852 } else { 1.0848 };
        format!("{asset},{k}.0,1.08500\n{asset},{k}.5,{close:.5}\n")
    };
    let history = |asset: &str| format!("history\n{}", (start..start + 590).map(|k| candle(asset, k)).collect::<String>());
    post("/ingest", ext, "assets\nEURUSD_otc,92,1,currency,EUR/USD OTC\nGBPUSD_otc,90,1,currency,GBP/USD OTC\n");
    post("/ingest", ext, &history("EURUSD_otc"));
    post("/ingest", ext, &history("GBPUSD_otc"));
    post("/ingest", ext, &format!("stream\n{}", candle("EURUSD_otc", start + 590)));
    wait_for("EURUSD_otc to go live", || snapshot(&addr).contains(r#""asset":"EURUSD_otc""#));
    post("/api/select", Some(&ui), "asset=EURUSD_otc&tf=1");
    post("/api/settings", Some(&ui), "mode=demo&stakePct=2&auto=1&awake=system");
    wait_for("auto mode", || {
        let s = snapshot(&addr);
        s.contains(r#""tf":1,"#) && s.contains(r#""phase":"live""#) && s.contains(r#""mode":"demo""#) && s.contains(r#""auto":true"#) && s.contains(r#""stakePct":2,"baseAmount":20,"#)
    });
    assert!(snapshot(&addr).contains(r#""awake":"system","awakeOk":"#));

    // Only GBP/USD ticks: auto mode trades it although EUR/USD is the pair on screen, staking 2% of 1000.
    // The order comes once the short wait for other pairs' closes is over.
    post("/ingest", ext, &format!("stream\nGBPUSD_otc,{}.0,1.08500\n", start + 590));
    let orders = request(&addr, "GET", "/bridge/orders", ext, "");
    assert!(orders.starts_with("HTTP/1.1 200"), "{orders}");
    let line = orders.lines().last().unwrap().to_owned();
    let f: Vec<&str> = line.split(',').collect();
    assert_eq!((f[0], f[2], f[4], f[5], f[6]), ("order", "GBPUSD_otc", "20", "1", "demo"), "{line}");
    wait_for("the open auto trade", || snapshot(&addr).contains(r#""open":{"asset":"GBPUSD_otc","tf":1,"#));
    post("/ingest", ext, &format!("stream\nGBPUSD_otc,{}.5,{:.5}\n", start + 590, close(start + 590)));

    // Its next candle settles it, recorded against GBP/USD at its own 90% payout.
    post("/ingest", ext, &format!("stream\n{}", candle("GBPUSD_otc", start + 591)));
    wait_for("the settled auto trade", || {
        let s = snapshot(&addr);
        s.contains(r#""asset":"GBPUSD_otc","tf":1,"source":"feed""#) && s.contains(r#""payout":0.9,"#)
    });
    assert!(!snapshot(&addr).contains(r#""balance":1000,"startBalance":1000,"#));

    // No result ever came from Pocket Option, so the candle close settled it, and the journal says so.
    assert!(snapshot(&addr).contains(r#""poExit":null,"poOutcome":null,"dropped":false"#));

    // Resetting the P&L starts the account over and clears the session's trades, not the journal.
    post("/api/settings", Some(&ui), "resetPnl=1");
    wait_for("the reset account", || {
        let s = snapshot(&addr);
        s.contains(r#""balance":1000,"startBalance":1000,"#) && s.contains(r#""trades":[]"#) && s.contains(r#""journal":[{"#)
    });

    // Auto mode logs every pair's candles, not only the one on screen: GBP/USD's two closes
    // (one traded), and EUR/USD's once it closes a candle too.
    post("/ingest", ext, &format!("stream\n{}", candle("EURUSD_otc", start + 591)));
    wait_for("both pairs' candles in the decision log", || {
        let log = decision_log(&dir);
        let rows = |asset: &str| {
            log.lines().filter(|l| l.contains(r#""type":"candle""#) && l.contains(&format!(r#""asset":"{asset}","tf":1,"#))).count()
        };
        rows("GBPUSD_otc") >= 2
            && rows("EURUSD_otc") >= 1
            && log.lines().any(|l| l.contains(r#""asset":"GBPUSD_otc","tf":1,"#) && l.contains(r#""traded":true,"entry":1.085"#))
    });
}

#[test]
fn follows_a_streaming_pair_when_the_selected_one_stops() {
    let addr = free_addr();
    let dir = std::env::temp_dir().join(format!("daytrade-follow-{}", std::process::id()));
    let child = Command::new(BIN)
        .args(["pocket", "--quiet", "--no-color", "--ui-addr", &addr, "--data-dir"])
        .arg(&dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _running = Running(child, dir.clone());
    wait_for("the UI server", || TcpStream::connect(&addr).is_ok());
    let ext = Some("chrome-extension://smoke-test");
    // Pocket Option's clock runs two hours ahead of this one; that mustn't matter.
    let ahead = || SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64() + 7200.0;
    let tick = |asset: &str| {
        let r = request(&addr, "POST", "/ingest", ext, &format!("stream\n{asset},{:.3},1.08512\n", ahead()));
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
    };
    tick("EURRUB_otc");
    wait_for("EURRUB_otc to be selected", || snapshot(&addr).contains(r#""asset":"EURRUB_otc","tf":60,"assets""#));

    // Its chart is closed in Pocket Option; another pair keeps streaming.
    let start = Instant::now();
    loop {
        tick("CADJPY_otc");
        let s = snapshot(&addr);
        if s.contains(r#""asset":"CADJPY_otc","tf":60,"assets""#) {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(45), "never moved off the stopped pair");
        thread::sleep(Duration::from_millis(1000));
    }
    assert!(start.elapsed() >= Duration::from_secs(25), "switched before the pair had stopped");
}

#[test]
fn balance_can_be_set_or_follow_pocket_option() {
    let addr = free_addr();
    let dir = std::env::temp_dir().join(format!("daytrade-balance-{}", std::process::id()));
    let child = Command::new(BIN)
        .args(["pocket", "--quiet", "--no-color", "--ui-addr", &addr, "--data-dir"])
        .arg(&dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _running = Running(child, dir.clone());
    wait_for("the UI server", || TcpStream::connect(&addr).is_ok());
    let ext = Some("chrome-extension://smoke-test");
    let ui = format!("http://{addr}");
    let post = |path: &str, origin: Option<&str>, body: &str| {
        let r = request(&addr, "POST", path, origin, body);
        assert!(r.starts_with("HTTP/1.1 200"), "{path}: {r}");
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
    post("/ingest", ext, &format!("stream\nEURUSD_otc,{now:.3},1.08512\n"));
    wait_for("a selected pair", || snapshot(&addr).contains(r#""asset":"EURUSD_otc","tf":60,"assets""#));

    // What the bridge reports from the logged-in Pocket Option tab.
    post("/ingest", ext, "balance\n1,52340.5\n0,87.25\n");
    post("/api/settings", Some(&ui), "sync=1&stakePct=1");
    wait_for("the synced demo balance", || {
        let s = snapshot(&addr);
        s.contains(r#""balance":52340.5,"startBalance":52340.5,"sync":true,"poDemo":52340.5,"poReal":87.25"#) && s.contains(r#""baseAmount":523.4,"#)
    });
    post("/ingest", ext, "balance\n1,52863.9\n");
    wait_for("the balance to follow", || snapshot(&addr).contains(r#""balance":52863.9,"startBalance":52340.5,"sync":true"#));

    assert_eq!(std::fs::read_to_string(dir.join("pocket-option-balance.txt")).unwrap(), "87.25\n52863.9\n");

    // Typing a balance goes back to a paper account at that amount.
    post("/api/settings", Some(&ui), "balance=5000");
    wait_for("the paper balance", || snapshot(&addr).contains(r#""balance":5000,"startBalance":5000,"sync":false"#));

    // Chain risk sizes the base so that a whole run of losses (36.2× at ×2.1, 4 steps) costs that share:
    // 10% of 5000 is 500, over 36.2191 is 13.80. Picking a % stake again turns it off.
    post("/api/settings", Some(&ui), "chainRisk=10");
    wait_for("the chain-sized stake", || {
        let s = snapshot(&addr);
        s.contains(r#""stakePct":0,"baseAmount":13.8,"chainRisk":10,"chainMult":36.219"#) && s.contains(r#""nextStake":13.8,"#)
    });
    post("/api/settings", Some(&ui), "stakePct=2");
    wait_for("the % stake again", || snapshot(&addr).contains(r#""stakePct":2,"baseAmount":100,"chainRisk":0,"#));
}

#[test]
fn auto_mode_keeps_to_its_pair_list_and_stays_on_a_losing_pair() {
    let addr = free_addr();
    let dir = std::env::temp_dir().join(format!("daytrade-hold-{}", std::process::id()));
    let child = Command::new(BIN)
        .args(["pocket", "--quiet", "--no-color", "--ui-addr", &addr, "--data-dir"])
        .arg(&dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _running = Running(child, dir.clone());
    wait_for("the UI server", || TcpStream::connect(&addr).is_ok());
    let ext = Some("chrome-extension://smoke-test");
    let ui = format!("http://{addr}");
    let post = |path: &str, origin: Option<&str>, body: &str| {
        let r = request(&addr, "POST", path, origin, body);
        assert!(r.starts_with("HTTP/1.1 200"), "{path}: {r}");
    };
    let orders = || {
        let r = request(&addr, "GET", "/bridge/orders", ext, "");
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        r.split("\r\n\r\n").nth(1).unwrap().lines().map(str::to_owned).collect::<Vec<_>>()
    };

    // Both pairs alternate colour every one-second candle; `flip` breaks the pattern once.
    let start = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64 - 600;
    let close = |k: i64| if k % 2 == 0 { 1.0852 } else { 1.0848 };
    let candle = |asset: &str, k: i64| format!("{asset},{k}.0,1.08500\n{asset},{k}.5,{:.5}\n", close(k));
    let flip = |asset: &str, k: i64| format!("{asset},{k}.0,1.08500\n{asset},{k}.5,{:.5}\n", close(k - 1));
    let history = |asset: &str| format!("history\n{}", (start..start + 590).map(|k| candle(asset, k)).collect::<String>());
    post("/ingest", ext, "assets\nEURUSD_otc,92,1,currency,EUR/USD OTC\nGBPUSD_otc,92,1,currency,GBP/USD OTC\n");
    post("/ingest", ext, &history("EURUSD_otc"));
    post("/ingest", ext, &history("GBPUSD_otc"));
    post("/ingest", ext, &format!("stream\nEURUSD_otc,{}.0,1.08500\n", start + 589));
    wait_for("EURUSD_otc to go live", || snapshot(&addr).contains(r#""asset":"EURUSD_otc","tf""#));
    post("/api/select", Some(&ui), "asset=EURUSD_otc&tf=1");
    post("/api/settings", Some(&ui), "mode=demo&stake=5&auto=1&autoList=GBPUSD_otc&chainPair=stay");
    wait_for("auto mode limited to GBP/USD, staying on a losing pair", || {
        let s = snapshot(&addr);
        s.contains(r#""tf":1,"#) && s.contains(r#""phase":"live""#) && s.contains(r#""autoList":["GBPUSD_otc"]"#) && s.contains(r#""chainPair":"stay""#)
    });

    // EUR/USD signals first but isn't on the list; GBP/USD is traded, and its candle breaks the pattern.
    post("/ingest", ext, &format!("stream\n{}", candle("EURUSD_otc", start + 590)));
    post("/ingest", ext, &format!("stream\n{}", flip("GBPUSD_otc", start + 590)));
    let first = orders();
    assert!(first.iter().all(|l| l.contains(",GBPUSD_otc,")) && first.len() == 1, "{first:?}");
    // Pocket Option settles it as a loss too; its result is what sizes the next stake.
    let req = first[0].split(',').nth(1).unwrap();
    post("/ingest", ext, &format!("orders\nclosed,{req},deal-1,-5,1.0848\n"));

    // All pairs allowed again. Paused, the loss settles without a new trade.
    post("/api/settings", Some(&ui), "autoList=&paused=1");
    post("/ingest", ext, &format!("stream\nGBPUSD_otc,{}.0,1.08500\n", start + 591));
    wait_for("the loss to be held on GBP/USD", || {
        let s = snapshot(&addr);
        s.contains(r#""heldOn":"GBPUSD_otc","autoList":[]"#) && s.contains(r#""outcome":"LOSS""#)
    });

    // EUR/USD signals first again, but the multiplied trade waits for GBP/USD.
    post("/api/settings", Some(&ui), "paused=0");
    wait_for("unpaused", || snapshot(&addr).contains(r#""paused":false"#));
    post("/ingest", ext, &format!("stream\nEURUSD_otc,{}.0,1.08500\n", start + 591));
    post("/ingest", ext, &format!("stream\nGBPUSD_otc,{}.5,{:.5}\nGBPUSD_otc,{}.0,1.08500\n", start + 591, close(start + 591), start + 592));
    let next = orders();
    assert!(!next.is_empty() && next.iter().all(|l| l.contains(",GBPUSD_otc,") && l.contains(",10.5,")), "{next:?}");
}

#[test]
fn any_pair_takes_the_multiplied_step_by_default() {
    let addr = free_addr();
    let dir = std::env::temp_dir().join(format!("daytrade-anypair-{}", std::process::id()));
    let child = Command::new(BIN)
        .args(["pocket", "--quiet", "--no-color", "--ui-addr", &addr, "--data-dir"])
        .arg(&dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _running = Running(child, dir.clone());
    wait_for("the UI server", || TcpStream::connect(&addr).is_ok());
    let ext = Some("chrome-extension://smoke-test");
    let ui = format!("http://{addr}");
    let post = |path: &str, origin: Option<&str>, body: &str| {
        let r = request(&addr, "POST", path, origin, body);
        assert!(r.starts_with("HTTP/1.1 200"), "{path}: {r}");
    };
    let orders = || {
        let r = request(&addr, "GET", "/bridge/orders", ext, "");
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        r.split("\r\n\r\n").nth(1).unwrap().lines().map(str::to_owned).collect::<Vec<_>>()
    };
    let start = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64 - 600;
    let close = |k: i64| if k % 2 == 0 { 1.0852 } else { 1.0848 };
    let candle = |asset: &str, k: i64| format!("{asset},{k}.0,1.08500\n{asset},{k}.5,{:.5}\n", close(k));
    let flip = |asset: &str, k: i64| format!("{asset},{k}.0,1.08500\n{asset},{k}.5,{:.5}\n", close(k - 1));
    let history = |asset: &str| format!("history\n{}", (start..start + 590).map(|k| candle(asset, k)).collect::<String>());
    post("/ingest", ext, "assets\nEURUSD_otc,92,1,currency,EUR/USD OTC\nGBPUSD_otc,92,1,currency,GBP/USD OTC\n");
    post("/ingest", ext, &history("EURUSD_otc"));
    post("/ingest", ext, &history("GBPUSD_otc"));
    post("/ingest", ext, &format!("stream\nEURUSD_otc,{}.0,1.08500\n", start + 589));
    wait_for("EURUSD_otc to go live", || snapshot(&addr).contains(r#""asset":"EURUSD_otc","tf""#));
    post("/api/select", Some(&ui), "asset=EURUSD_otc&tf=1");
    post("/api/settings", Some(&ui), "mode=demo&stake=5&auto=1");
    wait_for("auto mode", || {
        let s = snapshot(&addr);
        s.contains(r#""tf":1,"#) && s.contains(r#""phase":"live""#) && s.contains(r#""auto":true"#) && s.contains(r#""chainPair":"any""#)
    });

    // GBP/USD signals first and loses, on paper and on Pocket Option.
    post("/ingest", ext, &format!("stream\n{}", flip("GBPUSD_otc", start + 590)));
    let first = orders();
    assert!(first.len() == 1 && first[0].contains(",GBPUSD_otc,") && first[0].contains(",5,"), "{first:?}");
    let req = first[0].split(',').nth(1).unwrap();
    post("/ingest", ext, &format!("orders\nclosed,{req},deal-1,-5,1.0848\n"));
    // Paused over the settlement, so GBP/USD's own next signal doesn't take the step first.
    post("/api/settings", Some(&ui), "paused=1");
    wait_for("the pause", || snapshot(&addr).contains(r#""paused":true"#));
    post("/ingest", ext, &format!("stream\nGBPUSD_otc,{}.0,1.08500\n", start + 591));
    wait_for("the loss", || {
        let s = snapshot(&addr);
        s.contains(r#""outcome":"LOSS""#) && s.contains(r#""nextStake":10.5,"#) && s.contains(r#""heldOn":null"#)
    });
    post("/api/settings", Some(&ui), "paused=0");
    wait_for("unpaused", || snapshot(&addr).contains(r#""paused":false"#));

    // EUR/USD signals next and takes the multiplied step, instead of waiting for GBP/USD.
    post("/ingest", ext, &format!("stream\n{}", candle("EURUSD_otc", start + 590)));
    let next = orders();
    assert!(next.len() == 1 && next[0].contains(",EURUSD_otc,") && next[0].contains(",10.5,"), "{next:?}");
}

#[test]
fn multiplied_steps_need_the_chain_payout() {
    let addr = free_addr();
    let dir = std::env::temp_dir().join(format!("daytrade-chainpay-{}", std::process::id()));
    let child = Command::new(BIN)
        .args(["pocket", "--quiet", "--no-color", "--ui-addr", &addr, "--data-dir"])
        .arg(&dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _running = Running(child, dir.clone());
    wait_for("the UI server", || TcpStream::connect(&addr).is_ok());
    let ext = Some("chrome-extension://smoke-test");
    let ui = format!("http://{addr}");
    let post = |path: &str, origin: Option<&str>, body: &str| {
        let r = request(&addr, "POST", path, origin, body);
        assert!(r.starts_with("HTTP/1.1 200"), "{path}: {r}");
    };
    let orders = || {
        let r = request(&addr, "GET", "/bridge/orders", ext, "");
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        r.split("\r\n\r\n").nth(1).unwrap().lines().map(str::to_owned).collect::<Vec<_>>()
    };
    let start = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64 - 600;
    let close = |k: i64| if k % 2 == 0 { 1.0852 } else { 1.0848 };
    let candle = |asset: &str, k: i64| format!("{asset},{k}.0,1.08500\n{asset},{k}.5,{:.5}\n", close(k));
    let flip = |asset: &str, k: i64| format!("{asset},{k}.0,1.08500\n{asset},{k}.5,{:.5}\n", close(k - 1));
    let history = |asset: &str| format!("history\n{}", (start..start + 590).map(|k| candle(asset, k)).collect::<String>());
    // EUR/USD pays 88%: enough for a base trade, not for a multiplied step (90% by default). GBP/USD pays 92%.
    post("/ingest", ext, "assets\nEURUSD_otc,88,1,currency,EUR/USD OTC\nGBPUSD_otc,92,1,currency,GBP/USD OTC\n");
    post("/ingest", ext, &history("EURUSD_otc"));
    post("/ingest", ext, &history("GBPUSD_otc"));
    post("/ingest", ext, &format!("stream\nEURUSD_otc,{}.0,1.08500\nGBPUSD_otc,{}.0,1.08500\n", start + 589, start + 589));
    wait_for("EURUSD_otc to go live", || snapshot(&addr).contains(r#""asset":"EURUSD_otc","tf""#));
    post("/api/select", Some(&ui), "asset=EURUSD_otc&tf=1");
    post("/api/settings", Some(&ui), "mode=demo&stake=5&mult=2.1&auto=1&autoPick=first");
    wait_for("auto mode", || {
        let s = snapshot(&addr);
        s.contains(r#""tf":1,"#) && s.contains(r#""phase":"live""#) && s.contains(r#""auto":true"#) && s.contains(r#""chainMinPayout":0.9,"#)
    });

    // GBP/USD signals first and loses: the next trade is a multiplied step.
    post("/ingest", ext, &format!("stream\n{}", flip("GBPUSD_otc", start + 590)));
    let first = orders();
    assert!(first.len() == 1 && first[0].contains(",GBPUSD_otc,") && first[0].contains(",5,"), "{first:?}");
    let req = first[0].split(',').nth(1).unwrap();
    post("/ingest", ext, &format!("orders\nclosed,{req},deal-1,-5,1.0848\n"));
    post("/api/settings", Some(&ui), "paused=1");
    wait_for("the pause", || snapshot(&addr).contains(r#""paused":true"#));
    post("/ingest", ext, &format!("stream\nGBPUSD_otc,{}.0,1.08500\n", start + 591));
    wait_for("the loss", || {
        let s = snapshot(&addr);
        s.contains(r#""outcome":"LOSS""#) && s.contains(r#""inRun":true"#) && s.contains(r#""nextStake":10.5,"#)
    });
    post("/api/settings", Some(&ui), "paused=0");
    wait_for("unpaused", || snapshot(&addr).contains(r#""paused":false"#));

    // EUR/USD (88%) signals while GBP/USD (92%) is streaming: the step waits for a pair paying enough.
    post("/ingest", ext, &format!("stream\n{}", candle("EURUSD_otc", start + 590)));
    thread::sleep(Duration::from_millis(300));
    let s = snapshot(&addr);
    assert!(s.matches(r#""requestId""#).count() == 1 && s.contains(r#""canTrade":false"#), "{s}");
    // GBP/USD signals: it takes the multiplied step.
    post("/ingest", ext, &format!("stream\nGBPUSD_otc,{}.5,{:.5}\nGBPUSD_otc,{}.0,1.08500\n", start + 591, close(start + 591), start + 592));
    let next = orders();
    assert!(next.len() == 1 && next[0].contains(",GBPUSD_otc,") && next[0].contains(",10.5,"), "{next:?}");
    let req = next[0].split(',').nth(1).unwrap();
    post("/ingest", ext, &format!("orders\nclosed,{req},deal-2,-10.5,1.0848\n"));

    // With only EUR/USD on screen (auto off), nothing pays the chain payout: the run ends and the
    // trade goes in at the base amount.
    post("/api/settings", Some(&ui), "paused=1&auto=0");
    post("/ingest", ext, &format!("stream\nGBPUSD_otc,{}.5,{:.5}\nGBPUSD_otc,{}.0,1.08500\n", start + 592, close(start + 592), start + 593));
    wait_for("the second loss", || {
        let s = snapshot(&addr);
        s.matches(r#""outcome":"LOSS""#).count() >= 4 && s.contains(r#""nextStake":22.05,"#) && s.contains(r#""auto":false"#)
    });
    post("/api/settings", Some(&ui), "paused=0");
    wait_for("unpaused again", || snapshot(&addr).contains(r#""paused":false"#) && snapshot(&addr).contains(r#""canTrade":true"#));
    post("/ingest", ext, &format!("stream\n{}", candle("EURUSD_otc", start + 591)));
    let base = orders();
    assert!(base.len() == 1 && base[0].contains(",EURUSD_otc,") && base[0].contains(",5,"), "{base:?}");
    wait_for("the run to have ended", || {
        let s = snapshot(&addr);
        s.contains(r#""open":{"asset":"EURUSD_otc","#) && s.contains(r#""inRun":false"#) && s.contains(r#""nextStake":5,"#)
    });
}

#[test]
fn daily_loss_caps_pause_for_the_day() {
    let addr = free_addr();
    let dir = std::env::temp_dir().join(format!("daytrade-daycap-{}", std::process::id()));
    let child = Command::new(BIN)
        .args(["pocket", "--quiet", "--no-color", "--ui-addr", &addr, "--data-dir"])
        .arg(&dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _running = Running(child, dir.clone());
    wait_for("the UI server", || TcpStream::connect(&addr).is_ok());
    let ext = Some("chrome-extension://smoke-test");
    let ui = format!("http://{addr}");
    let post = |path: &str, origin: Option<&str>, body: &str| {
        let r = request(&addr, "POST", path, origin, body);
        assert!(r.starts_with("HTTP/1.1 200"), "{path}: {r}");
    };
    let orders = || {
        let r = request(&addr, "GET", "/bridge/orders", ext, "");
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        r.split("\r\n\r\n").nth(1).unwrap().lines().map(str::to_owned).collect::<Vec<_>>()
    };
    let start = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64 - 600;
    let close = |k: i64| if k % 2 == 0 { 1.0852 } else { 1.0848 };
    let candle = |k: i64| format!("EURUSD_otc,{k}.0,1.08500\nEURUSD_otc,{k}.5,{:.5}\n", close(k));
    post("/ingest", ext, "assets\nEURUSD_otc,92,1,currency,EUR/USD OTC\n");
    post("/ingest", ext, &format!("history\n{}", (start..start + 590).map(candle).collect::<String>()));
    post("/ingest", ext, &format!("stream\n{}", candle(start + 590)));
    wait_for("EURUSD_otc to go live", || snapshot(&addr).contains(r#""asset":"EURUSD_otc""#));
    post("/api/select", Some(&ui), "asset=EURUSD_otc&tf=1");
    post("/api/settings", Some(&ui), "mode=demo&stake=5&mult=2.1&dailyLossLimit=4");
    wait_for("the daily loss limit", || {
        let s = snapshot(&addr);
        s.contains(r#""tf":1,"#) && s.contains(r#""phase":"live""#) && s.contains(r#""dailyLossLimit":4,"#)
    });

    // One loss of 5 reaches the limit: trading pauses for the day, and says so in the banner.
    post("/ingest", ext, &format!("stream\n{}", candle(start + 591)));
    let first = orders();
    let req = first[0].split(',').nth(1).unwrap();
    post("/ingest", ext, &format!("orders\nclosed,{req},deal-1,-5,1.0849\n"));
    post("/ingest", ext, &format!("stream\n{}", candle(start + 592)));
    wait_for("the pause", || {
        let s = snapshot(&addr);
        s.contains(r#""paused":true"#) && s.contains(r#""dailyStop":true"#) && s.contains("paused by the daily loss limit: lost 5.00 today, the limit is 4.00")
    });
    post("/ingest", ext, &format!("stream\n{}", candle(start + 593)));
    thread::sleep(Duration::from_millis(300));
    assert_eq!(snapshot(&addr).matches(r#""requestId""#).count(), 1, "no order while paused for the day");
    assert!(std::fs::read_to_string(dir.join("run.txt")).unwrap().contains("\t-5\t0\n"));

    // Continue resumes the day. With the loss limit off and one full chain allowed, the run of two
    // losses (×2.1, 1 step) is a full chain lost, which pauses again.
    post("/api/settings", Some(&ui), "paused=0&dailyLossLimit=0&chainLossLimit=1&martingale=1");
    wait_for("the chain loss limit", || {
        let s = snapshot(&addr);
        s.contains(r#""paused":false"#) && s.contains(r#""dailyStop":false"#) && s.contains(r#""chainLossLimit":1,"#) && s.contains(r#""steps":1,"#)
    });
    post("/ingest", ext, &format!("stream\n{}", candle(start + 594)));
    let next = orders();
    assert!(next.len() == 1 && next[0].contains(",10.5,"), "{next:?}");
    let req = next[0].split(',').nth(1).unwrap();
    post("/ingest", ext, &format!("orders\nclosed,{req},deal-2,-10.5,1.0849\n"));
    post("/ingest", ext, &format!("stream\n{}", candle(start + 595)));
    wait_for("the chain pause", || {
        let s = snapshot(&addr);
        s.contains(r#""dailyStop":true"#) && s.contains("paused by the chain loss limit: 1 full run of losses today, the limit is 1") && s.contains(r#""dayChainsLost":1,"#)
    });
    post("/ingest", ext, &format!("stream\n{}", candle(start + 596)));
    thread::sleep(Duration::from_millis(300));
    assert_eq!(snapshot(&addr).matches(r#""requestId""#).count(), 2, "no order after the chain loss limit");
}

#[test]
fn calibrate_writes_the_bars_the_app_then_uses() {
    let dir = std::env::temp_dir().join(format!("daytrade-calibrate-{}", std::process::id()));
    let out = Command::new(BIN)
        .args(["calibrate", "--runs", "2", "--candles", "300", "--data-dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("99% bars on random walks") && text.contains("1m       *") && text.contains("written to"), "{text}");
    let file = std::fs::read_to_string(dir.join("calibration.txt")).unwrap();
    assert!(file.starts_with("# daytrade-assist calibration v1 half-life 400"), "{file}");
    // Six timeframes, two z values each, for the default profile.
    assert_eq!(file.lines().filter(|l| !l.starts_with('#')).count(), 12, "{file}");

    // The app picks the file up and says so; its rules now need the calibrated bar, not just break-even.
    let addr = free_addr();
    let start_app = |extra: &[&str]| {
        Command::new(BIN)
            .args(["pocket", "--quiet", "--no-color", "--ui-addr", &addr, "--data-dir"])
            .arg(&dir)
            .args(extra)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    let ext = Some("chrome-extension://smoke-test");
    let first = Kill(start_app(&[]));
    wait_for("the UI server", || TcpStream::connect(&addr).is_ok());
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
    let mut history = String::from("history\n");
    for i in 0..3600 {
        let t = now - 3600.0 + i as f64;
        history.push_str(&format!("EURUSD_otc,{t:.3},{:.5}\n", 1.085 + (i % 97) as f64 * 1e-5));
    }
    assert!(request(&addr, "POST", "/ingest", ext, &history).starts_with("HTTP/1.1 200"));
    wait_for("the calibration in the Training tab", || {
        let s = snapshot(&addr);
        s.contains(r#""calibration":"Calibrated under an hour ago: 2 random walks × 300 candles per timeframe, 0 pairs with their own profile""#)
    });
    let s = snapshot(&addr);
    let need = s.split(r#""tf":60,"candles":"#).nth(1).and_then(|r| r.split(r#""need":"#).nth(1)).and_then(|r| r.split(',').next()).and_then(|n| n.parse::<f64>().ok());
    assert!(need.is_some_and(|n| n > 0.53), "the 1m bar should be above break-even: {need:?}");
    drop(first);

    let second = start_app(&["--no-calibration"]);
    let _running = Running(second, dir.clone());
    wait_for("the UI server again", || TcpStream::connect(&addr).is_ok());
    wait_for("calibration off", || {
        let _ = request(&addr, "POST", "/ingest", ext, &format!("stream\nEURUSD_otc,{:.3},1.08512\n", now + 1.0));
        snapshot(&addr).contains(r#""calibration":"Calibration off (--no-calibration)"#)
    });
}

#[test]
fn auto_mode_picks_the_highest_payout_among_pairs_closing_together() {
    let addr = free_addr();
    let dir = std::env::temp_dir().join(format!("daytrade-pick-{}", std::process::id()));
    let child = Command::new(BIN)
        .args(["pocket", "--quiet", "--no-color", "--ui-addr", &addr, "--data-dir"])
        .arg(&dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _running = Running(child, dir.clone());
    wait_for("the UI server", || TcpStream::connect(&addr).is_ok());
    let ext = Some("chrome-extension://smoke-test");
    let ui = format!("http://{addr}");
    let post = |path: &str, origin: Option<&str>, body: &str| {
        let r = request(&addr, "POST", path, origin, body);
        assert!(r.starts_with("HTTP/1.1 200"), "{path}: {r}");
    };
    let orders = || {
        let r = request(&addr, "GET", "/bridge/orders", ext, "");
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        r.split("\r\n\r\n").nth(1).unwrap().lines().map(str::to_owned).collect::<Vec<_>>()
    };
    let start = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64 - 600;
    let close = |k: i64| if k % 2 == 0 { 1.0852 } else { 1.0848 };
    let candle = |asset: &str, k: i64| format!("{asset},{k}.0,1.08500\n{asset},{k}.5,{:.5}\n", close(k));
    let history = |asset: &str| format!("history\n{}", (start..start + 590).map(|k| candle(asset, k)).collect::<String>());
    // GBP/USD pays less than EUR/USD.
    post("/ingest", ext, "assets\nEURUSD_otc,92,1,currency,EUR/USD OTC\nGBPUSD_otc,90,1,currency,GBP/USD OTC\n");
    post("/ingest", ext, &history("EURUSD_otc"));
    post("/ingest", ext, &history("GBPUSD_otc"));
    post("/ingest", ext, &format!("stream\nEURUSD_otc,{}.0,1.08500\n", start + 589));
    wait_for("EURUSD_otc to go live", || snapshot(&addr).contains(r#""asset":"EURUSD_otc","tf""#));
    post("/api/select", Some(&ui), "asset=EURUSD_otc&tf=1");
    post("/api/settings", Some(&ui), "mode=demo&stake=5&auto=1");
    wait_for("auto mode", || {
        let s = snapshot(&addr);
        s.contains(r#""tf":1,"#) && s.contains(r#""phase":"live""#) && s.contains(r#""auto":true"#) && s.contains(r#""autoPick":"payout""#)
    });

    // GBP/USD's candle closes first, EUR/USD's right after: the trade goes to the 92% pair.
    post("/ingest", ext, &format!("stream\n{}{}", candle("GBPUSD_otc", start + 590), candle("EURUSD_otc", start + 590)));
    let first = orders();
    assert!(first.len() == 1 && first[0].contains(",EURUSD_otc,"), "{first:?}");
    let req = first[0].split(',').nth(1).unwrap();
    post("/ingest", ext, &format!("orders\nclosed,{req},deal-1,4.6,1.0852\n"));

    // Picking the first pair to signal instead: GBP/USD closes first and gets it.
    post("/api/settings", Some(&ui), "paused=1&autoPick=first");
    wait_for("the setting", || snapshot(&addr).contains(r#""autoPick":"first""#));
    post("/ingest", ext, &format!("stream\nEURUSD_otc,{}.0,1.08500\n", start + 591));
    wait_for("the first trade to settle", || snapshot(&addr).contains(r#""outcome":"WIN""#));
    post("/api/settings", Some(&ui), "paused=0");
    wait_for("unpaused", || snapshot(&addr).contains(r#""paused":false"#));
    post("/ingest", ext, &format!("stream\nGBPUSD_otc,{}.0,1.08500\nEURUSD_otc,{}.5,{:.5}\n", start + 591, start + 591, close(start + 591)));
    let next = orders();
    assert!(next.len() == 1 && next[0].contains(",GBPUSD_otc,"), "{next:?}");
}

#[test]
fn auto_mode_trades_the_best_of_the_scanned_pairs() {
    let addr = free_addr();
    let dir = std::env::temp_dir().join(format!("daytrade-scan-{}", std::process::id()));
    let child = Command::new(BIN)
        .args(["pocket", "--quiet", "--no-color", "--ui-addr", &addr, "--data-dir"])
        .arg(&dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _running = Running(child, dir.clone());
    wait_for("the UI server", || TcpStream::connect(&addr).is_ok());
    let ext = Some("chrome-extension://smoke-test");
    let ui = format!("http://{addr}");
    let post = |path: &str, origin: Option<&str>, body: &str| {
        let r = request(&addr, "POST", path, origin, body);
        assert!(r.starts_with("HTTP/1.1 200"), "{path}: {r}");
    };
    let orders = || {
        let r = request(&addr, "GET", "/bridge/orders", ext, "");
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        r.split("\r\n\r\n").nth(1).unwrap().lines().map(str::to_owned).collect::<Vec<_>>()
    };
    let start = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64 - 600;
    // GBP/USD and AUD/USD alternate colour every candle. EUR/USD repeats a colour one candle in
    // ten, so the rule that fades the last candle is right less often there.
    let close = |asset: &str, k: i64| {
        let i = k - start;
        let flips = if asset == "EURUSD_otc" { i + (i + 5) / 10 } else { i };
        if flips % 2 == 0 { 1.0852 } else { 1.0848 }
    };
    let candle = |asset: &str, k: i64| format!("{asset},{k}.0,1.08500\n{asset},{k}.5,{:.5}\n", close(asset, k));
    let history = |asset: &str| format!("history\n{}", (start..start + 590).map(|k| candle(asset, k)).collect::<String>());
    let pairs = ["EURUSD_otc", "GBPUSD_otc", "AUDUSD_otc"];
    post("/ingest", ext, "assets\nEURUSD_otc,92,1,currency,EUR/USD OTC\nGBPUSD_otc,90,1,currency,GBP/USD OTC\nAUDUSD_otc,88,1,currency,AUD/USD OTC\n");
    for pair in pairs {
        post("/ingest", ext, &history(pair));
    }
    post("/ingest", ext, &format!("stream\nEURUSD_otc,{}.0,1.08500\n", start + 589));
    wait_for("EURUSD_otc to go live", || snapshot(&addr).contains(r#""asset":"EURUSD_otc","tf""#));
    post("/api/select", Some(&ui), "asset=EURUSD_otc&tf=1");
    post("/api/settings", Some(&ui), "mode=demo&stake=5&auto=1&autoScan=1&autoPick=best");
    wait_for("auto mode on the scanned pairs", || {
        let s = snapshot(&addr);
        s.contains(r#""tf":1,"#) && s.contains(r#""phase":"live""#) && s.contains(r#""auto":true"#) && s.contains(r#""autoPick":"best","scanPayout":0.9,"autoScan":true"#)
    });

    // All three close together. EUR/USD pays the most, but GBP/USD's steadier record is worth more.
    post("/ingest", ext, &format!("stream\n{}", pairs.map(|p| candle(p, start + 590)).concat()));
    let first = orders();
    assert!(first.len() == 1 && first[0].contains(",GBPUSD_otc,"), "{first:?}");

    // The scan ranks the two pairs paying 90% or more, GBP/USD first, and leaves out the 88% pair.
    wait_for("the scan", || {
        let s = snapshot(&addr);
        let scan = s.split(r#""scan":"#).nth(1).and_then(|x| x.split(r#","orders":"#).next()).unwrap_or_default().to_owned();
        scan.starts_with(r#"{"tf":1,"minPayout":0.9,"rows":[{"asset":"GBPUSD_otc","payout":0.9,"side":""#)
            && scan.contains(r#"{"asset":"EURUSD_otc","payout":0.92,"side":""#)
            && !scan.contains("AUDUSD_otc")
    });
    let req = first[0].split(',').nth(1).unwrap();
    post("/ingest", ext, &format!("orders\nclosed,{req},deal-1,4.5,1.0852\n"));

    // AUD/USD signals first, but at 88% it isn't one of the scanned pairs: the trade goes to GBP/USD.
    post("/api/settings", Some(&ui), "paused=1&autoPick=first");
    wait_for("the setting", || snapshot(&addr).contains(r#""autoPick":"first""#));
    post("/ingest", ext, &format!("stream\nGBPUSD_otc,{}.0,1.08500\n", start + 591));
    wait_for("the first trade to settle", || snapshot(&addr).contains(r#""outcome":"WIN""#));
    post("/api/settings", Some(&ui), "paused=0");
    wait_for("unpaused", || snapshot(&addr).contains(r#""paused":false"#));
    post(
        "/ingest",
        ext,
        &format!("stream\nGBPUSD_otc,{}.5,{:.5}\n{}{}", start + 591, close("GBPUSD_otc", start + 591), candle("AUDUSD_otc", start + 592), candle("GBPUSD_otc", start + 592)),
    );
    let next = orders();
    assert!(next.len() == 1 && next[0].contains(",GBPUSD_otc,"), "{next:?}");
}

#[test]
fn bounce_entry_enters_on_a_tick_against_the_trade() {
    let addr = free_addr();
    let dir = std::env::temp_dir().join(format!("daytrade-bounce-{}", std::process::id()));
    let child = Command::new(BIN)
        .args(["pocket", "--quiet", "--no-color", "--ui-addr", &addr, "--data-dir"])
        .arg(&dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _running = Running(child, dir.clone());
    wait_for("the UI server", || TcpStream::connect(&addr).is_ok());
    let ext = Some("chrome-extension://smoke-test");
    let ui = format!("http://{addr}");
    let post = |path: &str, origin: Option<&str>, body: &str| {
        let r = request(&addr, "POST", path, origin, body);
        assert!(r.starts_with("HTTP/1.1 200"), "{path}: {r}");
    };
    let orders = || {
        let r = request(&addr, "GET", "/bridge/orders", ext, "");
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        r.split("\r\n\r\n").nth(1).unwrap().lines().map(str::to_owned).collect::<Vec<_>>()
    };
    // An even start, so candle k is up when k is even: the fade rule says PUT after an up candle.
    let start = (SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64 - 600) & !1;
    let close = |k: i64| if k % 2 == 0 { 1.0852 } else { 1.0848 };
    let candle = |k: i64| format!("EURUSD_otc,{k}.0,1.08500\nEURUSD_otc,{k}.5,{:.5}\n", close(k));
    post("/ingest", ext, "assets\nEURUSD_otc,92,1,currency,EUR/USD OTC\n");
    post("/ingest", ext, &format!("history\n{}", (start..start + 590).map(candle).collect::<String>()));
    post("/ingest", ext, &format!("stream\n{}", candle(start + 590)));
    wait_for("EURUSD_otc to go live", || snapshot(&addr).contains(r#""asset":"EURUSD_otc""#));
    post("/api/select", Some(&ui), "asset=EURUSD_otc&tf=1");
    post("/api/settings", Some(&ui), "mode=demo&stake=5&bounceWaitMs=-1&bounceMiss=skip");
    wait_for("bounce entry on", || {
        let s = snapshot(&addr);
        s.contains(r#""tf":1,"#) && s.contains(r#""phase":"live""#) && s.contains(r#""bounceWaitMs":-1,"bounceMiss":"skip""#)
    });

    // Candle 590 (up) closes at 591.0: PUT. The only tick inside the window goes down, never against
    // a PUT, so with "skip" nothing is placed; 592.0 ends the wait and closes candle 591 (down): CALL.
    post("/ingest", ext, &format!("stream\n{}", candle(start + 591)));
    thread::sleep(Duration::from_millis(300));
    assert_eq!(snapshot(&addr).matches(r#""requestId""#).count(), 0, "no order without a tick against the trade");
    // A tick down against the CALL 200 ms in: the trade enters there, marked as a bounce.
    post("/ingest", ext, &format!("stream\nEURUSD_otc,{}.0,1.08500\nEURUSD_otc,{}.2,1.08490\n", start + 592, start + 592));
    let first = orders();
    assert!(first.len() == 1 && first[0].contains(",EURUSD_otc,call,5,"), "{first:?}");
    wait_for("the bounced order", || snapshot(&addr).contains(r#""entryWait":200,"bounced":true,"status":"sent""#));
    let req = first[0].split(',').nth(1).unwrap();
    post("/ingest", ext, &format!("orders\nclosed,{req},deal-1,4.6,1.0852\n"));
    post("/ingest", ext, &format!("stream\nEURUSD_otc,{}.5,{:.5}\n", start + 592, close(start + 592)));

    // Entering at the end of the wait instead: the trade goes in on the last tick before it.
    post("/api/settings", Some(&ui), "bounceMiss=place");
    wait_for("place on a miss", || snapshot(&addr).contains(r#""bounceMiss":"place""#));
    post("/ingest", ext, &format!("stream\n{}", candle(start + 593)));
    wait_for("the first trade to settle", || snapshot(&addr).contains(r#""entryWait":200,"bounced":true"#) && snapshot(&addr).contains(r#""outcome":"WIN""#));
    post("/ingest", ext, &format!("stream\nEURUSD_otc,{}.0,1.08500\n", start + 594));
    let next = orders();
    assert!(next.len() == 1, "{next:?}");
    wait_for("the placed order", || snapshot(&addr).contains(r#""entryWait":500,"bounced":false,"status":"sent""#));
}

#[test]
fn the_multiplier_follows_what_pocket_option_paid() {
    let addr = free_addr();
    let dir = std::env::temp_dir().join(format!("daytrade-results-{}", std::process::id()));
    let child = Command::new(BIN)
        .args(["pocket", "--quiet", "--no-color", "--ui-addr", &addr, "--data-dir"])
        .arg(&dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _running = Running(child, dir.clone());
    wait_for("the UI server", || TcpStream::connect(&addr).is_ok());
    let ext = Some("chrome-extension://smoke-test");
    let ui = format!("http://{addr}");
    let post = |path: &str, origin: Option<&str>, body: &str| {
        let r = request(&addr, "POST", path, origin, body);
        assert!(r.starts_with("HTTP/1.1 200"), "{path}: {r}");
    };
    let order = || {
        let r = request(&addr, "GET", "/bridge/orders", ext, "");
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        let lines: Vec<String> = r.split("\r\n\r\n").nth(1).unwrap().lines().map(str::to_owned).collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        let f: Vec<String> = lines[0].split(',').map(str::to_owned).collect();
        (f[1].clone(), f[4].clone())
    };

    // One-second candles that alternate colour: every paper trade wins.
    let start = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64 - 600;
    let close = |k: i64| if k % 2 == 0 { 1.0852 } else { 1.0848 };
    let candle = |k: i64| format!("EURUSD_otc,{k}.0,1.08500\nEURUSD_otc,{k}.5,{:.5}\n", close(k));
    post("/ingest", ext, "assets\nEURUSD_otc,92,1,currency,EUR/USD OTC\n");
    post("/ingest", ext, &format!("history\n{}", (start..start + 590).map(candle).collect::<String>()));
    post("/ingest", ext, &format!("stream\n{}", candle(start + 590)));
    wait_for("EURUSD_otc to go live", || snapshot(&addr).contains(r#""asset":"EURUSD_otc""#));
    post("/api/select", Some(&ui), "asset=EURUSD_otc&tf=1");
    post("/api/settings", Some(&ui), "mode=demo&stake=5&mult=2.1");
    wait_for("demo trading on 1s candles", || {
        let s = snapshot(&addr);
        s.contains(r#""tf":1,"#) && s.contains(r#""phase":"live""#) && s.contains(r#""mode":"demo""#) && s.contains(r#""stake":5,"#)
    });

    // Paper wins, but Pocket Option settled it as a loss: the next stake is multiplied.
    post("/ingest", ext, &format!("stream\n{}", candle(start + 591)));
    let (req, amount) = order();
    assert_eq!(amount, "5");
    post("/ingest", ext, &format!("orders\nopened,{req},deal-1,1.085\nclosed,{req},deal-1,-5,1.0849\n"));
    post("/ingest", ext, &format!("stream\n{}", candle(start + 592)));
    let (req, amount) = order();
    assert_eq!(amount, "10.5");

    // Pocket Option refuses the amount: no trade happened, so it isn't booked and the run ends.
    post("/ingest", ext, &format!("orders\nfailed,{req},IncorrectMaxAmount\n"));
    wait_for("the refused order", || snapshot(&addr).contains(r#""status":"failed""#));
    post("/ingest", ext, &format!("stream\n{}", candle(start + 593)));
    let (req, amount) = order();
    assert_eq!(amount, "5");
    let s = snapshot(&addr);
    assert!(s.matches(r#""outcome":"#).count() == 2 && !s.contains(r#""stake":10.5,"#), "{s}");

    // The candle closes, but the paper trade is held open for Pocket Option's result instead of
    // settling on the candle close, and the next signal waits with it.
    post("/ingest", ext, &format!("stream\nEURUSD_otc,{}.0,1.08500\n", start + 594));
    thread::sleep(Duration::from_millis(500));
    let s = snapshot(&addr);
    assert!(s.matches(r#""outcome":"#).count() == 2 && s.contains(r#""open":{"#), "{s}");
    assert_eq!(s.matches(r#""requestId""#).count(), 3);
    post("/ingest", ext, &format!("orders\nclosed,{req},deal-3,4.6,1.0852\n"));
    wait_for("the trade to settle Pocket Option's way", || {
        let s = snapshot(&addr);
        s.contains(r#""poExit":1.0852,"poOutcome":"WIN","dropped":false"#) && s.matches(r#""outcome":"WIN""#).count() == 2
    });
    // The first trade: the candle closed up, Pocket Option settled it as a loss, and the journal shows both.
    let s = snapshot(&addr);
    assert!(s.contains(r#""outcome":"LOSS","pnl":-5,"stake":5,"step":0,"payout":0.92"#), "{s}");
    assert!(s.contains(r#""poExit":1.0849,"poOutcome":"LOSS""#), "{s}");
    let (_, amount) = order();
    assert_eq!(amount, "5");
}

#[test]
fn a_dropped_trades_order_still_counts_and_the_run_survives_a_restart() {
    let addr = free_addr();
    let dir = std::env::temp_dir().join(format!("daytrade-dropped-{}", std::process::id()));
    let start_app = |dir: &PathBuf| {
        Command::new(BIN)
            .args(["pocket", "--quiet", "--no-color", "--ui-addr", &addr, "--data-dir"])
            .arg(dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    let first = Kill(start_app(&dir));
    wait_for("the UI server", || TcpStream::connect(&addr).is_ok());
    let ext = Some("chrome-extension://smoke-test");
    let ui = format!("http://{addr}");
    let post = |path: &str, origin: Option<&str>, body: &str| {
        let r = request(&addr, "POST", path, origin, body);
        assert!(r.starts_with("HTTP/1.1 200"), "{path}: {r}");
    };

    let start = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64 - 600;
    let close = |k: i64| if k % 2 == 0 { 1.0852 } else { 1.0848 };
    let candle = |k: i64| format!("EURUSD_otc,{k}.0,1.08500\nEURUSD_otc,{k}.5,{:.5}\n", close(k));
    post("/ingest", ext, "assets\nEURUSD_otc,92,1,currency,EUR/USD OTC\n");
    post("/ingest", ext, &format!("history\n{}", (start..start + 590).map(candle).collect::<String>()));
    post("/ingest", ext, &format!("stream\n{}", candle(start + 590)));
    wait_for("EURUSD_otc to go live", || snapshot(&addr).contains(r#""asset":"EURUSD_otc""#));
    post("/api/select", Some(&ui), "asset=EURUSD_otc&tf=1");
    post("/api/settings", Some(&ui), "mode=demo&stake=5&mult=2.1");
    wait_for("demo trading on 1s candles", || {
        let s = snapshot(&addr);
        s.contains(r#""tf":1,"#) && s.contains(r#""phase":"live""#) && s.contains(r#""mode":"demo""#) && s.contains(r#""stake":5,"#)
    });
    post("/ingest", ext, &format!("stream\n{}", candle(start + 591)));
    let orders = request(&addr, "GET", "/bridge/orders", ext, "");
    let line = orders.lines().last().unwrap().to_owned();
    let req = line.split(',').nth(1).unwrap().to_owned();
    assert!(line.ends_with(",5,1,demo"), "{line}");
    post("/ingest", ext, &format!("orders\nopened,{req},deal-1,1.085\n"));

    // Prices stop. After two candles and ten seconds the paper trade is dropped, without a result.
    wait_for("the trade to be dropped", || decision_log(&dir).contains(r#""type":"dropped""#));
    let s = snapshot(&addr);
    assert!(s.contains(r#""open":null"#) && s.contains(r#""nextStake":5,"#) && s.contains(r#""balance":1000,"#), "{s}");

    // Pocket Option settles the order as a loss long after: the step follows it, the loss is
    // booked into the account, and the journal records it as an order-only settlement.
    post("/ingest", ext, &format!("orders\nclosed,{req},deal-1,-5,1.0848\n"));
    wait_for("the dropped order's result to count", || {
        let s = snapshot(&addr);
        s.contains(r#""nextStake":10.5,"canAfford":true,"step":1,"#) && s.contains(r#""balance":995,"startBalance":1000,"#)
    });
    let s = snapshot(&addr);
    assert!(s.contains(r#""source":"feed""#) && s.contains(r#""exit":1.0848,"outcome":"LOSS","pnl":-5,"stake":5,"step":0,"#), "{s}");
    assert!(s.contains(r#""poExit":1.0848,"poOutcome":"LOSS","dropped":true"#), "{s}");
    let run = std::fs::read_to_string(dir.join("run.txt")).unwrap();
    assert!(run.starts_with("1\t5\tEURUSD_otc\t1000\t") && run.ends_with("\t-5\t0\n"), "{run}");
    drop(first);

    // The run of losses carries on after a restart, at the same step.
    let second = start_app(&dir);
    let _running = Running(second, dir.clone());
    wait_for("the UI server again", || TcpStream::connect(&addr).is_ok());
    wait_for("the resumed run", || {
        let _ = request(&addr, "POST", "/ingest", ext, &format!("stream\n{}", candle(start + 592)));
        let s = snapshot(&addr);
        s.contains(r#""nextStake":10.5,"canAfford":true,"step":1,"resumedStep":1,"#)
    });
}
