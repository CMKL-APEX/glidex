//! Cloud Hypervisor's event monitor (`--event-monitor path=<file>`): one
//! JSON object per event, pretty-printed, each followed by a blank line,
//! as `{"timestamp": …, "source": "vm", "event": "…", "properties": {…}}`.
//!
//! A live migration's send is the only thing read from it here
//! (spec/32-live-migration.md §4, §14). Cloud Hypervisor v55 has no API
//! call for a migration's progress; its event monitor says when a send
//! starts (`migration-started`) and each time a pass over the guest's
//! memory has been sent (`migration-memory-iteration`, with the pass's
//! number from 0 in `id`). How many bytes each pass sent, and how fast the
//! guest dirties its pages, are only in its debug log.

/// The pass over the guest's memory that the latest send in `events` is
/// sending, from 1 (the first full copy); `None` until a send has started.
/// After pass `n` (from 0) was sent, the next, `n + 2` from 1, is under
/// way. `events` is what the monitor wrote, read from any point between
/// two events: the read may end inside one, which is left for the next.
pub fn migration_pass(events: &str) -> Option<u64> {
    let mut pass = None;
    let stream = serde_json::Deserializer::from_str(events).into_iter::<serde_json::Value>();
    for ev in stream {
        // A read that ends inside an event, or anything not JSON, stops it.
        let Ok(ev) = ev else { break };
        if ev.get("source").and_then(|s| s.as_str()) != Some("vm") {
            continue;
        }
        match ev.get("event").and_then(|e| e.as_str()) {
            Some("migration-started") => pass = Some(1),
            Some("migration-memory-iteration") => {
                let id = ev
                    .pointer("/properties/id")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<u64>().ok());
                if let Some(id) = id
                    && pass.is_some()
                {
                    pass = Some(id.saturating_add(2));
                }
            }
            _ => {}
        }
    }
    pass
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One event as Cloud Hypervisor v55 writes it: pretty JSON, then a
    /// blank line.
    fn ev(event: &str, id: Option<u64>) -> String {
        let mut v = serde_json::json!({
            "timestamp": { "secs": 12, "nanos": 5 },
            "source": "vm",
            "event": event,
            "properties": null,
        });
        if let Some(id) = id {
            v["properties"] = serde_json::json!({ "id": id.to_string() });
        }
        format!("{}\n\n", serde_json::to_string_pretty(&v).unwrap())
    }

    #[test]
    fn a_send_counts_its_passes_from_the_events() {
        assert_eq!(migration_pass(""), None);
        let boot = ev("booting", None) + &ev("booted", None);
        assert_eq!(migration_pass(&boot), None);
        let mut s = boot.clone() + &ev("migration-started", None);
        assert_eq!(migration_pass(&s), Some(1));
        s += &ev("migration-memory-iteration", Some(0));
        assert_eq!(migration_pass(&s), Some(2));
        s += &ev("migration-memory-iteration", Some(1));
        s += &ev("migration-memory-iteration", Some(2));
        assert_eq!(migration_pass(&s), Some(4));
        // A second send (after one that failed) starts again.
        s += &ev("migration-started", None);
        assert_eq!(migration_pass(&s), Some(1));
    }

    #[test]
    fn a_read_inside_an_event_or_other_sources_change_nothing() {
        let s = ev("migration-started", None) + &ev("migration-memory-iteration", Some(0));
        let cut = s.len() - 20;
        assert_eq!(migration_pass(&s[..cut]), Some(1));
        // An iteration without a start in what was read isn't counted.
        assert_eq!(
            migration_pass(&ev("migration-memory-iteration", Some(3))),
            None
        );
        let other = ev("migration-started", None)
            + &ev("migration-memory-iteration", Some(1)).replace("\"vm\"", "\"vmm\"");
        assert_eq!(migration_pass(&other), Some(1));
        let bad_id = ev("migration-started", None)
            + &ev("migration-memory-iteration", Some(0)).replace("\"0\"", "\"x\"");
        assert_eq!(migration_pass(&bad_id), Some(1));
    }
}
