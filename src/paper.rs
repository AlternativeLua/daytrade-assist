#[cfg(test)]
use crate::candle::Candle;
use crate::strategy::Side;

#[derive(Clone, Copy, Debug)]
pub struct Trade {
    pub side: Side,
    pub entry: f64,
    pub expiry_slot: i64,
    pub stake: f64,
    pub payout: f64,
    /// Martingale step the stake was sized at (0 = base stake).
    pub step: u32,
    /// How long after the signal's candle close the trade entered, in ms.
    pub wait_ms: i64,
    /// Entered on a tick against its direction (bounce entry).
    pub bounced: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Win,
    Loss,
    Tie,
}

#[derive(Clone, Copy, Debug)]
pub struct Settlement {
    pub trade: Trade,
    /// The candle close the paper trade would settle on.
    pub exit: f64,
    pub outcome: Outcome,
    pub pnl: f64,
    /// Pocket Option's close price, when its result decided the outcome.
    pub po_exit: Option<f64>,
    /// Pocket Option's outcome, when it decided the trade.
    pub po_outcome: Option<Outcome>,
    /// The paper trade was dropped (its prices stopped) and this is the
    /// order's result, booked when it arrived.
    pub dropped: bool,
}

/// In auto mode, which pair takes the multiplied step after a loss.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChainPair {
    /// The pair that lost, waiting for its next signal.
    Stay,
    /// Whichever pair signals next.
    Any,
}

impl ChainPair {
    pub fn name(self) -> &'static str {
        match self {
            ChainPair::Stay => "stay",
            ChainPair::Any => "any",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "stay" => Some(ChainPair::Stay),
            "any" => Some(ChainPair::Any),
            _ => None,
        }
    }
}

/// Stake sizing after losses: multiply the stake by `mult` after each loss, for
/// at most `steps` losses in a row, then go back to the base stake. A win also
/// resets it. `steps` 0 keeps the stake fixed.
#[derive(Clone, Copy, Debug)]
pub struct Martingale {
    pub steps: u32,
    pub mult: f64,
}

/// Fixed-expiry paper account paying the way OTC binary platforms do.
/// A win returns `stake * payout`, a loss forfeits the stake, a tie refunds it.
pub struct Paper {
    pub start_balance: f64,
    pub balance: f64,
    pub base_stake: f64,
    /// When above 0, each run of trades starts at this % of the balance instead of `base_stake`.
    pub stake_pct: f64,
    /// When above 0, each run starts at this % of the balance divided by the
    /// full chain's cost, so a whole run of losses costs that share of the balance.
    pub chain_risk: f64,
    /// Base amount of the current run, so multiplying after a loss scales what the run started with.
    run_base: f64,
    pub payout: f64,
    pub martingale: Martingale,
    pub step: u32,
    /// Pocket Option refused a stake this big, so a run that gets here ends.
    pub stake_cap: f64,
    pub open: Option<Trade>,
    pub wins: u32,
    pub losses: u32,
    pub ties: u32,
    pub staked: f64,
    pub max_stake: f64,
    peak: f64,
    pub max_drawdown: f64,
}

impl Paper {
    pub fn new(balance: f64, stake: f64, payout: f64, martingale: Martingale) -> Self {
        Self {
            start_balance: balance,
            balance,
            base_stake: stake,
            stake_pct: 0.0,
            chain_risk: 0.0,
            run_base: stake,
            payout,
            martingale,
            step: 0,
            stake_cap: f64::INFINITY,
            open: None,
            wins: 0,
            losses: 0,
            ties: 0,
            staked: 0.0,
            max_stake: 0.0,
            peak: balance,
            max_drawdown: 0.0,
        }
    }

    /// What a full run of losses costs, as a multiple of the base amount:
    /// the sum of `mult^k` for every step (36.2 at ×2.1, 4 steps).
    pub fn chain_cost(&self) -> f64 {
        (0..=self.martingale.steps).map(|k| self.martingale.mult.powi(k as i32)).sum()
    }

    /// What a run of trades starts at: the fixed amount, the % of the balance,
    /// or the chain risk spread over the whole run (at least 1, the smallest
    /// trade Pocket Option takes), to the cent.
    pub fn base_amount(&self) -> f64 {
        let cents = |x: f64| (x * 100.0).floor().max(100.0) / 100.0;
        if self.chain_risk > 0.0 {
            cents(self.balance * self.chain_risk / 100.0 / self.chain_cost())
        } else if self.stake_pct > 0.0 {
            cents(self.balance * self.stake_pct / 100.0)
        } else {
            self.base_stake
        }
    }

    fn stake_at(&self, step: u32) -> f64 {
        let base = if step == 0 { self.base_amount() } else { self.run_base };
        base * self.martingale.mult.powi(step as i32)
    }

    /// The step the next trade is sized at. A multiplied stake the balance
    /// can't cover, or that Pocket Option won't take, ends the run, so the
    /// account goes back to the base amount instead of skipping every signal
    /// from then on.
    fn next_step(&self) -> u32 {
        let stake = self.stake_at(self.step);
        if self.step > 0 && (self.balance < stake || stake >= self.stake_cap) { 0 } else { self.step }
    }

    /// Base amount of the current run of losses.
    pub fn run_base(&self) -> f64 {
        self.run_base
    }

    /// Carries on a run of losses from an earlier session.
    pub fn resume(&mut self, step: u32, run_base: f64) {
        self.step = step.min(self.martingale.steps);
        if run_base > 0.0 && run_base.is_finite() {
            self.run_base = run_base;
        }
    }

    /// Sets the multiplier step after a trade sized at `step` ended in
    /// `outcome`: a win resets it, a loss multiplies until the last step, a
    /// tie keeps it.
    pub fn step_after(&mut self, step: u32, outcome: Outcome) {
        self.step = match outcome {
            Outcome::Win => 0,
            Outcome::Loss if step < self.martingale.steps => step + 1,
            Outcome::Tie if step <= self.martingale.steps => step,
            Outcome::Loss | Outcome::Tie => 0,
        };
    }

    /// Whether the next trade continues a run of losses at a multiplied stake.
    pub fn in_run(&self) -> bool {
        self.next_step() > 0
    }

    /// Ends the run of losses: the next trade goes in at the base amount.
    pub fn end_run(&mut self) {
        self.step = 0;
    }

    /// Stake the next trade would use.
    pub fn next_stake(&self) -> f64 {
        self.stake_at(self.next_step())
    }

    /// Whether the balance covers the next stake.
    pub fn can_afford(&self) -> bool {
        self.balance >= self.next_stake()
    }

    pub fn set_martingale(&mut self, m: Martingale) {
        self.martingale = m;
        if self.step > m.steps {
            self.step = 0;
        }
    }

    /// Opens a trade that expires when `expiry_slot`'s candle closes, unless
    /// one is already open or the balance can't cover the stake.
    pub fn open(&mut self, side: Side, entry: f64, expiry_slot: i64) -> bool {
        let stake = self.next_stake();
        if self.open.is_some() || self.balance < stake {
            return false;
        }
        self.step = self.next_step();
        if self.step == 0 {
            self.run_base = self.base_amount();
        }
        self.staked += stake;
        self.max_stake = self.max_stake.max(stake);
        self.open = Some(Trade {
            side,
            entry,
            expiry_slot,
            stake,
            payout: self.payout,
            step: self.step,
            wait_ms: 0,
            bounced: false,
        });
        true
    }

    /// Sets the balance. `restart` also makes it the new starting point for
    /// P&L and drawdown; otherwise it is an update, e.g. from the broker.
    pub fn set_balance(&mut self, balance: f64, restart: bool) {
        self.balance = balance;
        if restart {
            self.start_balance = balance;
            self.peak = balance;
            self.max_drawdown = 0.0;
        } else {
            self.peak = self.peak.max(balance);
            self.max_drawdown = self.max_drawdown.max(self.peak - balance);
        }
    }

    /// Starts the account over at `balance`: P&L, the win/loss count, stake
    /// totals and the multiplier after a loss go back to zero. An open trade
    /// is kept and settles into the new account.
    pub fn reset(&mut self, balance: f64) {
        let open = self.open;
        *self = Self {
            stake_pct: self.stake_pct,
            chain_risk: self.chain_risk,
            stake_cap: self.stake_cap,
            ..Self::new(balance, self.base_stake, self.payout, self.martingale)
        };
        self.open = open;
    }

    /// Drops the open trade without a result, for when its prices stop arriving.
    /// Nothing was taken from the balance when it opened, so nothing is refunded.
    pub fn void(&mut self) -> Option<Trade> {
        let trade = self.open.take()?;
        self.staked -= trade.stake;
        Some(trade)
    }

    /// How a trade ends at `exit`.
    pub fn outcome_at(trade: &Trade, exit: f64) -> Outcome {
        if exit == trade.entry {
            Outcome::Tie
        } else if (exit > trade.entry) == (trade.side == Side::Call) {
            Outcome::Win
        } else {
            Outcome::Loss
        }
    }

    /// Settles the open trade on `closed` once it has expired. The session
    /// applies this rule itself, because it may hold a trade for Pocket
    /// Option's result instead.
    #[cfg(test)]
    pub fn settle(&mut self, closed: &Candle) -> Option<Settlement> {
        self.open.filter(|t| closed.slot >= t.expiry_slot)?;
        self.settle_at(closed.close)
    }

    /// Settles the open trade at `exit`, whatever its expiry.
    pub fn settle_at(&mut self, exit: f64) -> Option<Settlement> {
        let trade = self.open?;
        self.close(trade, exit, Self::outcome_at(&trade, exit), None)
    }

    /// Settles the open trade with an outcome decided elsewhere (Pocket
    /// Option's), priced at the trade's payout. `exit` is the candle close,
    /// kept for the record next to Pocket Option's own close price.
    pub fn settle_as(&mut self, exit: f64, outcome: Outcome, po_exit: Option<f64>) -> Option<Settlement> {
        let trade = self.open?;
        self.close(trade, exit, outcome, Some((outcome, po_exit)))
    }

    fn close(&mut self, trade: Trade, exit: f64, outcome: Outcome, po: Option<(Outcome, Option<f64>)>) -> Option<Settlement> {
        self.open = None;
        self.step_after(trade.step, outcome);
        let pnl = match outcome {
            Outcome::Win => trade.stake * trade.payout,
            Outcome::Loss => -trade.stake,
            Outcome::Tie => 0.0,
        };
        self.count(outcome, pnl);
        Some(Settlement {
            trade,
            exit,
            outcome,
            pnl,
            po_exit: po.and_then(|(_, exit)| exit),
            po_outcome: po.map(|(o, _)| o),
            dropped: false,
        })
    }

    /// Books the result of a trade that was dropped before it settled (its
    /// prices stopped), as Pocket Option paid it: the step follows the
    /// outcome and the profit goes into the balance.
    pub fn book(&mut self, trade: Trade, exit: f64, outcome: Outcome, pnl: f64) -> Settlement {
        self.staked += trade.stake;
        self.max_stake = self.max_stake.max(trade.stake);
        self.step_after(trade.step, outcome);
        self.count(outcome, pnl);
        Settlement {
            trade,
            exit,
            outcome,
            pnl,
            po_exit: Some(exit),
            po_outcome: Some(outcome),
            dropped: true,
        }
    }

    fn count(&mut self, outcome: Outcome, pnl: f64) {
        match outcome {
            Outcome::Win => self.wins += 1,
            Outcome::Loss => self.losses += 1,
            Outcome::Tie => self.ties += 1,
        }
        self.balance += pnl;
        self.peak = self.peak.max(self.balance);
        self.max_drawdown = self.max_drawdown.max(self.peak - self.balance);
    }

    pub fn decided(&self) -> u32 {
        self.wins + self.losses
    }

    pub fn win_rate(&self) -> f64 {
        if self.decided() == 0 { 0.0 } else { self.wins as f64 / self.decided() as f64 }
    }

    /// Win rate needed to break even at this payout.
    pub fn breakeven(&self) -> f64 {
        1.0 / (1.0 + self.payout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn closing_at(minute: i64, close: f64) -> Candle {
        Candle {
            slot: minute,
            open: close,
            high: close,
            low: close,
            close,
            late: None,
            ticks: 1,
        }
    }

    const FLAT: Martingale = Martingale { steps: 0, mult: 2.0 };

    #[test]
    fn settles_binary_payouts() {
        let mut p = Paper::new(100.0, 10.0, 0.8, FLAT);
        assert!(p.open(Side::Call, 1.0, 5));
        assert!(!p.open(Side::Put, 1.0, 5));
        assert!(p.settle(&closing_at(4, 2.0)).is_none());
        let s = p.settle(&closing_at(5, 1.1)).unwrap();
        assert_eq!(s.outcome, Outcome::Win);
        assert!((p.balance - 108.0).abs() < 1e-9);

        p.open(Side::Call, 1.0, 6);
        assert_eq!(p.settle(&closing_at(6, 0.9)).unwrap().outcome, Outcome::Loss);
        p.open(Side::Put, 1.0, 7);
        assert_eq!(p.settle(&closing_at(7, 1.0)).unwrap().outcome, Outcome::Tie);
        assert!((p.balance - 98.0).abs() < 1e-9);
        assert!((p.max_drawdown - 10.0).abs() < 1e-9);
        assert!((p.breakeven() - 1.0 / 1.8).abs() < 1e-12);
    }

    #[test]
    fn doubles_after_losses_then_resets() {
        let mut p = Paper::new(10_000.0, 10.0, 0.85, Martingale { steps: 4, mult: 2.0 });
        let mut stakes = Vec::new();
        // Six losses in a row: 10, 20, 40, 80, 160, then back to 10.
        for slot in 0..6 {
            p.open(Side::Call, 1.0, slot);
            stakes.push(p.open.unwrap().stake);
            p.settle(&closing_at(slot, 0.9));
        }
        assert_eq!(stakes, vec![10.0, 20.0, 40.0, 80.0, 160.0, 10.0]);
        // A win resets; a tie keeps the step.
        p.open(Side::Call, 1.0, 6);
        p.settle(&closing_at(6, 1.0));
        assert_eq!(p.next_stake(), 20.0);
        p.open(Side::Call, 1.0, 7);
        p.settle(&closing_at(7, 1.1));
        assert_eq!(p.next_stake(), 10.0);
        assert!((p.balance - (10_000.0 - 310.0 - 10.0 + 17.0)).abs() < 1e-9);
        assert_eq!(p.max_stake, 160.0);
    }

    #[test]
    fn percent_stakes_follow_the_balance_and_multiply_within_a_run() {
        let mut p = Paper::new(1000.0, 10.0, 0.9, Martingale { steps: 2, mult: 2.0 });
        p.stake_pct = 2.0;
        assert_eq!(p.next_stake(), 20.0);
        p.open(Side::Call, 1.0, 0);
        p.settle(&closing_at(0, 0.9));
        // After a loss the run keeps its 20 base, not 2% of the lower balance.
        assert_eq!(p.next_stake(), 40.0);
        p.open(Side::Call, 1.0, 1);
        p.settle(&closing_at(1, 1.1));
        assert!((p.balance - 1016.0).abs() < 1e-9);
        assert_eq!(p.next_stake(), 20.32);
        p.stake_pct = 0.01;
        assert_eq!(p.next_stake(), 1.0);
    }

    #[test]
    fn a_stake_the_balance_cannot_cover_ends_the_run() {
        let mut p = Paper::new(500.0, 100.0, 0.92, Martingale { steps: 4, mult: 2.1 });
        for slot in 0..2 {
            p.open(Side::Call, 1.0, slot);
            p.settle(&closing_at(slot, 0.9));
        }
        // 500 − 100 − 210 = 190 can't cover 441, so it stakes 100 again rather than stalling.
        assert!((p.balance - 190.0).abs() < 1e-9);
        assert_eq!(p.next_stake(), 100.0);
        assert!(p.open(Side::Call, 1.0, 2));
        assert_eq!(p.open.unwrap().step, 0);
        p.settle(&closing_at(2, 0.9));
        // 90 left covers neither 210 nor the 100 base: now it really can't trade.
        assert_eq!(p.next_stake(), 100.0);
        assert!(!p.can_afford());
    }

    #[test]
    fn reset_starts_over_but_keeps_the_open_trade() {
        let mut p = Paper::new(100.0, 10.0, 0.9, Martingale { steps: 2, mult: 2.0 });
        p.stake_pct = 5.0;
        p.open(Side::Call, 1.0, 0);
        p.settle(&closing_at(0, 0.9));
        p.open(Side::Call, 1.0, 1);
        p.reset(250.0);
        assert_eq!((p.balance, p.start_balance, p.wins, p.losses, p.step), (250.0, 250.0, 0, 0, 0));
        assert_eq!((p.staked, p.max_drawdown, p.stake_pct), (0.0, 0.0, 5.0));
        assert!(p.settle(&closing_at(1, 1.1)).is_some());
        assert_eq!(p.wins, 1);
    }

    #[test]
    fn a_stake_pocket_option_refused_ends_the_run() {
        let mut p = Paper::new(10_000.0, 100.0, 0.92, Martingale { steps: 4, mult: 2.1 });
        p.stake_cap = 441.0;
        p.open(Side::Call, 1.0, 0);
        p.settle(&closing_at(0, 0.9));
        assert_eq!(p.next_stake(), 210.0);
        p.open(Side::Call, 1.0, 1);
        p.settle(&closing_at(1, 0.9));
        // 441 was refused before, so the run starts over at the base amount.
        assert_eq!((p.in_run(), p.next_stake()), (false, 100.0));
    }

    #[test]
    fn the_step_can_follow_another_result() {
        let mut p = Paper::new(1000.0, 10.0, 0.9, Martingale { steps: 2, mult: 2.0 });
        p.open(Side::Call, 1.0, 0);
        p.settle(&closing_at(0, 0.9));
        assert_eq!(p.step, 1);
        // Pocket Option paid it as a win.
        p.step_after(0, Outcome::Win);
        assert_eq!(p.next_stake(), 10.0);
        p.step_after(2, Outcome::Loss);
        assert_eq!(p.step, 0);
        p.step_after(1, Outcome::Tie);
        assert_eq!(p.next_stake(), 20.0);
    }

    #[test]
    fn settles_the_way_pocket_option_did() {
        let mut p = Paper::new(1000.0, 10.0, 0.9, Martingale { steps: 2, mult: 2.0 });
        p.open(Side::Call, 1.0, 0);
        // The candle closed up, but Pocket Option's own tick at expiry was down.
        let s = p.settle_as(1.1, Outcome::Loss, Some(0.99)).unwrap();
        assert_eq!((s.outcome, s.exit, s.po_exit, s.po_outcome, s.dropped), (Outcome::Loss, 1.1, Some(0.99), Some(Outcome::Loss), false));
        assert_eq!((p.losses, p.step, p.next_stake()), (1, 1, 20.0));
        assert!((p.balance - 990.0).abs() < 1e-9);
        let s = p.settle_at(1.0);
        assert!(s.is_none());
    }

    #[test]
    fn a_dropped_trades_result_is_booked_when_it_arrives() {
        let mut p = Paper::new(1000.0, 10.0, 0.9, Martingale { steps: 2, mult: 2.0 });
        p.open(Side::Call, 1.0, 0);
        p.settle(&closing_at(0, 0.9));
        p.open(Side::Call, 1.0, 1);
        let trade = p.void().unwrap();
        assert_eq!((trade.stake, p.staked), (20.0, 10.0));
        // Pocket Option paid the dropped order as a win: the run ends and the profit lands.
        let s = p.book(trade, 1.05, Outcome::Win, 18.0);
        assert!(s.dropped && s.po_outcome == Some(Outcome::Win));
        assert_eq!((p.step, p.wins, p.staked, p.max_stake), (0, 1, 30.0, 20.0));
        assert!((p.balance - 1008.0).abs() < 1e-9);
    }

    #[test]
    fn chain_risk_sizes_the_whole_run() {
        let mut p = Paper::new(1000.0, 10.0, 0.92, Martingale { steps: 4, mult: 2.1 });
        assert!((p.chain_cost() - 36.2191).abs() < 1e-9);
        p.chain_risk = 10.0;
        // 100 over the run: 100 / 36.2191 = 2.761, to the cent.
        assert_eq!(p.base_amount(), 2.76);
        p.chain_risk = 0.01;
        assert_eq!(p.base_amount(), 1.0);
        // Chain risk wins over a % stake; a fixed stake has no chain cost to spread.
        p.stake_pct = 5.0;
        p.chain_risk = 10.0;
        assert_eq!(p.base_amount(), 2.76);
        p.set_martingale(Martingale { steps: 0, mult: 2.1 });
        assert_eq!((p.chain_cost(), p.base_amount()), (1.0, 100.0));
    }

    #[test]
    fn a_run_can_be_resumed() {
        let mut p = Paper::new(1000.0, 10.0, 0.9, Martingale { steps: 4, mult: 2.1 });
        p.resume(2, 25.0);
        assert_eq!((p.step, p.run_base(), p.in_run()), (2, 25.0, true));
        assert!((p.next_stake() - 25.0 * 2.1 * 2.1).abs() < 1e-9);
        p.resume(9, 0.0);
        assert_eq!((p.step, p.run_base()), (4, 25.0));
    }

    #[test]
    fn trade_keeps_the_payout_it_opened_with() {
        let mut p = Paper::new(100.0, 10.0, 0.9, FLAT);
        p.open(Side::Put, 1.0, 1);
        p.payout = 0.5;
        assert!((p.settle(&closing_at(1, 0.9)).unwrap().pnl - 9.0).abs() < 1e-9);
    }
}
