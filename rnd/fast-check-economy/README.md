# R&D Prototype: Property-Based Testing (`fast-check`) on L2Solo Economy

Isolated `fast-check` harness testing production L2Solo economy and stock accounting modules (`OfferQuery`, `PurchaseFunding`, `WishNetwork`) without modifying `server/package.json` (tracked in `TON14/L2Solo#9`).

## Run
```bash
cd rnd/fast-check-economy
npm install
node run-properties.js
```

Optional env vars:
- `FC_RUNS=5000` — runs per property (default `1500`)
- `FC_SEED=20261211` — deterministic replay seed
