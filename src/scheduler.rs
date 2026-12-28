//! Pure redraw and wake-deadline scheduling for UI and LSP events.

use std::time::{Duration, Instant};

/// Minimum interval between redraws triggered by throttled events (such as server logs).
pub const LOG_REDRAW_INTERVAL: Duration = Duration::from_millis(50);
/// Delay before showing a loading indicator while resolving completion documentation.
pub const DOC_LOADING_DELAY: Duration = Duration::from_millis(120);
/// Time-to-live for LSP server log messages shown in the footer.
pub const SERVER_LOG_TTL: Duration = Duration::from_secs(5);

/// Redraw urgency produced by processing one or more UI/LSP events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventRedrawKind {
    None,
    Throttled,
    Immediate,
}

impl EventRedrawKind {
    /// Combines two redraw urgencies, keeping the higher priority.
    #[must_use]
    pub const fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Immediate, _) | (_, Self::Immediate) => Self::Immediate,
            (Self::Throttled, _) | (_, Self::Throttled) => Self::Throttled,
            (Self::None, Self::None) => Self::None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RedrawState {
    Clean,
    Throttled(Instant),
    Immediate,
}

/// Pure redraw and wake-deadline scheduler parameterized by caller-supplied timestamps.
#[derive(Debug)]
pub struct EventScheduler {
    redraw: RedrawState,
    last_draw: Instant,
}

impl EventScheduler {
    /// Creates a scheduler whose initial state requests an immediate first draw.
    #[must_use]
    pub const fn new(now: Instant) -> Self {
        Self {
            redraw: RedrawState::Immediate,
            last_draw: now,
        }
    }

    /// Returns `true` when a frame should be drawn at `now`.
    #[must_use]
    pub fn should_draw(&self, now: Instant) -> bool {
        match self.redraw {
            RedrawState::Clean => false,
            RedrawState::Throttled(deadline) => now >= deadline,
            RedrawState::Immediate => true,
        }
    }

    /// Records that a frame finished drawing at `now` and clears pending redraw flags.
    pub fn mark_drawn(&mut self, now: Instant) {
        self.last_draw = now;
        self.redraw = RedrawState::Clean;
    }

    /// Returns the earliest wake deadline across the internal throttle timer and `extra_deadlines`.
    #[must_use]
    pub fn next_deadline(
        &self,
        extra_deadlines: impl IntoIterator<Item = Option<Instant>>,
    ) -> Option<Instant> {
        let throttle = match self.redraw {
            RedrawState::Throttled(deadline) => Some(deadline),
            RedrawState::Clean | RedrawState::Immediate => None,
        };
        extra_deadlines
            .into_iter()
            .chain(std::iter::once(throttle))
            .flatten()
            .min()
    }

    /// Marks a redraw due if the throttle deadline or any deadline in `extra_deadlines` has fired.
    pub fn on_timeout(
        &mut self,
        now: Instant,
        extra_deadlines: impl IntoIterator<Item = Option<Instant>>,
    ) {
        let throttle_expired = matches!(self.redraw, RedrawState::Throttled(t) if now >= t);
        let extra_expired = extra_deadlines
            .into_iter()
            .flatten()
            .any(|deadline| now >= deadline);
        if throttle_expired || extra_expired {
            self.redraw = RedrawState::Immediate;
        }
    }

    /// Updates redraw state after processing a batch of events at `now`.
    pub fn on_events(&mut self, kind: EventRedrawKind, now: Instant) {
        match kind {
            EventRedrawKind::Immediate => {
                self.redraw = RedrawState::Immediate;
            }
            EventRedrawKind::Throttled => {
                if now.saturating_duration_since(self.last_draw) >= LOG_REDRAW_INTERVAL {
                    self.redraw = RedrawState::Immediate;
                } else if matches!(self.redraw, RedrawState::Clean) {
                    self.redraw = RedrawState::Throttled(self.last_draw + LOG_REDRAW_INTERVAL);
                }
            }
            EventRedrawKind::None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_state_draws_immediately_and_mark_drawn_clears() {
        let t0 = Instant::now();
        let mut scheduler = EventScheduler::new(t0);

        assert!(scheduler.should_draw(t0));
        assert_eq!(scheduler.next_deadline([None, None]), None);

        let t1 = t0 + Duration::from_millis(5);
        scheduler.mark_drawn(t1);
        assert!(!scheduler.should_draw(t1));
        assert!(!scheduler.should_draw(t1 + Duration::from_secs(10)));
        assert_eq!(scheduler.next_deadline([None]), None);
    }

    #[test]
    fn event_redraw_kind_merge_picks_highest_priority() {
        use EventRedrawKind::{Immediate, None, Throttled};

        assert_eq!(None.merge(None), None);
        assert_eq!(None.merge(Throttled), Throttled);
        assert_eq!(Throttled.merge(None), Throttled);
        assert_eq!(Throttled.merge(Throttled), Throttled);
        assert_eq!(None.merge(Immediate), Immediate);
        assert_eq!(Immediate.merge(None), Immediate);
        assert_eq!(Throttled.merge(Immediate), Immediate);
        assert_eq!(Immediate.merge(Throttled), Immediate);
        assert_eq!(Immediate.merge(Immediate), Immediate);
    }

    #[test]
    fn throttled_within_interval_defers_until_deadline() {
        let t0 = Instant::now();
        let mut scheduler = EventScheduler::new(t0);
        scheduler.mark_drawn(t0);

        let t1 = t0 + Duration::from_millis(10);
        scheduler.on_events(EventRedrawKind::Throttled, t1);

        let expected = t0 + LOG_REDRAW_INTERVAL;
        assert!(!scheduler.should_draw(t1));
        assert!(
            !scheduler.should_draw(
                expected
                    .checked_sub(Duration::from_millis(1))
                    .expect("clock uptime >= 1ms")
            )
        );
        assert!(scheduler.should_draw(expected));
        assert_eq!(scheduler.next_deadline([]), Some(expected));
    }

    #[test]
    fn throttled_past_interval_draws_immediately() {
        let t0 = Instant::now();
        let mut scheduler = EventScheduler::new(t0);
        scheduler.mark_drawn(t0);

        let t1 = t0 + LOG_REDRAW_INTERVAL;
        scheduler.on_events(EventRedrawKind::Throttled, t1);

        assert!(scheduler.should_draw(t1));
        assert_eq!(scheduler.next_deadline([]), None);

        // Well past the interval also draws immediately.
        scheduler.mark_drawn(t1);
        let t2 = t1 + LOG_REDRAW_INTERVAL + Duration::from_millis(25);
        scheduler.on_events(EventRedrawKind::Throttled, t2);
        assert!(scheduler.should_draw(t2));
        assert_eq!(scheduler.next_deadline([]), None);
    }

    #[test]
    fn repeated_throttled_bursts_do_not_push_out_deadline() {
        let t0 = Instant::now();
        let mut scheduler = EventScheduler::new(t0);
        scheduler.mark_drawn(t0);

        let expected = t0 + LOG_REDRAW_INTERVAL;
        for ms in [5, 15, 25, 35, 45] {
            scheduler.on_events(EventRedrawKind::Throttled, t0 + Duration::from_millis(ms));
            assert_eq!(scheduler.next_deadline([]), Some(expected));
            assert!(!scheduler.should_draw(t0 + Duration::from_millis(ms)));
        }
        assert!(scheduler.should_draw(expected));
    }

    #[test]
    fn immediate_overrides_pending_throttle() {
        let t0 = Instant::now();
        let mut scheduler = EventScheduler::new(t0);
        scheduler.mark_drawn(t0);

        scheduler.on_events(EventRedrawKind::Throttled, t0 + Duration::from_millis(10));
        assert_eq!(scheduler.next_deadline([]), Some(t0 + LOG_REDRAW_INTERVAL));

        let t_imm = t0 + Duration::from_millis(12);
        scheduler.on_events(EventRedrawKind::Immediate, t_imm);
        assert!(scheduler.should_draw(t_imm));
        assert_eq!(scheduler.next_deadline([]), None);
    }

    #[test]
    fn next_deadline_selects_minimum_across_throttle_doc_and_log_deadlines() {
        let t0 = Instant::now();
        let mut scheduler = EventScheduler::new(t0);
        scheduler.mark_drawn(t0);

        let throttle_dl = t0 + LOG_REDRAW_INTERVAL; // +50ms
        let doc_dl = t0 + Duration::from_millis(30);
        let log_dl = t0 + Duration::from_millis(80);

        assert_eq!(
            scheduler.next_deadline([Some(doc_dl), Some(log_dl)]),
            Some(doc_dl)
        );

        scheduler.on_events(EventRedrawKind::Throttled, t0 + Duration::from_millis(10));
        assert_eq!(
            scheduler.next_deadline([Some(log_dl), None]),
            Some(throttle_dl)
        );
        assert_eq!(
            scheduler.next_deadline([Some(doc_dl), Some(log_dl)]),
            Some(doc_dl)
        );
        let earlier_log = t0 + Duration::from_millis(15);
        assert_eq!(
            scheduler.next_deadline([Some(doc_dl), Some(earlier_log)]),
            Some(earlier_log)
        );
    }

    #[test]
    fn on_timeout_fires_on_expiry_and_ignores_early_wakeups() {
        let t0 = Instant::now();
        let mut scheduler = EventScheduler::new(t0);
        scheduler.mark_drawn(t0);

        // Early wakeup before throttle deadline.
        let throttle_dl = t0 + LOG_REDRAW_INTERVAL;
        scheduler.on_events(EventRedrawKind::Throttled, t0 + Duration::from_millis(10));
        let before_throttle = throttle_dl
            .checked_sub(Duration::from_millis(1))
            .expect("clock uptime >= 1ms");
        scheduler.on_timeout(before_throttle, [None, None]);
        assert!(!scheduler.should_draw(before_throttle));
        assert_eq!(scheduler.next_deadline([]), Some(throttle_dl));

        // Exact expiry of throttle deadline triggers redraw and clears pending throttle.
        scheduler.on_timeout(throttle_dl, [None, None]);
        assert!(scheduler.should_draw(throttle_dl));
        assert_eq!(scheduler.next_deadline([]), None);

        // Extra deadline early wakeup is ignored; expiry triggers redraw.
        scheduler.mark_drawn(throttle_dl);
        let doc_dl = throttle_dl + Duration::from_millis(40);
        let log_dl = throttle_dl + Duration::from_millis(90);
        let before_doc = doc_dl
            .checked_sub(Duration::from_millis(1))
            .expect("clock uptime >= 1ms");
        scheduler.on_timeout(before_doc, [Some(doc_dl), Some(log_dl)]);
        assert!(!scheduler.should_draw(before_doc));

        scheduler.on_timeout(doc_dl, [Some(doc_dl), Some(log_dl)]);
        assert!(scheduler.should_draw(doc_dl));

        // Also test log deadline expiry clearing an active throttle.
        scheduler.mark_drawn(doc_dl);
        scheduler.on_events(
            EventRedrawKind::Throttled,
            doc_dl + Duration::from_millis(5),
        );
        let earlier_log = doc_dl + Duration::from_millis(20);
        scheduler.on_timeout(earlier_log, [None, Some(earlier_log)]);
        assert!(scheduler.should_draw(earlier_log));
        assert_eq!(scheduler.next_deadline([]), None);
    }

    #[test]
    fn none_events_leave_scheduler_unchanged() {
        let t0 = Instant::now();
        let mut scheduler = EventScheduler::new(t0);
        scheduler.mark_drawn(t0);

        scheduler.on_events(EventRedrawKind::None, t0 + Duration::from_millis(100));
        assert!(!scheduler.should_draw(t0 + Duration::from_millis(100)));
        assert_eq!(scheduler.next_deadline([]), None);

        scheduler.on_events(EventRedrawKind::Throttled, t0 + Duration::from_millis(10));
        scheduler.mark_drawn(t0 + Duration::from_millis(60));
        scheduler.on_events(EventRedrawKind::Throttled, t0 + Duration::from_millis(70));
        let dl = scheduler.next_deadline([]);
        scheduler.on_events(EventRedrawKind::None, t0 + Duration::from_millis(80));
        assert_eq!(scheduler.next_deadline([]), dl);
        assert!(!scheduler.should_draw(t0 + Duration::from_millis(80)));
    }
}
