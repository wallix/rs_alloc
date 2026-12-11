//! `maps_hash`: the hash-table half of `maps` alone: small HashMaps and
//! HashSets built and dropped (hashbrown allocates its tables 16-byte
//! aligned and grows by a fresh table, a rehash and a drop). The hasher has
//! fixed keys, so every run probes the same way.
//! Argument: step count; the harness takes Ir(2n) - Ir(n).
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, DefaultHasher};

#[path = "../arm.rs"]
mod arm;
#[global_allocator]
static A: arm::Arm = arm::ARM;

type Fixed = BuildHasherDefault<DefaultHasher>;

fn main() {
    let n: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(20000);
    let mut sink = 0u64;
    for r in 0..n / 1000 {
        for k in 0..200u64 {
            let mut m: HashMap<u64, u64, Fixed> = HashMap::default();
            for i in 0..(k % 13) {
                m.insert(i * 7 + r, i);
            }
            let s: HashSet<u32, Fixed> = (0..(k % 7) as u32).collect();
            sink = sink.wrapping_add(m.len() as u64 + s.len() as u64);
        }
    }
    println!("{sink}");
}
