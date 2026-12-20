#![allow(clippy::unwrap_used)]

use enbygg_plugin::entity::{Command, Kind};
use enbygg_plugin::testing::Harness;
use enbygg_plugin::{Action, Event, HttpRequest, NetError, Response};
use serde_json::{Value, json};

use crate::Ntfy;

type H = Harness<Ntfy>;

fn requests(h: &H) -> Vec<(u32, HttpRequest)> {
    h.actions
        .iter()
        .filter_map(|a| match a {
            Action::Http { request, http } => Some((*request, http.clone())),
            _ => None,
        })
        .collect()
}

fn send(h: &mut H, message: &str, title: Option<&str>, data: Value) {
    h.send(Event::Command {
        entity: "notify".into(),
        command: Command::SendMessage {
            message: message.into(),
            title: title.map(str::to_string),
            data,
        },
    });
}

fn answer(h: &mut H, request: u32, status: u16) {
    h.send(Event::Response {
        request,
        result: Ok(Response {
            status,
            body: if status < 300 {
                "{}".into()
            } else {
                r#"{"error":"nope"}"#.into()
            },
            certificate: None,
        }),
    });
}

#[test]
fn makes_up_a_topic_once_and_sends_json_to_ntfy_sh() {
    let mut h = H::new();
    h.start(json!({}));
    let e = &h.entities["notify"];
    assert_eq!(e.kind, Kind::Notify);
    assert_eq!(e.name, "phone");
    let topic = h.stored.as_ref().unwrap()["topic"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(topic.starts_with("enbygg-") && topic.len() == 29, "{topic}");
    assert!(
        h.messages()
            .iter()
            .any(|m| m.contains(&format!("https://ntfy.sh/{topic}")))
    );

    send(
        &mut h,
        "Water in the bathroom!",
        Some("Water"),
        json!({"priority": "urgent", "tags": "warning, droplet"}),
    );
    let (_, req) = requests(&h).pop().unwrap();
    assert_eq!(
        (req.method.as_str(), req.url.as_str()),
        ("POST", "https://ntfy.sh/")
    );
    assert_eq!(req.tls, Some(enbygg_plugin::Tls::public()));
    let body: Value = serde_json::from_str(req.body.as_deref().unwrap()).unwrap();
    assert_eq!(
        body,
        json!({"topic": topic, "message": "Water in the bathroom!", "title": "Water",
               "priority": 5, "tags": ["warning", "droplet"]})
    );

    // The same topic after a restart.
    let stored = h.stored.clone();
    let mut h2 = H::new();
    h2.stored = stored;
    h2.start(json!({}));
    assert!(h2.messages().iter().any(|m| m.contains(&topic)));
}

#[test]
fn a_configured_server_topic_and_token_are_used() {
    let mut h = H::new();
    h.start(json!({"name": "Alarm", "topic": "house", "host": "192.168.1.5", "port": "8080", "http": true, "token": "tk_x"}));
    assert!(h.stored.is_none(), "no topic to make up");
    send(&mut h, "Hi", None, json!(null));
    let (_, req) = requests(&h).pop().unwrap();
    assert_eq!(req.url, "http://192.168.1.5:8080/");
    assert_eq!(req.tls, None);
    assert!(
        req.headers
            .contains(&("authorization".into(), "Bearer tk_x".into()))
    );
    let body: Value = serde_json::from_str(req.body.as_deref().unwrap()).unwrap();
    assert_eq!(body, json!({"topic": "house", "message": "Hi"}));
}

#[test]
fn undelivered_messages_are_tried_again_then_given_up() {
    let mut h = H::new();
    h.start(json!({"topic": "t"}));
    send(&mut h, "Hi", None, json!({}));
    let (id, _) = requests(&h).pop().unwrap();
    h.send(Event::Response {
        request: id,
        result: Err(NetError::new(
            enbygg_plugin::ErrorKind::Io,
            "no route to host",
        )),
    });
    assert_eq!(requests(&h).len(), 1);
    h.advance(5_000);
    assert_eq!(requests(&h).len(), 2, "tried again after 5 s");
    answer(&mut h, id, 503);
    h.advance(30_000);
    assert_eq!(requests(&h).len(), 3);
    answer(&mut h, id, 200);
    h.advance(3_600_000);
    assert_eq!(requests(&h).len(), 3, "delivered: no more tries");

    // A message that never gets through is given up after five tries.
    send(&mut h, "Again", None, json!({}));
    let (id, _) = requests(&h).pop().unwrap();
    for _ in 0..5 {
        answer(&mut h, id, 502);
        h.advance(600_000);
    }
    assert_eq!(requests(&h).len(), 3 + 5);
    assert!(h.messages().iter().any(|m| m.contains("gave up")));
}

#[test]
fn a_refused_message_is_not_retried() {
    let mut h = H::new();
    h.start(json!({"topic": "t"}));
    send(&mut h, "Hi", None, json!({}));
    let (id, _) = requests(&h).pop().unwrap();
    answer(&mut h, id, 403);
    h.advance(3_600_000);
    assert_eq!(requests(&h).len(), 1);
    assert!(
        h.messages()
            .iter()
            .any(|m| m.contains("403") && m.contains("nope"))
    );
}
