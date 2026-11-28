// SPDX-License-Identifier: GPL-3.0-or-later

//! A deterministic driver for the state machine: request effects run
//! immediately against a [`FakeBroker`] (one connection for the main worker,
//! one for the safety worker), timers run on a manual millisecond counter,
//! and every other effect is recorded for the test to inspect or answer.
//! No threads, no Slint, no wall clock.

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use time::{OffsetDateTime, UtcOffset};

use crate::fake::{FakeBroker, FakeClient};
use crate::prefs::Preferences;
use crate::reduce::{Effect, PickKind, Startup, TimerId, UiEvent, reduce};
use crate::state::AppState;
use crate::worker::{execute, execute_safety};

/// Wall clock at harness time zero.
pub const START: OffsetDateTime = time::macros::datetime!(2026-11-28 14:00:00 UTC);

pub struct Harness {
    pub state: AppState,
    pub fake: FakeBroker,
    main: FakeClient,
    safety: FakeClient,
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

impl Harness {
    pub fn new(fake: FakeBroker) -> Self {
        Self {
            state: AppState::default(),
            main: fake.connect(),
            safety: fake.connect(),
            fake,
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

    /// A harness with the demo broker, started.
    pub fn demo() -> Self {
        let mut h = Self::new(FakeBroker::demo());
        h.start();
        h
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
            note: None,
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
            Effect::Request { id, request } => {
                if self.hold_requests {
                    self.held.push_back(Effect::Request { id, request });
                } else {
                    let result = execute(&mut self.main, &request);
                    queue.push_back(UiEvent::Completed { id, result });
                }
            }
            Effect::Safety { id, request } => {
                if self.hold_safety {
                    self.held_safety.push_back(Effect::Safety { id, request });
                } else {
                    let result = execute_safety(&mut self.safety, &request);
                    queue.push_back(UiEvent::Completed { id, result });
                }
            }
            Effect::StartTimer {
                timer,
                interval,
                repeat,
            } => {
                let ms = interval.as_millis() as u64;
                self.timers
                    .insert(timer, (self.elapsed_ms + ms, repeat.then_some(ms)));
            }
            Effect::StopTimer(timer) => {
                self.timers.remove(&timer);
            }
            other => self.host.push(other),
        }
    }

    /// Executes queued requests (see [`Self::hold_requests`]), oldest first.
    pub fn release_held(&mut self) -> Vec<Effect> {
        let mut produced = Vec::new();
        while let Some(Effect::Request { id, request }) = self.held.pop_front() {
            let result = execute(&mut self.main, &request);
            produced.extend(self.send(UiEvent::Completed { id, result }));
        }
        produced
    }

    /// Executes queued safety requests (see [`Self::hold_safety`]) in order.
    pub fn release_safety(&mut self) -> Vec<Effect> {
        let mut produced = Vec::new();
        while let Some(Effect::Safety { id, request }) = self.held_safety.pop_front() {
            let result = execute_safety(&mut self.safety, &request);
            produced.extend(self.send(UiEvent::Completed { id, result }));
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
