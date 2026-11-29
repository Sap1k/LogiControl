// SPDX-License-Identifier: GPL-3.0-or-later

//! Pins how an entrance animation must be written for it to actually play.
//!
//! A component that sets a flag in `init` and binds an animated property to
//! that flag does NOT animate: the binding is first evaluated after `init`, so
//! it never sees the old value. The entrance components in `ui/` therefore
//! assign the animated property itself in `init`.

use std::time::Duration;

// No `#[edition]`: build.rs compiles ui/ without one, and this pins the
// behaviour of that same language edition.
#[allow(deprecated)]
mod components {
    slint::slint! {
        export component FlagInInit inherits Window {
            property <bool> entered;
            out property <float> progress: root.entered ? 1 : 0;
            animate progress { duration: 200ms; }
            init => { root.entered = true; }
        }

        export component AssignInInit inherits Window {
            out property <float> progress: 0;
            animate progress { duration: 200ms; }
            init => { root.progress = 1; }
        }
    }
}
use components::{AssignInInit, FlagInInit};

fn step(milliseconds: u64) {
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(milliseconds));
}

#[test]
fn a_flag_set_in_init_does_not_animate_but_assigning_the_property_does() {
    i_slint_backend_testing::init_no_event_loop();

    let flag = FlagInInit::new().unwrap();
    step(1);
    let flag_start = flag.get_progress();

    let assign = AssignInInit::new().unwrap();
    step(1);
    let assign_start = assign.get_progress();
    step(100);
    let assign_middle = assign.get_progress();
    step(200);
    let assign_end = assign.get_progress();

    // The broken pattern jumps straight to the end value.
    assert_eq!(flag_start, 1.0, "flag-in-init unexpectedly animates");
    // The working pattern starts near zero, passes through the middle, and finishes.
    assert!(assign_start < 0.2, "start {assign_start}");
    assert!(
        assign_middle > 0.2 && assign_middle < 0.9,
        "middle {assign_middle}"
    );
    assert_eq!(assign_end, 1.0);
}
