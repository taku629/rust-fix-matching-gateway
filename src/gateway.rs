//! End-to-end FIX 4.4 order gateway combining zero-copy parsing, pre-trade risk, and encoding.

use crate::fix::{encode_execution_report, parse_fix_message, FixError, MsgType};
use crate::risk::{RiskDecision, RiskEngine};

/// Gateway telemetry counters.
#[derive(Debug, Default, Clone, Copy)]
pub struct GatewayStats {
    /// Total inbound frames processed.
    pub frames_processed: u64,
    /// Orders approved by pre-trade risk.
    pub orders_approved: u64,
    /// Orders rejected by pre-trade risk.
    pub orders_rejected: u64,
    /// Frames rejected due to malformed FIX wire syntax or bad checksum.
    pub parse_errors: u64,
}

/// Low-latency FIX 4.4 pre-trade risk & order gateway.
pub struct FixOrderGateway {
    /// Underlying O(1) pre-trade risk engine.
    pub risk: RiskEngine,
    next_order_id: u64,
    /// Telemetry counters.
    pub stats: GatewayStats,
}

impl FixOrderGateway {
    /// Creates a new FIX 4.4 order gateway wrapping a `RiskEngine`.
    pub fn new(risk: RiskEngine) -> Self {
        Self {
            risk,
            next_order_id: 1,
            stats: GatewayStats::default(),
        }
    }

    /// Processes a raw inbound FIX 4.4 frame and writes an `ExecutionReport (35=8)` into `out_buf`.
    ///
    /// Performs zero heap allocations on the hot path.
    #[inline]
    pub fn on_fix_frame(
        &mut self,
        raw_in: &[u8],
        out_buf: &mut [u8],
        now_ns: u64,
    ) -> Result<(usize, RiskDecision), FixError> {
        self.stats.frames_processed += 1;
        let msg = match parse_fix_message(raw_in) {
            Ok(m) => m,
            Err(e) => {
                self.stats.parse_errors += 1;
                return Err(e);
            }
        };

        let decision = match msg.msg_type {
            MsgType::NewOrderSingle => self.risk.check_new_order(
                msg.cl_ord_id,
                msg.symbol,
                msg.side,
                msg.qty,
                msg.price_ticks,
                now_ns,
            ),
            MsgType::OrderCancelRequest => match msg.orig_cl_ord_id {
                Some(orig_id) => self.risk.cancel_order(orig_id),
                None => return Err(FixError::MissingOrInvalidField),
            },
            MsgType::ExecutionReport => return Err(FixError::UnsupportedMsgType),
        };

        let order_id = self.next_order_id;
        self.next_order_id += 1;

        let (accepted, rej_code) = match decision {
            RiskDecision::Approved => {
                self.stats.orders_approved += 1;
                (true, None)
            }
            RiskDecision::Rejected(reason) => {
                self.stats.orders_rejected += 1;
                (false, Some(reason.fix_reject_code()))
            }
        };

        let written = encode_execution_report(
            out_buf,
            order_id,
            msg.cl_ord_id,
            msg.symbol,
            msg.side,
            msg.qty,
            msg.price_ticks,
            accepted,
            rej_code,
        )?;
        Ok((written, decision))
    }
}
