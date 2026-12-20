use crate::pdu::{self, Bits, Error, Exception, Request, Response, ServerRequest, Table, Words};
use crate::{rtu, tcp};

#[test]
fn crc_matches_the_spec_examples() {
    // Modbus serial-line spec: read 3 holding registers from 0x006B on unit 0x11.
    let mut out = [0u8; 16];
    let req = Request::Read {
        table: Table::Holding,
        address: 0x006B,
        count: 3,
    };
    let n = rtu::encode_request(0x11, &req, &mut out).unwrap();
    assert_eq!(&out[..n], &[0x11, 0x03, 0x00, 0x6B, 0x00, 0x03, 0x76, 0x87]);
    let n = rtu::encode_request(
        1,
        &Request::Read {
            table: Table::Holding,
            address: 0,
            count: 10,
        },
        &mut out,
    )
    .unwrap();
    assert_eq!(&out[..n], &[0x01, 0x03, 0x00, 0x00, 0x00, 0x0A, 0xC5, 0xCD]);
    assert_eq!(rtu::parse(&out[..n]).unwrap(), (1, &out[1..6]));
    out[3] ^= 1;
    assert_eq!(rtu::parse(&out[..n]), Err(Error::BadCrc));
}

#[test]
fn tcp_frames_round_trip_and_stream_split() {
    let req = Request::Read {
        table: Table::Input,
        address: 100,
        count: 2,
    };
    let mut buf = [0u8; tcp::MAX_FRAME];
    let n = tcp::encode_request(0x1234, 7, &req, &mut buf).unwrap();
    assert_eq!(&buf[..n], &[0x12, 0x34, 0, 0, 0, 6, 7, 4, 0, 100, 0, 2]);
    assert_eq!(tcp::frame_len(&buf[..5]), None);
    assert_eq!(tcp::frame_len(&buf[..n]), Some(Ok(n)));
    let f = tcp::parse(&buf[..n]).unwrap();
    assert_eq!((f.transaction, f.unit, f.pdu), (0x1234, 7, &buf[7..n]));
    let mut bad = buf;
    bad[2] = 1;
    assert_eq!(tcp::frame_len(&bad[..n]), Some(Err(Error::BadHeader)));
}

#[test]
fn a_server_and_a_client_understand_each_other() {
    // Client asks for 3 holding registers.
    let req = Request::Read {
        table: Table::Holding,
        address: 213,
        count: 3,
    };
    let mut pdu_buf = [0u8; pdu::MAX_PDU];
    let n = pdu::encode_request(&req, &mut pdu_buf).unwrap();
    // Server parses and answers, including a negative temperature.
    let ServerRequest::Read {
        table,
        address,
        count,
    } = pdu::parse_request(&pdu_buf[..n]).unwrap()
    else {
        panic!("not a read");
    };
    assert_eq!((table, address, count), (Table::Holding, 213, 3));
    let values = [215u16, (-53i16) as u16, 198];
    let mut reply = [0u8; pdu::MAX_PDU];
    let m = pdu::encode_registers(table.read_function(), values, &mut reply).unwrap();
    let Response::Registers(words) = pdu::parse_response(&req, &reply[..m]).unwrap() else {
        panic!("not registers");
    };
    assert_eq!(words.len(), 3);
    assert_eq!(words.get(1).map(|v| v as i16), Some(-53));
    assert_eq!(words.iter().collect::<heapless_vec::V>().0[..3], values);
}

#[test]
fn bits_pack_least_significant_first() {
    let req = Request::Read {
        table: Table::Coils,
        address: 12800,
        count: 10,
    };
    let mut reply = [0u8; 8];
    let on = [
        true, false, false, true, false, false, false, false, false, true,
    ];
    let m = pdu::encode_bits(1, on, &mut reply).unwrap();
    assert_eq!(&reply[..m], &[1, 2, 0b0000_1001, 0b0000_0010]);
    let Response::Bits(bits) = pdu::parse_response(&req, &reply[..m]).unwrap() else {
        panic!("not bits");
    };
    assert_eq!(bits.len(), 10);
    assert_eq!(bits.get(0), Some(true));
    assert_eq!(bits.get(9), Some(true));
    assert_eq!(bits.get(10), None);
    assert_eq!(Bits::new(&[0xFF], 3).iter().count(), 3);
}

#[test]
fn exceptions_and_wrong_replies_are_errors() {
    let req = Request::Read {
        table: Table::Holding,
        address: 0,
        count: 1,
    };
    assert_eq!(
        pdu::parse_response(&req, &[0x83, 0x02]),
        Err(Error::Exception(Exception::ILLEGAL_DATA_ADDRESS))
    );
    assert_eq!(
        pdu::parse_response(&req, &[0x04, 2, 0, 1]),
        Err(Error::WrongFunction {
            expected: 3,
            got: 4
        })
    );
    assert_eq!(
        pdu::parse_response(&req, &[0x03, 4, 0, 1, 0, 2]),
        Err(Error::BadLength)
    );
    let w = Request::WriteRegister {
        address: 100,
        value: 3,
    };
    assert_eq!(
        pdu::parse_response(&w, &[6, 0, 100, 0, 3]),
        Ok(Response::Written)
    );
    assert_eq!(
        pdu::parse_response(&w, &[6, 0, 100, 0, 2]),
        Err(Error::Mismatch)
    );
    assert!(
        Exception::GATEWAY_TARGET_FAILED
            .describe()
            .contains("no answer")
    );
}

#[test]
fn servers_refuse_malformed_requests() {
    assert_eq!(
        pdu::parse_request(&[0x2B, 0x0E, 1, 0]),
        Err(Exception::ILLEGAL_FUNCTION)
    );
    assert_eq!(
        pdu::parse_request(&[3, 0, 0, 0, 0]),
        Err(Exception::ILLEGAL_DATA_VALUE)
    );
    assert_eq!(
        pdu::parse_request(&[3, 0xFF, 0xFF, 0, 2]),
        Err(Exception::ILLEGAL_DATA_ADDRESS)
    );
    assert_eq!(
        pdu::parse_request(&[5, 0, 1, 0x12, 0x34]),
        Err(Exception::ILLEGAL_DATA_VALUE)
    );
    // Write multiple registers whose byte count lies.
    assert_eq!(
        pdu::parse_request(&[0x10, 0, 1, 0, 2, 3, 0, 1, 0]),
        Err(Exception::ILLEGAL_DATA_VALUE)
    );
}

#[test]
fn writes_encode_and_parse() {
    let mut buf = [0u8; pdu::MAX_PDU];
    let n = pdu::encode_request(
        &Request::WriteRegisters {
            address: 10,
            values: &[1, 0xABCD],
        },
        &mut buf,
    )
    .unwrap();
    assert_eq!(&buf[..n], &[0x10, 0, 10, 0, 2, 4, 0, 1, 0xAB, 0xCD]);
    let ServerRequest::WriteRegisters { address, values } = pdu::parse_request(&buf[..n]).unwrap()
    else {
        panic!("not a write");
    };
    assert_eq!((address, values.get(1)), (10, Some(0xABCD)));
    let n = pdu::encode_request(
        &Request::WriteCoils {
            address: 3,
            values: &[true, true, false, false, false, false, false, false, true],
        },
        &mut buf,
    )
    .unwrap();
    assert_eq!(&buf[..n], &[0x0F, 0, 3, 0, 9, 2, 0b11, 1]);
    assert_eq!(
        pdu::encode_request(
            &Request::Read {
                table: Table::Holding,
                address: 0,
                count: 126
            },
            &mut buf
        ),
        Err(Error::BadCount)
    );
    assert_eq!(Words::new(&[1, 2, 3]).len(), 1);
}

#[test]
fn rtu_lengths_frame_a_serial_stream() {
    let req = Request::Read {
        table: Table::Holding,
        address: 0,
        count: 2,
    };
    assert_eq!(rtu::response_len(&req, &[1]), None);
    assert_eq!(rtu::response_len(&req, &[1, 3, 4]), Some(9));
    assert_eq!(rtu::response_len(&req, &[1, 0x83]), Some(5));
    assert_eq!(rtu::request_len(&[1, 3]), Some(8));
    assert_eq!(rtu::request_len(&[1, 0x10, 0, 0, 0, 2, 4]), Some(13));
    assert_eq!(rtu::frame_gap_us(9600), 4010);
    assert_eq!(rtu::frame_gap_us(115_200), 1750);
}

/// A tiny fixed vector for collecting in tests, since the crate has no allocator.
mod heapless_vec {
    pub struct V(pub [u16; 8], usize);
    impl FromIterator<u16> for V {
        fn from_iter<I: IntoIterator<Item = u16>>(iter: I) -> Self {
            let mut v = V([0; 8], 0);
            for x in iter {
                v.0[v.1] = x;
                v.1 += 1;
            }
            v
        }
    }
}
