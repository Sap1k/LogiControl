// SPDX-License-Identifier: GPL-3.0-or-later

//! A deterministic driver for the state machine (feature `testing`): request
//! effects run immediately on the calling thread against two `ControlApi`
//! clients (one for the main worker, one for the safety worker), timers run
//! on a manual millisecond counter, and every other effect is recorded for
//! the test to inspect or answer. No threads, no Slint, no wall clock.
//!
//! The clients are usually connections to a [`FakeBroker`]
//! ([`Harness::new`]); [`Harness::with_clients`] drives any other
//! `ControlApi`, such as pipe clients to a real broker.

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use logicontrol_client::ControlApi;
use time::{OffsetDateTime, UtcOffset};

use crate::fake::{FakeBroker, FakeClient};
use crate::prefs::Preferences;
use crate::reduce::{Effect, PickKind, Startup, TimerId, UiEvent, reduce};
use crate::state::AppState;
use crate::worker::run_inline;

/// Wall clock at harness time zero.
pub const START: OffsetDateTime = time::macros::datetime!(2026-11-28 14:00:00 UTC);

/// Drives [`reduce`] with requests executed inline on `A`.
pub struct Harness<A: ControlApi = FakeClient> {
    pub state: AppState,
    main: A,
    safety: A,
    /// Milliseconds since start.
    pub elapsed_ms: u64,
    /// Running timers: due time and repeat interval.
    pub timers: BTreeMap<TimerId, (u64, Option<u64>)>,
    /// Every effect produced, in order.
    pub log: Vec<Effect>,
    /// Effects for the host (dialogs, clipboard, broker launch, ...).
    pub host: Vec<Effect>,
    /// While set, main-worker requests are queued instead of executed.
    pub hold_requests: bool,
    /// While set, safety requests are queued instead of executed.
    pub hold_safety: bool,
    held: VecDeque<Effect>,
    held_safety: VecDeque<Effect>,
}

impl Harness<FakeClient> {
    /// A harness on two connections to `fake`, not started.
    pub fn new(fake: FakeBroker) -> Self {
        Self::with_clients(fake.connect(), fake.connect())
    }

    /// A harness with the demo broker, started.
    pub fn demo() -> Self {
        let mut h = Self::new(FakeBroker::demo());
        h.start();
        h
    }

    /// The simulated broker the clients talk to.
    pub fn fake(&self) -> &FakeBroker {
        self.main.broker()
    }
}

impl<A: ControlApi> Harness<A> {
    /// A harness that sends main-worker requests on `main` and safety
    /// requests on `safety`; not started.
    pub fn with_clients(main: A, safety: A) -> Self {
        Self {
            state: AppState::default(),
            main,
            safety,
            elapsed_ms: 0,
            timers: BTreeMap::new(),
            log: Vec::new(),
            host: Vec::new(),
            hold_requests: false,
            hold_safety: false,
            held: VecDeque::new(),
            held_safety: VecDeque::new(),
        }
    }

    pub fn now(&self) -> OffsetDateTime {
        START + Duration::from_millis(self.elapsed_ms)
    }

    pub fn start(&mut self) {
        let now = self.now();
        self.send(UiEvent::Started(Startup {
            now,
            utc_offset: UtcOffset::UTC,
            user_name: "Tester".into(),
            preferences: Preferences::default(),
            window_visible: true,
            launch_at_sign_in: false,
            auto_launch: false,
        }));
    }

    /// Feeds an event and everything it causes; returns all effects produced.
    pub fn send(&mut self, event: UiEvent) -> Vec<Effect> {
        let mut produced = Vec::new();
        let mut queue = VecDeque::from([event]);
        while let Some(event) = queue.pop_front() {
            for effect in reduce(&mut self.state, event) {
                produced.push(effect.clone());
                self.log.push(effect.clone());
                self.run(effect, &mut queue);
            }
        }
        produced
    }

    fn run(&mut self, effect: Effect, queue: &mut VecDeque<UiEvent>) {
        match effect {
            Effect::Request { .. } if self.hold_requests => self.held.push_back(effect),
            Effect::Safety { .. } if self.hold_safety => self.held_safety.push_back(effect),
            Effect::StartTimer(timer) => {
                let ms = timer.interval().as_millis() as u64;
                self.timers
                    .insert(timer, (self.elapsed_ms + ms, timer.repeats().then_some(ms)));
            }
            Effect::StopTimer(timer) => {
                self.timers.remove(&timer);
            }
            effect => match run_inline(&mut self.main, &mut self.safety, &effect) {
                Some(completed) => queue.push_back(completed),
                None => self.host.push(effect),
            },
        }
    }

    /// Executes queued requests (see [`Self::hold_requests`]), oldest first,
    /// including any queued while releasing.
    pub fn release_held(&mut self) -> Vec<Effect> {
        let mut produced = Vec::new();
        while let Some(effect) = self.held.pop_front() {
            if let Some(completed) = run_inline(&mut self.main, &mut self.safety, &effect) {
                produced.extend(self.send(completed));
            }
        }
        produced
    }

    /// Executes queued safety requests (see [`Self::hold_safety`]) in order,
    /// including any queued while releasing.
    pub fn release_safety(&mut self) -> Vec<Effect> {
        let mut produced = Vec::new();
        while let Some(effect) = self.held_safety.pop_front() {
            if let Some(completed) = run_inline(&mut self.main, &mut self.safety, &effect) {
                produced.extend(self.send(completed));
            }
        }
        produced
    }

    /// Safety requests waiting in the held queue.
    pub fn held_safety(&self) -> Vec<Effect> {
        self.held_safety.iter().cloned().collect()
    }

    /// Requests waiting in the held queue.
    pub fn held(&self) -> Vec<Effect> {
        self.held.iter().cloned().collect()
    }

    /// Advances the manual clock, firing due timers in order.
    pub fn advance(&mut self, ms: u64) -> Vec<Effect> {
        let target = self.elapsed_ms + ms;
        let mut produced = Vec::new();
        loop {
            let next = self
                .timers
                .iter()
                .filter(|(_, (due, _))| *due <= target)
                .min_by_key(|(id, (due, _))| (*due, **id))
                .map(|(id, (due, repeat))| (*id, *due, *repeat));
            let Some((id, due, repeat)) = next else { break };
            self.elapsed_ms = due;
            match repeat {
                Some(interval) => {
                    self.timers
                        .insert(id, (due + interval.max(1), Some(interval)));
                }
                None => {
                    self.timers.remove(&id);
                }
            }
            let now = self.now();
            produced.extend(self.send(UiEvent::Timer { id, now }));
        }
        self.elapsed_ms = target;
        produced
    }

    /// Token of the last file-pick request of `kind`.
    pub fn last_pick(&self, kind: PickKind) -> Option<u64> {
        self.host.iter().rev().find_map(|e| match e {
            Effect::PickFile { token, kind: k } if *k == kind => Some(*token),
            _ => None,
        })
    }

    /// The last file-save request: token, suggested name and bytes.
    pub fn last_save(&self) -> Option<(u64, String, Vec<u8>)> {
        self.host.iter().rev().find_map(|e| match e {
            Effect::SaveFile {
                token,
                suggested_name,
                bytes,
                ..
            } => Some((*token, suggested_name.clone(), bytes.clone())),
            _ => None,
        })
    }

    /// The token of the open confirmation dialog.
    pub fn confirm_token(&self) -> Option<String> {
        self.state.confirm.as_ref().map(|c| c.token.clone())
    }
}
