//! Device profiles: which registers a device has and what they mean.
//!
//! A profile is a TOML file (built in, see `builtin`, with the `toml` feature) or a list of
//! registers in a config, in the same format. The Modbus plugin uses it to poll through a
//! Modbus TCP gateway, and PLC nodes use it to poll their own RS-485 bus: the server sends the
//! node the resolved registers ([`Resolved`]) as JSON. Registers are numbered as the device's manual
//! numbers them; `offset` turns that into protocol addresses (`address = register + offset`),
//! because manuals disagree on counting from 0 or 1.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{Response, Table};

/// The profiles that ship with enbygg.
#[cfg(feature = "toml")]
pub const BUILTIN: &[(&str, &str)] = &[(
    "systemair-residential",
    include_str!("../profiles/systemair-residential.toml"),
)];

#[cfg(feature = "toml")]
pub fn builtin(name: &str) -> Option<&'static str> {
    BUILTIN.iter().find(|(n, _)| *n == name).map(|(_, t)| *t)
}

#[cfg(feature = "toml")]
pub fn builtin_names() -> String {
    BUILTIN
        .iter()
        .map(|(n, _)| *n)
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub name: String,
    #[serde(default)]
    pub manufacturer: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    /// Protocol address = register number + offset.
    #[serde(default)]
    pub offset: i32,
    /// Most registers (or bits ÷ 16) one read asks for. Old devices like small reads.
    #[serde(default = "default_max_block")]
    pub max_block: u16,
    /// Unused registers a read may span to join two blocks.
    #[serde(default = "default_max_gap")]
    pub max_gap: u16,
    #[serde(default)]
    pub identify: Option<Identify>,
    #[serde(default, rename = "register")]
    pub registers: Vec<RegisterDef>,
    /// Free text for people reading the file.
    #[serde(default)]
    pub notes: Option<String>,
}

fn default_max_block() -> u16 {
    32
}

fn default_max_gap() -> u16 {
    4
}

/// A register that names the model, read once before polling starts.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identify {
    pub register: u16,
    #[serde(default)]
    pub table: TableName,
    /// Value → model name.
    #[serde(default)]
    pub values: BTreeMap<String, String>,
    /// Registers holding the firmware version's parts, shown as `a.b.c`.
    #[serde(default)]
    pub version: Vec<u16>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TableName {
    #[default]
    Holding,
    Input,
    Coil,
    Discrete,
}

impl TableName {
    pub fn table(self) -> Table {
        match self {
            TableName::Holding => Table::Holding,
            TableName::Input => Table::Input,
            TableName::Coil => Table::Coils,
            TableName::Discrete => Table::DiscreteInputs,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValueType {
    #[default]
    U16,
    I16,
    U32,
    I32,
    F32,
}

impl ValueType {
    pub fn words(self) -> u16 {
        match self {
            ValueType::U16 | ValueType::I16 => 1,
            _ => 2,
        }
    }
}

/// One value of the device, and the entity it becomes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisterDef {
    pub key: String,
    pub name: String,
    pub register: u16,
    #[serde(default)]
    pub table: TableName,
    #[serde(default, rename = "type")]
    pub ty: ValueType,
    /// For 32-bit types: low word first.
    #[serde(default, skip_serializing_if = "is_false")]
    pub swap_words: bool,
    /// value = raw × scale + add.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub add: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_class: Option<String>,
    /// `measurement` (default for numbers), `total` or `total_increasing`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_class: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precision: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Raw value → text. With `writable`, the entity is a select of these options.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub values: BTreeMap<String, String>,
    /// One bit of a register (0 = least significant): a binary sensor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bit: Option<u8>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub invert: bool,
    /// May enbygg write it? Selects (with `values`) and coils (switches) only.
    #[serde(default, skip_serializing_if = "is_false")]
    pub writable: bool,
    /// Writing it is saved in the device's EEPROM or flash, which wears out: refused unless
    /// the config says `allow_persistent_writes = true`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub persistent: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub diagnostic: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// What a register becomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    Number,
    Text,
    Select,
    Binary,
    Switch,
}

impl RegisterDef {
    pub fn shape(&self) -> Shape {
        let bits = matches!(self.table, TableName::Coil | TableName::Discrete);
        if bits && self.writable {
            Shape::Switch
        } else if bits || self.bit.is_some() {
            Shape::Binary
        } else if !self.values.is_empty() {
            if self.writable {
                Shape::Select
            } else {
                Shape::Text
            }
        } else {
            Shape::Number
        }
    }

    /// Registers (or bits) it occupies.
    pub fn width(&self) -> u16 {
        match self.table {
            TableName::Coil | TableName::Discrete => 1,
            _ if self.bit.is_some() => 1,
            _ => self.ty.words(),
        }
    }

    /// The options of a select, in raw-value order.
    pub fn options(&self) -> Vec<(i64, String)> {
        let mut v: Vec<(i64, String)> = self
            .values
            .iter()
            .filter_map(|(k, name)| Some((k.trim().parse().ok()?, name.clone())))
            .collect();
        v.sort();
        v
    }

    /// Turn the words read into a number (before `values` lookup).
    pub fn raw(&self, words: &[u16]) -> Option<f64> {
        let w0 = *words.first()?;
        let pair = || -> Option<u32> {
            let w1 = *words.get(1)?;
            let (hi, lo) = if self.swap_words { (w1, w0) } else { (w0, w1) };
            Some((u32::from(hi) << 16) | u32::from(lo))
        };
        Some(match self.ty {
            ValueType::U16 => f64::from(w0),
            ValueType::I16 => f64::from(w0 as i16),
            ValueType::U32 => f64::from(pair()?),
            ValueType::I32 => f64::from(pair()? as i32),
            ValueType::F32 => f64::from(f32::from_bits(pair()?)),
        })
    }

    /// The value shown: raw × scale + add, rounded to drop float noise.
    pub fn scaled(&self, raw: f64) -> f64 {
        let v = raw * self.scale.unwrap_or(1.0) + self.add.unwrap_or(0.0);
        (v * 1e6).round() / 1e6
    }
}

/// Parse a profile file.
#[cfg(feature = "toml")]
pub fn parse(text: &str) -> Result<Profile, String> {
    toml::from_str(text).map_err(|e| e.to_string())
}

/// Check a set of registers before anything is read: one clear message per mistake.
pub fn validate(registers: &[RegisterDef], offset: i32) -> Result<(), String> {
    let mut keys = BTreeSet::new();
    for r in registers {
        let at = format!("register `{}` ({})", r.key, r.register);
        if r.key.trim().is_empty() || !r.key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(format!(
                "{at}: `key` must be letters, digits and _ (it becomes the entity id)"
            ));
        }
        if !keys.insert(r.key.as_str()) {
            return Err(format!("{at}: the key `{}` is used twice", r.key));
        }
        let address = i64::from(r.register) + i64::from(offset);
        if !(0..=i64::from(u16::MAX) - i64::from(r.width()) + 1).contains(&address) {
            return Err(format!(
                "{at}: with offset {offset} the protocol address is {address}, outside 0–65535"
            ));
        }
        if let Some(b) = r.bit {
            if b > 15 {
                return Err(format!("{at}: `bit` must be 0–15"));
            }
            if matches!(r.table, TableName::Coil | TableName::Discrete) {
                return Err(format!(
                    "{at}: coils and discrete inputs are single bits already"
                ));
            }
        }
        if r.values.keys().any(|k| k.trim().parse::<i64>().is_err()) {
            return Err(format!("{at}: the keys of `values` must be whole numbers"));
        }
        if r.writable {
            match r.shape() {
                Shape::Select | Shape::Switch => {}
                _ if r.bit.is_some() => {
                    return Err(format!(
                        "{at}: writing single bits of a register is not supported"
                    ));
                }
                _ => {
                    return Err(format!(
                        "{at}: only registers with `values` (a select) or coils (a switch) can \
                         be writable for now"
                    ));
                }
            }
            if r.table == TableName::Input {
                return Err(format!("{at}: input registers are read-only"));
            }
            if r.ty != ValueType::U16 && r.ty != ValueType::I16 {
                return Err(format!(
                    "{at}: only 16-bit registers can be writable for now"
                ));
            }
        }
        if let Some(c) = &r.state_class
            && !matches!(c.as_str(), "measurement" | "total" | "total_increasing")
        {
            return Err(format!(
                "{at}: `state_class` is measurement, total or total_increasing, not `{c}`"
            ));
        }
    }
    Ok(())
}

/// A run of registers read with one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub table: Table,
    /// Protocol address.
    pub address: u16,
    pub count: u16,
    /// Indexes into the register list.
    pub members: Vec<usize>,
}

/// Group registers into as few reads as the limits allow.
pub fn plan(registers: &[RegisterDef], offset: i32, max_block: u16, max_gap: u16) -> Vec<Block> {
    let max_block = max_block.clamp(1, 125);
    let mut spans: Vec<(Table, u16, u16, usize)> = registers
        .iter()
        .enumerate()
        .filter_map(|(i, r)| {
            let a = u16::try_from(i64::from(r.register) + i64::from(offset)).ok()?;
            Some((r.table.table(), a, r.width(), i))
        })
        .collect();
    spans.sort_by_key(|&(t, a, w, i)| (t, a, w, i));
    let mut blocks: Vec<Block> = Vec::new();
    for (table, address, width, i) in spans {
        // Bits are cheap: allow 16 bits per register of the block size.
        let limit = if table.is_bits() {
            max_block.saturating_mul(16).min(table.max_read())
        } else {
            max_block
        };
        let end = u32::from(address) + u32::from(width);
        if let Some(b) = blocks.last_mut()
            && b.table == table
        {
            let b_end = u32::from(b.address) + u32::from(b.count);
            let gap = u32::from(address).saturating_sub(b_end);
            let new_count = end.max(b_end) - u32::from(b.address);
            if gap <= u32::from(max_gap) && new_count <= u32::from(limit) {
                b.count = new_count as u16;
                b.members.push(i);
                continue;
            }
        }
        blocks.push(Block {
            table,
            address,
            count: width,
            members: vec![i],
        });
    }
    blocks
}

/// A device's registers, ready to poll: a profile with a config's changes applied, checked.
/// This is also what the server sends a PLC node for each device on its bus.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Resolved {
    pub registers: Vec<RegisterDef>,
    pub offset: i32,
    pub max_block: u16,
    pub max_gap: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identify: Option<Identify>,
}

impl Resolved {
    /// `profile` (if any), then `extra` registers (a key the profile has replaces its
    /// register), then an `offset` override; checked with [`validate`], and refused if a
    /// writable register writes to EEPROM unless `allow_persistent`.
    pub fn new(
        profile: Option<&Profile>,
        extra: Vec<RegisterDef>,
        offset: Option<i32>,
        allow_persistent: bool,
    ) -> Result<Self, String> {
        let mut registers = profile.map(|p| p.registers.clone()).unwrap_or_default();
        let keys: BTreeSet<String> = extra.iter().map(|r| r.key.clone()).collect();
        registers.retain(|r| !keys.contains(&r.key));
        registers.extend(extra);
        let offset = offset.or(profile.map(|p| p.offset)).unwrap_or(0);
        if registers.is_empty() {
            return Err("nothing to read: give a profile or a list of registers".into());
        }
        validate(&registers, offset)?;
        if !allow_persistent && let Some(r) = registers.iter().find(|r| r.writable && r.persistent)
        {
            return Err(format!(
                "`{}` is writable, but the device saves every write to its EEPROM, which wears \
                 out; set `allow_persistent_writes = true` to allow it, or drop `writable`",
                r.key
            ));
        }
        Ok(Self {
            registers,
            offset,
            max_block: profile.map_or_else(default_max_block, |p| p.max_block),
            max_gap: profile.map_or_else(default_max_gap, |p| p.max_gap),
            identify: profile.and_then(|p| p.identify.clone()),
        })
    }

    /// The reads that cover every register.
    pub fn plan(&self) -> Vec<Block> {
        plan(&self.registers, self.offset, self.max_block, self.max_gap)
    }

    /// The protocol address of a register number.
    pub fn address(&self, register: u16) -> Option<u16> {
        u16::try_from(i64::from(register) + i64::from(self.offset)).ok()
    }
}

/// One register's value, from a read.
#[derive(Debug, Clone, PartialEq)]
pub enum Reading {
    /// A coil, discrete input or register bit, after `invert`.
    On(bool),
    /// A number, scaled.
    Number(f64),
    /// A register with named values: the raw value, to look up in `values`.
    Raw(i64),
}

/// The value of register `def` in the answer `r` to the read `block` (whose address is the
/// protocol address `block.address`), if the answer holds it.
pub fn reading(
    def: &RegisterDef,
    address: u16,
    block: &Block,
    r: &Response<'_>,
) -> Option<Reading> {
    let at = usize::from(address.checked_sub(block.address)?);
    match r {
        Response::Bits(bits) => bits.get(at).map(|on| Reading::On(on != def.invert)),
        Response::Registers(words) => {
            let w: Vec<u16> = (at..at + usize::from(def.ty.words()))
                .filter_map(|j| words.get(j))
                .collect();
            if let Some(bit) = def.bit {
                return w
                    .first()
                    .map(|v| Reading::On(((v >> bit) & 1 == 1) != def.invert));
            }
            let raw = def.raw(&w)?;
            Some(match def.shape() {
                Shape::Text | Shape::Select => Reading::Raw(raw as i64),
                _ => Reading::Number(def.scaled(raw)),
            })
        }
        Response::Written => None,
    }
}
