'use strict';
const assert = require('node:assert/strict');
const WishJs = require('../../src/GameServer/Bot/Economy/WishNetwork');
const WishRs = require('./wish_napi.node');

// 1. Exhaustive equivalence check: JS WishNetwork.remainingQuantity vs Rust napi-rs
let checked = 0;
for (let req = 0; req <= 20; req++) {
    for (let phys = 0; phys <= 20; phys++) {
        for (let inc = 0; inc <= 20; inc++) {
            const js = WishJs.remainingQuantity({ required: req, freePhysical: phys, acceptedIncoming: inc });
            const rs = WishRs.remainingQuantityRs(req, phys, inc);
            assert.strictEqual(rs.toOrder, js.toOrder, `toOrder mismatch at ${req},${phys},${inc}`);
            assert.strictEqual(rs.toExecute, js.toExecute, `toExecute mismatch at ${req},${phys},${inc}`);
            assert.strictEqual(rs.usedPhysical + rs.usedIncoming + rs.toOrder, req);
            checked++;
        }
    }
}

// 2. Equivalence check: JS WishNetwork.cashCharge vs Rust napi-rs
for (let price = 0; price <= 50; price += 5) {
    for (let reserved = 0; reserved <= 50; reserved += 5) {
        const js = WishJs.cashCharge({ price, reserved });
        const rs = WishRs.cashChargeRs(price, reserved);
        assert.strictEqual(rs, js, `cashCharge mismatch at ${price},${reserved}`);
    }
}

// 3. Stock allocation step check
const s1 = WishRs.allocateItemStockRs(10, 5, 0, 7);
assert.deepStrictEqual(s1, {
    ownedClaimed: 7, incomingClaimed: 0, toOrder: 0,
    awaitingIncoming: false, fullyCovered: true, newUsed: 7
});
const s2 = WishRs.allocateItemStockRs(10, 5, s1.newUsed, 12);
assert.deepStrictEqual(s2, {
    ownedClaimed: 3, incomingClaimed: 5, toOrder: 4,
    awaitingIncoming: true, fullyCovered: false, newUsed: 15
});

console.log(JSON.stringify({
    ok: true,
    node: process.version,
    remainingQuantityCasesVerified: checked,
    mergedBranchesSample: [
        WishRs.mergedBranchesRs(2, 3),
        WishRs.mergedBranchesRs(3, 2),
        WishRs.mergedBranchesRs(3, 3)
    ]
}, null, 2));
