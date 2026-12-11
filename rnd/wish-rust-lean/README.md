# R&D Prototype: `Node.js <-> napi-rs <-> Rust (wish-core) -> Charon -> Aeneas -> Lean 4`

Isolated R&D prototype evaluating native Rust acceleration and Lean 4 formal verification on L2Solo's `WishNetwork` DAG solver (tracked in `TON14/L2Solo#6`).

## Layout
- `wish-core/` — Pure safe Rust DAG solver (`MAX_NODES = 40`, `MAX_DEPTH = 6`, zero `unsafe`/`HashMap`/`f64`, stack `[u64; 40]` stock claims, `u64` bitmasks).
- `wish-napi/` — Thin `napi-rs` adapter compiling to `wish_napi.node`.
- `wish-lean/` — Lean 4.36.0 project with Aeneas-generated `WishLean/WishCore.lean` and 7 machine-checked theorems in `WishLean/Proofs.lean`.
- `verify-js-rust.js` — 9,261-case equivalence check against `src/GameServer/Bot/Economy/WishNetwork.js`.
- `bench-dag.js` — 38-node, 12-root x 2,000-iteration head-to-head benchmark vs `WishNetwork.createSolver`.

## Reproducible Commands

### 1. Test Rust core & build native Node.js addon
```bash
cd rnd/wish-rust-lean/wish-core && cargo test
cd ../wish-napi && cargo build --release && cp target/release/libwish_napi.so ../wish_napi.node
```

### 2. Run JS <-> Rust equivalence & DAG benchmark (Node 22+)
```bash
cd rnd/wish-rust-lean
node verify-js-rust.js
node --expose-gc bench-dag.js
```

### 3. Re-translate Rust -> Lean 4 (`Charon` + `Aeneas`) and verify all 7 proofs
Requires prebuilt `AeneasVerif/aeneas` (`aeneas-linux-x86_64.tar.gz` + `lean-build-aeneas-x86_64-unknown-linux-gnu.tar.gz`), `elan`, and matching Rust nightly (`rust-toolchain` inside the Aeneas release).

```bash
export AENEAS_DIR="${AENEAS_DIR:-$HOME/.local/opt/aeneas-toolchain/aeneas}"
export AENEAS_LEAN_DIR="${AENEAS_LEAN_DIR:-$AENEAS_DIR/backends/lean}"
export PATH="$AENEAS_DIR:$HOME/.elan/bin:$HOME/.cargo/bin:$PATH"
export RUSTUP_TOOLCHAIN="nightly-2026-11-25"

cd rnd/wish-rust-lean/wish-core
"$AENEAS_DIR/charon" cargo --preset=aeneas --dest-file ../wish-lean/wish_core.llbc
"$AENEAS_DIR/aeneas" -backend lean -dest ../wish-lean/WishLean ../wish-lean/wish_core.llbc

cd ../wish-lean
lake build WishLean.WishCore WishLean.Proofs
```
