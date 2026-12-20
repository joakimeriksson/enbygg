//! Device profiles: which registers a device has and what they mean.
//!
//! A profile is a TOML file (built in, see [`builtin`]) or the `[[plugin.register]]` lists of
//! the plugin's config, in the same format. Registers are numbered as the device's manual
//! numbers them; `offset` turns that into protocol addresses (`address = register + offset`),
//! because manuals disagree on counting from 0 or 1.

use std::collections::BTreeMap;

use enbygg_modbus::Table;
use serde::Deserialize;

/// The profiles that ship with the plugin.
pub const BUILTIN: &[(&str, &str)] = &[(
    "systemair-residential",
    include_str!("../profiles/systemair-residential.toml"),
)];

pub fn builtin(name: &str) -> Option<&'static str> {
    BUILTIN.iter().find(|(n, _)| *n == name).map(|(_, t)| *t)
}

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
#[derive(Debug, Clone, Deserialize)]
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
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
#[derive(Debug, Clone, Deserialize)]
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
    #[serde(default)]
    pub swap_words: bool,
    /// value = raw × scale + add.
    #[serde(default)]
    pub scale: Option<f64>,
    #[serde(default)]
    pub add: Option<f64>,
    #[serde(default)]
    pub unit: Option<String>,
    #[serde(default)]
    pub device_class: Option<String>,
    /// `measurement` (default for numbers), `total` or `total_increasing`.
    #[serde(default)]
    pub state_class: Option<String>,
    #[serde(default)]
    pub precision: Option<u8>,
    #[serde(default)]
    pub icon: Option<String>,
    /// Raw value → text. With `writable`, the entity is a select of these options.
    #[serde(default)]
    pub values: BTreeMap<String, String>,
    /// One bit of a register (0 = least significant): a binary sensor.
    #[serde(default)]
    pub bit: Option<u8>,
    #[serde(default)]
    pub invert: bool,
    /// May enbygg write it? Selects (with `values`) and coils (switches) only.
    #[serde(default)]
    pub writable: bool,
    /// Writing it is saved in the device's EEPROM or flash, which wears out: refused unless
    /// the config says `allow_persistent_writes = true`.
    #[serde(default)]
    pub persistent: bool,
    #[serde(default)]
    pub diagnostic: bool,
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
pub fn parse(text: &str) -> Result<Profile, String> {
    toml::from_str(text).map_err(|e| e.to_string())
}

/// Check a set of registers before anything is read: one clear message per mistake.
pub fn validate(registers: &[RegisterDef], offset: i32) -> Result<(), String> {
    let mut keys = std::collections::BTreeSet::new();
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
