// SPDX-License-Identifier: GPL-3.0-or-later

//! Steering calibration tracking.
//!
//! A classic Logitech wheel in its compatibility presentation sweeps the
//! steering axis to both ends and back to the centre after power-on. Sending a
//! mode switch during that sweep confuses the firmware, so the broker waits
//! until the axis has moved and then rested near the centre.
//!
//! [`SteeringCalibrationTracker`] is a faithful port of the legacy
//! `SteeringCalibrationTracker.cs` (thresholds, integer arithmetic and the
//! completion rule are unchanged); times are [`Micros`] instead of `TimeSpan`.
//! [`wait_for_calibration`] is the blocking loop of the legacy
//! `WindowsHidCalibrationMonitor`, separated from the Win32 reads so that it
//! can be driven on fake time.

use crate::api::{HidError, SteeringCalibrationObservation};
use crate::input::ValueCapability;
use logicontrol_common::{CancelToken, Clock, Micros};
use std::time::Duration;

/// How long the steering axis must rest near the centre after moving (legacy: 350 ms).
pub const STABLE_CENTER_DURATION: Micros = Micros::from_millis(350);

/// Generic Desktop usage page.
pub const STEERING_USAGE_PAGE: u16 = 0x01;
/// Generic Desktop / X, the steering axis.
pub const STEERING_USAGE: u16 = 0x30;
/// The link collection the legacy monitor assumed for the steering axis.
///
/// No longer used: the monitor locates the X axis with [`find_steering_axis`]
/// and reads it from the link collection the descriptor declares (on the
/// Driving Force GT that is the top-level collection, 0).
pub const STEERING_LINK_COLLECTION: u16 = 0;

/// Upper bound of one wait inside [`wait_for_calibration`], so that a
/// cancellation is noticed within this span even while no report arrives.
pub const CANCEL_POLL_INTERVAL: Micros = Micros::from_millis(50);

/// Tracks the steering axis during the power-on calibration sweep.
///
/// Times passed to [`observe`](Self::observe), [`is_complete`](Self::is_complete)
/// and [`stability_remaining`](Self::stability_remaining) must come from the
/// same monotonic timeline.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SteeringCalibrationTracker {
    movement_threshold: u32,
    motion_jitter_threshold: u32,
    center_low_threshold: u32,
    center_high_threshold: u32,
    sample_count: u32,
    minimum: u32,
    maximum: u32,
    last: u32,
    last_motion_at: Micros,
}

impl SteeringCalibrationTracker {
    /// Creates a tracker for an axis with the descriptor's logical bounds.
    ///
    /// Fails with [`HidError::InvalidData`] unless `logical_maximum > logical_minimum`.
    pub fn new(logical_minimum: u32, logical_maximum: u32) -> Result<Self, HidError> {
        if logical_maximum <= logical_minimum {
            return Err(HidError::InvalidData(format!(
                "the steering logical maximum {logical_maximum} must be greater than its minimum {logical_minimum}"
            )));
        }

        let value_count = u64::from(logical_maximum) - u64::from(logical_minimum) + 1;
        Ok(Self {
            movement_threshold: (value_count / 32).max(16) as u32,
            motion_jitter_threshold: (value_count / 1024).max(4) as u32,
            center_low_threshold: logical_minimum.wrapping_add((value_count * 7 / 16) as u32),
            center_high_threshold: logical_minimum
                .wrapping_add((value_count * 9 / 16) as u32)
                .wrapping_sub(1),
            sample_count: 0,
            minimum: u32::MAX,
            maximum: 0,
            last: 0,
            last_motion_at: Micros::ZERO,
        })
    }

    /// Number of samples observed (saturating).
    pub fn sample_count(&self) -> u32 {
        self.sample_count
    }

    /// Smallest observed value; `u32::MAX` before the first sample.
    pub fn minimum(&self) -> u32 {
        self.minimum
    }

    /// Largest observed value; zero before the first sample.
    pub fn maximum(&self) -> u32 {
        self.maximum
    }

    /// Most recent value; zero before the first sample.
    pub fn last(&self) -> u32 {
        self.last
    }

    /// When the axis last moved by at least the jitter threshold.
    pub fn last_motion_at(&self) -> Micros {
        self.last_motion_at
    }

    /// `true` once at least two samples span at least 1/32 of the axis (minimum 16 counts).
    pub fn has_moved(&self) -> bool {
        self.sample_count > 1 && self.maximum - self.minimum >= self.movement_threshold
    }

    /// `true` when the last sample lies in the centre eighth of the axis (7/16 .. 9/16).
    pub fn is_near_center(&self) -> bool {
        self.sample_count > 0
            && self.last >= self.center_low_threshold
            && self.last <= self.center_high_threshold
    }

    /// Records one steering sample observed at `observed_at`.
    pub fn observe(&mut self, value: u32, observed_at: Micros) {
        if self.sample_count == 0 || value.abs_diff(self.last) >= self.motion_jitter_threshold {
            self.last_motion_at = observed_at;
        }
        self.sample_count = self.sample_count.saturating_add(1);
        self.last = value;
        self.minimum = self.minimum.min(value);
        self.maximum = self.maximum.max(value);
    }

    /// `true` when the axis has moved, rests near the centre, and has not moved for `stable_duration`.
    pub fn is_complete(&self, now: Micros, stable_duration: Micros) -> bool {
        self.has_moved()
            && self.is_near_center()
            && now.saturating_since(self.last_motion_at) >= stable_duration
    }

    /// How much longer the axis must stay still; `None` while completion is not
    /// yet possible (not moved, or not near the centre). Never negative.
    pub fn stability_remaining(&self, now: Micros, stable_duration: Micros) -> Option<Micros> {
        if !self.has_moved() || !self.is_near_center() {
            return None;
        }
        let remaining = Micros(
            stable_duration
                .0
                .saturating_sub(now.saturating_since(self.last_motion_at).0),
        );
        Some(remaining.max(Micros::ZERO))
    }

    /// The observation so far. `minimum` is zero before the first sample.
    pub fn snapshot(&self) -> SteeringCalibrationObservation {
        SteeringCalibrationObservation {
            sample_count: self.sample_count,
            minimum: if self.sample_count == 0 {
                0
            } else {
                self.minimum
            },
            maximum: self.maximum,
            last: self.last,
        }
    }
}

/// Validates the steering axis logical bounds read from the descriptor.
///
/// Like the legacy monitor, a negative minimum or `maximum <= minimum` is rejected.
pub fn steering_bounds(logical_minimum: i32, logical_maximum: i32) -> Result<(u32, u32), HidError> {
    if logical_minimum < 0 || logical_maximum <= logical_minimum {
        return Err(HidError::InvalidData(format!(
            "unsupported steering logical bounds {logical_minimum}..{logical_maximum}"
        )));
    }
    Ok((logical_minimum as u32, logical_maximum as u32))
}

/// Locates the steering axis among a device's input value capabilities: the
/// first capability (in descriptor order) on the Generic Desktop page whose
/// usage range contains X. Its link_collection is where the value is read
/// and its logical bounds feed [steering_bounds].
pub fn find_steering_axis(values: &[ValueCapability]) -> Option<ValueCapability> {
    values
        .iter()
        .find(|cap| {
            cap.usage_page == STEERING_USAGE_PAGE
                && (cap.usage_first.min(cap.usage_last)..=cap.usage_first.max(cap.usage_last))
                    .contains(&STEERING_USAGE)
        })
        .copied()
}

/// A source of steering-axis samples for [`wait_for_calibration`].
pub trait SteeringSampleSource {
    /// Waits up to `wait` for the next steering value. `Ok(None)` means none arrived in time.
    fn next_sample(&mut self, wait: Duration) -> Result<Option<u32>, HidError>;
}

/// Runs the legacy calibration wait loop.
///
/// Returns the observation once `tracker` reports completion with
/// [`STABLE_CENTER_DURATION`]; [`HidError::Timeout`] once `timeout` has elapsed
/// on `clock`; [`HidError::Cancelled`] once `cancel` fires; or the first error
/// of `source`. Sample times are measured from the start of this call, like
/// the legacy `Stopwatch`. Each wait is bounded by the time to the deadline,
/// the remaining quiet period and [`CANCEL_POLL_INTERVAL`].
///
/// When completion and the deadline coincide, completion wins.
pub fn wait_for_calibration<S: SteeringSampleSource + ?Sized>(
    source: &mut S,
    tracker: &mut SteeringCalibrationTracker,
    clock: &dyn Clock,
    timeout: Duration,
    cancel: &CancelToken,
) -> Result<SteeringCalibrationObservation, HidError> {
    let started = clock.now();
    let deadline = started.saturating_add(Micros::from_duration(timeout));
    loop {
        if cancel.is_cancelled() {
            return Err(HidError::Cancelled);
        }

        let now = clock.now();
        let elapsed = now.saturating_since(started);
        if tracker.is_complete(elapsed, STABLE_CENTER_DURATION) {
            return Ok(tracker.snapshot());
        }
        if now >= deadline {
            return Err(HidError::Timeout);
        }

        let mut wait = deadline.saturating_since(now).min(CANCEL_POLL_INTERVAL);
        if let Some(remaining) = tracker.stability_remaining(elapsed, STABLE_CENTER_DURATION) {
            wait = wait.min(remaining);
        }

        if let Some(value) = source.next_sample(wait.to_duration())? {
            tracker.observe(value, clock.now().saturating_since(started));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use logicontrol_common::ManualClock;
    use std::collections::VecDeque;

    fn ms(value: i64) -> Micros {
        Micros::from_millis(value)
    }

    // Ported from HidContractTests.CalibrationUsesDescriptorLogicalBoundsIncludingNonzeroMinimum.
    #[test]
    fn calibration_uses_descriptor_logical_bounds_including_nonzero_minimum() {
        let mut calibration = SteeringCalibrationTracker::new(100, 4_195).unwrap();
        calibration.observe(100, Micros::ZERO);
        calibration.observe(2_500, ms(100));
        calibration.observe(2_147, ms(200));
        assert!(calibration.is_complete(ms(600), ms(350)));
    }

    // Ported from HidContractTests.CalibrationRequiresMovementFollowedByStableCenter.
    #[test]
    fn calibration_requires_movement_followed_by_stable_center() {
        let mut calibration = SteeringCalibrationTracker::new(0, 1023).unwrap();
        calibration.observe(0, Micros::ZERO);
        calibration.observe(583, ms(100));
        calibration.observe(509, ms(200));
        assert!(!calibration.is_complete(ms(400), ms(350)));
        calibration.observe(511, ms(450));
        assert!(calibration.is_complete(ms(600), ms(350)));
        assert_eq!(
            calibration.snapshot(),
            SteeringCalibrationObservation {
                sample_count: 4,
                minimum: 0,
                maximum: 583,
                last: 511
            }
        );
    }

    // Ported from HidContractTests.CalibrationRejectsStationaryAndOffCenterInput.
    #[test]
    fn calibration_rejects_stationary_and_off_center_input() {
        let mut stationary = SteeringCalibrationTracker::new(0, 1023).unwrap();
        stationary.observe(509, Micros::ZERO);
        stationary.observe(511, Micros::from_secs(1));
        assert!(!stationary.is_complete(Micros::from_secs(2), ms(350)));

        let mut departed_center = SteeringCalibrationTracker::new(0, 1023).unwrap();
        departed_center.observe(0, Micros::ZERO);
        departed_center.observe(509, ms(100));
        departed_center.observe(300, ms(300));
        assert!(!departed_center.is_complete(Micros::from_secs(1), ms(350)));
    }

    #[test]
    fn rejects_empty_or_inverted_bounds() {
        assert!(matches!(
            SteeringCalibrationTracker::new(5, 5),
            Err(HidError::InvalidData(_))
        ));
        assert!(matches!(
            SteeringCalibrationTracker::new(6, 5),
            Err(HidError::InvalidData(_))
        ));
        assert!(SteeringCalibrationTracker::new(0, 1).is_ok());
    }

    #[test]
    fn thresholds_match_legacy_integer_arithmetic() {
        // 1024 values: movement max(16, 32) = 32, jitter max(4, 1) = 4,
        // centre 448 ..= 575.
        let tracker = SteeringCalibrationTracker::new(0, 1023).unwrap();
        assert_eq!(tracker.movement_threshold, 32);
        assert_eq!(tracker.motion_jitter_threshold, 4);
        assert_eq!(tracker.center_low_threshold, 448);
        assert_eq!(tracker.center_high_threshold, 575);

        // 16384 values (DFGT native): movement 512, jitter 16, centre 7168 ..= 9215.
        let tracker = SteeringCalibrationTracker::new(0, 16_383).unwrap();
        assert_eq!(tracker.movement_threshold, 512);
        assert_eq!(tracker.motion_jitter_threshold, 16);
        assert_eq!(tracker.center_low_threshold, 7_168);
        assert_eq!(tracker.center_high_threshold, 9_215);

        // Tiny axis: minimums apply; centre of 2 values is 0 ..= 0.
        let tracker = SteeringCalibrationTracker::new(0, 1).unwrap();
        assert_eq!(tracker.movement_threshold, 16);
        assert_eq!(tracker.motion_jitter_threshold, 4);
        assert_eq!(tracker.center_low_threshold, 0);
        assert_eq!(tracker.center_high_threshold, 0);

        // Full u32 range does not overflow.
        let tracker = SteeringCalibrationTracker::new(0, u32::MAX).unwrap();
        assert_eq!(tracker.movement_threshold, 1 << 27);
        assert_eq!(tracker.motion_jitter_threshold, 1 << 22);
        assert_eq!(tracker.center_low_threshold, 0x7000_0000);
        assert_eq!(tracker.center_high_threshold, 0x8FFF_FFFF);
    }

    #[test]
    fn center_band_edges_are_inclusive() {
        let mut tracker = SteeringCalibrationTracker::new(0, 1023).unwrap();
        tracker.observe(0, Micros::ZERO);
        tracker.observe(448, ms(1));
        assert!(tracker.is_near_center());
        tracker.observe(447, ms(2));
        assert!(!tracker.is_near_center());
        tracker.observe(575, ms(3));
        assert!(tracker.is_near_center());
        tracker.observe(576, ms(4));
        assert!(!tracker.is_near_center());
    }

    #[test]
    fn movement_threshold_is_inclusive_and_needs_two_samples() {
        let mut tracker = SteeringCalibrationTracker::new(0, 1023).unwrap();
        tracker.observe(500, Micros::ZERO);
        assert!(!tracker.has_moved());
        tracker.observe(531, ms(1));
        assert!(
            !tracker.has_moved(),
            "a 31-count span is below the threshold"
        );
        tracker.observe(532, ms(2));
        assert!(tracker.has_moved(), "a 32-count span reaches the threshold");
    }

    #[test]
    fn jitter_below_threshold_does_not_reset_the_quiet_period() {
        let mut tracker = SteeringCalibrationTracker::new(0, 1023).unwrap();
        tracker.observe(0, Micros::ZERO);
        tracker.observe(510, ms(100));
        assert_eq!(tracker.last_motion_at(), ms(100));
        tracker.observe(513, ms(200)); // 3 < jitter 4
        assert_eq!(tracker.last_motion_at(), ms(100));
        tracker.observe(509, ms(300)); // 4 >= jitter 4
        assert_eq!(tracker.last_motion_at(), ms(300));
    }

    #[test]
    fn stability_remaining_counts_down_and_clamps_at_zero() {
        let mut tracker = SteeringCalibrationTracker::new(0, 1023).unwrap();
        assert_eq!(tracker.stability_remaining(Micros::ZERO, ms(350)), None);
        tracker.observe(0, Micros::ZERO);
        tracker.observe(512, ms(100));
        assert_eq!(tracker.stability_remaining(ms(100), ms(350)), Some(ms(350)));
        assert_eq!(tracker.stability_remaining(ms(300), ms(350)), Some(ms(150)));
        assert_eq!(tracker.stability_remaining(ms(900), ms(350)), Some(ms(0)));
        tracker.observe(100, ms(950));
        assert_eq!(tracker.stability_remaining(ms(960), ms(350)), None);
    }

    #[test]
    fn snapshot_before_any_sample_reports_zero_minimum() {
        let tracker = SteeringCalibrationTracker::new(10, 20).unwrap();
        assert_eq!(tracker.minimum(), u32::MAX);
        assert_eq!(
            tracker.snapshot(),
            SteeringCalibrationObservation::default()
        );
    }

    #[test]
    fn steering_bounds_validation() {
        assert_eq!(steering_bounds(0, 1023), Ok((0, 1023)));
        assert_eq!(steering_bounds(100, 4195), Ok((100, 4195)));
        assert!(steering_bounds(-512, 511).is_err());
        assert!(steering_bounds(10, 10).is_err());
    }

    fn value_cap(page: u16, link: u16, first: u16, last: u16, max: i32) -> ValueCapability {
        ValueCapability {
            usage_page: page,
            link_collection: link,
            usage_first: first,
            usage_last: last,
            bit_size: 16,
            logical_minimum: 0,
            logical_maximum: max,
        }
    }

    #[test]
    fn steering_axis_is_found_in_its_own_link_collection() {
        let values = [
            value_cap(0x02, 0, 0x30, 0x30, 1),      // X on another page
            value_cap(0x01, 3, 0x31, 0x35, 255),    // Y..Rz, not X
            value_cap(0x01, 2, 0x30, 0x30, 16_383), // the wheel's X in collection 2
            value_cap(0x01, 0, 0x30, 0x30, 1_023),  // a later X is ignored
        ];
        let axis = find_steering_axis(&values).unwrap();
        assert_eq!(axis.link_collection, 2);
        assert_eq!(axis.logical_maximum, 16_383);
        assert_eq!(
            steering_bounds(axis.logical_minimum, axis.logical_maximum),
            Ok((0, 16_383))
        );
    }

    #[test]
    fn steering_axis_inside_a_usage_range_and_absent() {
        let values = [value_cap(0x01, 1, 0x30, 0x32, 1_023)];
        assert_eq!(
            find_steering_axis(&values).map(|a| a.link_collection),
            Some(1)
        );
        let inverted = [value_cap(0x01, 0, 0x32, 0x2F, 1_023)];
        assert!(find_steering_axis(&inverted).is_some());
        assert_eq!(
            find_steering_axis(&[value_cap(0x01, 0, 0x31, 0x39, 1)]),
            None
        );
        assert_eq!(find_steering_axis(&[]), None);
    }

    /// Scripted samples on a manual clock: each entry is (delay, value).
    struct ScriptedSource {
        clock: ManualClock,
        samples: VecDeque<(Micros, Result<u32, HidError>)>,
        waits: Vec<Duration>,
    }

    impl SteeringSampleSource for ScriptedSource {
        fn next_sample(&mut self, wait: Duration) -> Result<Option<u32>, HidError> {
            self.waits.push(wait);
            let wait = Micros::from_duration(wait);
            match self.samples.front() {
                Some((delay, _)) if *delay <= wait => {
                    let (delay, value) = self.samples.pop_front().unwrap();
                    self.clock.advance(delay);
                    value.map(Some)
                }
                Some((delay, _)) => {
                    let remaining = Micros(delay.0 - wait.0);
                    self.samples.front_mut().unwrap().0 = remaining;
                    self.clock.advance(wait);
                    Ok(None)
                }
                None => {
                    self.clock.advance(wait);
                    Ok(None)
                }
            }
        }
    }

    fn source(clock: &ManualClock, samples: &[(i64, u32)]) -> ScriptedSource {
        ScriptedSource {
            clock: clock.clone(),
            samples: samples.iter().map(|(d, v)| (ms(*d), Ok(*v))).collect(),
            waits: Vec::new(),
        }
    }

    #[test]
    fn wait_completes_after_quiet_period_without_further_reports() {
        let clock = ManualClock::new(Micros::from_secs(10));
        let mut source = source(&clock, &[(10, 0), (100, 900), (100, 512)]);
        let mut tracker = SteeringCalibrationTracker::new(0, 1023).unwrap();
        let result = wait_for_calibration(
            &mut source,
            &mut tracker,
            &clock,
            Duration::from_secs(5),
            &CancelToken::new(),
        );
        assert_eq!(
            result,
            Ok(SteeringCalibrationObservation {
                sample_count: 3,
                minimum: 0,
                maximum: 900,
                last: 512
            })
        );
        // Last motion at +210 ms; complete at +560 ms.
        assert_eq!(clock.now(), Micros::from_secs(10).saturating_add(ms(560)));
        assert!(
            source
                .waits
                .iter()
                .all(|w| *w <= CANCEL_POLL_INTERVAL.to_duration())
        );
    }

    #[test]
    fn wait_times_out_when_the_axis_never_settles() {
        let clock = ManualClock::new(Micros::ZERO);
        let mut source = source(&clock, &[(10, 512), (10, 513)]);
        let mut tracker = SteeringCalibrationTracker::new(0, 1023).unwrap();
        let result = wait_for_calibration(
            &mut source,
            &mut tracker,
            &clock,
            Duration::from_millis(1_000),
            &CancelToken::new(),
        );
        assert_eq!(result, Err(HidError::Timeout));
        assert_eq!(clock.now(), ms(1_000));
        assert_eq!(tracker.sample_count(), 2);
    }

    #[test]
    fn wait_honours_cancellation_and_source_errors() {
        let clock = ManualClock::new(Micros::ZERO);
        let cancel = CancelToken::new();
        cancel.cancel();
        let mut tracker = SteeringCalibrationTracker::new(0, 1023).unwrap();
        assert_eq!(
            wait_for_calibration(
                &mut source(&clock, &[]),
                &mut tracker,
                &clock,
                Duration::from_secs(1),
                &cancel
            ),
            Err(HidError::Cancelled)
        );

        let mut failing = ScriptedSource {
            clock: clock.clone(),
            samples: [(ms(5), Err(HidError::NotConnected))].into_iter().collect(),
            waits: Vec::new(),
        };
        assert_eq!(
            wait_for_calibration(
                &mut failing,
                &mut tracker,
                &clock,
                Duration::from_secs(1),
                &CancelToken::new()
            ),
            Err(HidError::NotConnected)
        );
    }

    #[test]
    fn motion_during_quiet_period_restarts_it() {
        let clock = ManualClock::new(Micros::ZERO);
        // Settles at 200 ms, moves within the centre at 400 ms (jitter >= 4),
        // so completion is at 750 ms instead of 550 ms.
        let mut source = source(&clock, &[(0, 0), (100, 900), (100, 512), (200, 530)]);
        let mut tracker = SteeringCalibrationTracker::new(0, 1023).unwrap();
        let result = wait_for_calibration(
            &mut source,
            &mut tracker,
            &clock,
            Duration::from_secs(5),
            &CancelToken::new(),
        );
        assert!(result.is_ok());
        assert_eq!(clock.now(), ms(750));
    }
}
