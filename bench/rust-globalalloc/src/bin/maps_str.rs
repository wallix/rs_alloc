//! `maps_str`: the string and B-tree half of `maps` alone: 400 formatted
//! Strings pushed on a growing Vec (realloc), cloned into a BTreeMap, and a
//! growing `Vec<u128>`.
//! Argument: step count; the harness takes Ir(2n) - Ir(n).
use std::collections::BTreeMap;

#[path = "../arm.rs"]
mod arm;
#[global_allocator]
static A: arm::Arm = arm::ARM;

fn main() {
    let n: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(20000);
    let mut sink = 0u64;
    for r in 0..n / 1000 {
        let mut v: Vec<String> = Vec::new();
        for i in 0..400u64 {
            v.push(format!("item-{i}-{r}"));
        }
        let mut b: BTreeMap<String, usize> = BTreeMap::new();
        for (i, s) in v.iter().enumerate() {
            b.insert(s.clone(), i);
        }
        let w: Vec<u128> = (0..(r % 50) as u128).collect();
        sink = sink.wrapping_add(b.len() as u64 + w.len() as u64);
    }
    println!("{sink}");
}
