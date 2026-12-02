// SPDX-License-Identifier: GPL-3.0-or-later

//! The Input Test page and the force test.

use super::*;

pub(super) fn force_block_text(block: ForceBlock) -> &'static str {
    match block {
        ForceBlock::NotConnected => strings::FORCE_DISABLED_BROKER,
        ForceBlock::NoWheel => strings::FORCE_DISABLED_NO_WHEEL,
        ForceBlock::NotReady => strings::FORCE_DISABLED_NOT_READY,
        ForceBlock::IdentityConflict => strings::FORCE_DISABLED_CONFLICT,
        ForceBlock::GameConnected => strings::FORCE_DISABLED_GAME,
        ForceBlock::EmergencyStop => strings::FORCE_DISABLED_ESTOP,
    }
}

pub(super) fn input_view(s: &AppState) -> InputView {
    let i = &s.input;
    let ready_wheel = s.selected_wheel().is_some_and(|w| w.is_ready)
        && s.overview.as_ref().is_some_and(|o| o.device_ready);
    let content_state = content_base(s).unwrap_or(if !ready_wheel {
        ContentState::NoWheel
    } else if matches!(i.monitor, MonitorPhase::Starting(_))
        || (i.monitor == MonitorPhase::Running && i.snapshot.is_none())
    {
        ContentState::Loading
    } else {
        ContentState::Ready
    });
    let range = s
        .overview
        .as_ref()
        .map_or(900, |o| o.active_settings.range_degrees);
    let axes = i
        .snapshot
        .as_ref()
        .map_or(&[][..], |snap| snap.axes.as_slice());
    let steering = axes
        .iter()
        .find(|a| (a.usage_page, a.usage) == input::STEERING);
    let degrees = steering.map_or(0.0, |a| input::steering_degrees(a.normalized_value, range));
    let hint = match &i.monitor {
        MonitorPhase::Failed(error) => strings::input_error(error),
        _ => match &i.snapshot {
            Some(snap) => input::hint(&i.observations, &snap.axes, snap.error.as_deref()),
            None => strings::INPUT_HINT.to_owned(),
        },
    };
    let observed = steering
        .and_then(|a| {
            i.observations
                .get(&input::axis_key(a.usage_page, a.usage))
                .map(|o| {
                    strings::observed_steering(
                        o.minimum,
                        o.maximum,
                        (a.normalized_value - 0.5).abs(),
                        o.center_spread(),
                    )
                })
        })
        .unwrap_or_else(|| strings::NO_SAMPLES.to_owned());
    let pressed = i
        .snapshot
        .as_ref()
        .map_or(&[][..], |snap| snap.pressed_buttons.as_slice());
    let target = s
        .force
        .held
        .map(|h| h.target)
        .or_else(|| s.selected_wheel().map(st::ForceTarget::of));
    let block = s.force_block();
    InputView {
        content_state,
        hint: ss(hint),
        steering_degrees: degrees as f32,
        steering_text: ss(strings::angle_1(degrees)),
        steering_range_text: ss(strings::of_range(range)),
        axes: axes
            .iter()
            .map(|a| AxisRow {
                key: ss(input::axis_key(a.usage_page, a.usage)),
                name: ss(input::axis_name(a.usage_page, a.usage)),
                normalized: a.normalized_value.clamp(0.0, 1.0) as f32,
                percent_text: ss(strings::percent_1(a.normalized_value.clamp(0.0, 1.0))),
                usage: ss(input::usage_text(a.usage_page, a.usage)),
                raw: ss(a.raw_value.to_string()),
                logical_min: ss(a.logical_minimum.to_string()),
                logical_max: ss(a.logical_maximum.to_string()),
                bar: input::is_bar_axis(a.usage_page, a.usage),
            })
            .collect(),
        buttons: (1..=i.button_count.max(if i.snapshot.is_some() {
            input::MIN_BUTTONS
        } else {
            0
        }))
            .map(|n| ButtonTile {
                number: i32::from(n),
                pressed: pressed.contains(&n),
            })
            .collect(),
        pressed_text: ss(input::pressed_list(pressed)),
        observed_range: ss(observed),
        raw_expanded: s.raw_expanded,
        force_target: ss(target.map_or_else(
            || strings::NO_WHEEL_SELECTED.to_owned(),
            |t| strings::force_target(t.model, t.vendor_id, t.product_id, t.revision),
        )),
        force_test_enabled: block.is_none(),
        force_test_disabled_reason: ss(block.map_or("", force_block_text)),
        force_release_epoch: s.force.release_epoch,
        force_status_text: ss(match s.force.held.map(|h| h.direction) {
            Some(st::HoldDirection::Left) => strings::FORCE_HOLDING_LEFT,
            Some(st::HoldDirection::Right) => strings::FORCE_HOLDING_RIGHT,
            None => "",
        }),
        force_error: ss(s.force.last_error.as_deref().unwrap_or("")),
    }
}
