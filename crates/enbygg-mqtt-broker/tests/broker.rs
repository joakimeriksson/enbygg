//! The broker over real sockets.

#![allow(clippy::unwrap_used)]

use std::time::Duration;

use enbygg_mqtt::{Connect, ConnectCode, Decoder, Packet, Publish, QoS, Will};
use enbygg_mqtt_broker::{Broker, Config};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

struct Client {
    s: TcpStream,
    d: Decoder,
}

impl Client {
    async fn open(b: &Broker, c: Connect) -> (Client, ConnectCode) {
        let s = TcpStream::connect(b.local_addr()).await.unwrap();
        let mut c2 = Client {
            s,
            d: Decoder::new(1 << 24),
        };
        c2.send(Packet::Connect(c)).await;
        let Packet::ConnAck { code, .. } = c2.recv().await.unwrap() else {
            panic!("no CONNACK")
        };
        (c2, code)
    }

    async fn connect(b: &Broker, id: &str) -> Client {
        let (c, code) = Self::open(b, Connect::new(id)).await;
        assert_eq!(code, ConnectCode::Accepted);
        c
    }

    async fn send(&mut self, p: Packet) {
        self.s.write_all(&p.to_bytes()).await.unwrap();
    }

    async fn recv(&mut self) -> Option<Packet> {
        let mut buf = [0u8; 4096];
        loop {
            if let Some(p) = self.d.next_packet().unwrap() {
                return Some(p);
            }
            let n = tokio::time::timeout(Duration::from_secs(3), self.s.read(&mut buf))
                .await
                .ok()?
                .ok()?;
            if n == 0 {
                return None;
            }
            self.d.push(&buf[..n]);
        }
    }

    async fn subscribe(&mut self, filter: &str, qos: QoS) -> Vec<u8> {
        self.send(Packet::Subscribe {
            packet_id: 1,
            filters: vec![(filter.into(), qos)],
        })
        .await;
        match self.recv().await {
            Some(Packet::SubAck { codes, .. }) => codes,
            other => panic!("expected SUBACK, got {other:?}"),
        }
    }

    async fn publish(&mut self, p: Publish) {
        self.send(Packet::Publish(p)).await;
    }

    async fn next_publish(&mut self) -> Publish {
        loop {
            match self.recv().await {
                Some(Packet::Publish(p)) => return p,
                Some(_) => {}
                None => panic!("no publish arrived"),
            }
        }
    }

    /// Prove nothing else is queued: a ping is answered before any further publish.
    async fn quiet(&mut self) {
        self.send(Packet::PingReq).await;
        assert_eq!(self.recv().await, Some(Packet::PingResp));
    }
}

async fn broker(config: Config) -> Broker {
    Broker::start(Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        ..config
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn publish_subscribe_with_wildcards_and_retained() {
    let b = broker(Config::default()).await;
    let mut z2m = Client::connect(&b, "zigbee2mqtt").await;
    z2m.publish(
        Publish::new(
            "homeassistant/light/0x01/light/config",
            b"{\"name\":null}".to_vec(),
        )
        .retain(true),
    )
    .await;
    z2m.quiet().await; // the broker has handled the publish

    let mut hass = Client::connect(&b, "enbygg").await;
    assert_eq!(
        hass.subscribe("homeassistant/+/+/+/config", QoS::AtLeastOnce)
            .await,
        [1]
    );
    let p = hass.next_publish().await;
    assert_eq!(p.topic, "homeassistant/light/0x01/light/config");
    assert!(p.retain, "retained messages arrive flagged as retained");
    assert_eq!(hass.subscribe("zigbee2mqtt/#", QoS::AtMostOnce).await, [0]);

    z2m.publish(
        Publish::new("zigbee2mqtt/lamp", b"{\"state\":\"ON\"}".to_vec()).qos(QoS::AtLeastOnce, 5),
    )
    .await;
    assert_eq!(z2m.recv().await, Some(Packet::PubAck(5)));
    let p = hass.next_publish().await;
    assert_eq!(
        (p.topic.as_str(), p.qos, p.retain),
        ("zigbee2mqtt/lamp", QoS::AtMostOnce, false)
    );
    // Not subscribed to this one.
    z2m.publish(Publish::new("tasmota/x", b"1".to_vec())).await;
    hass.quiet().await;

    // An empty retained publish clears it.
    z2m.publish(Publish::new("homeassistant/light/0x01/light/config", Vec::new()).retain(true))
        .await;
    z2m.quiet().await;
    assert_eq!(b.retained_count(), 0);
    // Subscribers see the removal too (that is how discovery deletes an entity).
    let p = hass.next_publish().await;
    assert!(p.payload.is_empty());
    assert_eq!(b.client_count(), 2);
    assert_eq!(
        hass.subscribe("bad/#/filter", QoS::AtMostOnce).await,
        [0x80]
    );
}

#[tokio::test]
async fn qos2_in_is_acknowledged_and_deduplicated() {
    let b = broker(Config::default()).await;
    let mut sub = Client::connect(&b, "sub").await;
    sub.subscribe("t", QoS::AtLeastOnce).await;
    let mut publisher = Client::connect(&b, "pub").await;
    let p = Publish::new("t", b"once".to_vec()).qos(QoS::ExactlyOnce, 9);
    publisher.publish(p.clone()).await;
    assert_eq!(publisher.recv().await, Some(Packet::PubRec(9)));
    let mut again = p;
    again.dup = true;
    publisher.publish(again).await; // a resend before PUBREL
    assert_eq!(publisher.recv().await, Some(Packet::PubRec(9)));
    publisher.send(Packet::PubRel(9)).await;
    assert_eq!(publisher.recv().await, Some(Packet::PubComp(9)));
    let got = sub.next_publish().await;
    assert_eq!(
        (got.payload.as_slice(), got.qos),
        (&b"once"[..], QoS::AtLeastOnce)
    );
    assert!(got.packet_id.is_some());
    sub.quiet().await;
}

#[tokio::test]
async fn wills_go_out_only_on_unclean_exits() {
    let b = broker(Config::default()).await;
    let mut watcher = Client::connect(&b, "watcher").await;
    watcher.subscribe("dev/+/status", QoS::AtMostOnce).await;
    let will = |id: &str| Connect {
        will: Some(Will {
            topic: format!("dev/{id}/status"),
            payload: b"offline".to_vec(),
            qos: QoS::AtMostOnce,
            retain: true,
        }),
        ..Connect::new(id)
    };
    let (mut polite, _) = Client::open(&b, will("polite")).await;
    polite.send(Packet::Disconnect).await;
    let (crashy, _) = Client::open(&b, will("crashy")).await;
    drop(crashy);
    let p = watcher.next_publish().await;
    assert_eq!(
        (p.topic.as_str(), p.payload.as_slice()),
        ("dev/crashy/status", &b"offline"[..])
    );
    watcher.quiet().await;
    assert_eq!(b.retained_count(), 1);
}

#[tokio::test]
async fn logins_and_takeover() {
    let b = broker(Config {
        users: [("z2m".to_string(), "secret".to_string())].into(),
        ..Config::default()
    })
    .await;
    let (_, code) = Client::open(&b, Connect::new("anon")).await;
    assert_eq!(code, ConnectCode::BadCredentials);
    let login = |pw: &str| Connect {
        username: Some("z2m".into()),
        password: Some(pw.as_bytes().to_vec()),
        ..Connect::new("z2m")
    };
    assert_eq!(
        Client::open(&b, login("wrong")).await.1,
        ConnectCode::BadCredentials
    );
    let (mut first, code) = Client::open(&b, login("secret")).await;
    assert_eq!(code, ConnectCode::Accepted);
    let (mut second, _) = Client::open(&b, login("secret")).await;
    assert_eq!(first.recv().await, None, "the older connection is closed");
    second.quiet().await;
    assert_eq!(b.client_count(), 1);
}

#[tokio::test]
async fn keep_alive_expiry_disconnects() {
    let b = broker(Config::default()).await;
    let mut watcher = Client::connect(&b, "watcher").await;
    watcher.subscribe("gone", QoS::AtMostOnce).await;
    let (_silent, _) = Client::open(
        &b,
        Connect {
            keep_alive: 1,
            will: Some(Will {
                topic: "gone".into(),
                payload: b"x".to_vec(),
                qos: QoS::AtMostOnce,
                retain: false,
            }),
            ..Connect::new("silent")
        },
    )
    .await;
    // 1.5 × keep-alive without a packet.
    let p = watcher.next_publish().await;
    assert_eq!(p.topic, "gone");
}

#[tokio::test]
async fn retained_messages_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("mqtt-retained");
    let config = || Config {
        retained_file: Some(file.clone()),
        ..Config::default()
    };
    let b = broker(config()).await;
    let mut c = Client::connect(&b, "c").await;
    for (t, v) in [("a/1", "one"), ("a/2", "two")] {
        c.publish(Publish::new(t, v.as_bytes().to_vec()).retain(true))
            .await;
    }
    c.quiet().await;
    b.flush();
    let b2 = broker(config()).await;
    assert_eq!(b2.retained_count(), 2);
    let mut c2 = Client::connect(&b2, "c2").await;
    c2.subscribe("a/#", QoS::AtMostOnce).await;
    let got = [c2.next_publish().await, c2.next_publish().await];
    assert_eq!(got.map(|p| p.payload), [b"one".to_vec(), b"two".to_vec()]);
}
