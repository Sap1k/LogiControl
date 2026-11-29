// SPDX-License-Identifier: GPL-3.0-or-later

//! Input Test observations: per-axis observed range, centre stability and the
//! "possibly stuck" / "possibly noisy" heuristics, plus HID usage naming.
//!
//! The heuristics follow the legacy view model (`AxisObservation`), with the
//! thresholds unchanged: at least 8 samples; stuck when the observed span is at
//! most 1 % of the logical span; noisy when at least half the samples reverse
//! direction and the span is at least 2 % of the logical span.

use std::collections::BTreeMap;

use logicontrol_protocol::control::InputControlValue;

use crate::strings;

/// Usage page / usage of the steering axis (Generic Desktop X).
pub const STEERING: (u16, u16) = (0x01, 0x30);
/// Generic Desktop Hat switch.
pub const HAT_SWITCH: (u16, u16) = (0x01, 0x39);
/// Buttons shown at minimum and at most.
pub const MIN_BUTTONS: u16 = 16;
pub const MAX_BUTTONS: u16 = 128;

/// Stable key of an axis, `"PPPP:UUUU"` in upper-case hex.
pub fn axis_key(usage_page: u16, usage: u16) -> String {
    format!("{usage_page:04X}:{usage:04X}")
}

/// Whether an axis is shown as a 0..100 % bar: Generic Desktop and
/// Simulation Controls axes. A hat switch reports a direction code, not a
/// position, and other pages (vendor-defined status bits, which the broker
/// reports as 0/1 values) are not controls, so they are listed only in the
/// raw table.
pub fn is_bar_axis(usage_page: u16, usage: u16) -> bool {
    matches!(usage_page, 0x01 | 0x02) && (usage_page, usage) != HAT_SWITCH
}

/// The raw pressed-button usages of a report, for the raw values section
/// (diagnoses a button that reads as pressed on hardware), e.g. "1, 7".
pub fn pressed_list(pressed: &[u16]) -> String {
    if pressed.is_empty() {
        strings::NONE_PRESSED.to_owned()
    } else {
        pressed
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// User-facing axis name. Simulation-controls usages (page 0x02) map to their
/// pedal names; Generic Desktop X is the steering axis on every supported
/// wheel. Other usages use the generic HID name: the classic wheels do not say
/// which Generic Desktop axis is which pedal, and guessing would mislabel them.
pub fn axis_name(usage_page: u16, usage: u16) -> String {
    let known = match (usage_page, usage) {
        (0x01, 0x30) | (0x02, 0xC8) => Some(strings::AXIS_STEERING),
        (0x02, 0xC4) | (0x02, 0xBB) => Some(strings::AXIS_ACCELERATOR),
        (0x02, 0xC5) => Some(strings::AXIS_BRAKE),
        (0x02, 0xC6) => Some(strings::AXIS_CLUTCH),
        (0x01, 0x31) => Some("Y axis"),
        (0x01, 0x32) => Some("Z axis"),
        (0x01, 0x33) => Some("X rotation"),
        (0x01, 0x34) => Some("Y rotation"),
        (0x01, 0x35) => Some("Z rotation"),
        (0x01, 0x36) => Some("Slider"),
        (0x01, 0x37) => Some("Dial"),
        (0x01, 0x38) => Some("Wheel"),
        (0x01, 0x39) => Some(strings::AXIS_HAT),
        _ => None,
    };
    known.map_or_else(|| strings::usage_generic(usage_page, usage), str::to_owned)
}

/// Raw-table description of a usage, e.g. "Generic Desktop / X (0x01:0x30)".
pub fn usage_text(usage_page: u16, usage: u16) -> String {
    let page = match usage_page {
        0x01 => "Generic Desktop",
        0x02 => "Simulation Controls",
        0x09 => "Button",
        _ => "Vendor",
    };
    let short = match (usage_page, usage) {
        (0x01, 0x30) => "X".to_owned(),
        (0x01, 0x31) => "Y".to_owned(),
        (0x01, 0x32) => "Z".to_owned(),
        (0x01, 0x33) => "Rx".to_owned(),
        (0x01, 0x34) => "Ry".to_owned(),
        (0x01, 0x35) => "Rz".to_owned(),
        (0x01, 0x36) => "Slider".to_owned(),
        (0x01, 0x37) => "Dial".to_owned(),
        (0x01, 0x38) => "Wheel".to_owned(),
        (0x01, 0x39) => "Hat switch".to_owned(),
        _ => axis_name(usage_page, usage),
    };
    format!("{page} / {short} (0x{usage_page:02X}:0x{usage:02X})")
}

/// Running observation of one axis.
#[derive(Clone, PartialEq, Debug)]
pub struct AxisObservation {
    pub minimum: i32,
    pub maximum: i32,
    pub samples: u32,
    previous: Option<i32>,
    previous_direction: i32,
    direction_changes: u32,
    center_minimum: i32,
    center_maximum: i32,
    center_logical_span: i64,
}

impl AxisObservation {
    pub fn new(initial: i32) -> Self {
        Self {
            minimum: initial,
            maximum: initial,
            samples: 0,
            previous: None,
            previous_direction: 0,
            direction_changes: 0,
            center_minimum: i32::MAX,
            center_maximum: i32::MIN,
            center_logical_span: 1,
        }
    }

    pub fn add(&mut self, value: &InputControlValue) {
        let raw = value.raw_value;
        self.minimum = self.minimum.min(raw);
        self.maximum = self.maximum.max(raw);
        self.samples = self.samples.saturating_add(1);
        if let Some(last) = self.previous {
            let direction = (i64::from(raw) - i64::from(last)).signum() as i32;
            if direction != 0
                && self.previous_direction != 0
                && direction != self.previous_direction
            {
                self.direction_changes += 1;
            }
            if direction != 0 {
                self.previous_direction = direction;
            }
        }
        self.previous = Some(raw);
        if (0.45..=0.55).contains(&value.normalized_value) {
            self.center_minimum = self.center_minimum.min(raw);
            self.center_maximum = self.center_maximum.max(raw);
            self.center_logical_span = logical_span(value).max(1);
        }
    }

    /// Spread of raw values seen near the centre as a fraction of the logical span.
    pub fn center_spread(&self) -> f64 {
        if self.center_maximum < self.center_minimum {
            0.0
        } else {
            (i64::from(self.center_maximum) - i64::from(self.center_minimum)) as f64
                / self.center_logical_span as f64
        }
    }

    fn span(&self) -> i64 {
        i64::from(self.maximum) - i64::from(self.minimum)
    }

    pub fn is_possibly_stuck(&self, value: &InputControlValue) -> bool {
        self.samples >= 8 && self.span() <= (logical_span(value) / 100).max(1)
    }

    pub fn is_possibly_noisy(&self, value: &InputControlValue) -> bool {
        self.samples >= 8
            && self.direction_changes >= self.samples / 2
            && self.span() >= (logical_span(value) / 50).max(2)
    }
}

fn logical_span(value: &InputControlValue) -> i64 {
    i64::from(value.logical_maximum) - i64::from(value.logical_minimum)
}

/// Observations for every axis seen since the monitor started or was reset.
pub type Observations = BTreeMap<String, AxisObservation>;

/// Adds one snapshot's axes to the observations.
pub fn observe(observations: &mut Observations, axes: &[InputControlValue]) {
    for axis in axes {
        observations
            .entry(axis_key(axis.usage_page, axis.usage))
            .or_insert_with(|| AxisObservation::new(axis.raw_value))
            .add(axis);
    }
}

/// The hint line for the current snapshot (legacy priority: snapshot error,
/// then stuck controls, then noisy controls, then the default hint).
pub fn hint(
    observations: &Observations,
    axes: &[InputControlValue],
    error: Option<&str>,
) -> String {
    if let Some(error) = error.filter(|e| !e.trim().is_empty()) {
        return strings::input_error(error);
    }
    let names = |pred: &dyn Fn(&AxisObservation, &InputControlValue) -> bool| -> Vec<String> {
        axes.iter()
            .filter(|a| {
                observations
                    .get(&axis_key(a.usage_page, a.usage))
                    .is_some_and(|o| pred(o, a))
            })
            .map(|a| axis_name(a.usage_page, a.usage))
            .collect()
    };
    let stuck = names(&|o, a| o.is_possibly_stuck(a));
    if !stuck.is_empty() {
        return strings::possibly_stuck(&stuck.join(", "));
    }
    let noisy = names(&|o, a| o.is_possibly_noisy(a));
    if !noisy.is_empty() {
        return strings::possibly_noisy(&noisy.join(", "));
    }
    strings::INPUT_HINT.to_owned()
}

/// Steering angle in degrees within the ACTIVE range (negative is left).
pub fn steering_degrees(normalized: f64, active_range_degrees: i32) -> f64 {
    (normalized.clamp(0.0, 1.0) - 0.5) * f64::from(active_range_degrees)
}

/// Number of button tiles to show: grows with the highest pressed button,
/// between [`MIN_BUTTONS`] and [`MAX_BUTTONS`], and never shrinks while the
/// monitor runs.
pub fn button_count(current: u16, pressed: &[u16]) -> u16 {
    let highest = pressed.iter().copied().max().unwrap_or(0);
    current.max(highest).clamp(MIN_BUTTONS, MAX_BUTTONS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(raw: i32, max: i32) -> InputControlValue {
        InputControlValue {
            usage_page: 1,
            usage: 0x30,
            name: "Steering".into(),
            raw_value: raw,
            logical_minimum: 0,
            logical_maximum: max,
            normalized_value: f64::from(raw) / f64::from(max),
        }
    }

    #[test]
    fn stuck_after_eight_identical_samples() {
        let mut o = AxisObservation::new(500);
        for _ in 0..7 {
            o.add(&value(500, 1000));
        }
        assert!(!o.is_possibly_stuck(&value(500, 1000)));
        o.add(&value(500, 1000));
        assert!(o.is_possibly_stuck(&value(500, 1000)));
        o.add(&value(900, 1000));
        assert!(!o.is_possibly_stuck(&value(900, 1000)));
    }

    #[test]
    fn noisy_when_direction_reverses_often() {
        let mut o = AxisObservation::new(500);
        for i in 0..10 {
            o.add(&value(if i % 2 == 0 { 480 } else { 520 }, 1000));
        }
        assert!(o.is_possibly_noisy(&value(500, 1000)));
        assert!((o.center_spread() - 0.04).abs() < 1e-9);
    }

    #[test]
    fn hint_priority() {
        let axes = vec![value(500, 1000)];
        let mut obs = Observations::new();
        for _ in 0..8 {
            observe(&mut obs, &axes);
        }
        assert!(hint(&obs, &axes, None).contains("Steering"));
        assert!(hint(&obs, &axes, Some("device gone")).contains("device gone"));
        assert_eq!(hint(&Observations::new(), &axes, None), strings::INPUT_HINT);
    }

    #[test]
    fn names_and_bars() {
        assert_eq!(axis_name(1, 0x30), "Steering");
        assert_eq!(axis_name(2, 0xC5), "Brake");
        assert_eq!(axis_name(1, 0x35), "Z rotation");
        assert_eq!(axis_name(0xFF00, 1), "Usage FF00:0001");
        assert!(!is_bar_axis(1, 0x39));
        assert!(is_bar_axis(1, 0x31));
        assert!(is_bar_axis(2, 0xC4));
        assert!(!is_bar_axis(0xFF00, 1), "vendor status bits are not bars");
        assert_eq!(pressed_list(&[]), strings::NONE_PRESSED);
        assert_eq!(pressed_list(&[1, 7, 21]), "1, 7, 21");
        assert_eq!(usage_text(1, 0x30), "Generic Desktop / X (0x01:0x30)");
    }

    #[test]
    fn steering_uses_given_range_and_buttons_grow() {
        assert_eq!(steering_degrees(1.0, 200), 100.0);
        assert_eq!(steering_degrees(0.0, 900), -450.0);
        assert_eq!(button_count(0, &[]), 16);
        assert_eq!(button_count(16, &[21]), 21);
        assert_eq!(button_count(21, &[1]), 21);
        assert_eq!(button_count(0, &[500]), 128);
    }
}
