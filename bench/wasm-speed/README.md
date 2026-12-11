# wasm-speed — rs_alloc vs the Rust default allocator, inside a real VM

The wasm size is ratcheted elsewhere; this asks the other half: **do the extra
bytes buy anything?**

```sh
cd bench/wasm-speed
cargo build --release --target wasm32-unknown-unknown            && cp target/wasm32-unknown-unknown/release/speedprobe.wasm dl.wasm
cargo build --release --target wasm32-unknown-unknown --features rs && cp target/wasm32-unknown-unknown/release/speedprobe.wasm rs.wasm
node run.mjs dl.wasm rs.wasm
```

One source; `--features rs` swaps the allocator and changes nothing else.

**Read the floor line first.** Both modules run identical floor code, so their
floors must agree; the harness prints a warning when they differ by more than
25 %. V8 tiers wasm up per code path, so a branch left cold reports a floor
several times higher for the same code; every branch is warmed.

**Checksums must match across arms** — printed on every row. They are what
proves both allocators serviced the identical size sequence, and that the
optimiser did not delete an alloc/free pair and leave an empty loop being timed.

**Arms are INTERLEAVED within each repeat**, not measured one after the other.
Measuring arm A to completion and then arm B lets drift land entirely on one
arm, enough to flip the sign of a result. Interleaving cancels anything slower
than one repeat, which makes a 7 % effect resolvable.

**Repeat before believing a row.** Between-process variance is ±25 %, so a 10 %
effect is not resolvable here. Only churn (~5x) and 2048 B (~0.7x) survive
repeats; the other two straddle 1.0 and are reported as ranges.
