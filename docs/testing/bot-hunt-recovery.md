# Background hunter recovery

In World Observer, search the map for `stuck` or one of the reasons below.
Open the bot's inspector to see its current blocker and up to four recent
decisions. A match is a reason to inspect a hunter. An archer can appear
briefly between firing the last arrow and setting off for a vendor.

| Search term | What to check |
| --- | --- |
| `empty_quiver` | The equipped bow has no matching arrows. Look for a vendor trip followed by a purchase. When the usual half-load budget allows none, a paid purchase of up to 100 arrows can use space below two-thirds load. |
| `party_route_unavailable` | Three gear requests failed without a kill in the same level, weapon grade and party context. Mandatory party routes are skipped until progress or a context change. |
| `unresolved_round` | At least ten minutes of simulated encounter time have accumulated. An eligible solo hunter checks another field between pulls. A hunter with karma must still walk outside peace zones and earn the wash. |
| `no_hunt_progress` | Thirty minutes of hunting without a completed outcome, or a field trip with no outcome in that window. The clock starts no earlier than server startup. This signal alone never moves a bot. |

If pre-fight safety rejects an income destination, `unsafe_income_route`
appears in the history. The next optional income search waits for a combat
outcome, twelve minutes of hunting on arrival, or thirty minutes since the
rejection, whichever comes first.

For a solo hunter cycling between fields, compare the spot IDs and kills
across arrivals. When choosing a safer field or a fallback, the hunter
checks whether combat would accept at least one possible group size there.
A field with both singles and large packs can still qualify. If a hunter
must leave but lacks mana for any route, it regenerates at the standing
rate while waiting. Combat checks again on arrival because resources may
have changed during travel.

The map exposes current reasons in `blockers`. Bot details expose
`recoveryHistory` when present. The same records persist in
`bot_life_state.statsJson.nativeRecovery`, newest first. Compare the saved
`kills` with the bot's current count to verify progress after a move.
Repeated identical decisions at the same spot and kill count share a row
with `count`, `at` and `lastAt`.
