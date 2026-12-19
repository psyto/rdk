//! `rdk-clearing` — per-account position bookkeeping under CLOB fills.
//!
//! Pure state machine. Given an [`Account`] and a fill at `(price, qty,
//! side)`, [`apply_fill`] mutates the account in place and returns the
//! signed quote-currency PnL realized by the fill (`0` if the fill only
//! opened or increased the position, non-zero only when contracts were
//! closed).
//!
//! ### What this crate is, in one paragraph
//!
//! Hyperliquid-shape perpetuals settle in two parallel mechanisms:
//! continuous price exposure via the *position* (size + avg_entry) and
//! periodic cash transfers via funding ([`rdk_funding`]). When a
//! CLOB fill matches a maker and a taker, both accounts' positions
//! must update: the avg_entry of any increase is a volume-weighted
//! mean, and any decrease realizes PnL at `qty × (fill_price −
//! avg_entry)`, signed by the side being decreased. This crate
//! formalizes that math as a pure function so every validator that
//! consumes the same fill sequence reaches the same per-account
//! state — the determinism guarantee the rest of rdk already
//! depends on.
//!
//! ### Why a separate crate
//!
//! `rdk-clob` produces fills; `rdk-funding` consumes positions;
//! `rdk-liquidation` consumes account snapshots; `rdk-vault`
//! holds collateral. None of them owns the "what does a fill do to my
//! position?" rule — that gap is what this crate fills.
//!
//! ### What this crate is NOT
//!
//! - **A holder of mutable account state.** The owning layer (bridge,
//!   eventual clearing house) is responsible for keeping accounts on
//!   disk + replaying fills against them. This crate is the pure
//!   `(state, input) → state` math.
//! - **A fee model.** Maker rebates, taker fees, exchange fees — all
//!   bridge-layer concerns. `apply_fill` returns the raw realized PnL;
//!   the caller subtracts fees if applicable.
//! - **A funding settler.** Funding settlement adjusts collateral on
//!   a separate cadence; see [`rdk_funding::FundingClock`].

use rdk_clob::{AccountId, Price, Qty, Side};
use rdk_funding::{MarkPrice, Notional, PositionSize};
use serde::{Deserialize, Serialize};

/// Scale factor for basis-point margin rates: 10⁴, so 1000 bps = 10%.
/// Matches `rdk_liquidation::MARGIN_SCALE`; duplicated here so the
/// margin helper below doesn't pull in the liquidation crate as a
/// dependency of clearing's consumers.
pub const MARGIN_SCALE: i64 = 10_000;

/// Default initial-margin rate for v0: 10% (1000 bps), matching
/// [`rdk_liquidation::LiquidationParams::hyperliquid_default`]. The
/// bridge and the deposit/withdraw precompiles need a margin rate to
/// enforce margin-aware withdrawal but can't easily reach the
/// integration coordinator's `LiquidationParams` at v0 — a constant
/// scoped to clearing closes that gap until param plumbing lands.
pub const DEFAULT_INITIAL_MARGIN_BPS: u32 = 1_000;

/// Default maintenance-margin rate for v0: 2% (200 bps), matching
/// [`rdk_liquidation::LiquidationParams::hyperliquid_default`].
/// Used as the static default for the maintenance bps the bridge
/// installs into a precompile global at Stage 17n so the EVM-side
/// `rdk_margin_health` classifier reads the same threshold the
/// liquidation engine uses.
pub const DEFAULT_MAINTENANCE_MARGIN_BPS: u32 = 200;

/// One account's persistent perp state. Same shape as
/// `rdk_liquidation::AccountSnapshot` by design — the snapshot is a
/// per-tick read of this. We don't re-use that type directly because
/// it lives in the liquidation crate's dep tree and conceptually models
/// a *view*, not the owning record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub account: AccountId,
    /// Net signed contracts. Positive = long, negative = short, zero
    /// = flat.
    pub position_size: PositionSize,
    /// Volume-weighted average entry price of the current open
    /// position. Undefined when `position_size == 0`; we keep the
    /// previous value for telemetry but [`apply_fill`] re-initializes
    /// it on the next open.
    pub avg_entry: MarkPrice,
    /// Quote-currency collateral balance. Funding settlements and
    /// realized PnL deltas accumulate here; the field is **not**
    /// touched by `apply_fill` itself — the caller adds the returned
    /// realized PnL if it wants the bookkeeping closed inside one
    /// crate.
    pub collateral: Notional,
}

impl Account {
    /// Construct a flat account with zero collateral. Tests and the
    /// bridge use this for account creation on first sight.
    #[must_use]
    pub const fn flat(account: AccountId) -> Self {
        Self {
            account,
            position_size: PositionSize(0),
            avg_entry: MarkPrice(0),
            collateral: Notional(0),
        }
    }
}

/// Apply one CLOB fill to one account's position. Returns the
/// realized PnL (signed quote-currency) the fill produced — `0` when
/// the fill only opened or increased the position, non-zero when any
/// contracts were closed.
///
/// `side` is **this account's effective side on the fill**, not the
/// fill's "aggressor side" or the order book's mechanical side.
/// Concretely: when the order book records a fill between a Buy
/// resting order and a Sell taker, the maker's `side` is `Buy`
/// (their contracts long-increase) and the taker's `side` is `Sell`
/// (their contracts short-increase). Callers (the bridge) translate
/// the maker/taker roles into per-account `side` before calling.
///
/// ### Four cases the function handles
///
/// 1. **Open from flat** (`position_size == 0`): position becomes
///    `±qty`, `avg_entry = fill_price`. No realized PnL.
///
/// 2. **Increase same direction** (`sign(position) == sign(side)`):
///    position grows; `avg_entry` is updated to the volume-weighted
///    mean `(|old_size| × old_avg + qty × price) / (|old_size| +
///    qty)`. No realized PnL.
///
/// 3. **Decrease opposite direction, partial close** (`sign(position)
///    != sign(side)` and `qty < |position|`): position shrinks by
///    `qty`; `avg_entry` stays at the existing basis (closing
///    contracts doesn't change the entry basis of the remainder).
///    Realized PnL = `qty × (fill_price − avg_entry)` for a long
///    being closed (Sell against a long); `qty × (avg_entry −
///    fill_price)` for a short being closed (Buy against a short).
///
/// 4. **Flip** (`sign(position) != sign(side)` and `qty >
///    |position|`): existing position closes fully (realize PnL on
///    the old size), then a new position opens in the opposite
///    direction with the remaining quantity (`qty − |position|`) at
///    `avg_entry = fill_price`.
///
/// ### Integer arithmetic
///
/// All operations are `i128`-widened and `saturating_*` so a
/// malicious overflow can't fork the chain. The final result is
/// narrowed back to `i64`/`u64`. Same conventions as
/// `rdk-funding` and `rdk-liquidation`.
pub fn apply_fill(
    account: &mut Account,
    fill_price: Price,
    fill_qty: Qty,
    side: Side,
) -> i64 {
    let qty_i = i128::try_from(fill_qty.0).unwrap_or(i128::MAX);
    let price_i = i128::from(fill_price.0);
    let old_size = i128::from(account.position_size.0);
    let old_avg = i128::from(account.avg_entry.0);

    // The signed delta this fill contributes to position_size.
    // Buy increases (positive), Sell decreases (negative).
    let side_sign: i128 = match side {
        Side::Buy => 1,
        Side::Sell => -1,
    };
    let signed_delta = qty_i.saturating_mul(side_sign);

    // Decompose into "closed contracts" and "opened contracts".
    //
    // closed_qty = min(|old_size|, qty) if old_size has the opposite
    //              sign to side; 0 otherwise.
    // opened_qty = qty - closed_qty.
    let opposite_sign = old_size.signum() != 0 && old_size.signum() != side_sign;
    let closed_qty = if opposite_sign {
        old_size.unsigned_abs().min(qty_i.unsigned_abs() as u128) as i128
    } else {
        0
    };
    let opened_qty = qty_i - closed_qty;

    // ---- Realized PnL on the closed portion ---------------------
    //
    // For a long being closed by a Sell: realized = closed × (price - avg)
    // For a short being closed by a Buy: realized = closed × (avg - price)
    //
    // Equivalently: realized = sign_of_old_position × closed × (price - avg).
    let realized = if closed_qty > 0 {
        let basis_delta = price_i - old_avg;
        let signed = i128::from(old_size.signum() as i64)
            .saturating_mul(closed_qty)
            .saturating_mul(basis_delta);
        signed.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
    } else {
        0
    };

    // ---- New position_size --------------------------------------
    let new_size = old_size.saturating_add(signed_delta);

    // ---- New avg_entry ------------------------------------------
    //
    // Three sub-cases:
    //   (a) Result is flat (new_size == 0): avg_entry is undefined;
    //       we leave the old value in place for telemetry.
    //   (b) The fill opened or grew on the same side: weighted-mean
    //       update.
    //   (c) The fill flipped the position: the remaining (opened)
    //       quantity is on the opposite side, all at fill_price.
    let new_avg = if new_size == 0 {
        // (a) — keep old_avg
        old_avg
    } else if old_size == 0 {
        // (a') opening from flat
        price_i
    } else if old_size.signum() == new_size.signum() {
        if opposite_sign {
            // (b') partial close on the same side as old_size's sign
            // means same direction (long shrinking but not flipping):
            // avg_entry of remainder stays as old_avg.
            old_avg
        } else {
            // (b) increase on same direction — weighted mean.
            let old_abs = old_size.unsigned_abs() as i128;
            let new_notional = old_abs
                .saturating_mul(old_avg)
                .saturating_add(opened_qty.saturating_mul(price_i));
            let total_abs = old_abs.saturating_add(opened_qty);
            if total_abs == 0 {
                old_avg
            } else {
                new_notional / total_abs
            }
        }
    } else {
        // (c) flip — new position is the opened qty leftover after
        // closing, all at fill_price.
        price_i
    };

    account.position_size = PositionSize(
        new_size.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64,
    );
    account.avg_entry = MarkPrice(
        new_avg.clamp(0, i128::from(u64::MAX)) as u64,
    );
    realized
}

/// Initial-margin requirement at the account's **`avg_entry`**, in
/// quote-currency units. The no-mark fallback used when the CLOB is
/// one-sided or empty and no current midpoint is available — see
/// [`initial_margin_requirement_at`] for the mark-based variant a
/// well-formed book lets you use.
///
/// `IM_req = |position_size| × avg_entry × im_bps / MARGIN_SCALE`,
/// saturating on overflow. Returns `0` for a flat position.
#[must_use]
pub fn initial_margin_requirement(acct: &Account, im_bps: u32) -> i64 {
    initial_margin_requirement_at(acct, acct.avg_entry, im_bps)
}

/// Initial-margin requirement at an externally-supplied `mark`, in
/// quote-currency units. The shape every production margin model
/// uses (Hyperliquid, Binance, Drift): the denominator is the current
/// notional value `|size| × mark`, not the entry notional.
///
/// `IM_req = |position_size| × mark × im_bps / MARGIN_SCALE`,
/// saturating. Returns `0` for a flat position.
#[must_use]
pub fn initial_margin_requirement_at(
    acct: &Account,
    mark: MarkPrice,
    im_bps: u32,
) -> i64 {
    let abs_size = i128::from(acct.position_size.0.unsigned_abs());
    let mark_i = i128::from(mark.0);
    let bps = i128::from(im_bps);
    let scaled = abs_size.saturating_mul(mark_i).saturating_mul(bps);
    let req = scaled / i128::from(MARGIN_SCALE);
    saturate_i128_to_i64(req)
}

/// Unrealized PnL for `acct` at `mark`, in quote-currency units.
/// Signed. `(mark − avg_entry) × position_size`, saturating.
///
/// Long position + mark above entry → positive (profit).
/// Long position + mark below entry → negative (loss).
/// Short position + mark above entry → negative (loss).
/// Short position + mark below entry → positive (profit).
/// Flat position → `0`.
#[must_use]
pub fn unrealized_pnl(acct: &Account, mark: MarkPrice) -> i64 {
    let diff = i128::from(mark.0) - i128::from(acct.avg_entry.0);
    let pnl = diff.saturating_mul(i128::from(acct.position_size.0));
    saturate_i128_to_i64(pnl)
}

/// Free collateral at `mark` for `acct`, in quote-currency units.
/// Signed: a position that's already past the initial-margin line
/// returns a negative number (the trader is "over-leveraged"
/// relative to the current mark and can't open more, let alone
/// withdraw).
///
/// `free = (collateral + unrealized_pnl) − IM_req_at_mark`,
/// saturating.
///
/// This is the bridge + precompile withdraw rule's denominator:
/// `withdraw(amount)` is allowed iff `amount ≤ free_collateral(...)`.
#[must_use]
pub fn free_collateral(acct: &Account, mark: MarkPrice, im_bps: u32) -> i64 {
    let upnl = unrealized_pnl(acct, mark);
    let equity = i128::from(acct.collateral.0).saturating_add(i128::from(upnl));
    let im_req = i128::from(initial_margin_requirement_at(acct, mark, im_bps));
    saturate_i128_to_i64(equity - im_req)
}

/// An account kept as a position and a quote balance, with no average
/// entry: each fill moves exactly `qty × price` of quote between the two
/// sides and `qty` contracts, so across all accounts the quote balances
/// and the positions each sum to what was deposited and to zero, exactly.
/// Equity is `quote + size × mark`. [`Account`] rounds `avg_entry`, so its
/// realized profit and loss is not zero-sum
/// ([psyto/rdk#3](https://github.com/psyto/rdk/issues/3)); use this where a
/// ledger must conserve collateral exactly, such as a proof of a batch.
/// Arithmetic is checked: `None` means overflow, never a saturated value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuoteAccount {
    /// Net signed contracts. Positive = long.
    pub size: PositionSize,
    /// Quote balance: deposits, minus what was paid for contracts bought,
    /// plus what was received for contracts sold, plus funding, minus fees.
    /// Negative while a long's equity is in its position.
    pub quote: Notional,
}

impl QuoteAccount {
    /// Apply one fill on this account's side (`Buy` adds contracts and pays
    /// `qty × price`, `Sell` the reverse).
    #[must_use]
    pub fn apply_fill(&mut self, price: Price, qty: Qty, side: Side) -> Option<()> {
        let q = i64::try_from(qty.0).ok()?;
        let cost = i64::try_from(u128::from(qty.0).checked_mul(u128::from(price.0))?).ok()?;
        let (dq, dc) = match side {
            Side::Buy => (q, cost.checked_neg()?),
            Side::Sell => (q.checked_neg()?, cost),
        };
        let new_size = self.size.0.checked_add(dq)?;
        let new_quote = self.quote.0.checked_add(dc)?;
        self.size = PositionSize(new_size);
        self.quote = Notional(new_quote);
        Some(())
    }

    /// `quote + size × mark`.
    #[must_use]
    pub fn equity(&self, mark: MarkPrice) -> Option<i64> {
        let v = i128::from(self.quote.0) + i128::from(self.size.0).checked_mul(i128::from(mark.0))?;
        i64::try_from(v).ok()
    }

    /// `|size| × mark × bps / MARGIN_SCALE`, rounded up (a requirement errs
    /// on the safe side).
    #[must_use]
    pub fn margin_requirement(&self, mark: MarkPrice, bps: u32) -> Option<i64> {
        let n = u128::from(self.size.0.unsigned_abs())
            .checked_mul(u128::from(mark.0))?
            .checked_mul(u128::from(bps))?;
        i64::try_from(n.div_ceil(MARGIN_SCALE as u128)).ok()
    }

    /// `equity − margin_requirement`: what the account can withdraw or use
    /// for new orders at `mark` with initial margin `im_bps`.
    #[must_use]
    pub fn free_collateral(&self, mark: MarkPrice, im_bps: u32) -> Option<i64> {
        self.equity(mark)?.checked_sub(self.margin_requirement(mark, im_bps)?)
    }
}

/// Saturating cast from `i128` to `i64`. Local copy of
/// `rdk_liquidation::compute::saturate_i128_to_i64`, duplicated to
/// avoid pulling the liquidation crate into clearing's dep graph.
fn saturate_i128_to_i64(v: i128) -> i64 {
    i64::try_from(v).unwrap_or(if v > 0 { i64::MAX } else { i64::MIN })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// psyto/rdk#3: random fills among four accounts, everything closed at
    /// 100. `Account`'s realized PnL drifts; `QuoteAccount` conserves exactly.
    #[test]
    fn quote_accounts_conserve_where_avg_entry_drifts() {
        let mut seed = 7u64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let mut drift = 0i64;
        for _ in 0..200 {
            let mut avg: Vec<Account> = (0..4).map(|i| Account::flat(AccountId(i))).collect();
            let mut cash = [QuoteAccount::default(); 4];
            for _ in 0..30 {
                let (buyer, seller) = (rnd(4) as usize, rnd(4) as usize);
                if buyer == seller {
                    continue;
                }
                let (qty, price) = (Qty(1 + rnd(9)), Price(90 + rnd(30)));
                let r = apply_fill(&mut avg[buyer], price, qty, Side::Buy);
                avg[buyer].collateral.0 += r;
                let r = apply_fill(&mut avg[seller], price, qty, Side::Sell);
                avg[seller].collateral.0 += r;
                cash[buyer].apply_fill(price, qty, Side::Buy).unwrap();
                cash[seller].apply_fill(price, qty, Side::Sell).unwrap();
                assert_eq!(cash.iter().map(|x| x.size.0).sum::<i64>(), 0);
                assert_eq!(cash.iter().map(|x| x.quote.0).sum::<i64>(), 0);
            }
            for i in 1..4 {
                let sz = avg[i].position_size.0;
                if sz == 0 {
                    continue;
                }
                let (mine, other) = if sz > 0 { (Side::Sell, Side::Buy) } else { (Side::Buy, Side::Sell) };
                let q = Qty(sz.unsigned_abs());
                let r = apply_fill(&mut avg[i], Price(100), q, mine);
                avg[i].collateral.0 += r;
                let r = apply_fill(&mut avg[0], Price(100), q, other);
                avg[0].collateral.0 += r;
                cash[i].apply_fill(Price(100), q, mine).unwrap();
                cash[0].apply_fill(Price(100), q, other).unwrap();
            }
            drift = drift.max(avg.iter().map(|x| x.collateral.0).sum::<i64>().abs());
            assert!(cash.iter().all(|x| x.size.0 == 0));
            assert_eq!(cash.iter().map(|x| x.quote.0).sum::<i64>(), 0, "exact");
        }
        assert!(drift > 0, "the bug this replaces");
        let long = QuoteAccount { size: PositionSize(3), quote: Notional(-300) };
        assert_eq!(long.equity(MarkPrice(110)), Some(30));
        assert_eq!(long.margin_requirement(MarkPrice(110), 1_000), Some(33));
        assert_eq!(long.margin_requirement(MarkPrice(111), 1), Some(1), "rounded up");
        assert_eq!(long.free_collateral(MarkPrice(110), 1_000), Some(-3));
        let mut big = QuoteAccount::default();
        assert!(big.apply_fill(Price(u64::MAX), Qty(u64::MAX), Side::Buy).is_none());
        assert_eq!(big, QuoteAccount::default(), "unchanged on overflow");
    }

    fn acct(id: u64) -> Account {
        Account::flat(AccountId(id))
    }

    fn long(id: u64, size: i64, entry: u64) -> Account {
        Account {
            account: AccountId(id),
            position_size: PositionSize(size),
            avg_entry: MarkPrice(entry),
            collateral: Notional(0),
        }
    }

    fn short(id: u64, size: i64, entry: u64) -> Account {
        long(id, size, entry) // size already signed by caller
    }

    // ─── case 1: open from flat ────────────────────────────────────

    #[test]
    fn open_long_from_flat() {
        let mut a = acct(1);
        let pnl = apply_fill(&mut a, Price(100), Qty(5), Side::Buy);
        assert_eq!(a.position_size, PositionSize(5));
        assert_eq!(a.avg_entry, MarkPrice(100));
        assert_eq!(pnl, 0);
    }

    #[test]
    fn open_short_from_flat() {
        let mut a = acct(1);
        let pnl = apply_fill(&mut a, Price(100), Qty(5), Side::Sell);
        assert_eq!(a.position_size, PositionSize(-5));
        assert_eq!(a.avg_entry, MarkPrice(100));
        assert_eq!(pnl, 0);
    }

    // ─── case 2: increase same direction ──────────────────────────

    #[test]
    fn increase_long_weighted_avg() {
        // Was long 2 @ 80; buy 5 more at 100.
        // new avg = (2*80 + 5*100) / 7 = (160 + 500) / 7 = 660/7 = 94 (floor).
        let mut a = long(1, 2, 80);
        let pnl = apply_fill(&mut a, Price(100), Qty(5), Side::Buy);
        assert_eq!(a.position_size, PositionSize(7));
        assert_eq!(a.avg_entry, MarkPrice(94));
        assert_eq!(pnl, 0);
    }

    #[test]
    fn increase_short_weighted_avg() {
        // Was short 3 @ 120; sell 2 more at 110.
        // new avg = (3*120 + 2*110) / 5 = (360 + 220) / 5 = 116.
        let mut a = short(1, -3, 120);
        let pnl = apply_fill(&mut a, Price(110), Qty(2), Side::Sell);
        assert_eq!(a.position_size, PositionSize(-5));
        assert_eq!(a.avg_entry, MarkPrice(116));
        assert_eq!(pnl, 0);
    }

    // ─── case 3: partial close opposite direction ──────────────────

    #[test]
    fn partial_close_long_at_profit() {
        // Long 10 @ 80; sell 3 at 100. Realize 3*(100-80) = 60.
        // avg_entry stays at 80.
        let mut a = long(1, 10, 80);
        let pnl = apply_fill(&mut a, Price(100), Qty(3), Side::Sell);
        assert_eq!(a.position_size, PositionSize(7));
        assert_eq!(a.avg_entry, MarkPrice(80));
        assert_eq!(pnl, 60);
    }

    #[test]
    fn partial_close_long_at_loss() {
        // Long 10 @ 100; sell 3 at 80. Realize 3*(80-100) = -60.
        let mut a = long(1, 10, 100);
        let pnl = apply_fill(&mut a, Price(80), Qty(3), Side::Sell);
        assert_eq!(a.position_size, PositionSize(7));
        assert_eq!(a.avg_entry, MarkPrice(100));
        assert_eq!(pnl, -60);
    }

    #[test]
    fn partial_close_short_at_profit() {
        // Short 10 @ 100; buy 3 at 80. Realize 3*(100-80) = 60.
        let mut a = short(1, -10, 100);
        let pnl = apply_fill(&mut a, Price(80), Qty(3), Side::Buy);
        assert_eq!(a.position_size, PositionSize(-7));
        assert_eq!(a.avg_entry, MarkPrice(100));
        assert_eq!(pnl, 60);
    }

    #[test]
    fn partial_close_short_at_loss() {
        // Short 10 @ 80; buy 3 at 100. Realize 3*(80-100) = -60.
        let mut a = short(1, -10, 80);
        let pnl = apply_fill(&mut a, Price(100), Qty(3), Side::Buy);
        assert_eq!(a.position_size, PositionSize(-7));
        assert_eq!(a.avg_entry, MarkPrice(80));
        assert_eq!(pnl, -60);
    }

    // ─── full close to flat ────────────────────────────────────────

    #[test]
    fn full_close_long_at_profit() {
        // Long 5 @ 80; sell 5 at 100. Realize 5*(100-80)=100.
        let mut a = long(1, 5, 80);
        let pnl = apply_fill(&mut a, Price(100), Qty(5), Side::Sell);
        assert_eq!(a.position_size, PositionSize(0));
        // avg_entry retained as telemetry per docstring.
        assert_eq!(a.avg_entry, MarkPrice(80));
        assert_eq!(pnl, 100);
    }

    // ─── case 4: flip ──────────────────────────────────────────────

    #[test]
    fn flip_long_to_short() {
        // Long 3 @ 80; sell 10 at 100.
        // First closes 3 @ 80: realize 3*(100-80)=60.
        // Then opens short 7 @ 100.
        let mut a = long(1, 3, 80);
        let pnl = apply_fill(&mut a, Price(100), Qty(10), Side::Sell);
        assert_eq!(a.position_size, PositionSize(-7));
        assert_eq!(a.avg_entry, MarkPrice(100));
        assert_eq!(pnl, 60);
    }

    #[test]
    fn flip_short_to_long() {
        // Short 3 @ 100; buy 10 at 80.
        // First closes 3 @ 100: realize 3*(100-80)=60.
        // Then opens long 7 @ 80.
        let mut a = short(1, -3, 100);
        let pnl = apply_fill(&mut a, Price(80), Qty(10), Side::Buy);
        assert_eq!(a.position_size, PositionSize(7));
        assert_eq!(a.avg_entry, MarkPrice(80));
        assert_eq!(pnl, 60);
    }

    // ─── invariants ────────────────────────────────────────────────

    #[test]
    fn flat_account_open_then_close_is_zero_realized_if_round_trip_at_same_price() {
        let mut a = acct(1);
        apply_fill(&mut a, Price(100), Qty(5), Side::Buy);
        let pnl = apply_fill(&mut a, Price(100), Qty(5), Side::Sell);
        assert_eq!(a.position_size, PositionSize(0));
        assert_eq!(pnl, 0);
    }

    #[test]
    fn account_id_preserved_across_fills() {
        let mut a = acct(42);
        apply_fill(&mut a, Price(100), Qty(5), Side::Buy);
        apply_fill(&mut a, Price(110), Qty(2), Side::Sell);
        assert_eq!(a.account, AccountId(42));
    }

    // ─── initial_margin_requirement ───────────────────────────────

    #[test]
    fn im_requirement_zero_for_flat_account() {
        let a = acct(1);
        assert_eq!(initial_margin_requirement(&a, DEFAULT_INITIAL_MARGIN_BPS), 0);
    }

    #[test]
    fn im_requirement_long_position_at_default_bps() {
        // 10 contracts × 100 entry × 10% = 100.
        let a = long(1, 10, 100);
        assert_eq!(
            initial_margin_requirement(&a, DEFAULT_INITIAL_MARGIN_BPS),
            100,
        );
    }

    #[test]
    fn im_requirement_short_position_uses_absolute_size() {
        // Short and long of the same |size| × avg_entry share IM_req.
        let s = short(1, -10, 100);
        let l = long(2, 10, 100);
        assert_eq!(
            initial_margin_requirement(&s, DEFAULT_INITIAL_MARGIN_BPS),
            initial_margin_requirement(&l, DEFAULT_INITIAL_MARGIN_BPS),
        );
    }

    #[test]
    fn im_requirement_zero_bps_is_zero() {
        // With a 0 bps rate (config-only edge), even a giant position
        // requires no IM.
        let a = long(1, 1_000_000, 1_000);
        assert_eq!(initial_margin_requirement(&a, 0), 0);
    }

    #[test]
    fn im_requirement_saturates_on_extreme_inputs() {
        // |size| × avg_entry × bps would overflow i64 but stays in
        // i128 until the final cast; we saturate to i64::MAX rather
        // than panicking. Validators disagreeing on overflow forks
        // the chain — bounded behavior is the contract.
        let a = Account {
            account: AccountId(1),
            position_size: PositionSize(i64::MAX),
            avg_entry: MarkPrice(u64::MAX),
            collateral: Notional(0),
        };
        assert_eq!(initial_margin_requirement(&a, u32::MAX), i64::MAX);
    }

    // ─── mark-aware helpers (Stage 17j) ───────────────────────────

    #[test]
    fn upnl_signs_follow_long_short_and_mark_direction() {
        // Long 10 @ 100, mark 110 → +100
        let l = long(1, 10, 100);
        assert_eq!(unrealized_pnl(&l, MarkPrice(110)), 100);
        // Long 10 @ 100, mark 90 → -100
        assert_eq!(unrealized_pnl(&l, MarkPrice(90)), -100);
        // Short 10 @ 100, mark 110 → -100
        let s = short(1, -10, 100);
        assert_eq!(unrealized_pnl(&s, MarkPrice(110)), -100);
        // Short 10 @ 100, mark 90 → +100
        assert_eq!(unrealized_pnl(&s, MarkPrice(90)), 100);
        // Flat → 0 at any mark
        let f = acct(1);
        assert_eq!(unrealized_pnl(&f, MarkPrice(50)), 0);
        assert_eq!(unrealized_pnl(&f, MarkPrice(5000)), 0);
    }

    #[test]
    fn im_at_mark_uses_mark_not_avg_entry() {
        // Long 10 @ 100, IM at avg_entry = 10*100*10%/1 = 100.
        // At mark 200: 10*200*10% = 200 (doubles with mark).
        let a = long(1, 10, 100);
        assert_eq!(initial_margin_requirement(&a, 1_000), 100);
        assert_eq!(
            initial_margin_requirement_at(&a, MarkPrice(200), 1_000),
            200,
        );
        assert_eq!(
            initial_margin_requirement_at(&a, MarkPrice(50), 1_000),
            50,
        );
    }

    #[test]
    fn free_collateral_long_in_profit_lets_trader_withdraw_against_gains() {
        // Long 10 @ 100, collateral 500. Mark = 120.
        // uPnL = (120-100)*10 = 200
        // equity = 500 + 200 = 700
        // IM at mark 120 = 10*120*10%/1 = 120
        // free = 700 - 120 = 580
        let mut a = long(1, 10, 100);
        a.collateral = Notional(500);
        assert_eq!(free_collateral(&a, MarkPrice(120), 1_000), 580);
    }

    #[test]
    fn free_collateral_long_at_loss_tighter_than_avg_entry_rule() {
        // Long 10 @ 100, collateral 500. Mark = 80.
        // uPnL = (80-100)*10 = -200
        // equity = 500 - 200 = 300
        // IM at mark 80 = 10*80*10%/1 = 80
        // free = 300 - 80 = 220
        //
        // Compare to the avg_entry rule (Stage 17g): free would have
        // been 500 - 100 = 400, way more permissive. The mark-aware
        // rule correctly reflects the actual loss.
        let mut a = long(1, 10, 100);
        a.collateral = Notional(500);
        assert_eq!(free_collateral(&a, MarkPrice(80), 1_000), 220);
    }

    #[test]
    fn free_collateral_underwater_position_returns_negative() {
        // Long 10 @ 100, collateral 50. Mark = 80.
        // uPnL = -200, equity = -150, IM = 80, free = -230.
        // Trader can't withdraw anything (any positive amount > -230
        // would fail the `amount ≤ free` check).
        let mut a = long(1, 10, 100);
        a.collateral = Notional(50);
        assert_eq!(free_collateral(&a, MarkPrice(80), 1_000), -230);
    }

    #[test]
    fn free_collateral_flat_account_equals_collateral() {
        let mut a = acct(1);
        a.collateral = Notional(1_000);
        assert_eq!(free_collateral(&a, MarkPrice(123), 1_000), 1_000);
        assert_eq!(free_collateral(&a, MarkPrice(456), 5_000), 1_000);
    }
}
