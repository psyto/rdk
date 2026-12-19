# rdk — perp DEX building blocks in Rust

**Pick the piece you need:** an orderbook, an oracle aggregator, funding, margin and liquidation,
settlement — each its own small crate with no Reth, no consensus and no I/O, so you can use one
without the rest. Two complete L1s built from them, a perp DEX (OpenHL) and a prime broker
(Princeps), show how the pieces fit.

## Pick a crate

| I want to… | Crate | Other rdk crates it pulls in |
|---|---|---|
| match orders (price-time priority, limit, immediate-or-cancel and market), or price a market order against a book without changing it (`Book::quote_market`), or snapshot the resting orders to rebuild the book (`Book::resting_orders`) | `rdk-clob` | `rdk-units` |
| combine several price feeds into one index, dropping outliers | `rdk-oracle` | `rdk-units` |
| compute funding rates and settle them | `rdk-funding` | `rdk-units` |
| check margin, liquidate, run an insurance fund and ADL | `rdk-liquidation` | `rdk-units` |
| settle fills and funding into balances | `rdk-clearing` | `rdk-clob`, `rdk-funding` |
| pool collateral into shares | `rdk-vault` | — |
| share account, price and size types between them | `rdk-units` | — |

New to the mechanics? [Funding Rates Explained](https://fabrknt.com/hip3/learn/how-perpetual-dexs-work/02-funding-rates-explained.html?utm_source=rdk) and [Hyperliquid Margin and Liquidations](https://fabrknt.com/hip3/learn/hyperliquid-architecture/06-margin-liquidations.html?utm_source=rdk) explain what `rdk-funding` and `rdk-liquidation` compute, and where these crates are simpler than Hyperliquid.

Outside rdk the crates use `serde`, and `rdk-oracle` also `k256` for signed observations.
`rdk-units` holds the newtypes (`AccountId`, `Price`, `Qty`, `Side`, `MarkPrice`, `IndexPrice`,
`PositionSize`, `Notional`). `rdk-clob` and `rdk-funding` re-export them, so `rdk_clob::AccountId`
and `rdk_units::AccountId` are the same type.

## Quickstart

Each builds only its own crate and needs no node:

```bash
git clone https://github.com/psyto/rdk && cd rdk
cargo run -p rdk-clob --example clob_quickstart         # a maker rests, a taker fills part of it
cargo run -p rdk-oracle --example oracle_quickstart       # three feeds, one 5% off, dropped
cargo run -p rdk-liquidation --example liquidation_quickstart  # a long checked as the mark falls
```
```
mark   100000000: margin  1500 bp, Safe
mark    90000000: margin   555 bp, AtRisk
mark    86000000: margin   116 bp, Liquidatable
mark    84000000: margin  -119 bp, Underwater
```

Use one in your project (not on crates.io yet; Cargo finds the crate inside the repo by name):

```toml
[dependencies]
rdk-liquidation = { git = "https://github.com/psyto/rdk", tag = "v0.2.1" }
rdk-units       = { git = "https://github.com/psyto/rdk", tag = "v0.2.1" }
```
```rust
use rdk_liquidation::{margin_health, AccountSnapshot, LiquidationParams};
use rdk_units::{AccountId, MarkPrice, Notional, PositionSize};

let account = AccountSnapshot {
    account: AccountId(1),
    position_size: PositionSize(10),        // long 10
    avg_entry: MarkPrice(100_000_000),      // at $100 (minor units)
    collateral: Notional(150_000_000),      // $150
};
let health = margin_health(&account, MarkPrice(86_000_000), &LiquidationParams::hyperliquid_default());
// Liquidatable
```
Pin a tag (or a `rev`) rather than following `main`; Cargo.lock then records the commit.

## Used in
Projects of ours that depend on rdk through the pinned tag, the way an outside project would:
- Fabrknt's Failsafe scenario server (`fabrknt/website`, `sim/`, private): replays an oracle
  attack, a stablecoin depeg and a treasury shock with `rdk-oracle`, `rdk-clob`, `rdk-funding`,
  `rdk-liquidation` and `rdk-vault`. Moved from a local `path` dependency to `tag = "v0.1.0"` on
  2026-11-04 (dropping `rdk-types` and `rdk-clearing`, which it declared but never imported); its
  three scenarios emit the same events as with the rdk commit it used before (3fa40d2). It is run
  locally: the public Failsafe page has no server behind it and plays a scripted demo instead.

- [fabrknt/research, one quote vs books](https://github.com/fabrknt/research/tree/main/2026-11-16-one-quote-vs-books)
  (public): loads saved Lighter and Hyperliquid order books into `rdk-clob` and prices $1k, $100k
  and $1M market orders with `Book::quote_market`, to compare them with Variational's single dealer
  quote. Pinned to `rev = "f263f08…"` (after `v0.1.0`). `quote_market` was added for it: before, the
  only way to price an order was to clone the book and submit one.

- [fabrknt/research, naive market maker](https://github.com/fabrknt/research/tree/main/2026-11-23-naive-mm)
  (public): rests a market maker's quotes in `rdk-clob` and replays 57,393 recorded Elysium swaps
  against them as `OrderType::ImmediateOrCancel` takers. Pinned to `rev = "653b8d4…"`. IOC was added
  for it: before, a replayed taker had to be a `Limit` cancelled by id afterwards, and a `Limit` that
  rests reports zero remaining, so the caller could not tell what was left.

- A private prototype (not public yet) runs `rdk-clob` inside the SP1 zkVM, and builds a perp
  market on `rdk-clearing`, `rdk-funding` and `rdk-liquidation`, pinned to `tag = "v0.2.3"`.
  `resting_orders` was added for it, to carry a book from one batch to the next; the Rust 1.88
  floor (v0.2.0, v0.2.2) was too: SP1's toolchain was 1.93. Building the perp market found that
  `Account`'s rounded `avg_entry` and `apply_funding` do not conserve collateral exactly (#3, #4);
  `QuoteAccount` and `apply_funding_conserving` (v0.2.3) are what it uses.

Three older prototypes and copies still use local `path` dependencies and are not counted.

## Versions
Tagged `vX.Y.Z`, all crates together. Not on crates.io yet.
- `v0.1.0` (15b6f35, 2026-11-04): the first tag. The per-crate layout above, with `rdk-units` for the
  shared types; 855 workspace tests pass.
- `v0.2.3` (2026-12-20): two additions for ledgers that must conserve collateral exactly (a proof
  of a batch): `rdk-clearing` `QuoteAccount` (position + quote balance, each fill moves exactly
  `qty × price`; `Account`'s rounded `avg_entry` makes realized PnL drift, #3) and `rdk-funding`
  `apply_funding_conserving` (rounds every payment down and returns the dust, so funding never pays
  out more than it collects, #4). Existing functions unchanged.
- `v0.2.2` (2026-12-20): `rdk-clearing`, `rdk-funding` and `rdk-liquidation` declare
  `rust-version = "1.88"` too (checked with `cargo +1.88.0` and SP1's toolchain), so a perp
  engine built from them runs inside the SP1 zkVM. No API change.
- `v0.2.1` (2026-12-17): `rdk-clob` `Book::resting_orders`: every resting order in price-time
  order, so a book can be snapshotted and rebuilt (a property test checks the rebuilt book matches
  the rest of a random order stream exactly like the original).
- `v0.2.0` (2026-12-17): `rdk-clob` `Book::quote_market` and `MarketQuote` (f263f08, 2026-11-16),
  `OrderType::ImmediateOrCancel` (653b8d4, 2026-11-23), and `rdk-clob` / `rdk-units` now declare
  `rust-version = "1.88"` instead of the workspace's 1.95, so they build inside the SP1 zkVM, whose
  toolchain is Rust 1.93. Adding `ImmediateOrCancel` is breaking for code that matches `OrderType`
  exhaustively.

## How the pieces fit: two reference L1s

- **`openhl/` — a Hyperliquid-shape perp DEX, as its own L1.** Reth (EVM execution) + Malachite (BFT
  consensus) + on-chain CLOB, funding, and liquidation via custom precompiles. A complete, explorable
  perp DEX you can run locally. → [`openhl/README.md`](openhl/README.md) · powers Fabrknt's
  [EVM Perp Sandbox](https://fabrknt.com/reactor/evm-perp); built step by step in the Build OpenHL
  courses on [Fabrknt Dojo](https://fabrknt.com/dojo#perp), starting from the
  [Perp DEX Primer](https://fabrknt.com/dojo/courses/perp-primer-en)
- **`princeps/` — a prime broker, as its own L1.** The same substrate, unifying lending + perps +
  (future) options under one shared risk engine. → [`princeps/README.md`](princeps/README.md) ·
  powers Fabrknt's [EVM Prime Broker Sandbox](https://fabrknt.com/reactor/evm-prime-broker)

Both are wired end to end — consensus, EVM precompiles, orderbook, funding, liquidation,
settlement — and tested (855 tests across the workspace, 2026-11-03). Built the way Reth ships: reusable
`rdk-*` crates with node binaries on top.

### Why one repo (not three)

OpenHL (perp DEX) and Princeps (prime broker) need the same substrate (Reth EVM + Malachite consensus
+ custom precompile patterns) and the same trading primitives (matching, funding, liquidation,
settlement). Forking one into the other produced massive duplication; the kit factors the shared
layer once so each app focuses on its own integration (precompile set, consensus hooks, node wiring)
and product-specific crates (e.g. `princeps-lending`, `princeps-portfolio`). **This mirrors how Reth
itself ships: one repo, reusable `reth-*` crates, and binaries on top.**

## Structure

```
rdk/
├── crates/                  ← shared DeFi primitives (consumed by openhl + princeps)
│   ├── units                ← shared account / price / size types (every trading crate uses these)
│   ├── types                ← consensus ↔ execution contract types
│   ├── codec
│   ├── clob                 ← central limit orderbook matching engine
│   ├── funding              ← funding rate computation
│   ├── vault                ← share-based collateral pooling primitive
│   ├── liquidation          ← margin math + insurance fund + scanner + ADL
│   ├── clearing             ← settlement
│   └── oracle               ← signed observation aggregation + circuit breaker
├── openhl/                  ← Perp DEX L1
│   ├── crates/{consensus,evm,node}
│   ├── bin/openhl
│   └── docs/
└── princeps/                ← Prime Broker L1
    ├── crates/{consensus,evm,node,lending,portfolio}
    ├── bin/{princeps,liquidator-bot,lending-rpc-server}
    └── docs/
```

## Layer rules

1. **`crates/*` (rdk shared)** — no Reth integration code, no consensus engine code. Pure data structures and business logic. Deterministic, microsecond unit tests. Both openhl and princeps depend on these. Crate prefix: `rdk-*`.
2. **`openhl/crates/*` and `princeps/crates/*` (per-app)** — Reth EVM glue (custom precompile sets), Malachite consensus integration, node wiring. May depend on rdk shared crates but never on the other app. Crate prefixes: `openhl-*`, `princeps-*`.
3. **`openhl/bin/*` and `princeps/bin/*`** — runnable binaries (node, RPC server, bots).

If new shared primitive logic emerges in only one app, it stays per-app until proven useful for the other. Promote to `rdk/crates/` only when both apps need it.

## Stack

- **Reth** v2.2.0 (Ethereum execution client, used as library)
- **Malachite** v0.5.0 (Tendermint-style BFT consensus from Informal Systems)
- **Alloy** v1.5 / v2.0 (Ethereum primitives)
- **Rust** edition 2024, resolver 3, 1.95+ (`rdk-clob`, `rdk-units`, `rdk-clearing`, `rdk-funding`, `rdk-liquidation`: 1.88+), `unsafe_code = forbid`

All pins are release-tag SHAs in `Cargo.toml`. Bump in a dedicated PR.

## Builds

```bash
cargo check                       # workspace
cargo test --workspace            # 855 tests (2026-11-03)
cargo test -p rdk-units -p rdk-clob -p rdk-funding -p rdk-oracle -p rdk-liquidation -p rdk-clearing -p rdk-vault  # shared crates only, no Reth build
cargo run --bin openhl -- --help  # OpenHL node
cargo run --bin princeps -- --help  # Princeps node
```

## Pronunciation

- **rdk** — "R-D-K" (initialism)
- **OpenHL** — "open H-L"
- **Princeps** — PRIN-seps (Latin)

## License

Apache-2.0.
