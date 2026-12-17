//! The state machine: `Arc<State>` per entity; a write swaps the pointer and fires `state_changed`.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use parking_lot::RwLock;
use serde_json::{Map, Value, json};

use crate::bus::{EVENT_STATE_CHANGED, Event, EventBus, EventData, Origin};
use crate::context::Context;
use crate::entity_id::EntityId;
use crate::time::Timestamp;

pub type Attributes = Map<String, Value>;

/// HA's `MAX_LENGTH_STATE_STATE`.
pub const MAX_STATE_LENGTH: usize = 255;

pub const STATE_ON: &str = "on";
pub const STATE_OFF: &str = "off";
pub const STATE_UNKNOWN: &str = "unknown";
pub const STATE_UNAVAILABLE: &str = "unavailable";

#[derive(Debug, Clone, PartialEq)]
pub struct State {
    pub entity_id: EntityId,
    pub state: String,
    pub attributes: Arc<Attributes>,
    pub last_changed: Timestamp,
    pub last_updated: Timestamp,
    pub last_reported: Timestamp,
    pub context: Context,
}

impl State {
    pub fn domain(&self) -> &str {
        self.entity_id.domain()
    }

    pub fn is_on(&self) -> bool {
        self.state == STATE_ON
    }

    /// `State.as_dict()`.
    pub fn to_json(&self) -> Value {
        json!({
            "entity_id": self.entity_id,
            "state": self.state,
            "attributes": &*self.attributes,
            "last_changed": self.last_changed.to_iso(),
            "last_reported": self.last_reported.to_iso(),
            "last_updated": self.last_updated.to_iso(),
            "context": self.context.to_json(),
        })
    }

    /// `State.as_compressed_state` for `subscribe_entities`.
    pub fn to_compressed(&self) -> Value {
        let mut m = Map::new();
        m.insert("s".into(), self.state.clone().into());
        m.insert("a".into(), Value::Object((*self.attributes).clone()));
        m.insert("c".into(), self.context.to_compressed());
        m.insert("lc".into(), self.last_changed.as_secs_f64().into());
        if self.last_updated != self.last_changed {
            m.insert("lu".into(), self.last_updated.as_secs_f64().into());
        }
        Value::Object(m)
    }

    /// HA's `_state_diff` for `subscribe_entities`: `{"+": {...}, "-": {"a": [...]}}`.
    pub fn diff_compressed(old: &State, new: &State) -> Value {
        let mut add = Map::new();
        if old.state != new.state {
            add.insert("s".into(), new.state.clone().into());
        }
        if old.last_changed != new.last_changed {
            add.insert("lc".into(), new.last_changed.as_secs_f64().into());
        } else if old.last_updated != new.last_updated {
            add.insert("lu".into(), new.last_updated.as_secs_f64().into());
        }
        if old.context.id != new.context.id {
            add.insert("c".into(), new.context.to_compressed());
        }
        let mut changed_attrs = Map::new();
        for (k, v) in new.attributes.iter() {
            if old.attributes.get(k) != Some(v) {
                changed_attrs.insert(k.clone(), v.clone());
            }
        }
        if !changed_attrs.is_empty() {
            add.insert("a".into(), Value::Object(changed_attrs));
        }
        let removed: Vec<Value> = old
            .attributes
            .keys()
            .filter(|k| !new.attributes.contains_key(*k))
            .map(|k| Value::String(k.clone()))
            .collect();
        let mut diff = Map::new();
        if !add.is_empty() {
            diff.insert("+".into(), Value::Object(add));
        }
        if !removed.is_empty() {
            diff.insert("-".into(), json!({ "a": removed }));
        }
        Value::Object(diff)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StateError {
    TooLong(EntityId),
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StateError::TooLong(id) => write!(
                f,
                "Invalid state with length over {MAX_STATE_LENGTH} characters for {id}"
            ),
        }
    }
}

impl std::error::Error for StateError {}

pub struct StateMachine {
    states: RwLock<HashMap<EntityId, Arc<State>>>,
    bus: EventBus,
}

impl StateMachine {
    pub fn new(bus: EventBus) -> Self {
        Self {
            states: RwLock::new(HashMap::new()),
            bus,
        }
    }

    pub fn get(&self, entity_id: &str) -> Option<Arc<State>> {
        self.states.read().get(entity_id).cloned()
    }

    pub fn all(&self) -> Vec<Arc<State>> {
        self.states.read().values().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.states.read().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn entity_ids(&self, domain: Option<&str>) -> Vec<EntityId> {
        self.states
            .read()
            .keys()
            .filter(|id| domain.is_none_or(|d| id.domain() == d))
            .cloned()
            .collect()
    }

    /// Write a state, following HA's `StateMachine.async_set`:
    /// - same state and attributes (and not `force_update`): only `last_reported` moves, no event;
    /// - same state, other attributes: `last_changed` is kept;
    /// - otherwise everything moves and `state_changed` fires.
    ///
    /// Returns the new state, or `None` when nothing changed. The event is fired under the write
    /// lock, so subscribers see changes in the order they were applied.
    pub fn set(
        &self,
        entity_id: EntityId,
        state: &str,
        attributes: Attributes,
        force_update: bool,
        context: Context,
    ) -> Result<Option<Arc<State>>, StateError> {
        if state.chars().count() > MAX_STATE_LENGTH {
            return Err(StateError::TooLong(entity_id));
        }
        let now = Timestamp::now();
        let mut states = self.states.write();
        let old = states.get(&entity_id).cloned();
        if let Some(o) = &old {
            if !force_update && o.state == state && *o.attributes == attributes {
                let reported = State {
                    last_reported: now,
                    ..(**o).clone()
                };
                states.insert(entity_id, Arc::new(reported));
                return Ok(None);
            }
        }
        let last_changed = match &old {
            Some(o) if o.state == state => o.last_changed,
            _ => now,
        };
        let new = Arc::new(State {
            entity_id: entity_id.clone(),
            state: state.to_string(),
            attributes: Arc::new(attributes),
            last_changed,
            last_updated: now,
            last_reported: now,
            context: context.clone(),
        });
        states.insert(entity_id.clone(), new.clone());
        self.bus.fire(Event {
            event_type: Arc::from(EVENT_STATE_CHANGED),
            data: EventData::StateChanged {
                entity_id,
                old_state: old,
                new_state: Some(new.clone()),
            },
            origin: Origin::Local,
            time_fired: now,
            context,
        });
        Ok(Some(new))
    }

    pub fn remove(&self, entity_id: &str, context: Context) -> bool {
        let mut states = self.states.write();
        let Some(old) = states.remove(entity_id) else {
            return false;
        };
        self.bus.fire(Event {
            event_type: Arc::from(EVENT_STATE_CHANGED),
            data: EventData::StateChanged {
                entity_id: old.entity_id.clone(),
                old_state: Some(old),
                new_state: None,
            },
            origin: Origin::Local,
            time_fired: Timestamp::now(),
            context,
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(s: &str) -> EntityId {
        EntityId::parse(s).unwrap()
    }

    fn attrs(v: Value) -> Attributes {
        v.as_object().cloned().unwrap_or_default()
    }

    #[tokio::test]
    async fn follows_ha_set_semantics() {
        let bus = EventBus::default();
        let mut rx = bus.subscribe();
        let sm = StateMachine::new(bus);
        let ctx = Context::default();

        let first = sm
            .set(
                id("light.a"),
                "on",
                attrs(json!({"b": 1})),
                false,
                ctx.clone(),
            )
            .unwrap()
            .unwrap();
        assert!(rx.recv().await.is_ok());

        // Unchanged: no event, only last_reported moves.
        assert!(
            sm.set(
                id("light.a"),
                "on",
                attrs(json!({"b": 1})),
                false,
                ctx.clone()
            )
            .unwrap()
            .is_none()
        );
        assert!(rx.try_recv().is_err());
        let s = sm.get("light.a").unwrap();
        assert_eq!(s.last_changed, first.last_changed);
        assert!(s.last_reported >= first.last_reported);

        // Attribute change keeps last_changed.
        let s = sm
            .set(
                id("light.a"),
                "on",
                attrs(json!({"b": 2})),
                false,
                ctx.clone(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(s.last_changed, first.last_changed);
        assert!(rx.recv().await.is_ok());

        // force_update always fires.
        assert!(
            sm.set(
                id("light.a"),
                "on",
                attrs(json!({"b": 2})),
                true,
                ctx.clone()
            )
            .unwrap()
            .is_some()
        );

        assert!(sm.remove("light.a", ctx.clone()));
        assert!(sm.get("light.a").is_none());
        assert!(!sm.remove("light.a", ctx));
    }

    #[test]
    fn rejects_long_states() {
        let sm = StateMachine::new(EventBus::default());
        let long = "x".repeat(256);
        assert!(
            sm.set(
                id("sensor.a"),
                &long,
                Attributes::new(),
                false,
                Context::default()
            )
            .is_err()
        );
    }

    #[test]
    fn compressed_diff() {
        let ctx = Context::default();
        let t0 = Timestamp::from_micros(1_000_000);
        let t1 = Timestamp::from_micros(2_000_000);
        let old = State {
            entity_id: id("light.a"),
            state: "off".into(),
            attributes: Arc::new(attrs(json!({"keep": 1, "gone": 2, "color_mode": null}))),
            last_changed: t0,
            last_updated: t0,
            last_reported: t0,
            context: ctx.clone(),
        };
        let new = State {
            state: "on".into(),
            attributes: Arc::new(attrs(json!({"keep": 1, "color_mode": "onoff"}))),
            last_changed: t1,
            last_updated: t1,
            last_reported: t1,
            ..old.clone()
        };
        assert_eq!(
            State::diff_compressed(&old, &new),
            json!({"+": {"s": "on", "lc": 2.0, "a": {"color_mode": "onoff"}}, "-": {"a": ["gone"]}})
        );
        assert_eq!(
            new.to_compressed(),
            json!({"s": "on", "a": {"keep": 1, "color_mode": "onoff"}, "c": ctx.id, "lc": 2.0})
        );
    }
}
