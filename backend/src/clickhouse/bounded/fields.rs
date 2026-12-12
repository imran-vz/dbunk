//! Keep wire numbers as text. Deserializing a generic JSON value first loses
//! precision for Decimal and UInt256, and changes duplicate Map keys and order.
use serde::{
    de::{Error, SeqAccess, Visitor},
    Deserialize, Deserializer,
};
use serde_json::value::RawValue;
use std::fmt;

pub(super) const MAX_WIDTH: usize = 16_384;
pub(super) struct Fields(pub Vec<Option<String>>);

impl<'de> Deserialize<'de> for Fields {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Row;
        impl<'de> Visitor<'de> for Row {
            type Value = Fields;
            fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str("one ClickHouse compact row")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Fields, A::Error> {
                let mut fields = Vec::new();
                while let Some(cell) = seq.next_element::<&RawValue>()? {
                    // Keep one sentinel beyond the limit so the caller can
                    // distinguish a wide row from an explicit text format.
                    if fields.len() > MAX_WIDTH {
                        continue;
                    }
                    let raw = cell.get();
                    fields.push(match raw {
                        "null" => None,
                        text if text.starts_with('"') => {
                            Some(serde_json::from_str(text).map_err(A::Error::custom)?)
                        }
                        _ => Some(raw.to_owned()),
                    });
                }
                Ok(Fields(fields))
            }
        }
        deserializer.deserialize_seq(Row)
    }
}
