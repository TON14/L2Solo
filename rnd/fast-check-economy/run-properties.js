'use strict';
const fc = require('fast-check');
const OfferQuery = require('../../src/GameServer/Bot/Economy/OfferQuery');
const PurchaseFunding = require('../../src/GameServer/Bot/Economy/PurchaseFunding');
const StatsPacket = require('../../src/GameServer/Bot/Economy/StatsPacket');
const WishNetwork = require('../../src/GameServer/Bot/Economy/WishNetwork');

const NUM_RUNS = Number(process.env.FC_RUNS || 1500);
const SEED = process.env.FC_SEED ? Number(process.env.FC_SEED) : 20261211;

const results = [];

function check(name, property, opts = {}) {
    const started = performance.now();
    const out = fc.check(property, { numRuns: opts.numRuns || NUM_RUNS, seed: SEED, ...opts });
    const ms = Number((performance.now() - started).toFixed(2));
    results.push({
        name,
        passed: !out.failed,
        numRuns: out.numRuns,
        numShrinks: out.numShrinks,
        ms,
        ...(out.failed ? {
            counterexample: out.counterexample,
            error: String(out.errorInstance || out.error || 'property failed')
        } : {})
    });
}

// --- Generators ---
const lineArb = fc.record({
    recordId: fc.integer({ min: 1, max: 12 }),
    lineId: fc.integer({ min: 1, max: 4 }),
    ownerId: fc.integer({ min: 1, max: 10 }),
    price: fc.integer({ min: 1, max: 10000 }),
    count: fc.integer({ min: 0, max: 200 })
});

const sortedLinesArb = fc.array(lineArb, { maxLength: 15 }).map(lines => {
    // Deduplicate (recordId, lineId) and sort ascending by price (board order)
    const seen = new Set();
    return lines
        .filter(l => {
            const k = `${l.recordId}:${l.lineId}`;
            if (seen.has(k)) return false;
            seen.add(k);
            return true;
        })
        .sort((a, b) => a.price - b.price);
});

// 1. OfferQuery.fill: budget, quantity, price ceilings, owner exclusion, exact sums
check('OfferQuery.fill: budget, quantity, ceilings, and exact accounting', fc.property(
    sortedLinesArb,
    fc.integer({ min: 0, max: 500 }),
    fc.integer({ min: 0, max: 200000 }),
    fc.integer({ min: 0, max: 10000 }),
    fc.integer({ min: 1, max: 12000 }),
    fc.integer({ min: 0, max: 10 }),
    (lines, amount, money, npcPrice, maxPrice, excludeOwner) => {
        const res = OfferQuery.fill(lines, amount, { npcPrice, money, maxPrice, excludeOwner });
        if (!Number.isFinite(res.cost) || !Number.isFinite(res.units) || !Number.isFinite(res.npc)) return false;
        if (res.cost < 0 || res.cost > money) return false;
        if (res.units < 0 || res.units > amount) return false;
        if (res.npc < 0) return false;
        let sumUnits = res.npc;
        let sumCost = res.npc * npcPrice;
        for (const entry of res.lines) {
            if (entry.count <= 0 || entry.count > entry.line.count) return false;
            if (entry.price !== entry.line.price) return false;
            if (entry.price > maxPrice) return false;
            if (npcPrice > 0 && entry.price > npcPrice) return false;
            if (excludeOwner > 0 && entry.line.ownerId === excludeOwner) return false;
            sumUnits += entry.count;
            sumCost += entry.count * entry.price;
        }
        return sumUnits === res.units && sumCost === res.cost;
    }
));

// 2. OfferQuery.fill: multi-buyer sequential claim conservation (no over-claiming)
check('OfferQuery.fill: multi-buyer claim conservation (no double-selling)', fc.property(
    sortedLinesArb,
    fc.array(fc.record({
        amount: fc.integer({ min: 1, max: 100 }),
        money: fc.integer({ min: 0, max: 50000 }),
        excludeOwner: fc.integer({ min: 0, max: 10 })
    }), { minLength: 1, maxLength: 8 }),
    (lines, buyers) => {
        const claimed = new Map();
        const totalTakenByKey = new Map();
        for (const b of buyers) {
            const res = OfferQuery.fill(lines, b.amount, { money: b.money, excludeOwner: b.excludeOwner, claimed });
            for (const entry of res.lines) {
                const key = `${entry.line.recordId}:${entry.line.lineId}`;
                claimed.set(key, (claimed.get(key) || 0) + entry.count);
                totalTakenByKey.set(key, (totalTakenByKey.get(key) || 0) + entry.count);
            }
        }
        for (const line of lines) {
            const key = `${line.recordId}:${line.lineId}`;
            const taken = totalTakenByKey.get(key) || 0;
            if (taken > line.count) return false;
        }
        return true;
    }
));

// 3. OfferQuery.fill: adversarial non-finite / negative / fractional inputs
check('OfferQuery.fill: adversarial inputs (NaN/negative money, fractional counts) never produce NaN', fc.property(
    fc.array(fc.record({
        recordId: fc.integer({ min: 1, max: 5 }),
        lineId: fc.integer({ min: 1, max: 3 }),
        ownerId: fc.integer({ min: 1, max: 5 }),
        price: fc.oneof(fc.integer({ min: -10, max: 100 }), fc.constant(NaN), fc.constant(0)),
        count: fc.oneof(fc.double({ min: -5, max: 50, noNaN: false }), fc.integer({ min: 0, max: 20 }))
    }), { maxLength: 6 }),
    fc.oneof(fc.integer({ min: -10, max: 100 }), fc.constant(NaN), fc.double({ min: 0, max: 20, noNaN: true })),
    fc.oneof(fc.integer({ min: -100, max: 1000 }), fc.constant(NaN), fc.constant(Infinity)),
    fc.oneof(fc.integer({ min: -10, max: 100 }), fc.constant(NaN)),
    (lines, amount, money, npcPrice) => {
        const res = OfferQuery.fill(lines, amount, { money, npcPrice });
        return Number.isFinite(res.cost) && res.cost >= 0
            && Number.isFinite(res.units) && res.units >= 0
            && Number.isFinite(res.npc) && res.npc >= 0;
    }
));

// 4. PurchaseFunding.budgetFor: monotonicity, non-negativity, priority ordering
const packetArb = fc.record({
    hourAdena: fc.integer({ min: 1000, max: 5000000 }),
    refillReserve: fc.integer({ min: 0, max: 100000 }),
    rows: fc.array(fc.record({
        ratio: fc.double({ min: 1e-7, max: 1e-2, noNaN: true }),
        contribution: fc.integer({ min: 1, max: 50000 }),
        itemId: fc.integer({ min: 100, max: 9999 }),
        rootKey: fc.string({ minLength: 3, maxLength: 12 })
    }), { minLength: 1, maxLength: 6 })
}).map(({ hourAdena, refillReserve, rows }) => {
    const packet = StatsPacket.money({
        hourAdena,
        moneyPrice: 1 / hourAdena,
        refillReserve,
        firstUnfundedPrice: 0
    });
    let cum = 0;
    for (const row of rows) {
        cum += row.contribution;
        StatsPacket.addFunded(packet, StatsPacket.roundRate(row.ratio), cum, row.itemId, StatsPacket.MONEY_ROWS, row.rootKey);
    }
    return { packet, refillReserve, rows };
});

check('PurchaseFunding.budgetFor: non-negative, monotonic in wallet/escrow, respects priority order', fc.property(
    packetArb,
    fc.integer({ min: 0, max: 500000 }),
    fc.integer({ min: 0, max: 50000 }),
    fc.integer({ min: 0, max: 100000 }),
    ({ packet, rows }, wallet, escrow, extraWallet) => {
        const bTop = PurchaseFunding.budgetFor(packet, wallet, escrow, Infinity);
        const bBottom = PurchaseFunding.budgetFor(packet, wallet, escrow, -Infinity);
        const bMore = PurchaseFunding.budgetFor(packet, wallet + extraWallet, escrow, -Infinity);
        if (!Number.isFinite(bTop) || !Number.isFinite(bBottom) || bTop < 0 || bBottom < 0) return false;
        if (bTop < bBottom) return false;
        if (bMore < bBottom) return false;
        // Funded rows in order must have non-increasing available budget
        let prev = bTop;
        for (let i = 0; i < rows.length; i++) {
            const r = StatsPacket.fundedRatio(packet, i);
            const root = StatsPacket.fundedRoot(packet, i);
            const bRow = PurchaseFunding.budgetFor(packet, wallet, escrow, r, null, root);
            if (!Number.isFinite(bRow) || bRow < 0 || bRow > prev || bRow < bBottom) return false;
            prev = bRow;
        }
        return true;
    }
));

// 5. PurchaseFunding.packetAfterPurchase: multi-step state machine invariants
check('PurchaseFunding.packetAfterPurchase: state machine preserves monotonicity and debit bounds', fc.property(
    packetArb,
    fc.array(fc.record({
        kind: fc.constantFrom('byRoot', 'byItem', 'side', 'free', 'unfunded'),
        rowIdx: fc.integer({ min: 0, max: 5 }),
        spent: fc.integer({ min: 0, max: 60000 })
    }), { minLength: 1, maxLength: 10 }),
    ({ packet, rows }, ops) => {
        let cur = packet;
        const totalCum = p => {
            const n = StatsPacket.fundedRows(p);
            return n > 0 ? StatsPacket.fundedCumulative(p, n - 1) : 0;
        };
        for (const op of ops) {
            const before = totalCum(cur);
            const idx = op.rowIdx % rows.length;
            let funding = {};
            if (op.kind === 'byRoot') {
                funding = { r: StatsPacket.fundedRatio(cur, idx), root: StatsPacket.fundedRoot(cur, idx) };
            } else if (op.kind === 'byItem') {
                funding = { itemId: StatsPacket.fundedItem(cur, idx) };
            } else if (op.kind === 'side') {
                funding = { side: true, r: StatsPacket.fundedRatio(cur, idx) };
            } else if (op.kind === 'free') {
                funding = { free: true, r: StatsPacket.fundedRatio(cur, idx) };
            } else {
                funding = { r: -Infinity };
            }
            const next = PurchaseFunding.packetAfterPurchase(cur, op.spent, funding);
            const after = totalCum(next);
            if (op.kind === 'side' || op.kind === 'free' || op.kind === 'unfunded') {
                if (after !== before) return false;
            } else {
                if (after > before) return false;
                if (before - after > op.spent) return false;
            }
            // Cumulative array must stay non-decreasing and non-negative
            let prev = 0;
            for (let i = 0; i < StatsPacket.fundedRows(next); i++) {
                const c = StatsPacket.fundedCumulative(next, i);
                if (!Number.isFinite(c) || c < prev) return false;
                prev = c;
            }
            cur = next;
        }
        return true;
    }
));

// 6. WishNetwork.remainingQuantity: exact conservation across all integer triples
check('WishNetwork.remainingQuantity: exact conservation and bounds', fc.property(
    fc.integer({ min: 0, max: 1e9 }),
    fc.integer({ min: 0, max: 1e9 }),
    fc.integer({ min: 0, max: 1e9 }),
    (required, freePhysical, acceptedIncoming) => {
        const r = WishNetwork.remainingQuantity({ required, freePhysical, acceptedIncoming });
        const usedPhysical = required - r.toExecute;
        const usedIncoming = r.toExecute - r.toOrder;
        return r.toOrder >= 0 && r.toExecute >= r.toOrder && r.toExecute <= required
            && usedPhysical >= 0 && usedPhysical <= freePhysical
            && usedIncoming >= 0 && usedIncoming <= acceptedIncoming
            && usedPhysical + usedIncoming + r.toOrder === required;
    }
));

// 7. WishNetwork.cashCharge: exact non-negative deduction
check('WishNetwork.cashCharge: exact non-negative deduction', fc.property(
    fc.integer({ min: 0, max: 1e9 }),
    fc.integer({ min: 0, max: 1e9 }),
    (price, reserved) => {
        const c = WishNetwork.cashCharge({ price, reserved });
        return c >= 0 && c <= price && c === Math.max(0, price - reserved);
    }
));

// 8. WishNetwork.craftMaterialLoss: proof classification soundness
check('WishNetwork.craftMaterialLoss: exact unchanged/loss/unknown classification', fc.property(
    fc.integer({ min: 1, max: 50000 }),
    fc.integer({ min: 0, max: 20 }),
    fc.integer({ min: 0, max: 20 }),
    fc.array(fc.record({
        itemId: fc.integer({ min: 1, max: 50000 }),
        required: fc.integer({ min: 1, max: 50 }),
        owned: fc.integer({ min: 0, max: 60 }),
        incoming: fc.integer({ min: 0, max: 60 })
    }), { minLength: 1, maxLength: 6 }),
    fc.boolean(),
    (outId, outOwned, outInc, rawInputs, corruptOutput) => {
        // Deduplicate input itemIds and avoid colliding with outId
        const seen = new Set([outId]);
        const inputs = rawInputs.filter(r => {
            if (seen.has(r.itemId)) return false;
            seen.add(r.itemId);
            return true;
        });
        if (!inputs.length) return true;
        const stock = new Map();
        stock.set(outId, { owned: corruptOutput ? outOwned + 1 : outOwned, incoming: outInc });
        for (const row of inputs) stock.set(row.itemId, { owned: row.owned, incoming: row.incoming });
        const proof = {
            rootKey: `power:${outId}:7`,
            output: [outId, outOwned, outInc],
            inputs: inputs.map(r => [r.itemId, r.required])
        };
        const verdict = WishNetwork.craftMaterialLoss(proof, id => stock.get(id));
        if (corruptOutput) return verdict === 'unknown';
        const anyMissingPhysical = inputs.some(r => r.owned < r.required);
        return verdict === (anyMissingPhysical ? 'loss' : 'unchanged');
    }
));

const passed = results.filter(r => r.passed).length;
const failed = results.filter(r => !r.passed).length;
console.log(JSON.stringify({ seed: SEED, runsPerProperty: NUM_RUNS, passed, failed, results }, null, 2));
process.exitCode = failed > 0 ? 1 : 0;
