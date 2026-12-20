//! Entity ids, checked the way Home Assistant checks them, and the slugs they are made from.
//! No dependencies beyond serde, so the rules engine can use them in a browser too.

//! Validated entity ids (`light.kitchen`).

use std::borrow::Borrow;
use std::fmt;
use std::sync::Arc;

use serde::{Serialize, Serializer};

/// A valid entity id, cheap to clone. Rules follow HA's `valid_entity_id`: lowercase `[a-z0-9_]`
/// on both sides of one `.`, no part starting or ending with `_`, no `__` in the domain.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EntityId(Arc<str>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidEntityId(pub String);

impl fmt::Display for InvalidEntityId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Invalid entity ID: {}", self.0)
    }
}

impl std::error::Error for InvalidEntityId {}

fn valid_part(p: &str) -> bool {
    !p.is_empty()
        && !p.starts_with('_')
        && !p.ends_with('_')
        && p.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

impl EntityId {
    pub fn parse(s: &str) -> Result<Self, InvalidEntityId> {
        match s.split_once('.') {
            Some((domain, object))
                if valid_part(domain) && !domain.contains("__") && valid_part(object) =>
            {
                Ok(Self(Arc::from(s)))
            }
            _ => Err(InvalidEntityId(s.to_string())),
        }
    }

    /// `domain.slugify(name)`, which is always valid when `name` has at least one ASCII
    /// letter or digit; otherwise `domain.unnamed`.
    pub fn from_parts(domain: &str, name: &str) -> Result<Self, InvalidEntityId> {
        let slug = slugify(name);
        let object = if slug.is_empty() { "unnamed" } else { &slug };
        Self::parse(&format!("{domain}.{object}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn domain(&self) -> &str {
        self.0.split_once('.').map_or("", |(d, _)| d)
    }

    pub fn object_id(&self) -> &str {
        self.0.split_once('.').map_or("", |(_, o)| o)
    }
}

/// ASCII for common accented Latin letters (HA's `slugify` transliterates via `unidecode`).
fn transliterate(c: char) -> Option<&'static str> {
    Some(match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' => "a",
        'æ' => "ae",
        'ç' | 'č' | 'ć' => "c",
        'ð' | 'ď' => "d",
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ě' => "e",
        'ì' | 'í' | 'î' | 'ï' => "i",
        'ł' => "l",
        'ñ' | 'ń' | 'ň' => "n",
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ő' => "o",
        'œ' => "oe",
        'ř' => "r",
        'ß' => "ss",
        'š' | 'ś' => "s",
        'ť' => "t",
        'þ' => "th",
        'ù' | 'ú' | 'û' | 'ü' | 'ů' | 'ű' => "u",
        'ý' | 'ÿ' => "y",
        'ž' | 'ź' | 'ż' => "z",
        _ => return None,
    })
}

/// HA's `slugify`: lowercase, common accented letters transliterated, runs of anything else
/// become one `_`, trimmed.
pub fn slugify(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut sep = false;
    for c in s.chars().flat_map(char::to_lowercase) {
        let ascii = if c.is_ascii_alphanumeric() {
            Some(c.encode_utf8(&mut [0; 4]).to_string())
        } else {
            transliterate(c).map(str::to_string)
        };
        match ascii {
            Some(a) => {
                if sep && !out.is_empty() {
                    out.push('_');
                }
                sep = false;
                out.push_str(&a);
            }
            None => sep = true,
        }
    }
    out
}

impl fmt::Display for EntityId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for EntityId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", &*self.0)
    }
}

impl Borrow<str> for EntityId {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for EntityId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Serialize for EntityId {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_like_ha() {
        for ok in ["light.kitchen", "sensor.temp_2", "a.b", "light.1"] {
            assert!(EntityId::parse(ok).is_ok(), "{ok}");
        }
        for bad in [
            "light",
            "light.",
            ".x",
            "Light.x",
            "light.x_",
            "light._x",
            "li__ght.x",
            "a.b.c",
            "light.kök",
        ] {
            assert!(EntityId::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn parts() {
        let id = EntityId::parse("light.kitchen").unwrap();
        assert_eq!(id.domain(), "light");
        assert_eq!(id.object_id(), "kitchen");
    }

    #[test]
    fn slugs() {
        assert_eq!(slugify("Living Room Lamp"), "living_room_lamp");
        assert_eq!(slugify("  Hall -- Light!! "), "hall_light");
        assert_eq!(
            EntityId::from_parts("light", "Kök Ö-lampa")
                .unwrap()
                .as_str(),
            "light.kok_o_lampa"
        );
        assert_eq!(
            EntityId::from_parts("light", "!!").unwrap().as_str(),
            "light.unnamed"
        );
    }
}
