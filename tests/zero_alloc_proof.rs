use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use rust_fix_matching_gateway::fix::{
    encode_cancel_request, encode_new_order_single, Side, PRICE_SCALE,
};
use rust_fix_matching_gateway::gateway::FixOrderGateway;
use rust_fix_matching_gateway::risk::{RiskConfig, RiskDecision, RiskEngine};

struct CountingAlloc;

static TRACKING: AtomicBool = AtomicBool::new(false);
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if TRACKING.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[test]
fn prove_zero_heap_allocations_on_fix_hot_path() {
    let mut risk = RiskEngine::new(RiskConfig {
        max_orders_per_sec: 1_000_000,
        ..RiskConfig::default()
    });
    let aapl = risk.register_symbol(b"AAPL", 200 * PRICE_SCALE).unwrap();
    let mut gw = FixOrderGateway::new(risk);

    let mut new_buf = [0u8; 256];
    let mut cxl_buf = [0u8; 256];
    let mut out_buf = [0u8; 256];

    // Pre-encode a batch of distinct frames before enabling allocation tracking
    let mut new_frames = Vec::with_capacity(2000);
    let mut cxl_frames = Vec::with_capacity(2000);
    for i in 0..2000u64 {
        let cl_id = format!("O{i}");
        let cx_id = format!("C{i}");
        let n1 = encode_new_order_single(
            &mut new_buf,
            cl_id.as_bytes(),
            b"AAPL",
            Side::Buy,
            100,
            200 * PRICE_SCALE,
        )
        .unwrap();
        let n2 = encode_cancel_request(
            &mut cxl_buf,
            cx_id.as_bytes(),
            cl_id.as_bytes(),
            b"AAPL",
            Side::Buy,
        )
        .unwrap();
        new_frames.push(new_buf[..n1].to_vec());
        cxl_frames.push(cxl_buf[..n2].to_vec());
    }

    ALLOC_COUNT.store(0, Ordering::SeqCst);
    TRACKING.store(true, Ordering::SeqCst);

    for i in 0..2000usize {
        let (_, d1) = gw
            .on_fix_frame(&new_frames[i], &mut out_buf, (i as u64) * 1000)
            .unwrap();
        assert_eq!(d1, RiskDecision::Approved);
        let (_, d2) = gw
            .on_fix_frame(&cxl_frames[i], &mut out_buf, (i as u64) * 1000 + 500)
            .unwrap();
        assert_eq!(d2, RiskDecision::Approved);
    }

    TRACKING.store(false, Ordering::SeqCst);
    let allocs = ALLOC_COUNT.load(Ordering::SeqCst);
    assert_eq!(
        allocs, 0,
        "Expected 0 heap allocations on FIX hot path, got {allocs}"
    );
    assert_eq!(gw.risk.net_position(aapl), 0);
}

#[test]
fn linear_probing_handles_hash_bucket_collisions_without_overwriting() {
    // Find two distinct ClOrdIDs colliding onto the same 16-bit table bucket (FNV-1a mod 65536).
    let fnv = |b: &[u8]| -> u64 {
        let mut h = 0xcbf29ce484222325u64;
        for &x in b {
            h ^= x as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        h
    };
    let id_a = b"COL_A".to_vec();
    let bucket_a = (fnv(&id_a) as usize) & 65_535;
    let mut id_b = Vec::new();
    for i in 0..500_000u64 {
        let cand = format!("COL_{i}").into_bytes();
        if ((fnv(&cand) as usize) & 65_535) == bucket_a && cand != id_a {
            id_b = cand;
            break;
        }
    }
    assert!(!id_b.is_empty());

    let mut risk = RiskEngine::new(RiskConfig::default());
    let aapl = risk.register_symbol(b"AAPL", 200 * PRICE_SCALE).unwrap();

    assert_eq!(
        risk.check_new_order(&id_a, b"AAPL", Side::Buy, 100, 200 * PRICE_SCALE, 1000),
        RiskDecision::Approved
    );
    assert_eq!(
        risk.check_new_order(&id_b, b"AAPL", Side::Buy, 250, 200 * PRICE_SCALE, 2000),
        RiskDecision::Approved
    );
    assert_eq!(risk.net_position(aapl), 350);

    // Cancel both in reverse order; neither entry may have overwritten the other.
    assert_eq!(risk.cancel_order(&id_b), RiskDecision::Approved);
    assert_eq!(risk.net_position(aapl), 100);
    assert_eq!(risk.cancel_order(&id_a), RiskDecision::Approved);
    assert_eq!(risk.net_position(aapl), 0);
}
