use rust_fix_matching_gateway::fix::{
    encode_cancel_request, encode_new_order_single, parse_fix_message, FixError, MsgType, Side,
    PRICE_SCALE,
};
use rust_fix_matching_gateway::gateway::FixOrderGateway;
use rust_fix_matching_gateway::risk::{RiskConfig, RiskDecision, RiskEngine, RiskRejectReason};

fn build_gateway() -> FixOrderGateway {
    let mut risk = RiskEngine::new(RiskConfig {
        max_order_qty: 1_000,
        max_notional_usd: 250_000,
        fat_finger_bps: 200, // ±2%
        max_net_position: 1_500,
        max_orders_per_sec: 5,
        kill_switch: false,
    });
    risk.register_symbol(b"AAPL", 200 * PRICE_SCALE);
    risk.register_symbol(b"MSFT", 400 * PRICE_SCALE);
    FixOrderGateway::new(risk)
}

#[test]
fn test_fix_roundtrip_and_checksum_validation() {
    let mut buf = [0u8; 256];
    let n = encode_new_order_single(
        &mut buf,
        b"CLORD-42",
        b"AAPL",
        Side::Buy,
        250,
        200 * PRICE_SCALE + 1250,
    )
    .expect("encode");

    let msg = parse_fix_message(&buf[..n]).expect("parse");
    assert_eq!(msg.msg_type, MsgType::NewOrderSingle);
    assert_eq!(msg.cl_ord_id, b"CLORD-42");
    assert_eq!(msg.symbol, b"AAPL");
    assert_eq!(msg.side, Side::Buy);
    assert_eq!(msg.qty, 250);
    assert_eq!(msg.price_ticks, 200 * PRICE_SCALE + 1250);

    // Corrupt a byte inside the body -> ChecksumMismatch
    let mut bad = buf;
    bad[25] ^= 0x01;
    assert_eq!(
        parse_fix_message(&bad[..n]),
        Err(FixError::ChecksumMismatch)
    );
}

#[test]
fn test_all_pretrade_risk_controls() {
    let mut gw = build_gateway();
    let mut in_buf = [0u8; 256];
    let mut out_buf = [0u8; 256];

    // 1. Valid order approved and ExecutionReport (35=8) is valid FIX 4.4
    let n = encode_new_order_single(
        &mut in_buf,
        b"O1",
        b"AAPL",
        Side::Buy,
        500,
        200 * PRICE_SCALE,
    )
    .unwrap();
    let (out_len, dec) = gw
        .on_fix_frame(&in_buf[..n], &mut out_buf, 1_000_000_000)
        .unwrap();
    assert_eq!(dec, RiskDecision::Approved);
    let rep = parse_fix_message(&out_buf[..out_len]).expect("valid exec report");
    assert_eq!(rep.msg_type, MsgType::ExecutionReport);
    assert_eq!(rep.cl_ord_id, b"O1");

    // 2. Duplicate ClOrdID rejected
    let (_, dec) = gw
        .on_fix_frame(&in_buf[..n], &mut out_buf, 1_000_001_000)
        .unwrap();
    assert_eq!(
        dec,
        RiskDecision::Rejected(RiskRejectReason::DuplicateClOrdId)
    );

    // 3. Max single-order qty exceeded
    let n = encode_new_order_single(
        &mut in_buf,
        b"O2",
        b"AAPL",
        Side::Buy,
        1_001,
        200 * PRICE_SCALE,
    )
    .unwrap();
    let (_, dec) = gw
        .on_fix_frame(&in_buf[..n], &mut out_buf, 1_000_002_000)
        .unwrap();
    assert_eq!(
        dec,
        RiskDecision::Rejected(RiskRejectReason::MaxQtyExceeded)
    );

    // 4. Max notional exceeded ($400 * 700 = $280,000 > $250,000)
    let n = encode_new_order_single(
        &mut in_buf,
        b"O3",
        b"MSFT",
        Side::Buy,
        700,
        400 * PRICE_SCALE,
    )
    .unwrap();
    let (_, dec) = gw
        .on_fix_frame(&in_buf[..n], &mut out_buf, 1_000_003_000)
        .unwrap();
    assert_eq!(
        dec,
        RiskDecision::Rejected(RiskRejectReason::MaxNotionalExceeded)
    );

    // 5. Fat-finger price collar (+5% > ±2%)
    let n = encode_new_order_single(
        &mut in_buf,
        b"O4",
        b"AAPL",
        Side::Buy,
        100,
        210 * PRICE_SCALE,
    )
    .unwrap();
    let (_, dec) = gw
        .on_fix_frame(&in_buf[..n], &mut out_buf, 1_000_004_000)
        .unwrap();
    assert_eq!(
        dec,
        RiskDecision::Rejected(RiskRejectReason::FatFingerPriceCollar)
    );

    // 6. Rate limit exceeded (6th order in same 1-second window)
    let n = encode_new_order_single(
        &mut in_buf,
        b"O5",
        b"AAPL",
        Side::Buy,
        100,
        200 * PRICE_SCALE,
    )
    .unwrap();
    let (_, dec) = gw
        .on_fix_frame(&in_buf[..n], &mut out_buf, 1_000_005_000)
        .unwrap();
    assert_eq!(
        dec,
        RiskDecision::Rejected(RiskRejectReason::RateLimitExceeded)
    );

    // 7. New second window -> Inventory limit exceeded (current +500, +1000 OK -> +1500, +100 rejected)
    let n = encode_new_order_single(
        &mut in_buf,
        b"O6",
        b"AAPL",
        Side::Buy,
        1_000,
        200 * PRICE_SCALE,
    )
    .unwrap();
    let (_, dec) = gw
        .on_fix_frame(&in_buf[..n], &mut out_buf, 2_500_000_000)
        .unwrap();
    assert_eq!(dec, RiskDecision::Approved);

    let n = encode_new_order_single(
        &mut in_buf,
        b"O7",
        b"AAPL",
        Side::Buy,
        100,
        200 * PRICE_SCALE,
    )
    .unwrap();
    let (_, dec) = gw
        .on_fix_frame(&in_buf[..n], &mut out_buf, 2_500_001_000)
        .unwrap();
    assert_eq!(
        dec,
        RiskDecision::Rejected(RiskRejectReason::InventoryLimitExceeded)
    );

    // 8. Kill switch blocks everything immediately
    gw.risk.set_kill_switch(true);
    let n = encode_new_order_single(
        &mut in_buf,
        b"O8",
        b"AAPL",
        Side::Sell,
        100,
        200 * PRICE_SCALE,
    )
    .unwrap();
    let (_, dec) = gw
        .on_fix_frame(&in_buf[..n], &mut out_buf, 2_500_002_000)
        .unwrap();
    assert_eq!(
        dec,
        RiskDecision::Rejected(RiskRejectReason::KillSwitchActive)
    );
}

#[test]
fn test_stress_100k_balanced_orders() {
    let mut risk = RiskEngine::new(RiskConfig {
        max_orders_per_sec: 1_000_000,
        ..RiskConfig::default()
    });
    let aapl = risk.register_symbol(b"AAPL", 195 * PRICE_SCALE).unwrap();
    risk.set_dedup_enabled(false);
    let mut gw = FixOrderGateway::new(risk);

    let mut buy_buf = [0u8; 256];
    let buy_len = encode_new_order_single(
        &mut buy_buf,
        b"B1",
        b"AAPL",
        Side::Buy,
        50,
        195 * PRICE_SCALE,
    )
    .unwrap();
    let mut sell_buf = [0u8; 256];
    let sell_len = encode_new_order_single(
        &mut sell_buf,
        b"S1",
        b"AAPL",
        Side::Sell,
        50,
        195 * PRICE_SCALE,
    )
    .unwrap();
    let mut out_buf = [0u8; 256];

    for i in 0..100_000u64 {
        let frame = if i & 1 == 0 {
            &buy_buf[..buy_len]
        } else {
            &sell_buf[..sell_len]
        };
        let (_, dec) = gw.on_fix_frame(frame, &mut out_buf, i * 100).unwrap();
        assert_eq!(dec, RiskDecision::Approved);
    }
    assert_eq!(gw.stats.orders_approved, 100_000);
    assert_eq!(gw.risk.net_position(aapl), 0);
}

#[test]
fn test_cancel_releases_exposure_and_rejects_unknown() {
    let mut gw = build_gateway();
    let mut in_buf = [0u8; 256];
    let mut out_buf = [0u8; 256];

    let n = encode_new_order_single(
        &mut in_buf,
        b"ORD-CXL-1",
        b"AAPL",
        Side::Buy,
        1_000,
        200 * PRICE_SCALE,
    )
    .unwrap();
    let (_, dec) = gw
        .on_fix_frame(&in_buf[..n], &mut out_buf, 1_000_000_000)
        .unwrap();
    assert_eq!(dec, RiskDecision::Approved);
    assert_eq!(gw.risk.net_position(0), 1_000);

    // Cancel releases full +1,000 net position exposure
    let n = encode_cancel_request(&mut in_buf, b"CXL-1", b"ORD-CXL-1", b"AAPL", Side::Buy).unwrap();
    let (_, dec) = gw
        .on_fix_frame(&in_buf[..n], &mut out_buf, 1_000_001_000)
        .unwrap();
    assert_eq!(dec, RiskDecision::Approved);
    assert_eq!(gw.risk.net_position(0), 0);

    // Second cancel of the same OrigClOrdID is rejected as UnknownOrder
    let n = encode_cancel_request(&mut in_buf, b"CXL-2", b"ORD-CXL-1", b"AAPL", Side::Buy).unwrap();
    let (_, dec) = gw
        .on_fix_frame(&in_buf[..n], &mut out_buf, 1_000_002_000)
        .unwrap();
    assert_eq!(dec, RiskDecision::Rejected(RiskRejectReason::UnknownOrder));
}
