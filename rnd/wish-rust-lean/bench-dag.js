'use strict';
const assert = require('node:assert/strict');
const { performance } = require('node:perf_hooks');
const WishJs = require('../../src/GameServer/Bot/Economy/WishNetwork');
const { CompiledWishDag } = require('./wish_napi.node');

// Build a realistic L2Solo 38-node economic DAG:
// 12 root equipment goals (depth 0) -> B-grade crafts (depth 1) -> C-grade materials/crystals (depth 2)
// -> Luxury C / D-grade intermediates (depth 3) -> base mats & recipes (depth 4)
// Multiple alternative paths (buy vs craft vs exchange), shared stock, and town trips.
function buildRealisticGraph() {
    const hourAdena = 1_000_000; // 1 adena = 1 micro-hour! Exact integer correspondence!
    const towns = ['Giran', 'Dion', 'Aden', 'Oren', 'Gludio', 'Heine'];
    const tripDefs = towns.map((town, i) => ({
        town,
        tripFees: (i + 1) * 500,
        tripHours: (i + 1) * 0.02
    }));

    const nodes = [];
    const stock = new Map();

    // Leaf base materials: item:100 .. item:115 (16 nodes, indices 22..37)
    // Mid-tier intermediates: item:200 .. item:209 (10 nodes, indices 12..21)
    // Root equipment wishes: power:300:1 .. power:311:1 (12 nodes, indices 0..11)
    const leafIds = Array.from({ length: 16 }, (_, i) => 100 + i);
    const midIds = Array.from({ length: 10 }, (_, i) => 200 + i);
    const rootKeys = Array.from({ length: 12 }, (_, i) => `power:${300 + i}:1`);

    for (let i = 0; i < 12; i++) {
        const m1 = midIds[i % 10];
        const m2 = midIds[(i + 3) % 10];
        const l1 = leafIds[(i * 2) % 16];
        const tBuy = tripDefs[i % towns.length];
        const tCraft = tripDefs[(i + 1) % towns.length];
        nodes.push({
            key: rootKeys[i],
            need: 'power',
            paths: [
                // Path 0: direct buy (expensive)
                {
                    kind: 'buy', quoted: true, town: tBuy.town,
                    tripFees: tBuy.tripFees, tripHours: tBuy.tripHours,
                    price: 500_000 + i * 25_000, costHours: 0.05, riskHours: 0,
                    executable: true, available: true, requirements: []
                },
                // Path 1: craft from 2 mid-tier items + 1 recipe (once)
                {
                    kind: 'craft', quoted: true, town: tCraft.town,
                    tripFees: tCraft.tripFees, tripHours: tCraft.tripHours,
                    price: 15_000, costHours: 0.02, riskHours: 0, productCount: 1,
                    executable: true, available: true,
                    requirements: [
                        { key: `item:${m1}`, amount: 3 },
                        { key: `item:${m2}`, amount: 2 },
                        { key: `item:${l1}`, amount: 1, once: true }
                    ]
                },
                // Path 2: alternative craft using different intermediates
                {
                    kind: 'craft', quoted: true, town: tBuy.town,
                    tripFees: tBuy.tripFees, tripHours: tBuy.tripHours,
                    price: 20_000, costHours: 0.03, riskHours: 0, productCount: 1,
                    executable: true, available: true,
                    requirements: [
                        { key: `item:${midIds[(i + 5) % 10]}`, amount: 4 },
                        { key: `item:${leafIds[(i + 7) % 16]}`, amount: 5 }
                    ]
                }
            ]
        });
    }

    for (let i = 0; i < 10; i++) {
        const id = midIds[i];
        stock.set(id, { owned: i % 3, incoming: i % 2 });
        const l1 = leafIds[i % 16];
        const l2 = leafIds[(i + 4) % 16];
        const l3 = leafIds[(i + 9) % 16];
        const t1 = tripDefs[(i + 2) % towns.length];
        const t2 = tripDefs[(i + 4) % towns.length];
        nodes.push({
            key: `item:${id}`,
            price: 60_000,
            exitValue: 40_000,
            paths: [
                {
                    kind: 'buy', quoted: true, town: t1.town,
                    tripFees: t1.tripFees, tripHours: t1.tripHours,
                    price: 80_000 + i * 3_000, costHours: 0.01, riskHours: 0,
                    executable: true, available: true, requirements: []
                },
                {
                    kind: 'craft', quoted: true, town: t2.town,
                    tripFees: t2.tripFees, tripHours: t2.tripHours,
                    price: 5_000, costHours: 0.01, riskHours: 0, productCount: 1,
                    executable: true, available: true,
                    requirements: [
                        { key: `item:${l1}`, amount: 4 },
                        { key: `item:${l2}`, amount: 3 },
                        { key: `item:${l3}`, amount: 2 }
                    ]
                }
            ]
        });
    }

    for (let i = 0; i < 16; i++) {
        const id = leafIds[i];
        stock.set(id, { owned: (i * 3) % 7, incoming: i % 4 === 0 ? 2 : 0 });
        const t1 = tripDefs[i % towns.length];
        const t2 = tripDefs[(i + 3) % towns.length];
        nodes.push({
            key: `item:${id}`,
            price: 4_000,
            exitValue: 3_000,
            paths: [
                {
                    kind: 'buy', quoted: true, town: t1.town,
                    tripFees: t1.tripFees, tripHours: t1.tripHours,
                    price: 4_000 + i * 250, costHours: 0.005, riskHours: 0,
                    executable: true, available: true, requirements: []
                },
                {
                    kind: 'buy', quoted: true, town: t2.town,
                    tripFees: t2.tripFees, tripHours: t2.tripHours,
                    price: 4_500 + i * 150, costHours: 0.003, riskHours: 0,
                    executable: true, available: true, requirements: []
                }
            ]
        });
    }

    return { nodes, stock, hourAdena, rootKeys };
}

// Pack JS graph into flat TypedArrays for Rust CompiledWishDag
function packForRust(nodes, stock, hourAdena) {
    const adenaToMicroHours = 1_000_000 / hourAdena;
    const keyToIdx = new Map(nodes.map((n, i) => [n.key, i]));
    const tripMap = new Map();
    const tripList = [];
    const getTripBit = (path) => {
        if (!path.town || !path.quoted) return 0;
        let idx = tripMap.get(path.town);
        if (idx === undefined) {
            idx = tripList.length;
            tripMap.set(path.town, idx);
            const fee = Math.max(0, Number(path.tripFees) || 0);
            const hrs = Math.max(0, Number(path.tripHours) || 0);
            tripList.push([fee, Math.round(hrs * 1_000_000 + fee * adenaToMicroHours), Math.round(hrs * 1_000_000)]);
        }
        return 2 ** idx;
    };

    const nodeU32 = new Uint32Array(nodes.length * 3);
    const nodeF64 = new Float64Array(nodes.length * 3);
    const pathU32Arr = [];
    const pathF64Arr = [];
    const reqU32Arr = [];
    const reqF64Arr = [];

    for (let i = 0; i < nodes.length; i++) {
        const node = nodes[i];
        const isItem = node.key.startsWith('item:');
        const itemId = isItem ? Number(node.key.slice(5)) : 0;
        const st = isItem ? (stock.get(itemId) || {}) : {};
        const exitVal = Number.isFinite(node.exitValue) ? node.exitValue : (node.price || 0);
        const pathStart = pathU32Arr.length / 3;
        const pList = node.paths || [];
        nodeU32[i * 3] = pathStart;
        nodeU32[i * 3 + 1] = pList.length;
        nodeU32[i * 3 + 2] = isItem ? 1 : 0;
        nodeF64[i * 3] = st.owned || 0;
        nodeF64[i * 3 + 1] = st.incoming || 0;
        nodeF64[i * 3 + 2] = Math.round(exitVal * adenaToMicroHours);

        for (const p of pList) {
            const reqStart = reqU32Arr.length / 2;
            const rList = p.requirements || [];
            const isCraft = p.kind === 'craft' || p.kind === 'crystallize';
            const flags = (isCraft ? 1 : 0)
                | (p.available !== false ? 2 : 0)
                | (p.executable !== false ? 4 : 0)
                | ((p.executable !== false && Number(p.availableUnits ?? Infinity) !== 0) ? 8 : 0);
            pathU32Arr.push(reqStart, rList.length, flags);
            const price = Math.max(0, Number(p.price) || 0);
            const hrs = Math.max(0, Number(p.costHours) || 0);
            const effortMicro = Math.round(price * adenaToMicroHours + hrs * 1_000_000);
            pathF64Arr.push(price, effortMicro, Math.round(hrs * 1_000_000), Number(p.productCount || 1), getTripBit(p));
            for (const r of rList) {
                reqU32Arr.push(keyToIdx.get(r.key), r.once ? 1 : 0);
                reqF64Arr.push(Number(r.amount || 1));
            }
        }
    }

    const tripF64 = new Float64Array(tripList.length * 3);
    for (let i = 0; i < tripList.length; i++) {
        tripF64[i * 3] = tripList[i][0];
        tripF64[i * 3 + 1] = tripList[i][1];
        tripF64[i * 3 + 2] = tripList[i][2];
    }

    return new CompiledWishDag(
        nodeU32, nodeF64,
        new Uint32Array(pathU32Arr), new Float64Array(pathF64Arr),
        new Uint32Array(reqU32Arr), new Float64Array(reqF64Arr),
        tripF64
    );
}

const { nodes, stock, hourAdena, rootKeys } = buildRealisticGraph();
const stockFor = (id) => stock.get(id) || { owned: 0, incoming: 0 };

// 1. Verify 100% EXACT equivalence across ALL 12 roots!
const jsSolver = WishJs.createSolver({ nodes, hourAdena, stockFor });
const rustDag = packForRust(nodes, stock, hourAdena);

for (let i = 0; i < rootKeys.length; i++) {
    const w = jsSolver.rootWish(rootKeys[i]);
    jsSolver.allocate(w, new Map());
    const jsPlan = jsSolver.plans.get(rootKeys[i]);
    const rsPlan = rustDag.solveRoot(i, 1);
    assert(jsPlan && rsPlan, `root ${i} must produce a plan`);
    assert.strictEqual(rsPlan.price, jsPlan.price, `price mismatch at root ${i}: rs=${rsPlan.price} js=${jsPlan.price}`);
    assert.strictEqual(rsPlan.basePrice, jsPlan.basePrice, `basePrice mismatch at root ${i}`);
    assert(Math.abs(rsPlan.effort - jsPlan.effort) < 1e-6, `effort mismatch at root ${i}: rs=${rsPlan.effort} js=${jsPlan.effort}`);
    assert(Math.abs(rsPlan.hours - jsPlan.hours) < 1e-6, `hours mismatch at root ${i}: rs=${rsPlan.hours} js=${jsPlan.hours}`);
    assert.strictEqual(rsPlan.executable, jsPlan.executable);
    assert.strictEqual(rsPlan.supported, jsPlan.supported);
}

// 2. Benchmark: solve all 12 roots (one full bot evaluation), 2000 iterations
const ITER = 2000;
const rootsArr = new Uint32Array(Array.from({ length: 12 }, (_, i) => i));
const qtyArr = new Float64Array(12).fill(1);

// Warmup
for (let w = 0; w < 200; w++) {
    const s = WishJs.createSolver({ nodes, hourAdena, stockFor });
    for (let i = 0; i < 12; i++) {
        const rw = s.rootWish(rootKeys[i]);
        s.allocate(rw, new Map());
    }
    rustDag.solveBatch(rootsArr, qtyArr);
    packForRust(nodes, stock, hourAdena).solveBatch(rootsArr, qtyArr);
}

// Measure JS (pure WishNetwork.createSolver)
if (global.gc) global.gc();
const jsHeap0 = process.memoryUsage().heapUsed;
const tJs0 = performance.now();
let jsChecksum = 0;
for (let it = 0; it < ITER; it++) {
    const s = WishJs.createSolver({ nodes, hourAdena, stockFor });
    for (let i = 0; i < 12; i++) {
        const rw = s.rootWish(rootKeys[i]);
        s.allocate(rw, new Map());
        jsChecksum += s.plans.get(rootKeys[i]).price;
    }
}
const jsMs = performance.now() - tJs0;
const jsHeapDelta = process.memoryUsage().heapUsed - jsHeap0;

// Measure Rust (including fresh packForRust every iteration — worst-case cold graph)
if (global.gc) global.gc();
const rsPackHeap0 = process.memoryUsage().heapUsed;
const tRsPack0 = performance.now();
let rsPackChecksum = 0;
for (let it = 0; it < ITER; it++) {
    const dag = packForRust(nodes, stock, hourAdena);
    const out = dag.solveBatch(rootsArr, qtyArr);
    for (let i = 0; i < 12; i++) rsPackChecksum += out[i * 3];
}
const rsPackMs = performance.now() - tRsPack0;
const rsPackHeapDelta = process.memoryUsage().heapUsed - rsPackHeap0;

// Measure Rust (pre-compiled DAG, solveBatch 12 roots per iteration — steady state)
if (global.gc) global.gc();
const rsHotHeap0 = process.memoryUsage().heapUsed;
const tRsHot0 = performance.now();
let rsHotChecksum = 0;
for (let it = 0; it < ITER; it++) {
    const out = rustDag.solveBatch(rootsArr, qtyArr);
    for (let i = 0; i < 12; i++) rsHotChecksum += out[i * 3];
}
const rsHotMs = performance.now() - tRsHot0;
const rsHotHeapDelta = process.memoryUsage().heapUsed - rsHotHeap0;

assert.strictEqual(rsPackChecksum, jsChecksum);
assert.strictEqual(rsHotChecksum, jsChecksum);

console.log(JSON.stringify({
    equivalenceVerified: '12/12 roots exact match (price, basePrice, effort, hours, executable, supported)',
    graph: { nodes: nodes.length, roots: 12, iterations: ITER, totalRootSolves: ITER * 12 },
    js_WishNetwork: {
        totalMs: Number(jsMs.toFixed(2)),
        usPerBotEval12Roots: Number((jsMs * 1000 / ITER).toFixed(2)),
        heapDeltaMiB: Number((jsHeapDelta / 1048576).toFixed(2))
    },
    rust_pack_plus_solve: {
        totalMs: Number(rsPackMs.toFixed(2)),
        usPerBotEval12Roots: Number((rsPackMs * 1000 / ITER).toFixed(2)),
        speedupVsJs: Number((jsMs / rsPackMs).toFixed(2)),
        heapDeltaMiB: Number((rsPackHeapDelta / 1048576).toFixed(2))
    },
    rust_compiled_solveBatch: {
        totalMs: Number(rsHotMs.toFixed(2)),
        usPerBotEval12Roots: Number((rsHotMs * 1000 / ITER).toFixed(2)),
        speedupVsJs: Number((jsMs / rsHotMs).toFixed(2)),
        heapDeltaMiB: Number((rsHotHeapDelta / 1048576).toFixed(2))
    }
}, null, 2));
