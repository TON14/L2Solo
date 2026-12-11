# R&D Prototype: Z3 SMT Solver Arbitrage Check on L2Solo C4 Economy

Isolated Z3 (`z3-solver` WASM) linear-arithmetic (QF_LRA) solver checking L2Solo's live datapack (`DataCache`, `MarketOpportunity`, `C4RecipeItems`, `BotCrystallization`) for positive-profit adena arbitrage cycles (tracked in `TON14/L2Solo#12`).

## Run
```bash
cd rnd/z3-economy-arbitrage
npm install
node check-arbitrage.js
```

## What It Checks
1. **Standard NPC shops + player-visible `fixedStoreOffers` (`reserve !== true`) + all 781 recipes + all 626 crystallizations (`gross` and `net`)**: mathematically proves `UNSAT` (zero positive-profit arbitrage cycles).
2. **Bot reserve stores (`fixedStoreOffers` with `reserve: true`)**: flags items whose `StaticMerchantPricing.configuredPrice` drops below C4 NPC buy-back (`NpcSellRules.npcBuyPrice(base) = floor(base / 2)`).
3. **Non-vacuity self-test**: injects a synthetic `100 -> 101` adena arbitrage and asserts Z3 returns `SAT`.
