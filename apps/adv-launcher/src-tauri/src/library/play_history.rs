//! Portable counters for one work. Only a device's own counters travel over
//! the wire. The view adds the latest known snapshot from each other device.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Counters {
    pub seconds: u64,
    pub daily: BTreeMap<String, u64>,
}

impl Counters {
    pub(crate) fn valid(&self) -> bool {
        self.seconds <= 100 * 366 * 86400
            && self.daily.len() <= 36600
            && self.daily.iter().all(|(day, seconds)| {
                *seconds <= self.seconds
                    && day.len() == 10
                    && chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").is_ok()
            })
            && self.daily.values().sum::<u64>() <= self.seconds
    }
}

#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Sharing {
    pub key: String,
    #[serde(default)]
    peers: BTreeMap<String, Counters>,
}

impl Sharing {
    pub(crate) fn new(key: String) -> Self {
        Self {
            key,
            ..Default::default()
        }
    }

    pub(crate) fn merge(&mut self, own: &str, device: &str, row: &Counters) {
        if own == device
            || !row.valid()
            || self.peers.len() >= 128 && !self.peers.contains_key(device)
        {
            return;
        }
        // LAN pushes, inboxes and cloud can all deliver the same snapshot.
        let prior = self.peers.entry(device.to_owned()).or_default();
        if row.seconds >= prior.seconds {
            prior.clone_from(row)
        }
    }

    pub(crate) fn apply(&self, total: &mut u64, daily: &mut BTreeMap<String, u64>) {
        for row in self.peers.values() {
            *total = total.saturating_add(row.seconds);
            for (date, seconds) in &row.daily {
                let local = daily.entry(date.clone()).or_default();
                *local = local.saturating_add(*seconds);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: HOST-VNDB-8
    #[test]
    fn snapshots_are_idempotent_and_out_of_order_safe() {
        let mut sharing = Sharing::new("vndb:v1".into());
        let row = |s| Counters {
            seconds: s,
            daily: BTreeMap::from([("2026-01-01".into(), s)]),
        };
        for (device, s) in [
            ("self", 12),
            ("b", 60),
            ("c", 30),
            ("b", 100),
            ("b", 100),
            ("b", 75),
        ] {
            sharing.merge("self", device, &row(s));
        }
        let mut local = row(12);
        sharing.apply(&mut local.seconds, &mut local.daily);
        assert_eq!(local, row(142));
    }

    // spec: HOST-VNDB-8
    #[test]
    fn invalid_totals_and_dates_cannot_pollute_statistics() {
        let mut sharing = Sharing::new("vndb:v1".into());
        for (seconds, date) in [
            (20, "2026-02-29"),
            (1, "2026-01-01"),
            (u64::MAX, "2026-01-01"),
        ] {
            sharing.merge(
                "self",
                "peer",
                &Counters {
                    seconds,
                    daily: BTreeMap::from([(date.into(), 20)]),
                },
            );
        }
        assert!(sharing.peers.is_empty());
    }
}
