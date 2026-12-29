from __future__ import annotations

import json
from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt
import numpy as np


def main() -> None:
    root = Path(__file__).resolve().parents[1]
    data = json.loads((root / "results" / "bench_summary.json").read_text())
    stages = data["stages"]

    labels = [s["name"].replace(" (", "\n(") for s in stages]
    p50 = [s["p50_ns"] for s in stages]
    p99 = [s["p99_ns"] for s in stages]
    p999 = [s["p999_ns"] for s in stages]
    tput = [s["throughput_mops"] for s in stages]

    fig, (ax1, ax2) = plt.subplots(1, 2, figsize=(12.0, 4.6))
    x = np.arange(len(labels))
    w = 0.25

    ax1.bar(x - w, p50, width=w, label="p50 (ns)", color="#2563eb")
    ax1.bar(x, p99, width=w, label="p99 (ns)", color="#f59e0b")
    ax1.bar(x + w, p999, width=w, label="p99.9 (ns)", color="#dc2626")
    ax1.set_xticks(x)
    ax1.set_xticklabels(labels, fontsize=8.5)
    ax1.set_ylabel("Latency (ns)")
    ax1.set_title("Rust Zero-Copy FIX 4.4 Gateway Latency")
    ax1.legend()
    ax1.grid(axis="y", alpha=0.3)

    colors = ["#2563eb", "#16a34a", "#7c3aed"]
    bars = ax2.bar(x, tput, width=0.5, color=colors)
    ax2.set_xticks(x)
    ax2.set_xticklabels(labels, fontsize=8.5)
    ax2.set_ylabel("Throughput (M msgs/sec)")
    ax2.set_title("Single-Thread Sustained Throughput")
    ax2.grid(axis="y", alpha=0.3)
    for b, v in zip(bars, tput):
        ax2.text(b.get_x() + b.get_width() / 2, v + 0.3, f"{v:.2f}M/s", ha="center", fontsize=9)

    fig.tight_layout()
    out = root / "docs" / "figures" / "fix_gateway_latency.svg"
    out.parent.mkdir(parents=True, exist_ok=True)
    fig.savefig(out)
    plt.close(fig)
    print(f"Saved {out}")


if __name__ == "__main__":
    main()
