'use strict';

// Value object: one fighter's numbers for one hit, as a hit's rules read
// them (HitRules). Two adapters build it: the hot Attack from a live actor
// (its effects, gear, position), the cold fight from its light profile.
// Frozen; compared by content; nothing in it knows where it came from.
//
// As the attacker: pAtk, pAtkRnd (weapon spread), mAtk, critRate (per mille,
// position applied), critDamageMul, critDamageAdd, mCritRate (per mille),
// str (effective, for a physical skill's critical). As the defender: pDef,
// mDef, shieldPDef, shieldRate (percent), dex.
const DEFAULTS = Object.freeze({ pAtk: 0, pAtkRnd: 0, mAtk: 0, critRate: 0, critDamageMul: 1, critDamageAdd: 0, mCritRate: 0,
    str: 1, pDef: 1, mDef: 1, shieldPDef: 0, shieldRate: 0, dex: 0 });

function finite(value, fallback) {
    const number = Number(value);
    return Number.isFinite(number) ? number : fallback;
}

function view(fields = {}) {
    return Object.freeze({
        pAtk: finite(fields.pAtk, 0),
        pAtkRnd: finite(fields.pAtkRnd, 0),
        mAtk: finite(fields.mAtk, 0),
        critRate: finite(fields.critRate, 0),
        critDamageMul: finite(fields.critDamageMul, 1),
        critDamageAdd: finite(fields.critDamageAdd, 0),
        mCritRate: finite(fields.mCritRate, 0),
        str: finite(fields.str, 1),
        pDef: finite(fields.pDef, 1),
        mDef: finite(fields.mDef, 1),
        shieldPDef: finite(fields.shieldPDef, 0),
        shieldRate: finite(fields.shieldRate, 0),
        dex: finite(fields.dex, 0)
    });
}

module.exports = { view, DEFAULTS };
