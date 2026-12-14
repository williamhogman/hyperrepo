//! What the hot opcodes cost in the core, with no kernel: an indication
//! for the reader of a budget, never a budget itself (the round-trip
//! budgets count requests, and a mount adds the kernel's share).
//!
//! ```sh
//! cargo test -p hr-snapfs --release --test perf -- --ignored --nocapture
//! ```
//!
//! prints `RESULT <metric> <value> <unit> <conditions>` lines. Each
//! request is handled 200,000 times on one thread from request bytes
//! built beforehand; the value is the median of five such runs.

// Helpers outside a test function unwrap too: a failed step of a test is
// a failed test.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::sync::Arc;
use std::time::Instant;

use hr_fuse::ThreadBuffers;
use hr_fuse::abi::Opcode;
use hr_snapfs::core::Handled;

use support::{Fixture, read_in, request_bytes};

#[test]
#[ignore = "a measurement: run it in release, on a machine that is not busy"]
fn the_cost_of_the_hot_opcodes() {
    let mut fx = Fixture::new("perf", 1);
    let one = fx.one.clone();
    let root = fx.walk(&one, "").nodeid;
    let wide = fx.walk(&one, "wide").nodeid;
    let readme = fx.walk(&one, "README.md").nodeid;
    let big = fx.walk(&one, "big.bin").nodeid;
    let lookup = |parent: u64, name: &str| {
        let mut body = name.as_bytes().to_vec();
        body.push(0);
        request_bytes(Opcode::Lookup, 1, parent, &body)
    };
    let cases = [
        ("lookup", lookup(root, "README.md"), 1u64),
        ("lookup_negative", lookup(root, ".gitignore"), 1),
        ("getattr", request_bytes(Opcode::Getattr, 2, readme, &[0; 16]), 1),
        // 25 entries fit a 4 KiB reply: the cost is per entry.
        ("readdirplus_entry", request_bytes(Opcode::Readdirplus, 3, wide, &read_in(2, 4096)), 25),
        ("read_6_bytes", request_bytes(Opcode::Read, 4, readme, &read_in(0, 4096)), 1),
        ("read_128k_of_chunked", request_bytes(Opcode::Read, 4, big, &read_in(0, 131_072)), 1),
    ];
    let transport = Arc::clone(&fx.transport);
    let mut buffers = ThreadBuffers::new();
    let load = std::fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|text| text.split(' ').next().map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned());
    for (name, request, units) in cases {
        let rounds: u32 = if name == "read_128k_of_chunked" { 2_000 } else { 200_000 };
        let mut runs: Vec<u128> = (0..5)
            .map(|_| {
                let start = Instant::now();
                for _ in 0..rounds {
                    let handled = fx.fs.handle(&request, &mut buffers, &transport);
                    assert_eq!(handled, Handled::Reply);
                }
                start.elapsed().as_nanos() / (u128::from(rounds) * u128::from(units))
            })
            .collect();
        runs.sort_unstable();
        println!(
            "RESULT snapfs_core_{name} {} ns threads=1,rounds={rounds},runs=5,stat=median,\
             kernel=none,load1={load}",
            runs[2]
        );
    }
}
