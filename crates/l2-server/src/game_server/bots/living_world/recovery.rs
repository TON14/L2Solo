//! Small decision history for cold hunters. A checkpoint already owns
//! extra_stats, so the history survives handoff without another DB write.
use super::*;

// A saved failure predating a completed fight is not evidence of a current
// loop. Stamp legacy rows once, so the first real kill releases the hold.
pub(super) fn restore(stats: &mut serde_json::Map<String, Value>, rewind: i64) {
    // First-hunt diagnostics count only this server session.
    stats.remove("nativeFirstFieldAt");
    if rewind > 0
        && let Some(plan) = stats.get_mut("earning")
        && let Some(at) = plan["rejectedAt"].as_i64()
    {
        plan["rejectedAt"] = at.saturating_sub(rewind).max(0).into();
    }
    let kills = stats
        .get("kills")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let last = stats
        .get("huntClock")
        .and_then(|v| v["at"].as_f64())
        .unwrap_or_default() as i64;
    if let Some(rows) = stats
        .get_mut("nativeGearRecovery")
        .and_then(Value::as_array_mut)
    {
        for r in rows {
            if r["kills"].is_null() && r["failedAt"].as_i64().is_some_and(|t| t >= last) {
                r["kills"] = kills.into();
            }
            if rewind > 0 && let Some(t) = r["failedAt"].as_i64() {
                r["failedAt"] = t.saturating_sub(rewind).max(0).into();
            }
        }
    }
    if let Some(rows) = stats
        .get_mut("nativeRecovery")
        .and_then(Value::as_array_mut)
    {
        rows.retain(Value::is_object);
        rows.truncate(4);
        for row in rows {
            for key in ["at", "lastAt"] {
                if let Some(t) = row[key].as_i64() {
                    row[key] = t.saturating_sub(rewind).max(0).into();
                }
            }
        }
    }
}

impl BotState {
    pub(super) fn overdue_round(&self) -> bool {
        self.learning.as_ref().is_some_and(|j| j.overdue())
    }

    pub(super) fn end_stalled_round(&mut self, now: i64, action: &str) {
        self.record_recovery(now, "unresolved_round", action, 0);
        if let Some(journal) = self.learning.as_mut() {
            journal.pause();
        }
    }

    // The solo safety estimate must not undo the resolver's field change
    // on arrival. The next completed fight releases the old field.
    pub(in crate::game_server::bots) fn stalled_spot(&self, now: i64) -> Option<&str> {
        self.recent_field_change("change_field", now)
    }

    pub(super) fn recent_field_change(&self, action: &str, now: i64) -> Option<&str> {
        let row = &self.extra_stats.get("nativeRecovery")?[0];
        let at = row["lastAt"].as_i64()?;
        if row["action"] != action
            || row["kills"] != self.kills
            || now.saturating_sub(at) >= 30 * 60_000
            || self.learning.as_ref().is_some_and(|j| j.last_outcome() > at)
        {
            return None;
        }
        row["spot"].as_str()
    }

    pub(in crate::game_server::bots) fn hunt_blockers(
        &self,
        now: i64,
        started: i64,
    ) -> &'static [&'static str] {
        if self.phase != "cold"
            || self.dead
            || self.observing_raid.is_some()
            || self.clan_duty()
            || self.on_ambition()
            || grounds::earning::commanded(self)
        {
            return &[];
        }
        let last = self.learning.as_ref().map_or(0, |j| j.last_outcome());
        let first = self.extra_stats.get("nativeFirstFieldAt").and_then(Value::as_i64);
        if self.activity != "hunting" {
            // Field-to-field travel resets activity_started_ms on every leg.
            if self.activity == "traveling"
                && (last > 0 || first.is_some())
                && now.saturating_sub(first.unwrap_or(last).max(started)) >= 30 * 60_000
                && self.errand.as_ref().is_some_and(|trip| {
                    trip.field_trip((self.spot_x, self.spot_y, self.spot_z))
                })
            {
                return &["no_hunt_progress"];
            }
            return &[];
        }
        if self.empty_quiver() {
            return &["empty_quiver"];
        }
        if self.party_id.is_none() && parties::objectives::party_stalled(self) {
            return &["party_route_unavailable"];
        }
        if self.overdue_round() {
            return &["unresolved_round"];
        }
        let since = first.unwrap_or_else(|| last.max(self.activity_started_ms)).max(started);
        if since > 0 && now.saturating_sub(since) >= 30 * 60_000 {
            return &["no_hunt_progress"];
        }
        &[]
    }

    pub(super) fn record_recovery(&mut self, now: i64, reason: &str, action: &str, item: u32) {
        let history = self
            .extra_stats
            .entry("nativeRecovery")
            .or_insert_with(|| json!([]));
        if !history.is_array() {
            *history = json!([]);
        }
        let rows = history
            .as_array_mut()
            .expect("initialized recovery history");
        if let Some(last) = rows.first_mut()
            && last["reason"] == reason
            && last["action"] == action
            && last["kills"] == self.kills
            && last["itemId"] == item
            && last["spot"] == self.spot_id
        {
            last["lastAt"] = now.into();
            last["count"] = last["count"].as_u64().unwrap_or(1).saturating_add(1).into();
            return;
        }
        rows.truncate(3);
        rows.insert(
            0,
            json!({
                "at": now, "lastAt": now, "count": 1, "reason": reason, "action": action,
                "spot": self.spot_id, "npcId": self.mob_id, "itemId": item, "kills": self.kills,
            }),
        );
    }
}
