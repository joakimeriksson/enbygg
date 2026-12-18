//! Drive a plugin in tests: feed events, inspect what it asked for, keep a model of its
//! entities. No network, no clock, no async runtime.

use std::collections::BTreeMap;

use crate::entity::{EntityDesc, EntityState};
use crate::{Action, Event, Json, Plugin, dispatch};

/// A plugin plus a model of what the host would hold for it.
pub struct Harness<P: Plugin> {
    pub plugin: P,
    /// Milliseconds since the epoch; advance it with [`Harness::advance`].
    pub now_ms: i64,
    pub entities: BTreeMap<String, EntityDesc>,
    /// Latest state per entity; `None` while unavailable.
    pub states: BTreeMap<String, Option<EntityState>>,
    /// Pending timers: id → due time.
    pub timers: BTreeMap<u32, i64>,
    pub stored: Option<Json>,
    /// Everything the plugin asked for, in order, since the last [`Harness::take`].
    pub actions: Vec<Action>,
}

impl<P: Plugin> Default for Harness<P> {
    fn default() -> Self {
        Self::new()
    }
}

impl<P: Plugin> Harness<P> {
    pub fn new() -> Self {
        Self {
            plugin: P::default(),
            now_ms: 1_700_000_000_000,
            entities: BTreeMap::new(),
            states: BTreeMap::new(),
            timers: BTreeMap::new(),
            stored: None,
            actions: Vec::new(),
        }
    }

    /// Send [`Event::Start`] with this config and whatever was stored before.
    pub fn start(&mut self, config: Json) -> &[Action] {
        let stored = self.stored.clone();
        self.send(Event::Start { config, stored })
    }

    /// Deliver one event; returns the actions it produced.
    pub fn send(&mut self, event: Event) -> &[Action] {
        let actions = dispatch(&mut self.plugin, self.now_ms, event);
        let from = self.actions.len();
        for a in &actions {
            self.apply(a);
        }
        self.actions.extend(actions);
        &self.actions[from..]
    }

    fn apply(&mut self, a: &Action) {
        match a {
            Action::AddEntity { entity } => {
                self.entities.insert(entity.key.clone(), entity.clone());
                self.states.entry(entity.key.clone()).or_insert(None);
            }
            Action::Update { entity, state } => {
                self.states.insert(entity.clone(), Some(state.clone()));
            }
            Action::Unavailable { entity: Some(e) } => {
                self.states.insert(e.clone(), None);
            }
            Action::RemoveEntity { entity } => {
                self.entities.remove(entity);
                self.states.remove(entity);
            }
            Action::Unavailable { entity: None } => {
                for s in self.states.values_mut() {
                    *s = None;
                }
            }
            Action::Timer { id, after_ms } => {
                let due = self
                    .now_ms
                    .saturating_add(i64::try_from(*after_ms).unwrap_or(i64::MAX));
                self.timers.insert(*id, due);
            }
            Action::CancelTimer { id } => {
                self.timers.remove(id);
            }
            Action::Store { data } => self.stored = Some(data.clone()),
            _ => {}
        }
    }

    /// Move the clock forward, firing due timers in order.
    pub fn advance(&mut self, ms: i64) {
        let until = self.now_ms + ms;
        loop {
            let next = self
                .timers
                .iter()
                .filter(|(_, due)| **due <= until)
                .min_by_key(|(id, due)| (**due, **id))
                .map(|(id, due)| (*id, *due));
            let Some((id, due)) = next else { break };
            self.timers.remove(&id);
            self.now_ms = self.now_ms.max(due);
            self.send(Event::Timer { id });
        }
        self.now_ms = until;
    }

    /// Take the recorded actions.
    pub fn take(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.actions)
    }

    pub fn state(&self, key: &str) -> Option<&EntityState> {
        self.states.get(key).and_then(Option::as_ref)
    }

    /// A sensor's current number.
    pub fn number(&self, key: &str) -> Option<f64> {
        match self.state(key) {
            Some(EntityState::Number { value }) => *value,
            _ => None,
        }
    }

    /// Log and notify messages so far.
    pub fn messages(&self) -> Vec<String> {
        self.actions
            .iter()
            .filter_map(|a| match a {
                Action::Log { message, .. }
                | Action::Notify { message }
                | Action::Fail { message } => Some(message.clone()),
                _ => None,
            })
            .collect()
    }
}
