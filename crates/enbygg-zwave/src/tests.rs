#![allow(clippy::unwrap_used)]

use crate::api::{self, ProtocolInfo, TxStatus, Unsolicited, func};
use crate::cc::{self, Message, Report};
use crate::frame::{self, Frame, Kind, Parsed, Parser};

fn data(func: u8, payload: &[u8]) -> Parsed {
    Parsed::Frame(Frame::Data {
        kind: Kind::Request,
        func,
        payload: payload.to_vec(),
    })
}

#[test]
fn requests_are_framed_with_their_checksum() {
    // GetVersion, as every Serial API document shows it.
    assert_eq!(frame::request(0x15, &[]), [0x01, 0x03, 0x00, 0x15, 0xE9]);
    assert_eq!(
        frame::request(0x41, &[4]),
        [0x01, 0x04, 0x00, 0x41, 0x04, 0xBE]
    );
}

#[test]
fn the_parser_splits_frames_acks_and_noise() {
    let mut p = Parser::default();
    // An ACK, a meter report from node 4 (recorded from an Aeotec Z-Stick Gen5), a CAN.
    let bytes = [
        0x06, 0x01, 0x0E, 0x00, 0x04, 0x00, 0x04, 0x08, 0x32, 0x02, 0x21, 0x74, 0x00, 0x00, 0x04,
        0x45, 0xDD, 0x18,
    ];
    let got = p.push(&bytes);
    assert_eq!(got.len(), 3);
    assert_eq!(got[0], Parsed::Frame(Frame::Ack));
    assert_eq!(
        got[1],
        data(
            0x04,
            &[
                0x00, 0x04, 0x08, 0x32, 0x02, 0x21, 0x74, 0x00, 0x00, 0x04, 0x45
            ]
        )
    );
    assert_eq!(got[2], Parsed::Frame(Frame::Can));
}

#[test]
fn a_frame_split_across_reads_waits_for_the_rest() {
    let mut p = Parser::default();
    let f = frame::request(0x15, &[]);
    assert!(p.push(&f[..2]).is_empty());
    assert!(p.push(&f[2..4]).is_empty());
    assert_eq!(p.push(&f[4..]), [data(0x15, &[])]);
}

#[test]
fn a_bad_checksum_is_corrupt_and_noise_is_skipped() {
    let mut p = Parser::default();
    let mut f = frame::request(0x15, &[]);
    *f.last_mut().unwrap() ^= 0xFF;
    assert_eq!(p.push(&f), [Parsed::Corrupt]);
    // A stray byte before a good frame.
    let mut bytes = vec![0x42];
    bytes.extend(frame::request(0x02, &[]));
    assert_eq!(p.push(&bytes), [data(0x02, &[])]);
    // An impossible length.
    assert_eq!(p.push(&[0x01, 0x01]), [Parsed::Corrupt]);
}

#[test]
fn a_stray_sof_does_not_swallow_the_frames_after_it() {
    let version = frame::request(0x15, b"Z-Wave 4.54\0\x01");
    // Noise that reads as a frame of 8 bytes, whose body is really an ACK and the start of a
    // frame: the frame is found again, and what follows the bad span is read as usual.
    let mut bytes = vec![0x01, 0x08, 0x06];
    bytes.extend(&version);
    bytes.push(0x18);
    let mut p = Parser::default();
    assert_eq!(
        p.push(&bytes),
        [
            Parsed::Corrupt,
            data(0x15, b"Z-Wave 4.54\0\x01"),
            Parsed::Frame(Frame::Can)
        ]
    );
    assert!(!p.waiting());

    // Noise that reads as a long frame, whose rest never comes: after the receive time-out its
    // SOF is dropped and what came after it is read.
    let mut bytes = vec![0x01, 0xF0, 0x06];
    bytes.extend(&version);
    let mut p = Parser::default();
    assert!(p.push(&bytes).is_empty());
    assert!(p.waiting() && p.started());
    assert!(p.push(&[0x42]).is_empty());
    assert!(
        !p.started(),
        "still the same frame: its time-out is not started again"
    );
    assert_eq!(
        p.timed_out(),
        [Parsed::Frame(Frame::Ack), data(0x15, b"Z-Wave 4.54\0\x01")]
    );
    // 0x42 is noise; nothing waits.
    assert!(!p.waiting());
}

#[test]
fn controller_answers_are_read() {
    // As an Aeotec Z-Stick Gen5 answers.
    let v = api::parse_version(b"Z-Wave 4.54\0\x01").unwrap();
    assert_eq!((v.library.as_str(), v.library_type), ("Z-Wave 4.54", 1));
    assert_eq!(
        api::parse_memory_id(&[0xDE, 0xAD, 0xBE, 0xEF, 0x01]),
        Some((0xDEAD_BEEF, 1))
    );
    assert_eq!(
        api::parse_capabilities(&[1, 1, 0x00, 0x86, 0x00, 0x01, 0x00, 0x5A]),
        Some((0x0086, 0x0001, 0x005A))
    );
    // Nodes 1, 4, 5, 6, 7 and 8.
    let mut init = vec![0x05, 0x08, 29, 0b1111_1001];
    init.extend([0; 28]);
    init.extend([0x05, 0x00]);
    assert_eq!(api::parse_init_data(&init), Some(vec![1, 4, 5, 6, 7, 8]));
    assert_eq!(
        api::parse_protocol_info(&[0xD3, 0x9C, 0x01, 0x04, 0x10, 0x01]),
        Some(ProtocolInfo {
            listening: true,
            flirs: false,
            basic: 0x04,
            generic: 0x10,
            specific: 0x01
        })
    );
    assert!(
        !api::parse_protocol_info(&[0x52, 0x9C, 0x01, 0x04, 0x20, 0x01])
            .unwrap()
            .listening
    );
    assert_eq!(api::parse_protocol_info(&[0, 0, 0, 0, 0, 0]), None);
}

#[test]
fn send_data_carries_node_command_options_and_callback() {
    assert_eq!(
        api::send_data(6, &cc::switch_binary_set(true), 7),
        [6, 3, 0x25, 0x01, 0xFF, 0x25, 7]
    );
}

#[test]
fn unsolicited_requests_are_read() {
    assert_eq!(
        api::parse_request(
            func::APPLICATION_COMMAND_HANDLER,
            &[0x00, 0x04, 0x03, 0x25, 0x03, 0xFF, 0xB2]
        ),
        Unsolicited::Command {
            node: 4,
            cmd: vec![0x25, 0x03, 0xFF]
        }
    );
    assert_eq!(
        api::parse_request(
            func::BRIDGE_APPLICATION_COMMAND_HANDLER,
            &[0x00, 0x01, 0x04, 0x02, 0x80, 0x03, 0x00]
        ),
        Unsolicited::Command {
            node: 4,
            cmd: vec![0x80, 0x03]
        }
    );
    // A node information frame: supported classes, then the 0xEF mark and controlled ones.
    assert_eq!(
        api::parse_request(
            func::APPLICATION_UPDATE,
            &[
                0x84, 0x06, 0x08, 0x04, 0x10, 0x01, 0x25, 0x32, 0x72, 0xEF, 0x20
            ]
        ),
        Unsolicited::NodeInfo {
            node: 6,
            basic: 0x04,
            generic: 0x10,
            specific: 0x01,
            ccs: vec![0x25, 0x32, 0x72]
        }
    );
    assert_eq!(
        api::parse_request(func::APPLICATION_UPDATE, &[0x81, 0x00, 0x00]),
        Unsolicited::NodeInfoFailed
    );
    assert_eq!(
        api::parse_request(func::SEND_DATA, &[0x07, 0x01, 0x00, 0x10]),
        Unsolicited::Transmitted {
            callback: 7,
            status: TxStatus::NoAck
        }
    );
}

#[test]
fn a_recorded_meter_report_is_watts() {
    // Node 4's report: electric, imported, scale 2 (W), precision 3, 4 bytes: 1.093 W.
    let r = cc::parse(&[0x32, 0x02, 0x21, 0x74, 0x00, 0x00, 0x04, 0x45]).unwrap();
    assert_eq!(
        r,
        Report::Meter {
            kind: 1,
            scale: 2,
            value: 1.093
        }
    );
    // kWh with delta time and previous value (version 3).
    let r = cc::parse(&[
        0x32, 0x02, 0x21, 0x64, 0x00, 0x00, 0x30, 0x39, 0x00, 0x3C, 0x00, 0x00, 0x30, 0x00,
    ])
    .unwrap();
    assert_eq!(
        r,
        Report::Meter {
            kind: 1,
            scale: 0,
            value: 12.345
        }
    );
    // Scale bit 2 in the first byte: 4 (V).
    let r = cc::parse(&[0x32, 0x02, 0xA1, 0x22, 0x08, 0xFC]).unwrap();
    assert_eq!(
        r,
        Report::Meter {
            kind: 1,
            scale: 4,
            value: 230.0
        }
    );
    // Scale 7 (version 4): the scale is 8 + Scale 2, the byte after the delta time. One past
    // what a byte holds is no scale, and no report.
    let r = cc::parse(&[0x32, 0x02, 0xA1, 0x19, 0x05, 0x00, 0x00, 0x01]).unwrap();
    assert!(matches!(r, Report::Meter { scale: 9, .. }), "{r:?}");
    assert_eq!(
        cc::parse(&[0x32, 0x02, 0xA1, 0x19, 0x05, 0x00, 0x00, 0xFA]),
        None
    );
    assert_eq!(
        cc::parse(&[0x32, 0x04, 0x01, 0b0011_0101]),
        Some(Report::MeterSupported {
            kind: 1,
            scales: vec![0, 2, 4, 5]
        })
    );
}

#[test]
fn values_are_signed_with_their_precision() {
    // -2.5 °C: precision 1, scale 0, size 2.
    assert_eq!(cc::number(&[0x22, 0xFF, 0xE7]), Some((0, -2.5)));
    assert_eq!(cc::number(&[0x01, 0x32]), Some((0, 50.0)));
    assert_eq!(cc::number(&[0x0A, 0x01, 0x00]), Some((1, 256.0)));
    assert_eq!(cc::number(&[0x03, 0x01]), None, "size 3 does not exist");
    assert_eq!(cc::number(&[0x04, 0x01]), None, "too short");
}

#[test]
fn reports_are_read() {
    assert_eq!(
        cc::parse(&[0x25, 0x03, 0x00]),
        Some(Report::SwitchBinary { on: Some(false) })
    );
    assert_eq!(
        cc::parse(&[0x25, 0x03, 0xFE]),
        Some(Report::SwitchBinary { on: None })
    );
    assert_eq!(
        cc::parse(&[0x26, 0x03, 0x32, 0x63, 0x00]),
        Some(Report::SwitchMultilevel { level: Some(50) })
    );
    assert_eq!(
        cc::parse(&[0x30, 0x03, 0xFF, 0x0C]),
        Some(Report::SensorBinary {
            on: true,
            kind: Some(12)
        })
    );
    // 21.5 °C.
    assert_eq!(
        cc::parse(&[0x31, 0x05, 0x01, 0x22, 0x00, 0xD7]),
        Some(Report::SensorMultilevel {
            kind: 1,
            scale: 0,
            value: 21.5
        })
    );
    assert_eq!(
        cc::parse(&[0x31, 0x02, 0b0001_0101]),
        Some(Report::SensorMultilevelSupported {
            kinds: vec![1, 3, 5]
        })
    );
    assert_eq!(
        cc::parse(&[0x80, 0x03, 0x5A]),
        Some(Report::Battery {
            level: Some(90),
            low: false
        })
    );
    assert_eq!(
        cc::parse(&[0x80, 0x03, 0xFF]),
        Some(Report::Battery {
            level: Some(0),
            low: true
        })
    );
    // Home security: motion detected; then idle, ending event 8.
    assert_eq!(
        cc::parse(&[0x71, 0x05, 0, 0, 0, 0xFF, 0x07, 0x08, 0x00]),
        Some(Report::Notification {
            kind: 7,
            event: 8,
            param: None
        })
    );
    assert_eq!(
        cc::parse(&[0x71, 0x05, 0, 0, 0, 0xFF, 0x07, 0x00, 0x01, 0x08]),
        Some(Report::Notification {
            kind: 7,
            event: 0,
            param: Some(8)
        })
    );
    assert_eq!(cc::parse(&[0x84, 0x07]), Some(Report::WakeUp));
    assert_eq!(
        cc::parse(&[0x72, 0x05, 0x00, 0x86, 0x00, 0x03, 0x00, 0x60]),
        Some(Report::ManufacturerSpecific {
            manufacturer: 0x86,
            product_type: 3,
            product: 0x60
        })
    );
    assert_eq!(
        cc::parse(&[0x60, 0x08, 0x40, 0x02]),
        Some(Report::EndPoints { count: 2 })
    );
    assert_eq!(
        cc::parse(&[0x60, 0x0A, 0x01, 0x10, 0x01, 0x5E, 0x25, 0x32, 0xEF, 0x20]),
        Some(Report::Capability {
            endpoint: 1,
            generic: 0x10,
            specific: 0x01,
            ccs: vec![0x5E, 0x25, 0x32]
        })
    );
    assert_eq!(
        cc::parse(&[0x70, 0x06, 0x01]),
        Some(Report::Other {
            cc: 0x70,
            cmd: 0x06
        })
    );
    assert_eq!(cc::parse(&[0x25]), None);
}

#[test]
fn encapsulations_are_opened() {
    let plain = cc::unwrap(&[0x25, 0x03, 0xFF]);
    assert_eq!(
        plain,
        [Message {
            endpoint: 0,
            cmd: vec![0x25, 0x03, 0xFF],
            supervision: None
        }]
    );
    // From endpoint 2.
    assert_eq!(
        cc::unwrap(&[0x60, 0x0D, 0x02, 0x00, 0x25, 0x03, 0x00])[0],
        Message {
            endpoint: 2,
            cmd: vec![0x25, 0x03, 0x00],
            supervision: None
        }
    );
    // A notification under Supervision (session 5): the device wants a Supervision Report.
    let sup = cc::unwrap(&[0x6C, 0x01, 0x85, 0x03, 0x30, 0x03, 0xFF]);
    assert_eq!(sup[0].supervision, Some(5));
    assert_eq!(sup[0].cmd, [0x30, 0x03, 0xFF]);
    // Two reports in one Multi Command.
    let multi = cc::unwrap(&[0x8F, 0x01, 0x02, 0x03, 0x80, 0x03, 0x50, 0x02, 0x84, 0x07]);
    assert_eq!(multi.len(), 2);
    assert_eq!(multi[1].cmd, [0x84, 0x07]);
    // CRC-16: kept when the CRC is right, dropped when not.
    let mut crc = vec![0x56, 0x01, 0x20, 0x01, 0x00];
    let sum = cc::crc16(&crc);
    crc.extend(sum.to_be_bytes());
    assert_eq!(cc::unwrap(&crc)[0].cmd, [0x20, 0x01, 0x00]);
    *crc.last_mut().unwrap() ^= 1;
    assert!(cc::unwrap(&crc).is_empty());
    // Endless nesting is cut off.
    let mut deep = vec![0x25, 0x03, 0xFF];
    for _ in 0..10 {
        let mut outer = vec![0x60, 0x0D, 0x01, 0x00];
        outer.extend(deep);
        deep = outer;
    }
    assert!(cc::unwrap(&deep).is_empty());
}

#[test]
fn the_crc_matches_the_specification() {
    // The CRC-16 Encapsulation example: Basic Get.
    assert_eq!(cc::crc16(&[0x56, 0x01, 0x20, 0x02]), 0x4D26);
}

#[test]
fn commands_are_built() {
    assert_eq!(cc::switch_multilevel_set(0xFF), [0x26, 0x01, 0xFF]);
    assert_eq!(cc::meter_get(Some(2)), [0x32, 0x01, 0x10]);
    assert_eq!(cc::meter_get(Some(9)), [0x32, 0x01, 0x38, 0x01]);
    assert_eq!(cc::sensor_multilevel_get(Some(1)), [0x31, 0x04, 0x01, 0x00]);
    assert_eq!(
        cc::to_endpoint(2, &cc::switch_binary_get()),
        [0x60, 0x0D, 0x00, 0x02, 0x25, 0x02]
    );
    assert_eq!(cc::to_endpoint(0, &cc::switch_binary_get()), [0x25, 0x02]);
    assert_eq!(cc::lifeline(1, false), [0x85, 0x01, 0x01, 0x01]);
    assert_eq!(cc::lifeline(1, true), [0x8E, 0x01, 0x01, 0x00, 0x01, 0x00]);
    assert_eq!(cc::supervision_report(0x45), [0x6C, 0x02, 0x05, 0xFF, 0x00]);
}

#[test]
fn adding_and_removing_nodes_is_read() {
    assert_eq!(api::pairing(api::pairing::START, 7), [0xC1, 7]);
    assert_eq!(
        api::parse_request(func::ADD_NODE_TO_NETWORK, &[7, 0x01, 0x00, 0x00]),
        Unsolicited::Pairing {
            adding: true,
            step: api::Step::Ready,
            node: 0,
            generic: 0,
            specific: 0,
            ccs: vec![],
        }
    );
    // Adding node 9, a binary switch, with its command classes.
    assert_eq!(
        api::parse_request(
            func::ADD_NODE_TO_NETWORK,
            &[7, 0x03, 9, 6, 0x04, 0x10, 0x01, 0x25, 0x72, 0x86]
        ),
        Unsolicited::Pairing {
            adding: true,
            step: api::Step::Busy { controller: false },
            node: 9,
            generic: 0x10,
            specific: 0x01,
            ccs: vec![0x25, 0x72, 0x86],
        }
    );
    assert!(matches!(
        api::parse_request(func::REMOVE_NODE_FROM_NETWORK, &[8, 0x06, 5, 0]),
        Unsolicited::Pairing {
            adding: false,
            step: api::Step::Done,
            node: 5,
            ..
        }
    ));
    assert!(matches!(
        api::parse_request(func::ADD_NODE_TO_NETWORK, &[7]),
        Unsolicited::Other { .. }
    ));
}

#[test]
fn wake_up_intervals_are_read_and_set() {
    assert_eq!(
        cc::parse(&[0x84, 0x06, 0x00, 0x0E, 0x10, 0x01]),
        Some(Report::WakeUpInterval {
            seconds: 3600,
            node: 1
        })
    );
    assert_eq!(
        cc::wake_up_interval_set(3600, 1),
        [0x84, 0x04, 0x00, 0x0E, 0x10, 0x01]
    );
    assert_eq!(cc::wake_up_interval_get(), [0x84, 0x05]);
}
