use std::hint::black_box;
use std::time::Instant;

use rust_fix_matching_gateway::fix::{
    encode_new_order_single, parse_fix_message, Side, PRICE_SCALE,
};
use rust_fix_matching_gateway::gateway::FixOrderGateway;
use rust_fix_matching_gateway::risk::{RiskConfig, RiskEngine};

struct BenchResult {
    name: &'static str,
    iters: usize,
    throughput_mops: f64,
    p50_ns: f64,
    p90_ns: f64,
    p99_ns: f64,
    p999_ns: f64,
}

fn measure_stage<F: FnMut(usize)>(name: &'static str, iters: usize, mut f: F) -> BenchResult {
    // Warmup
    for i in 0..10_000 {
        f(i);
    }

    let mut samples_ns = Vec::with_capacity(iters);
    let total_start = Instant::now();
    for i in 0..iters {
        let t0 = Instant::now();
        f(i);
        samples_ns.push(t0.elapsed().as_nanos() as u64);
    }
    let total_secs = total_start.elapsed().as_secs_f64();
    samples_ns.sort_unstable();

    let pct = |p: f64| -> f64 {
        let idx = (((samples_ns.len() - 1) as f64) * p).round() as usize;
        samples_ns[idx] as f64
    };

    BenchResult {
        name,
        iters,
        throughput_mops: (iters as f64) / total_secs / 1_000_000.0,
        p50_ns: pct(0.50),
        p90_ns: pct(0.90),
        p99_ns: pct(0.99),
        p999_ns: pct(0.999),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut iters: usize = 300_000;
    let mut json_out: Option<String> = None;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--iters" if i + 1 < args.len() => {
                iters = args[i + 1].parse().unwrap_or(300_000);
                i += 2;
            }
            "--json" if i + 1 < args.len() => {
                json_out = Some(args[i + 1].clone());
                i += 2;
            }
            _ => i += 1,
        }
    }

    let mut buy_buf = [0u8; 256];
    let buy_len = encode_new_order_single(
        &mut buy_buf,
        b"ORD100001",
        b"AAPL",
        Side::Buy,
        100,
        195 * PRICE_SCALE + 2500,
    )
    .expect("encode buy");

    let mut sell_buf = [0u8; 256];
    let sell_len = encode_new_order_single(
        &mut sell_buf,
        b"ORD100002",
        b"AAPL",
        Side::Sell,
        100,
        195 * PRICE_SCALE + 2500,
    )
    .expect("encode sell");

    let buy_frame = &buy_buf[..buy_len];
    let sell_frame = &sell_buf[..sell_len];

    // 1. Parse-only benchmark
    let r_parse = measure_stage("FIX 4.4 Zero-Copy Parse", iters, |k| {
        let frame = if k & 1 == 0 { buy_frame } else { sell_frame };
        let parsed = parse_fix_message(black_box(frame)).expect("parse");
        black_box(parsed);
    });

    // 2. Risk-only benchmark
    let mut risk_only = RiskEngine::new(RiskConfig {
        max_orders_per_sec: 100_000_000,
        ..RiskConfig::default()
    });
    risk_only.register_symbol(b"AAPL", 195 * PRICE_SCALE + 2500);
    risk_only.set_dedup_enabled(false);
    let r_risk = measure_stage("Pre-Trade Risk Check O(1)", iters, |k| {
        let side = if k & 1 == 0 { Side::Buy } else { Side::Sell };
        let dec = risk_only.check_new_order(
            b"ORD100001",
            b"AAPL",
            side,
            100,
            195 * PRICE_SCALE + 2500,
            (k as u64) * 100,
        );
        black_box(dec);
    });

    // 3. Full End-to-End Gateway (Parse + Risk + ExecutionReport Encode)
    let mut risk_gw = RiskEngine::new(RiskConfig {
        max_orders_per_sec: 100_000_000,
        ..RiskConfig::default()
    });
    risk_gw.register_symbol(b"AAPL", 195 * PRICE_SCALE + 2500);
    risk_gw.set_dedup_enabled(false);
    let mut gw = FixOrderGateway::new(risk_gw);
    let mut out_buf = [0u8; 256];

    let r_e2e = measure_stage("Full E2E Gateway (Parse+Risk+Encode)", iters, |k| {
        let frame = if k & 1 == 0 { buy_frame } else { sell_frame };
        let res = gw
            .on_fix_frame(black_box(frame), &mut out_buf, (k as u64) * 100)
            .expect("e2e");
        black_box(res);
    });

    let results = [&r_parse, &r_risk, &r_e2e];
    println!(
        "{:<38} {:>12} {:>9} {:>9} {:>9} {:>9}",
        "Stage", "M msgs/s", "p50(ns)", "p90(ns)", "p99(ns)", "p99.9(ns)"
    );
    println!("{}", "-".repeat(90));
    for r in &results {
        println!(
            "{:<38} {:>12.2} {:>9.1} {:>9.1} {:>9.1} {:>9.1}",
            r.name, r.throughput_mops, r.p50_ns, r.p90_ns, r.p99_ns, r.p999_ns
        );
    }

    if let Some(path) = json_out {
        let mut s = String::from("{\n  \"stages\": [\n");
        for (idx, r) in results.iter().enumerate() {
            let comma = if idx + 1 < results.len() { "," } else { "" };
            s.push_str(&format!(
                "    {{\"name\": \"{}\", \"iters\": {}, \"throughput_mops\": {:.4}, \"p50_ns\": {:.1}, \"p90_ns\": {:.1}, \"p99_ns\": {:.1}, \"p999_ns\": {:.1}}}{}\n",
                r.name, r.iters, r.throughput_mops, r.p50_ns, r.p90_ns, r.p99_ns, r.p999_ns, comma
            ));
        }
        s.push_str("  ]\n}\n");
        if let Some(parent) = std::path::Path::new(&path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(&path, s).expect("write json");
    }
}
