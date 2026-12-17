//! Context: who or what caused a change (HA's `homeassistant.core.Context`).

use serde_json::{Value, json};

use crate::ids::ulid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Context {
    pub id: String,
    pub parent_id: Option<String>,
    pub user_id: Option<String>,
}

impl Context {
    pub fn new(user_id: Option<String>) -> Self {
        Self {
            id: ulid(),
            parent_id: None,
            user_id,
        }
    }

    /// A new context caused by this one (an automation step, a service calling another).
    pub fn child(&self) -> Self {
        Self {
            id: ulid(),
            parent_id: Some(self.id.clone()),
            user_id: self.user_id.clone(),
        }
    }

    /// `Context.as_dict()`.
    pub fn to_json(&self) -> Value {
        json!({"id": self.id, "parent_id": self.parent_id, "user_id": self.user_id})
    }

    /// The compressed form in `subscribe_entities`: the bare id when there is no parent or user,
    /// otherwise an object with only the fields that are set.
    pub fn to_compressed(&self) -> Value {
        if self.parent_id.is_none() && self.user_id.is_none() {
            return Value::String(self.id.clone());
        }
        let mut m = serde_json::Map::new();
        m.insert("id".into(), self.id.clone().into());
        if let Some(p) = &self.parent_id {
            m.insert("parent_id".into(), p.clone().into());
        }
        if let Some(u) = &self.user_id {
            m.insert("user_id".into(), u.clone().into());
        }
        Value::Object(m)
    }
}

impl Default for Context {
    fn default() -> Self {
        Self::new(None)
    }
}
