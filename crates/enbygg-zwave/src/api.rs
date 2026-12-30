//! Serial API functions: what the host asks the stick, and what the stick sends on its own.

/// Function IDs.
pub mod func {
    pub const GET_INIT_DATA: u8 = 0x02;
    pub const APPLICATION_COMMAND_HANDLER: u8 = 0x04;
    pub const GET_CAPABILITIES: u8 = 0x07;
    pub const SEND_DATA: u8 = 0x13;
    pub const GET_VERSION: u8 = 0x15;
    pub const MEMORY_GET_ID: u8 = 0x20;
    pub const GET_NODE_PROTOCOL_INFO: u8 = 0x41;
    pub const APPLICATION_UPDATE: u8 = 0x49;
    pub const ADD_NODE_TO_NETWORK: u8 = 0x4A;
    pub const REMOVE_NODE_FROM_NETWORK: u8 = 0x4B;
    pub const REQUEST_NODE_INFO: u8 = 0x60;
    /// The bridge controller library's variant of [`APPLICATION_COMMAND_HANDLER`].
    pub const BRIDGE_APPLICATION_COMMAND_HANDLER: u8 = 0xA8;
}

/// Adding and removing nodes: the stick listens for a device whose inclusion (or exclusion) button
/// is pressed, and reports each step as a request with the same function.
pub mod pairing {
    /// Any kind of node, at full power, found through the whole network.
    pub const START: u8 = 0x01 | 0x80 | 0x40;
    pub const STOP: u8 = 0x05;
}

/// AddNodeToNetwork or RemoveNodeFromNetwork: `mode`, then the callback ID its steps carry (0 for
/// none, as for the last stop).
pub fn pairing(mode: u8, callback: u8) -> Vec<u8> {
    vec![mode, callback]
}

/// A step of adding or removing a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The stick is listening.
    Ready,
    /// A device pressed its button.
    Found,
    /// The stick is adding (or removing) this node; a controller if `controller`.
    Busy {
        controller: bool,
    },
    /// Added at the protocol level: the stick waits to be stopped.
    ProtocolDone,
    Done,
    Failed,
    Other(u8),
}

impl Step {
    pub fn from_byte(b: u8) -> Self {
        match b {
            0x01 => Self::Ready,
            0x02 => Self::Found,
            0x03 => Self::Busy { controller: false },
            0x04 => Self::Busy { controller: true },
            0x05 => Self::ProtocolDone,
            0x06 => Self::Done,
            0x07 => Self::Failed,
            other => Self::Other(other),
        }
    }
}

/// Transmit options for SendData: ask for an ACK from the node, let the stick find a route, and
/// let it explore for one when the known routes fail.
pub const TX_OPTIONS: u8 = 0x01 | 0x04 | 0x20;

/// The payload of a SendData request: `cmd` (a command class message) for `node`. `callback` is
/// echoed in the transmit result; 0 means none is wanted.
pub fn send_data(node: u8, cmd: &[u8], callback: u8) -> Vec<u8> {
    let cmd = &cmd[..cmd.len().min(MAX_COMMAND)];
    let mut out = Vec::with_capacity(cmd.len() + 4);
    out.push(node);
    out.push(u8::try_from(cmd.len()).unwrap_or(u8::MAX));
    out.extend_from_slice(cmd);
    out.push(TX_OPTIONS);
    out.push(callback);
    out
}

/// The longest command a frame carries; Z-Wave frames are shorter still (46 bytes at 9.6 kbit/s,
/// more at 40 and 100), so real commands are far below this.
pub const MAX_COMMAND: usize = 200;

/// The protocol library on the stick: "Z-Wave 4.54", and what kind it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub library: String,
    /// 1 static controller, 2 controller, 7 bridge controller, …
    pub library_type: u8,
}

pub fn parse_version(p: &[u8]) -> Option<Version> {
    let (&library_type, text) = p.split_last()?;
    let text = text.split(|b| *b == 0).next().unwrap_or_default();
    Some(Version {
        library: String::from_utf8_lossy(text).trim().to_string(),
        library_type,
    })
}

/// MemoryGetId: the network's home ID and the stick's own node ID.
pub fn parse_memory_id(p: &[u8]) -> Option<(u32, u8)> {
    let home = u32::from_be_bytes(p.get(..4)?.try_into().ok()?);
    Some((home, *p.get(4)?))
}

/// The stick's manufacturer, product type and product ID, from GetCapabilities.
pub fn parse_capabilities(p: &[u8]) -> Option<(u16, u16, u16)> {
    let word = |i: usize| Some(u16::from_be_bytes([*p.get(i)?, *p.get(i + 1)?]));
    Some((word(2)?, word(4)?, word(6)?))
}

/// GetInitData: the IDs of every node in the network, the stick's own included.
pub fn parse_init_data(p: &[u8]) -> Option<Vec<u8>> {
    let len = usize::from(*p.get(2)?);
    let mask = p.get(3..3 + len)?;
    Some(nodes_in(mask))
}

/// Node IDs from a bitmask: bit 0 of the first byte is node 1.
pub fn nodes_in(mask: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, byte) in mask.iter().enumerate() {
        for bit in 0..8 {
            if byte >> bit & 1 == 1
                && let Ok(id) = u8::try_from(i * 8 + bit + 1)
            {
                out.push(id);
            }
        }
    }
    out
}

/// What the stick remembers about a node: GetNodeProtocolInfo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProtocolInfo {
    /// Always listening (mains powered); otherwise it sleeps and wakes up now and then.
    pub listening: bool,
    /// Frequently listening (FLiRS: locks, thermostats): reachable with a wake-up beam.
    pub flirs: bool,
    pub basic: u8,
    pub generic: u8,
    pub specific: u8,
}

pub fn parse_protocol_info(p: &[u8]) -> Option<ProtocolInfo> {
    let (cap, security) = (*p.first()?, *p.get(1)?);
    let generic = *p.get(4)?;
    // A node the stick does not know comes back all zero.
    if generic == 0 {
        return None;
    }
    Some(ProtocolInfo {
        listening: cap & 0x80 != 0,
        flirs: security & 0x60 != 0,
        basic: *p.get(3)?,
        generic,
        specific: *p.get(5)?,
    })
}

/// How a SendData ended, from the stick's transmit report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxStatus {
    Ok,
    /// The node did not answer: asleep, out of range or unplugged.
    NoAck,
    Fail,
    Other(u8),
}

impl TxStatus {
    pub fn from_byte(b: u8) -> Self {
        match b {
            0 => Self::Ok,
            1 => Self::NoAck,
            2 => Self::Fail,
            other => Self::Other(other),
        }
    }
}

/// A request the stick sends on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unsolicited {
    /// A command class message from a node.
    Command { node: u8, cmd: Vec<u8> },
    /// A node's node information frame: its device class and the command classes it supports.
    NodeInfo {
        node: u8,
        basic: u8,
        generic: u8,
        specific: u8,
        /// Supported command classes (those before the 0xEF mark; after it are the ones it
        /// controls).
        ccs: Vec<u8>,
    },
    /// A RequestNodeInfo got no answer.
    NodeInfoFailed,
    /// The result of a SendData.
    Transmitted { callback: u8, status: TxStatus },
    /// A step of adding (`adding`) or removing a node. `node` is 0 where the step names none; a
    /// node being added also brings its node information.
    Pairing {
        adding: bool,
        step: Step,
        node: u8,
        generic: u8,
        specific: u8,
        ccs: Vec<u8>,
    },
    /// Anything else: function and payload.
    Other { func: u8, payload: Vec<u8> },
}

pub fn parse_request(func: u8, p: &[u8]) -> Unsolicited {
    let other = || Unsolicited::Other {
        func,
        payload: p.to_vec(),
    };
    match func {
        func::APPLICATION_COMMAND_HANDLER => command(p.get(1).copied(), p.get(2..)),
        // Receive status, destination, source, length, command.
        func::BRIDGE_APPLICATION_COMMAND_HANDLER => command(p.get(2).copied(), p.get(3..)),
        func::APPLICATION_UPDATE => match p.first() {
            // Node info received.
            Some(0x84) => {
                let (Some(&node), Some(&len)) = (p.get(1), p.get(2)) else {
                    return other();
                };
                let info = p.get(3..3 + usize::from(len)).unwrap_or(&p[p.len()..]);
                if info.len() < 3 {
                    return other();
                }
                let ccs = info[3..]
                    .iter()
                    .copied()
                    .take_while(|c| *c != 0xEF)
                    .collect();
                Unsolicited::NodeInfo {
                    node,
                    basic: info[0],
                    generic: info[1],
                    specific: info[2],
                    ccs,
                }
            }
            Some(0x81) => Unsolicited::NodeInfoFailed,
            _ => other(),
        },
        func::ADD_NODE_TO_NETWORK | func::REMOVE_NODE_FROM_NETWORK => {
            // Callback, status, node, length, basic, generic, specific, command classes.
            let Some(&status) = p.get(1) else {
                return other();
            };
            let len = p.get(3).map_or(0, |l| usize::from(*l));
            let info = p.get(4..4 + len).unwrap_or(&[]);
            Unsolicited::Pairing {
                adding: func == func::ADD_NODE_TO_NETWORK,
                step: Step::from_byte(status),
                node: p.get(2).copied().unwrap_or(0),
                generic: info.get(1).copied().unwrap_or(0),
                specific: info.get(2).copied().unwrap_or(0),
                ccs: info
                    .get(3..)
                    .unwrap_or(&[])
                    .iter()
                    .copied()
                    .take_while(|c| *c != 0xEF)
                    .collect(),
            }
        }
        func::SEND_DATA => match (p.first(), p.get(1)) {
            (Some(&callback), Some(&status)) => Unsolicited::Transmitted {
                callback,
                status: TxStatus::from_byte(status),
            },
            _ => other(),
        },
        _ => other(),
    }
}

/// `node, length, command…` (anything after the command, such as RSSI, is ignored).
fn command(node: Option<u8>, rest: Option<&[u8]>) -> Unsolicited {
    let (Some(node), Some(rest)) = (node, rest) else {
        return Unsolicited::Other {
            func: func::APPLICATION_COMMAND_HANDLER,
            payload: Vec::new(),
        };
    };
    let len = rest.first().map_or(0, |l| usize::from(*l));
    let cmd = rest
        .get(1..1 + len)
        .unwrap_or(rest.get(1..).unwrap_or_default());
    Unsolicited::Command {
        node,
        cmd: cmd.to_vec(),
    }
}
