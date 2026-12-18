//! Event bus. Events are `Arc`s; `state_changed` carries state pointers, not JSON.
//!
//! Two kinds of subscription (docs/design.md §4):
//! - [`EventBus::subscribe`]: lossy, bounded. For API clients; one that falls behind gets
//!   `Lagged` and should disconnect and resync.
//! - [`EventBus::subscribe_lossless`]: unbounded and ordered. For internal consumers that keep up
//!   (automations, the recorder).

use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use tokio::sync::{broadcast, mpsc};

use crate::context::Context;
use crate::entity_id::EntityId;
use crate::state::State;
use crate::time::Timestamp;

pub const EVENT_STATE_CHANGED: &str = "state_changed";
pub const EVENT_CALL_SERVICE: &str = "call_service";
pub const EVENT_SERVICE_REGISTERED: &str = "service_registered";
pub const EVENT_COMPONENT_LOADED: &str = "component_loaded";
pub const EVENT_ENTITY_REGISTRY_UPDATED: &str = "entity_registry_updated";
pub const EVENT_AREA_REGISTRY_UPDATED: &str = "area_registry_updated";
pub const EVENT_DEVICE_REGISTRY_UPDATED: &str = "device_registry_updated";
pub const EVENT_CORE_CONFIG_UPDATED: &str = "core_config_updated";

/// How many events an API subscriber may fall behind before it is cut off.
const LOSSY_CAPACITY: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Local,
    Remote,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Local => "LOCAL",
            Origin::Remote => "REMOTE",
        }
    }
}

#[derive(Debug, Clone)]
pub enum EventData {
    /// Any event's data, a JSON object.
    Json(Map<String, Value>),
    /// `state_changed`, kept as pointers until something needs JSON.
    StateChanged {
        entity_id: EntityId,
        old_state: Option<Arc<State>>,
        new_state: Option<Arc<State>>,
    },
}

#[derive(Debug, Clone)]
pub struct Event {
    pub event_type: Arc<str>,
    pub data: EventData,
    pub origin: Origin,
    pub time_fired: Timestamp,
    pub context: Context,
}

impl Event {
    pub fn new(event_type: &str, data: Map<String, Value>, context: Context) -> Self {
        Self {
            event_type: Arc::from(event_type),
            data: EventData::Json(data),
            origin: Origin::Local,
            time_fired: Timestamp::now(),
            context,
        }
    }

    pub fn data_json(&self) -> Value {
        match &self.data {
            EventData::Json(m) => Value::Object(m.clone()),
            EventData::StateChanged {
                entity_id,
                old_state,
                new_state,
            } => json!({
                "entity_id": entity_id,
                "old_state": old_state.as_ref().map(|s| s.to_json()),
                "new_state": new_state.as_ref().map(|s| s.to_json()),
            }),
        }
    }

    /// `Event.as_dict()`.
    pub fn to_json(&self) -> Value {
        json!({
            "event_type": &*self.event_type,
            "data": self.data_json(),
            "origin": self.origin.as_str(),
            "time_fired": self.time_fired.to_iso(),
            "context": self.context.to_json(),
        })
    }
}

/// Cheap to clone; all clones share one bus.
#[derive(Clone)]
pub struct EventBus(Arc<Inner>);

struct Inner {
    lossy: broadcast::Sender<Arc<Event>>,
    lossless: Mutex<Vec<mpsc::UnboundedSender<Arc<Event>>>>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self(Arc::new(Inner {
            lossy: broadcast::channel(LOSSY_CAPACITY).0,
            lossless: Mutex::new(Vec::new()),
        }))
    }
}

impl EventBus {
    pub fn fire(&self, event: Event) -> Arc<Event> {
        let event = Arc::new(event);
        // No receivers is not an error.
        let _ = self.0.lossy.send(event.clone());
        self.0
            .lossless
            .lock()
            .retain(|tx| tx.send(event.clone()).is_ok());
        event
    }

    /// Shorthand for an event with JSON data.
    pub fn fire_json(&self, event_type: &str, data: Value, context: Context) -> Arc<Event> {
        let data = match data {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        self.fire(Event::new(event_type, data, context))
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<Event>> {
        self.0.lossy.subscribe()
    }

    pub fn subscribe_lossless(&self) -> mpsc::UnboundedReceiver<Arc<Event>> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.0.lossless.lock().push(tx);
        rx
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn both_kinds_of_subscriber_see_events() {
        let bus = EventBus::default();
        let mut lossy = bus.subscribe();
        let mut lossless = bus.subscribe_lossless();
        bus.fire_json("test_event", json!({"x": 1}), Context::default());
        assert_eq!(&*lossy.recv().await.unwrap().event_type, "test_event");
        let ev = lossless.recv().await.unwrap();
        assert_eq!(ev.data_json(), json!({"x": 1}));
        assert_eq!(ev.to_json()["origin"], "LOCAL");
    }

    #[tokio::test]
    async fn dropped_lossless_subscribers_are_removed() {
        let bus = EventBus::default();
        drop(bus.subscribe_lossless());
        bus.fire_json("a", json!({}), Context::default());
        assert!(bus.0.lossless.lock().is_empty());
    }
}
