//! `notify`: something that delivers messages, such as a phone through ntfy.
//!
//! As in Home Assistant, each notifier is an entity (`notify.phone`), sent to with
//! `notify.send_message` and its state is when it last sent. Each one also gets the classic
//! service named after it (`notify.phone`, with `message`, `title` and `data`), which is what
//! rules call (`notify phone "…"`) and what most HA automations use.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Map, Value, json};

use crate::entity::{EntityComponent, EntityHandle, EntityInfo};
use crate::entity_id::{EntityId, InvalidEntityId};
use crate::hass::Hass;
use crate::service::{ServiceCall, ServiceError, ServiceResult, SupportsResponse, handler};
use crate::state::Attributes;
use crate::time::Timestamp;

pub const DOMAIN: &str = "notify";

/// One message.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Message {
    pub message: String,
    pub title: Option<String>,
    /// Extras the notifier understands, such as `priority`, `tags` or `click` for ntfy.
    pub data: Map<String, Value>,
}

#[async_trait]
pub trait Notify: Send + Sync + 'static {
    /// Deliver `message`. Returns once it is handed over (or failed for good).
    async fn send_message(&self, message: Message) -> Result<(), ServiceError>;
}

type Component = EntityComponent<dyn Notify>;

pub fn add<N: Notify>(
    hass: &Hass,
    info: EntityInfo,
    make: impl FnOnce(EntityHandle) -> Arc<N>,
) -> Result<Arc<N>, InvalidEntityId> {
    setup(hass);
    let entity = EntityHandle::register(hass, DOMAIN, info)?;
    let notifier = make(entity.clone());
    hass.extension::<Component>()
        .insert(entity.clone(), notifier.clone() as Arc<dyn Notify>);
    // HA shows a notify entity as `unknown` until it has sent something.
    entity.write(crate::state::STATE_UNKNOWN, Attributes::new());
    classic_service(hass, &entity.entity_id());
    Ok(notifier)
}

/// The classic service named after the entity: `notify.phone`.
fn classic_service(hass: &Hass, entity_id: &EntityId) {
    let name = entity_id.object_id().to_string();
    if name != "send_message" {
        let (h, id) = (hass.clone(), entity_id.to_string());
        hass.register_service(
            DOMAIN,
            &name,
            json!({
                "name": format!("Send a message to {name}"),
                "description": "",
                "fields": {
                    "message": {"required": true, "selector": {"text": {}}},
                    "title": {"selector": {"text": {}}},
                    "data": {"selector": {"object": {}}},
                },
            }),
            SupportsResponse::None,
            handler(move |call| {
                let (h, id) = (h.clone(), id.clone());
                async move { send_to(&h, &id, &call).await }
            }),
        );
    }
}

/// Forget a notifier added with [`add`], and its classic service.
pub fn remove(hass: &Hass, entity_id: &str) -> bool {
    if let Some(name) = entity_id.strip_prefix("notify.")
        && name != "send_message"
    {
        hass.services().remove(DOMAIN, name);
    }
    hass.extension::<Component>().remove(entity_id)
}

pub fn setup(hass: &Hass) {
    if hass.is_loaded(DOMAIN) {
        return;
    }
    let h = hass.clone();
    hass.register_service(
        DOMAIN,
        "send_message",
        json!({
            "fields": {
                "message": {"required": true, "selector": {"text": {}}},
                "title": {"selector": {"text": {}}},
            },
            "target": {"entity": [{"domain": ["notify"]}]},
        }),
        SupportsResponse::None,
        handler(move |call| {
            let h = h.clone();
            async move {
                let mut sent = false;
                for (notifier, handle) in h.extension::<Component>().resolve(&call.data) {
                    deliver(&notifier, &handle, &call).await?;
                    sent = true;
                }
                if !sent {
                    return Err(ServiceError::Invalid(
                        "send_message needs a notify entity as its target".into(),
                    ));
                }
                Ok(None::<Value>)
            }
        }),
    );
    let h = hass.clone();
    hass.on_entity_renamed(move |old, new| {
        let component = h.extension::<Component>();
        if component.get(old).is_none() {
            return;
        }
        component.rename(old, new);
        if let Some(name) = old.strip_prefix("notify.")
            && name != "send_message"
        {
            h.services().remove(DOMAIN, name);
        }
        classic_service(&h, new);
    });
    hass.mark_loaded(DOMAIN);
}

async fn send_to(hass: &Hass, entity_id: &str, call: &ServiceCall) -> ServiceResult {
    let found = hass
        .extension::<Component>()
        .resolve(&Map::from_iter([("entity_id".into(), json!(entity_id))]));
    let Some((notifier, handle)) = found.into_iter().next() else {
        return Err(ServiceError::Failed(format!("{entity_id} is not running")));
    };
    deliver(&notifier, &handle, call).await?;
    Ok(None::<Value>)
}

fn message_of(call: &ServiceCall) -> Result<Message, ServiceError> {
    let text = |k: &str| call.data.get(k).and_then(Value::as_str).map(str::to_string);
    let message = text("message")
        .filter(|m| !m.trim().is_empty())
        .ok_or_else(|| ServiceError::Invalid("a notification needs a message".into()))?;
    Ok(Message {
        message,
        title: text("title").filter(|t| !t.is_empty()),
        data: call
            .data
            .get("data")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default(),
    })
}

async fn deliver(
    notifier: &Arc<dyn Notify>,
    handle: &EntityHandle,
    call: &ServiceCall,
) -> Result<(), ServiceError> {
    let message = message_of(call)?;
    handle.set_context(call.context.clone());
    notifier.send_message(message).await?;
    handle.write(&Timestamp::now().to_iso(), Attributes::new());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::Context;
    use parking_lot::Mutex;

    #[derive(Default)]
    struct Phone(Mutex<Vec<Message>>);

    #[async_trait]
    impl Notify for Phone {
        async fn send_message(&self, message: Message) -> Result<(), ServiceError> {
            self.0.lock().push(message);
            Ok(())
        }
    }

    #[tokio::test]
    async fn the_entity_and_its_classic_service_both_deliver() {
        let hass = Hass::new(crate::config::CoreConfig::default());
        let phone = add(
            &hass,
            EntityInfo::new("test", "phone").name("Phone"),
            |_| Arc::new(Phone::default()),
        )
        .unwrap();
        assert_eq!(hass.states().get("notify.phone").unwrap().state, "unknown");

        let data = |v: Value| v.as_object().cloned().unwrap();
        hass.call_service(
            "notify",
            "phone",
            data(json!({"message": "Water!", "title": "Bathroom", "data": {"priority": "urgent"}})),
            Context::default(),
            false,
        )
        .await
        .unwrap();
        hass.call_service(
            "notify",
            "send_message",
            data(json!({"entity_id": "notify.phone", "message": "Hello"})),
            Context::default(),
            false,
        )
        .await
        .unwrap();
        let got = phone.0.lock().clone();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].title.as_deref(), Some("Bathroom"));
        assert_eq!(got[0].data["priority"], "urgent");
        assert_eq!(got[1].message, "Hello");
        // The state is when it last sent.
        assert!(
            hass.states()
                .get("notify.phone")
                .unwrap()
                .state
                .starts_with("20")
        );

        // A message is required.
        assert!(
            hass.call_service(
                "notify",
                "phone",
                data(json!({"message": " "})),
                Context::default(),
                false
            )
            .await
            .is_err()
        );

        assert!(remove(&hass, "notify.phone"));
        assert!(!hass.services().has("notify", "phone"));
    }

    #[tokio::test]
    async fn a_renamed_notifier_gets_the_classic_service_of_its_new_name() {
        let hass = Hass::new(crate::config::CoreConfig::default());
        let phone = add(
            &hass,
            EntityInfo::new("test", "phone").name("Phone"),
            |_| Arc::new(Phone::default()),
        )
        .unwrap();
        hass.rename_entity("notify.phone", "notify.my_phone")
            .unwrap();
        assert!(!hass.services().has("notify", "phone"));
        assert!(hass.services().has("notify", "my_phone"));
        let data = |v: Value| v.as_object().cloned().unwrap();
        hass.call_service(
            "notify",
            "my_phone",
            data(json!({"message": "Hi"})),
            Context::default(),
            false,
        )
        .await
        .unwrap();
        assert_eq!(phone.0.lock().len(), 1);
        assert!(remove(&hass, "notify.my_phone"));
        assert!(!hass.services().has("notify", "my_phone"));
    }
}
