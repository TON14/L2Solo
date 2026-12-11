'use strict';
const path = require('node:path');
const { performance } = require('node:perf_hooks');

const serverRoot = path.resolve(__dirname, '../..');
process.chdir(serverRoot);
process.env.L2NODE_PROGRESSION_RATE = 'x50';
require(path.join(serverRoot, 'tests/helpers/databaseIsolation'));
require(path.join(serverRoot, 'src/Global'));

const Data = invoke('GameServer/DataCache');
Data.init({ validate: false });
const Recipes = invoke('GameServer/Items/C4RecipeItems');
const Cryst = invoke('GameServer/Bot/Economy/BotCrystallization');
const Market = invoke('GameServer/Bot/Economy/MarketOpportunity');
const { init: initZ3 } = require('z3-solver');

function buildEconomyGraph() {
    const itemsById = new Map();
    const npcBuy = new Map();     // itemId -> { price, town, sourceName }
    const npcSell = new Map();    // itemId -> sellBackPrice (C4: floor(price / 2))
    const crystEdges = [];        // { fromId, crystalId, gross, net }

    for (const item of Data.items) {
        const id = Number(item.selfId);
        itemsById.set(id, item);

        const basePrice = Number(item.template?.price || 0);
        const sellBack = Math.floor(basePrice / 2);
        const sellable = item.template?.sellable !== false;
        if (sellable && sellBack > 0) {
            npcSell.set(id, sellBack);
        }

        const offers = [
            ...(Market.npcOffersAll(id) || []),
            ...(Market.fixedStoreOffers?.(id) || [])
        ];
        let bestOffer = null;
        for (const o of offers) {
            const p = Number(o.price);
            if (p > 0 && (!bestOffer || p < bestOffer.price)) {
                bestOffer = { price: p, town: o.town, sourceName: o.sourceName };
            }
        }
        if (bestOffer) npcBuy.set(id, bestOffer);

        const rew = Cryst.reward(item);
        if (rew && rew.gross > 0 && rew.crystalId > 0) {
            crystEdges.push({ fromId: id, crystalId: rew.crystalId, gross: rew.gross, net: rew.net });
        }
    }

    const rawRecipes = Recipes.loadRecipeItems();
    const recipeList = Object.values(rawRecipes || {}).filter(r =>
        r && r.productId > 0 && r.productCount > 0 && Array.isArray(r.materials) && r.materials.length > 0
    );

    return { itemsById, npcBuy, npcSell, crystEdges, recipeList };
}

// Compute items reachable from NPC-buyable items through recipes + crystallization
// (reduces Z3 variables to only the active reachable subgraph!)
function computeReachable(npcBuy, crystEdges, recipeList) {
    const reachable = new Set(npcBuy.keys());
    let changed = true;
    while (changed) {
        changed = false;
        for (const e of crystEdges) {
            if (reachable.has(e.fromId) && !reachable.has(e.crystalId)) {
                reachable.add(e.crystalId);
                changed = true;
            }
        }
        for (const r of recipeList) {
            if (r.materials.every(m => reachable.has(Number(m.selfId))) && !reachable.has(Number(r.productId))) {
                reachable.add(Number(r.productId));
                changed = true;
            }
        }
    }
    return reachable;
}

async function solveArbitrage(Z3, graph, { crystMode = 'gross', maxCycles = 5 } = {}) {
    const { itemsById, npcBuy, npcSell, crystEdges, recipeList } = graph;
    const reachable = computeReachable(npcBuy, crystEdges, recipeList);

    const activeCryst = crystEdges.filter(e => reachable.has(e.fromId) && (crystMode === 'gross' ? e.gross > 0 : e.net > 0));
    const activeRecipes = recipeList.filter(r => r.materials.every(m => reachable.has(Number(m.selfId))));

    const { Context } = Z3;
    const ctx = new Context(`l2_econ_${crystMode}`);
    const solver = new ctx.Solver();
    const Real = ctx.Real;

    const buyVars = new Map();
    const sellVars = new Map();
    const crystVars = new Map();
    const craftVars = new Map();

    const inflow = new Map();  // itemId -> expr[]
    const outflow = new Map(); // itemId -> expr[]
    const addIn = (id, expr) => { if (!inflow.has(id)) inflow.set(id, []); inflow.get(id).push(expr); };
    const addOut = (id, expr) => { if (!outflow.has(id)) outflow.set(id, []); outflow.get(id).push(expr); };

    const profitTerms = [];
    const activityTerms = [];

    for (const id of reachable) {
        if (npcBuy.has(id)) {
            const v = Real.const(`buy_${id}`);
            buyVars.set(id, v);
            solver.add(v.ge(0));
            addIn(id, v);
            profitTerms.push(v.mul(-npcBuy.get(id).price));
            activityTerms.push(v);
        }
        if (npcSell.has(id)) {
            const v = Real.const(`sell_${id}`);
            sellVars.set(id, v);
            solver.add(v.ge(0));
            addOut(id, v);
            profitTerms.push(v.mul(npcSell.get(id)));
        }
    }

    for (const e of activeCryst) {
        const yieldCount = crystMode === 'gross' ? e.gross : e.net;
        const v = Real.const(`cryst_${e.fromId}`);
        crystVars.set(e.fromId, { v, edge: e, yieldCount });
        solver.add(v.ge(0));
        addOut(e.fromId, v);
        addIn(e.crystalId, v.mul(yieldCount));
        activityTerms.push(v);
    }

    for (const r of activeRecipes) {
        const v = Real.const(`craft_${r.recipeId}`);
        // Expected yield: productCount * successRate / 100
        const expectedYield = (Number(r.productCount) * Number(r.successRate ?? 100)) / 100;
        craftVars.set(r.recipeId, { v, recipe: r, expectedYield });
        solver.add(v.ge(0));
        addIn(Number(r.productId), v.mul(expectedYield));
        for (const m of r.materials) {
            addOut(Number(m.selfId), v.mul(Number(m.amount)));
        }
        activityTerms.push(v);
    }

    // Flow conservation: inflow[i] >= outflow[i] for every reachable item
    for (const id of reachable) {
        const ins = inflow.get(id) || [];
        const outs = outflow.get(id) || [];
        if (!outs.length) continue;
        const inSum = ins.length ? ctx.Sum(...ins) : Real.val(0);
        const outSum = ctx.Sum(...outs);
        solver.add(inSum.ge(outSum));
    }

    // Normalize total activity to [1, 100] and require strictly positive net adena profit
    if (activityTerms.length) {
        const actSum = ctx.Sum(...activityTerms);
        solver.add(actSum.ge(1));
        solver.add(actSum.le(100));
    }
    const netProfit = profitTerms.length ? ctx.Sum(...profitTerms) : Real.val(0);
    solver.add(netProfit.gt(0));

    const found = [];
    const evalNum = (model, expr) => {
        const val = model.eval(expr, true);
        const s = val.toString().trim();
        // Z3 prints rationals as `1/2`, `(- 1/2)`, or `(/ 1 2)`
        const lisp = /^\(\/\s*(-?\d+(?:\.\d+)?)\s*(-?\d+(?:\.\d+)?)\)$/.exec(s);
        if (lisp) return Number(lisp[1]) / Number(lisp[2]);
        const negLisp = /^\(-\s*\(\/\s*(\d+(?:\.\d+)?)\s*(\d+(?:\.\d+)?)\)\)$/.exec(s);
        if (negLisp) return -Number(negLisp[1]) / Number(negLisp[2]);
        if (s.includes('/')) {
            const clean = s.replace(/[() ]/g, '');
            const [num, den] = clean.split('/').map(Number);
            return num / den;
        }
        return Number(s);
    };

    for (let k = 0; k < maxCycles; k++) {
        const status = await solver.check();
        if (status !== 'sat') {
            return {
                crystMode,
                reachableItems: reachable.size,
                activeCryst: activeCryst.length,
                activeRecipes: activeRecipes.length,
                finalStatus: status,
                arbitrageCyclesFound: found.length,
                cycles: found
            };
        }
        const model = solver.model();
        const buys = [], sells = [], crysts = [], crafts = [];
        const blockVars = [];
        for (const [id, v] of buyVars) {
            const val = evalNum(model, v);
            if (val > 1e-9) {
                const info = npcBuy.get(id);
                buys.push({ itemId: id, name: itemsById.get(id)?.template?.name, qty: Number(val.toFixed(4)), unitBuyPrice: info.price, town: info.town });
                blockVars.push(v);
            }
        }
        for (const [id, v] of sellVars) {
            const val = evalNum(model, v);
            if (val > 1e-9) {
                sells.push({ itemId: id, name: itemsById.get(id)?.template?.name, qty: Number(val.toFixed(4)), unitSellPrice: npcSell.get(id) });
            }
        }
        for (const [id, { v, edge, yieldCount }] of crystVars) {
            const val = evalNum(model, v);
            if (val > 1e-9) {
                crysts.push({ fromId: id, name: itemsById.get(id)?.template?.name, qty: Number(val.toFixed(4)), crystalId: edge.crystalId, yieldEach: yieldCount });
                blockVars.push(v);
            }
        }
        for (const [rid, { v, recipe, expectedYield }] of craftVars) {
            const val = evalNum(model, v);
            if (val > 1e-9) {
                crafts.push({ recipeId: rid, productId: recipe.productId, productName: itemsById.get(recipe.productId)?.template?.name, qty: Number(val.toFixed(4)), expectedYield });
                blockVars.push(v);
            }
        }
        const profit = evalNum(model, netProfit);
        found.push({ netAdenaProfit: Number(profit.toFixed(2)), buys, crysts, crafts, sells });
        // Block at least one of the used buy/cryst/craft variables to search for other independent cycles
        if (!blockVars.length) break;
        solver.add(ctx.Or(...blockVars.map(v => v.eq(0))));
    }

    return {
        crystMode,
        reachableItems: reachable.size,
        activeCryst: activeCryst.length,
        activeRecipes: activeRecipes.length,
        finalStatus: 'sat_limit_reached',
        arbitrageCyclesFound: found.length,
        cycles: found
    };
}

(async () => {
    const t0 = performance.now();
    const graph = buildEconomyGraph();
    const Z3 = await initZ3();
    const grossRes = await solveArbitrage(Z3, graph, { crystMode: 'gross', maxCycles: 5 });
    const netRes = await solveArbitrage(Z3, graph, { crystMode: 'net', maxCycles: 5 });

    // Non-vacuity self-test: inject a 1-adena synthetic arbitrage and verify Z3 returns SAT
    const sanityGraph = {
        itemsById: new Map([[999999, { template: { name: 'Synthetic Arbitrage Test' } }]]),
        npcBuy: new Map([[999999, { price: 100, town: 'TestTown', sourceName: 'TestNPC' }]]),
        npcSell: new Map([[999999, 101]]),
        crystEdges: [],
        recipeList: []
    };
    const sanityRes = await solveArbitrage(Z3, sanityGraph, { crystMode: 'gross', maxCycles: 1 });
    if (sanityRes.arbitrageCyclesFound !== 1) {
        throw new Error('Z3 sanity check failed: solver did not detect synthetic +1 adena arbitrage');
    }

    const elapsedMs = Number((performance.now() - t0).toFixed(2));
    console.log(JSON.stringify({
        elapsedMs,
        sanitySelfTest: 'PASS (detected synthetic 100 -> 101 adena arbitrage)',
        datapackStats: {
            totalItems: graph.itemsById.size,
            npcBuyableItems: graph.npcBuy.size,
            npcSellableItems: graph.npcSell.size,
            crystallizableItems: graph.crystEdges.length,
            totalRecipes: graph.recipeList.length
        },
        grossCrystallizeCheck: grossRes,
        netCrystallizeCheck: netRes
    }, null, 2));
    process.exit(0);
})().catch(err => {
    console.error(err);
    process.exit(1);
});
