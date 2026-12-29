//! Deterministic O(1) pre-trade risk engine with zero hot-path heap allocations.

use crate::fix::{Side, PRICE_SCALE};

/// Maximum number of tracked instruments in the fixed-size symbol table.
pub const MAX_SYMBOLS: usize = 16;

/// Size of the pre-allocated duplicate-ClOrdID ring bloom/hash table (power of 2).
const DEDUP_TABLE_SIZE: usize = 65_536;
const DEDUP_MASK: usize = DEDUP_TABLE_SIZE - 1;

/// Pre-trade risk limits enforced on every incoming order.
#[derive(Debug, Clone, Copy)]
pub struct RiskConfig {
    /// Maximum single-order quantity.
    pub max_order_qty: u64,
    /// Maximum single-order notional in whole currency units.
    pub max_notional_usd: u64,
    /// Symmetric fat-finger price collar around reference mid-price (basis points).
    pub fat_finger_bps: u64,
    /// Maximum absolute net position per symbol.
    pub max_net_position: i64,
    /// Maximum orders allowed per 1-second tumbling window.
    pub max_orders_per_sec: u64,
    /// Emergency global kill switch.
    pub kill_switch: bool,
}

impl Default for RiskConfig {
    fn default() -> Self {
        Self {
            max_order_qty: 10_000,
            max_notional_usd: 2_000_000,
            fat_finger_bps: 200, // ±2.00%
            max_net_position: 50_000,
            max_orders_per_sec: 100_000,
            kill_switch: false,
        }
    }
}

/// Specific reason an order was rejected by pre-trade risk controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RiskRejectReason {
    /// Global kill switch is engaged.
    KillSwitchActive,
    /// Unknown instrument symbol.
    UnknownSymbol,
    /// Quantity or price is non-positive.
    InvalidOrder,
    /// Duplicate `ClOrdID` detected.
    DuplicateClOrdId,
    /// Single-order quantity exceeds `max_order_qty`.
    MaxQtyExceeded,
    /// Single-order notional exceeds `max_notional_usd`.
    MaxNotionalExceeded,
    /// Order price breaches fat-finger collar around reference mid-price.
    FatFingerPriceCollar,
    /// Order arrival rate exceeds `max_orders_per_sec`.
    RateLimitExceeded,
    /// Projected net position exceeds `max_net_position`.
    InventoryLimitExceeded,
    /// Cancel target `OrigClOrdID` was not found or already canceled.
    UnknownOrder,
}

impl RiskRejectReason {
    /// Maps each reject reason to a FIX tag 103 (`OrdRejReason`) numeric code.
    #[inline]
    pub const fn fix_reject_code(self) -> u64 {
        match self {
            Self::KillSwitchActive => 1,
            Self::UnknownSymbol => 2,
            Self::InvalidOrder => 3,
            Self::DuplicateClOrdId => 6,
            Self::MaxQtyExceeded => 13,
            Self::MaxNotionalExceeded => 14,
            Self::FatFingerPriceCollar => 15,
            Self::RateLimitExceeded => 16,
            Self::InventoryLimitExceeded => 17,
            Self::UnknownOrder => 18,
        }
    }
}

/// Result of a pre-trade risk check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RiskDecision {
    /// Order passed all risk checks.
    Approved,
    /// Order rejected with a deterministic reason.
    Rejected(RiskRejectReason),
}

/// Fixed-capacity symbol risk state.
#[derive(Debug, Clone, Copy)]
struct SymbolState {
    name: [u8; 8],
    name_len: usize,
    ref_price_ticks: i64,
    net_position: i64,
}

impl SymbolState {
    const fn empty() -> Self {
        Self {
            name: [0u8; 8],
            name_len: 0,
            ref_price_ticks: 0,
            net_position: 0,
        }
    }
}

/// Maximum linear-probing distance in the pre-allocated active-order table.
const MAX_PROBE_LEN: usize = 64;

/// Slot occupancy state for open-addressed linear probing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotState {
    Empty,
    Active,
    Canceled,
}

/// Fixed-capacity active order entry for collision-safe O(1) cancel exposure release.
#[derive(Debug, Clone, Copy)]
struct ActiveOrder {
    cl_ord_hash: u64,
    symbol_id: usize,
    side: Side,
    qty: u64,
    state: SlotState,
}

impl ActiveOrder {
    const fn empty() -> Self {
        Self {
            cl_ord_hash: 0,
            symbol_id: 0,
            side: Side::Buy,
            qty: 0,
            state: SlotState::Empty,
        }
    }
}

/// O(1) pre-trade risk engine holding all state in pre-allocated inline/boxed arrays.
pub struct RiskEngine {
    cfg: RiskConfig,
    symbols: [SymbolState; MAX_SYMBOLS],
    num_symbols: usize,
    window_start_ns: u64,
    window_count: u64,
    active_orders: Box<[ActiveOrder]>,
    dedup_enabled: bool,
}

impl RiskEngine {
    /// Creates a new pre-trade risk engine with pre-allocated state.
    pub fn new(cfg: RiskConfig) -> Self {
        Self {
            cfg,
            symbols: [SymbolState::empty(); MAX_SYMBOLS],
            num_symbols: 0,
            window_start_ns: 0,
            window_count: 0,
            active_orders: vec![ActiveOrder::empty(); DEDUP_TABLE_SIZE].into_boxed_slice(),
            dedup_enabled: true,
        }
    }

    /// Registers an instrument symbol and its reference mid-price in fixed-point ticks.
    pub fn register_symbol(&mut self, symbol: &[u8], ref_price_ticks: i64) -> Option<usize> {
        if self.num_symbols >= MAX_SYMBOLS || symbol.is_empty() || symbol.len() > 8 {
            return None;
        }
        let id = self.num_symbols;
        self.symbols[id].name[..symbol.len()].copy_from_slice(symbol);
        self.symbols[id].name_len = symbol.len();
        self.symbols[id].ref_price_ticks = ref_price_ticks;
        self.symbols[id].net_position = 0;
        self.num_symbols += 1;
        Some(id)
    }

    /// Enables or disables the global kill switch.
    #[inline]
    pub fn set_kill_switch(&mut self, active: bool) {
        self.cfg.kill_switch = active;
    }

    /// Enables or disables duplicate ClOrdID checking (useful for repeated-frame benchmarks).
    #[inline]
    pub fn set_dedup_enabled(&mut self, enabled: bool) {
        self.dedup_enabled = enabled;
    }

    /// Looks up a symbol ID in O(num_symbols) with zero allocation.
    #[inline]
    pub fn lookup_symbol(&self, symbol: &[u8]) -> Option<usize> {
        for (i, s) in self.symbols.iter().enumerate().take(self.num_symbols) {
            if s.name_len == symbol.len() && &s.name[..s.name_len] == symbol {
                return Some(i);
            }
        }
        None
    }

    /// Returns the current net position for a symbol ID.
    #[inline]
    pub fn net_position(&self, symbol_id: usize) -> i64 {
        self.symbols[symbol_id].net_position
    }

    /// Resets per-symbol net positions to zero (e.g. start of trading session).
    pub fn reset_positions(&mut self) {
        for i in 0..self.num_symbols {
            self.symbols[i].net_position = 0;
        }
    }

    /// Runs all pre-trade risk checks in O(1) time and updates net exposure on approval.
    #[inline]
    pub fn check_new_order(
        &mut self,
        cl_ord_id: &[u8],
        symbol: &[u8],
        side: Side,
        qty: u64,
        price_ticks: i64,
        now_ns: u64,
    ) -> RiskDecision {
        if self.cfg.kill_switch {
            return RiskDecision::Rejected(RiskRejectReason::KillSwitchActive);
        }
        if qty == 0 || price_ticks <= 0 {
            return RiskDecision::Rejected(RiskRejectReason::InvalidOrder);
        }
        let Some(sym_id) = self.lookup_symbol(symbol) else {
            return RiskDecision::Rejected(RiskRejectReason::UnknownSymbol);
        };

        // 1. Rate limiter (1-second tumbling window)
        if now_ns.saturating_sub(self.window_start_ns) >= 1_000_000_000 {
            self.window_start_ns = now_ns;
            self.window_count = 0;
        }
        self.window_count += 1;
        if self.window_count > self.cfg.max_orders_per_sec {
            return RiskDecision::Rejected(RiskRejectReason::RateLimitExceeded);
        }

        // 2. Max single-order quantity
        if qty > self.cfg.max_order_qty {
            return RiskDecision::Rejected(RiskRejectReason::MaxQtyExceeded);
        }

        // 3. Max single-order notional
        let notional_usd =
            (qty as u128).saturating_mul(price_ticks as u128) / (PRICE_SCALE as u128);
        if notional_usd > self.cfg.max_notional_usd as u128 {
            return RiskDecision::Rejected(RiskRejectReason::MaxNotionalExceeded);
        }

        // 4. Fat-finger price collar around reference mid-price
        let ref_px = self.symbols[sym_id].ref_price_ticks;
        let max_dev = ((ref_px as i128) * (self.cfg.fat_finger_bps as i128)) / 10_000;
        let dev = (price_ticks as i128 - ref_px as i128).abs();
        if dev > max_dev {
            return RiskDecision::Rejected(RiskRejectReason::FatFingerPriceCollar);
        }

        // 5. Projected net inventory limit
        let signed_qty = match side {
            Side::Buy => qty as i64,
            Side::Sell => -(qty as i64),
        };
        let projected_pos = self.symbols[sym_id].net_position.saturating_add(signed_qty);
        if projected_pos.abs() > self.cfg.max_net_position {
            return RiskDecision::Rejected(RiskRejectReason::InventoryLimitExceeded);
        }

        // 6. Duplicate ClOrdID check & collision-safe linear-probing active-order tracking
        if self.dedup_enabled {
            let h = fnv1a_64(cl_ord_id);
            let start = (h as usize) & DEDUP_MASK;
            let mut insert_slot: Option<usize> = None;
            for step in 0..MAX_PROBE_LEN {
                let idx = (start + step) & DEDUP_MASK;
                let entry = self.active_orders[idx];
                match entry.state {
                    SlotState::Empty => {
                        if insert_slot.is_none() {
                            insert_slot = Some(idx);
                        }
                        break;
                    }
                    SlotState::Active | SlotState::Canceled => {
                        if entry.cl_ord_hash == h {
                            return RiskDecision::Rejected(RiskRejectReason::DuplicateClOrdId);
                        }
                        if entry.state == SlotState::Canceled && insert_slot.is_none() {
                            insert_slot = Some(idx);
                        }
                    }
                }
            }
            let Some(slot) = insert_slot else {
                return RiskDecision::Rejected(RiskRejectReason::RateLimitExceeded);
            };
            self.active_orders[slot] = ActiveOrder {
                cl_ord_hash: h,
                symbol_id: sym_id,
                side,
                qty,
                state: SlotState::Active,
            };
        }

        self.symbols[sym_id].net_position = projected_pos;
        RiskDecision::Approved
    }

    /// Cancels an active order by `OrigClOrdID` via linear probing and releases net exposure.
    #[inline]
    pub fn cancel_order(&mut self, orig_cl_ord_id: &[u8]) -> RiskDecision {
        let h = fnv1a_64(orig_cl_ord_id);
        let start = (h as usize) & DEDUP_MASK;
        for step in 0..MAX_PROBE_LEN {
            let idx = (start + step) & DEDUP_MASK;
            let entry = &mut self.active_orders[idx];
            match entry.state {
                SlotState::Empty => return RiskDecision::Rejected(RiskRejectReason::UnknownOrder),
                SlotState::Active if entry.cl_ord_hash == h => {
                    entry.state = SlotState::Canceled;
                    let signed_qty = match entry.side {
                        Side::Buy => entry.qty as i64,
                        Side::Sell => -(entry.qty as i64),
                    };
                    self.symbols[entry.symbol_id].net_position = self.symbols[entry.symbol_id]
                        .net_position
                        .saturating_sub(signed_qty);
                    return RiskDecision::Approved;
                }
                SlotState::Canceled if entry.cl_ord_hash == h => {
                    return RiskDecision::Rejected(RiskRejectReason::UnknownOrder);
                }
                _ => continue,
            }
        }
        RiskDecision::Rejected(RiskRejectReason::UnknownOrder)
    }
}

#[inline]
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    if hash == 0 {
        1
    } else {
        hash
    }
}
