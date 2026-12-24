//! Rust owns the ready set, latest unsent command and first-send permission.
use std::collections::BTreeMap;
use std::time::Instant;

use crate::models::UrlDetectedEvent;

pub struct Navigation {
    pub started: Instant,
    pub event: UrlDetectedEvent,
    pub consecutive: bool,
}

#[derive(Default)]
pub struct RelayDrivers {
    ready: BTreeMap<usize, (bool, usize)>,
    manual_order: usize,
    pub pending: Option<Navigation>,
    management_opened: bool,
    started: bool,
    sent: Option<(usize, String, bool)>,
    cooldown: RelayCooldown,
    revision: u64,
    result: String,
    current: Option<UrlDetectedEvent>,
    playback: Option<crate::models::PlaybackStatusMessage>,
    audio: String,
}

impl RelayDrivers {
    pub fn remove(&mut self, id: usize) {
        self.ready.remove(&id);
    }

    pub fn ready(&mut self, id: usize, has_target: bool, manual: bool) {
        let order = if manual && has_target {
            self.manual_order += 1;
            self.manual_order
        } else {
            self.ready.get(&id).map_or(0, |(_, order)| *order)
        };
        self.ready.insert(id, (has_target, order));
    }

    pub fn selected(&self) -> Option<usize> {
        self.ready
            .iter()
            .max_by_key(|(id, (target, order))| (*order, *target, std::cmp::Reverse(**id)))
            .map(|(id, _)| *id)
    }

    pub fn request(&mut self, command: Navigation) -> bool {
        self.pending = Some(command);
        if self.selected().is_none() && !self.management_opened && !self.started {
            self.management_opened = true;
            true
        } else {
            false
        }
    }

    pub fn take(&mut self, id: usize) -> Option<Navigation> {
        if self.selected() == Some(id) {
            self.pending.take()
        } else {
            None
        }
    }

    pub fn permits(&self, nav: &Navigation, seconds: u64) -> bool {
        self.cooldown.allows(
            &crate::url_normalizer::normalize_url(&nav.event.url).content_key,
            nav.started,
            nav.consecutive,
            std::time::Duration::from_secs(seconds),
        )
    }

    pub fn record(&mut self, nav: &Navigation) {
        self.cooldown.record(
            crate::url_normalizer::normalize_url(&nav.event.url).content_key,
            nav.started,
        );
    }

    pub fn display(
        &mut self,
        current: Option<UrlDetectedEvent>,
        playback: crate::models::PlaybackStatusMessage,
        audio: &str,
    ) -> Option<crate::models::RelayUiMessage> {
        if self.current != current {
            self.result.clear();
        }
        self.current = current;
        self.playback = Some(playback);
        self.audio = audio.into();
        self.revision += 1;
        self.snapshot()
    }

    pub fn set_result(
        &mut self,
        event_id: String,
        result: &'static str,
    ) -> Option<crate::models::RelayUiMessage> {
        if self.current.as_ref().and_then(|e| e.event_id.as_ref()) != Some(&event_id) {
            return None;
        }
        self.revision += 1;
        self.result = result.into();
        self.snapshot()
    }

    pub fn snapshot(&self) -> Option<crate::models::RelayUiMessage> {
        self.current
            .as_ref()
            .map(|e| crate::models::RelayUiMessage::RelaySnapshot {
                revision: self.revision,
                event_id: e.event_id.clone().unwrap_or_default(),
                current: self.current.clone(),
                playback: self.playback.clone(),
                result: self.result.clone(),
                audio: self.audio.clone(),
            })
    }

    pub fn begin_send(&mut self, id: usize, event_id: String) -> bool {
        self.sent = Some((id, event_id, false));
        !std::mem::replace(&mut self.started, true)
    }

    pub fn accept_result(&mut self, id: usize, event_id: &str) -> bool {
        let Some((driver, event, received)) = self.sent.as_mut() else {
            return false;
        };
        if *driver != id || event != event_id || *received {
            return false;
        }
        *received = true;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nav(id: &str) -> Navigation {
        Navigation {
            started: Instant::now(),
            consecutive: false,
            event: UrlDetectedEvent {
                url: "https://example.com/video".into(),
                source_file: "fixture".into(),
                line_number: 1,
                log_timestamp: None,
                event_id: Some(id.into()),
                catch_up: false,
            },
        }
    }

    #[test]
    fn reconnecting_with_target_wins_unless_manually_overridden() {
        let mut d = RelayDrivers::default();
        d.ready(1, true, false);
        d.ready(2, false, false);
        assert_eq!(d.selected(), Some(1));
        d.remove(1);
        assert_eq!(d.selected(), Some(2));
        d.ready(3, true, false);
        assert_eq!(d.selected(), Some(3));
        d.ready(2, true, true);
        assert_eq!(d.selected(), Some(2));
    }

    #[test]
    fn only_latest_unsent_is_delivered_and_result_is_bound_to_one_connection() {
        let mut d = RelayDrivers::default();
        assert!(d.request(nav("A")));
        assert!(!d.request(nav("B")));
        d.ready(1, false, false);
        assert_eq!(d.take(1).unwrap().event.event_id.as_deref(), Some("B"));
        assert!(d.begin_send(1, "B".into()));
        d.remove(1);
        d.ready(2, false, false);
        assert!(d.take(2).is_none());
        assert!(!d.accept_result(2, "B"));
        assert!(!d.accept_result(1, "A"));
        assert!(d.accept_result(1, "B"));
        assert!(!d.accept_result(1, "B"));
        assert!(!d.begin_send(2, "C".into()));
    }
}

#[derive(Default)]
pub struct RelayCooldown(Option<(String, Instant)>);

impl RelayCooldown {
    pub fn allows(
        &self,
        key: &str,
        started: Instant,
        consecutive: bool,
        cooldown: std::time::Duration,
    ) -> bool {
        !consecutive
            || self.0.as_ref().is_none_or(|(last, last_start)| {
                last != key || started.saturating_duration_since(*last_start) >= cooldown
            })
    }

    pub fn record(&mut self, key: String, started: Instant) {
        self.0 = Some((key, started));
    }
}

#[test]
fn consecutive_relay_uses_attempt_start_not_failure_time() {
    use std::time::Duration;
    let start = Instant::now();
    let mut gate = RelayCooldown::default();
    let cooldown = Duration::from_secs(15);
    gate.record("A".into(), start); // Failure/request may happen 8 seconds later.
    assert!(!gate.allows("A", start + Duration::from_secs(14), true, cooldown));
    assert!(gate.allows("A", start + Duration::from_secs(15), true, cooldown));
    assert!(gate.allows("A", start + Duration::from_secs(10), false, cooldown));
}
