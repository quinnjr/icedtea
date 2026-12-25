//! The `hints` of a `Notify` call, read straight from the message.
//!
//! They are whatever an app put there. One that is unknown, or of another type
//! than it should be, is passed over: a mistake in one hint must not cost the
//! notification. And it is passed over without being built first. The general
//! way to read a dictionary of variants makes a value of every element, which
//! turns the bytes of one screenshot into gigabytes.

use std::fmt;

use icedtea_contract::Pixels;
use icedtea_contract::notifications::MAX_ICON_SIDE;
use icedtea_contract::pixels::ImageData;
use serde::Deserialize;
use serde::de::{Deserializer, Error as _, IgnoredAny, MapAccess, SeqAccess, Visitor};
use zbus::{Signature, Type};

/// The hints this daemon knows, of the notification spec's every version.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Hints {
    /// `image-data`, or 1.1's `image_data`, already scaled down; `None` as
    /// well when it was sent but no image can be made of it.
    pub image_data: Option<Pixels>,
    /// `icon_data`, from before 1.1, likewise.
    pub icon_data: Option<Pixels>,
    /// `image-path` and then 1.1's `image_path`.
    pub image_paths: [Option<String>; 2],
    pub urgency: Option<u8>,
    pub category: Option<String>,
    pub resident: bool,
    pub transient: bool,
}

impl Type for Hints {
    const SIGNATURE: &'static Signature =
        <std::collections::HashMap<String, zbus::Variant<'static>> as Type>::SIGNATURE;
}

impl<'de> Deserialize<'de> for Hints {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Dict;
        impl<'de> Visitor<'de> for Dict {
            type Value = Hints;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a dictionary of hints")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Hints, A::Error> {
                let mut hints = Hints::default();
                let mut old_image_data = None;
                while let Some(name) = map.next_key::<&str>()? {
                    let hint: Hint<'de> = map.next_value()?;
                    match name {
                        "image-data" => hints.image_data = hint.image(),
                        "image_data" => old_image_data = hint.image(),
                        "icon_data" => hints.icon_data = hint.image(),
                        "image-path" => hints.image_paths[0] = hint.text(),
                        "image_path" => hints.image_paths[1] = hint.text(),
                        "urgency" => {
                            hints.urgency = hint.number().and_then(|n| u8::try_from(n).ok());
                        }
                        "category" => hints.category = hint.text(),
                        "resident" => hints.resident = hint.flag(),
                        "transient" => hints.transient = hint.flag(),
                        _ => {}
                    }
                }
                hints.image_data = hints.image_data.or(old_image_data);
                Ok(hints)
            }
        }
        deserializer.deserialize_map(Dict)
    }
}

/// One hint's value, if it is of a type any hint has.
enum Hint<'a> {
    Text(&'a str),
    /// A number or a boolean: `notify-send` can send `transient` as either.
    Number(i64),
    Image(ImageData<'a>),
    Other,
}

impl Hint<'_> {
    fn text(self) -> Option<String> {
        match self {
            Hint::Text(text) => Some(text.to_owned()),
            _ => None,
        }
    }

    fn number(self) -> Option<i64> {
        match self {
            Hint::Number(number) => Some(number),
            _ => None,
        }
    }

    fn flag(self) -> bool {
        self.number().is_some_and(|number| number != 0)
    }

    fn image(self) -> Option<Pixels> {
        match self {
            Hint::Image(data) => Pixels::from_image_data(data, MAX_ICON_SIDE),
            _ => None,
        }
    }
}

impl<'de> Deserialize<'de> for Hint<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Variant;
        impl<'de> Visitor<'de> for Variant {
            type Value = Hint<'de>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a variant")
            }
            /// A variant is its value's signature, and then the value.
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Hint<'de>, A::Error> {
                fn value<'de, A: SeqAccess<'de>, T: Deserialize<'de>>(
                    seq: &mut A,
                ) -> Result<T, A::Error> {
                    let value = seq.next_element()?;
                    value.ok_or_else(|| A::Error::custom("a variant without a value"))
                }
                let signature: Signature = value(&mut seq)?;
                Ok(match signature {
                    Signature::Str => Hint::Text(value(&mut seq)?),
                    Signature::Bool => Hint::Number(value::<_, bool>(&mut seq)?.into()),
                    Signature::U8 => Hint::Number(value::<_, u8>(&mut seq)?.into()),
                    Signature::I16 => Hint::Number(value::<_, i16>(&mut seq)?.into()),
                    Signature::U16 => Hint::Number(value::<_, u16>(&mut seq)?.into()),
                    Signature::I32 => Hint::Number(value::<_, i32>(&mut seq)?.into()),
                    Signature::U32 => Hint::Number(value::<_, u32>(&mut seq)?.into()),
                    Signature::I64 => Hint::Number(value(&mut seq)?),
                    // One past `i64` is past every number a hint can be, too.
                    Signature::U64 => {
                        let number = value::<_, u64>(&mut seq)?;
                        Hint::Number(i64::try_from(number).unwrap_or(i64::MAX))
                    }
                    image if image == *<ImageData<'_> as Type>::SIGNATURE => {
                        Hint::Image(value(&mut seq)?)
                    }
                    _ => {
                        value::<_, IgnoredAny>(&mut seq)?;
                        Hint::Other
                    }
                })
            }
        }
        deserializer.deserialize_struct("Variant", &["signature", "value"], Variant)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use zbus::Variant;
    use zbus::wire::{LE, serialized::Context, to_bytes};

    fn read(hints: &[(&str, Variant<'_>)]) -> Hints {
        let sent: HashMap<&str, &Variant<'_>> = hints.iter().map(|(k, v)| (*k, v)).collect();
        let message = to_bytes(Context::new(LE, 0), &sent).expect("serializes");
        message.deserialize().expect("whatever they hold").0
    }

    fn image(level: u8, bits: i32) -> Variant<'static> {
        Variant::from((1i32, 1i32, 3i32, false, bits, 3i32, vec![level; 3]))
    }

    fn grey(level: u8) -> Option<Pixels> {
        Pixels::new(1, 1, vec![level, level, level, 255])
    }

    #[test]
    fn every_hint_is_read_under_every_name_it_has_had() {
        let all = read(&[
            ("image-data", image(1, 8)),
            ("image_data", image(2, 8)),
            ("icon_data", image(3, 8)),
            ("image-path", "/new.png".into()),
            ("image_path", "/old.png".into()),
            ("urgency", 2u8.into()),
            ("category", "email.arrived".into()),
            ("resident", true.into()),
            // As `notify-send -h int:transient:1` has it.
            ("transient", 1i32.into()),
        ]);
        let expected = Hints {
            image_data: grey(1),
            icon_data: grey(3),
            image_paths: [Some("/new.png".into()), Some("/old.png".into())],
            urgency: Some(2),
            category: Some("email.arrived".into()),
            resident: true,
            transient: true,
        };
        assert_eq!(all, expected);
        // Mutation check: drop the fallback to `image_data`.
        assert_eq!(read(&[("image_data", image(2, 8))]).image_data, grey(2));
        let unusable = [("image-data", image(1, 16)), ("image_data", image(2, 8))];
        assert_eq!(read(&unusable).image_data, grey(2));
        assert_eq!(read(&[]), Hints::default());
    }

    /// Mutation check: leave out `I64` or `U64`, or read a `u64` past `i64` as
    /// nothing.
    #[test]
    fn a_number_is_read_at_any_width() {
        for critical in [Variant::from(2i64), Variant::from(2u64)] {
            assert_eq!(read(&[("urgency", critical)]).urgency, Some(2));
        }
        for set in [Variant::from(1i64), Variant::from(u64::MAX)] {
            assert!(read(&[("transient", set)]).transient);
        }
        for out_of_range in [Variant::from(-1i64), Variant::from(u64::MAX)] {
            let hints = read(&[("urgency", out_of_range), ("category", "im".into())]);
            assert_eq!(hints.urgency, None);
            assert_eq!(hints.category.as_deref(), Some("im"));
        }
    }

    /// Whatever stands between two hints, the second is read.
    ///
    /// Mutation check: have `Hint::Other` leave its value unread.
    #[test]
    fn unknown_and_mistyped_hints_are_passed_over() {
        let nested: HashMap<&str, Variant<'_>> = HashMap::from([
            ("list", Variant::from(vec!["a", "b"])),
            ("pair", Variant::from((1u8, 2.5f64))),
            ("none", Variant::from(Vec::<u64>::new())),
        ]);
        let sent = |name| {
            read(&[
                (name, Variant::from(nested.clone())),
                ("x-variant", Variant::Variant(Box::new("inside".into()))),
                ("x-double", 1.5f64.into()),
                ("x-bytes", Variant::from(vec![7u8; 1000])),
                ("urgency", "very".into()),
                ("image-data", "not an image".into()),
                ("image-path", 7u32.into()),
                ("resident", image(1, 8)),
                ("category", "im".into()),
            ])
        };
        for name in ["x-nested", "transient", "icon_data"] {
            let expected = Hints {
                category: Some("im".into()),
                ..Hints::default()
            };
            assert_eq!(sent(name), expected, "{name}");
        }
    }
}
