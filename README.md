# rust-fix-matching-gateway

[![CI](https://github.com/taku629/rust-fix-matching-gateway/actions/workflows/ci.yml/badge.svg)](https://github.com/taku629/rust-fix-matching-gateway/actions/workflows/ci.yml)

Zero-copy **Rust FIX 4.4** parser/encoder and deterministic **\(O(1)\) pre-trade risk gateway** built with `#![deny(unsafe_code)]`, zero external dependencies, and zero hot-path heap allocations.

## Architecture

1. **Zero-Copy FIX 4.4 Wire Engine (`src/fix.rs`)**
   - Borrows `&'a [u8]` fields (`ClOrdID`, `Symbol`, `OrigClOrdID`) directly from the inbound wire frame without allocating `String` or `Vec`.
   - Enforces `8=FIX.4.4`, exact `9=BodyLength`, and modulo-256 `10=CheckSum` validation.
   - Parses prices into fixed-point ticks (`1 tick = 0.0001`, `i64`) to eliminate floating-point drift on the hot path.
   - Encodes complete `ExecutionReport (35=8)` frames directly into caller-provided stack buffers.

2. **Deterministic \(O(1)\) Pre-Trade Risk Engine (`src/risk.rs`)**
   - Global **Kill Switch** (`103=1`)
   - **Tumbling 1-second Rate Limiter** (`max_orders_per_sec`, `103=16`)
   - **Max Single-Order Quantity** (`103=13`) & **Max Single-Order Notional** (`103=14`)
   - **Fat-Finger Price Collar** around per-symbol reference mid-price in bps (`103=15`)
   - **Net Inventory Limit** (`max_net_position`, `103=17`)
   - **Duplicate `ClOrdID` Detection** & **Live `OrderCancelRequest (35=F)` Exposure Release** via pre-allocated 65,536-slot FNV-1a table (`103=6`, `103=18`)

3. **End-to-End Order Gateway (`src/gateway.rs`) & Zero-Allocation Proof (`tests/zero_alloc_proof.rs`)**
   - Inbound FIX 4.4 `NewOrderSingle (35=D)` / `OrderCancelRequest (35=F)` → Zero-Copy Parse → Pre-Trade Risk Check → Outbound FIX 4.4 `ExecutionReport (35=8)` (`39=0` New or `39=8` Rejected with `103=OrdRejReason`).
   - Verified with a custom `#[global_allocator]` counting allocator proving **strictly `0` heap allocations** across 4,000 end-to-end `35=D` + `35=F` hot-path frames.

## Verified Benchmark Results (300,000 Frames, `--release`)

| Stage | Throughput | p50 | p90 | p99 | p99.9 |
|---|---:|---:|---:|---:|---:|
| **FIX 4.4 Zero-Copy Parse** | `7.78 M msgs/s` | `90.0 ns` | `97.0 ns` | `107.0 ns` | `155.0 ns` |
| **Pre-Trade Risk Check O(1)** | `14.12 M msgs/s` | `38.0 ns` | `41.0 ns` | `46.0 ns` | `69.0 ns` |
| **Full E2E Gateway (Parse + Risk + Encode)** | `5.22 M msgs/s` | `160.0 ns` | `179.0 ns` | `195.0 ns` | `263.0 ns` |

![Rust FIX 4.4 Gateway Latency](docs/figures/fix_gateway_latency.svg)

## Quick Start

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --release
cargo run --release -- --iters 300000 --json results/bench_summary.json
```
