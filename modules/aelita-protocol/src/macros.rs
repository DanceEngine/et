use std::borrow::Cow;
use std::fmt::{self, Formatter};

use serde::{
    Deserialize, Deserializer,
    de::{self, Visitor},
};

pub(crate) struct BorrowedKey<'de>(pub(crate) Cow<'de, str>);

impl<'de> Deserialize<'de> for BorrowedKey<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct KeyVisitor;
        impl<'de> Visitor<'de> for KeyVisitor {
            type Value = BorrowedKey<'de>;
            fn expecting(&self, f: &mut Formatter<'_>) -> fmt::Result {
                f.write_str("a header name string")
            }
            fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
                Ok(BorrowedKey(Cow::Borrowed(v)))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(BorrowedKey(Cow::Owned(v.to_owned())))
            }
            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(BorrowedKey(Cow::Owned(v)))
            }
        }
        deserializer.deserialize_str(KeyVisitor)
    }
}

macro_rules! define_open_string_enum {
    ($( $(#[$meta:meta])* $vis:vis enum $name:ident { $( $variant:ident => $wire:literal ),+ $(,)? } )+) => {
        $(
            $(#[$meta])*
            #[derive(Debug, Clone, PartialEq, Eq, Hash)]
            $vis enum $name { $($variant,)+ Unknown(String) }

            impl $name {
                #[must_use]
                pub fn as_str(&self) -> &str {
                    match self {
                        $(Self::$variant => $wire,)+
                        Self::Unknown(value) => value.as_str(),
                    }
                }
            }

            impl std::fmt::Display for $name {
                fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str(self.as_str())
                }
            }

            impl<'de> serde::Deserialize<'de> for $name {
                fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                    use std::fmt::{self, Formatter};
                    use serde::de::{self, Visitor};

                    struct EnumVisitor;
                    impl Visitor<'_> for EnumVisitor {
                        type Value = $name;
                        fn expecting(&self, f: &mut Formatter<'_>) -> fmt::Result { f.write_str("a string") }
                        fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                            Ok(match v { $($wire => $name::$variant,)+ _ => $name::Unknown(v.to_owned()) })
                        }
                        fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                            Ok(match v.as_str() { $($wire => $name::$variant,)+ _ => $name::Unknown(v) })
                        }
                    }
                    deserializer.deserialize_str(EnumVisitor)
                }
            }

            impl serde::Serialize for $name {
                fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                    serializer.serialize_str(self.as_str())
                }
            }
        )+
    };
}

macro_rules! wire_structs {
    (@emit [$($derives:tt)*]) => {};
    (
        @emit [$($derives:tt)*]
        $(#[$meta:meta])* $vis:vis struct $name:ident {
            $( $(#[$rmeta:meta])* $rfield:ident : $rty:ty , )*
            $( ? $(#[$ometa:meta])* $ofield:ident : $oty:ty , )*
        }
        $($rest:tt)*
    ) => {
        #[derive($($derives)*)]
        $(#[$meta])*
        $vis struct $name {
            $( $(#[$rmeta])* pub $rfield: $rty, )*
            $( $(#[$ometa])* #[serde(default, skip_serializing_if = "Option::is_none")] pub $ofield: Option<$oty>, )*
        }
        $crate::macros::wire_structs!(@emit [$($derives)*] $($rest)*);
    };
    (@no_eq $($rest:tt)*) => {
        $crate::macros::wire_structs!(@emit [Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize] $($rest)*);
    };
    ($($rest:tt)*) => {
        $crate::macros::wire_structs!(@emit [Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize] $($rest)*);
    };
}

macro_rules! wire_tagged_enum {
    (
        @munch [$($hdr:tt)*] $vis:vis $name:ident [$($acc:tt)*]
        $(#[$vmeta:meta])* $variant:ident {
            $( $(#[$rmeta:meta])* $rfield:ident : $rty:ty , )*
            $( ? $(#[$ometa:meta])* $ofield:ident : $oty:ty , )*
        } $(, $($rest:tt)*)?
    ) => {
        $crate::macros::wire_tagged_enum!(@munch [$($hdr)*] $vis $name [
            $($acc)*
            $(#[$vmeta])* $variant {
                $( $(#[$rmeta])* $rfield: $rty, )*
                $( $(#[$ometa])* #[serde(default, skip_serializing_if = "Option::is_none")] $ofield: Option<$oty>, )*
            },
        ] $($($rest)*)?);
    };
    (
        @munch [$($hdr:tt)*] $vis:vis $name:ident [$($acc:tt)*]
        $(#[$vmeta:meta])* $variant:ident ( $ty:ty ) $(, $($rest:tt)*)?
    ) => {
        $crate::macros::wire_tagged_enum!(@munch [$($hdr)*] $vis $name [
            $($acc)* $(#[$vmeta])* $variant($ty),
        ] $($($rest)*)?);
    };
    (
        @munch [$($hdr:tt)*] $vis:vis $name:ident [$($acc:tt)*]
        $(#[$vmeta:meta])* $variant:ident $(, $($rest:tt)*)?
    ) => {
        $crate::macros::wire_tagged_enum!(@munch [$($hdr)*] $vis $name [
            $($acc)* $(#[$vmeta])* $variant,
        ] $($($rest)*)?);
    };
    (@munch [$($hdr:tt)*] $vis:vis $name:ident [$($acc:tt)*]) => {
        $($hdr)*
        $vis enum $name { $($acc)* #[serde(other)] Unknown }
    };
    (@no_eq $( $(#[$meta:meta])* $vis:vis enum $name:ident { $($body:tt)* } )+) => {
        $(
            $crate::macros::wire_tagged_enum!(@munch
                [ #[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)] $(#[$meta])* ]
                $vis $name [] $($body)*
            );
        )+
    };
    ($( $(#[$meta:meta])* $vis:vis enum $name:ident { $($body:tt)* } )+) => {
        $(
            $crate::macros::wire_tagged_enum!(@munch
                [ #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)] $(#[$meta])* ]
                $vis $name [] $($body)*
            );
        )+
    };
}

macro_rules! ci_headers {
    ($(#[$meta:meta])* $vis:vis struct $name:ident ($expecting:literal) { $( $field:ident => $wire:literal ),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Default, serde::Serialize, PartialEq, Eq)]
        $vis struct $name {
            $( #[serde(rename = $wire, skip_serializing_if = "Option::is_none")] pub $field: Option<String>, )+
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                use std::fmt::{self, Formatter};
                use serde::de::{IgnoredAny, MapAccess, Visitor};
                use $crate::macros::BorrowedKey;

                struct HeadersVisitor;
                impl<'de> Visitor<'de> for HeadersVisitor {
                    type Value = $name;
                    fn expecting(&self, f: &mut Formatter<'_>) -> fmt::Result { f.write_str($expecting) }
                    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                        let mut headers = $name::default();
                        while let Some(name) = map.next_key::<BorrowedKey<'de>>()? {
                            $(
                                if name.0.eq_ignore_ascii_case($wire) {
                                    headers.$field = map.next_value()?;
                                    continue;
                                }
                            )+
                            let _: IgnoredAny = map.next_value()?;
                        }
                        Ok(headers)
                    }
                }
                deserializer.deserialize_map(HeadersVisitor)
            }
        }
    };
}

pub(crate) fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

pub(crate) fn write_non_empty<'a>(out: &mut String, parts: impl Iterator<Item = &'a str> + Clone) {
    let (mut count, mut bytes) = (0_usize, 0_usize);
    for segment in parts.clone() {
        if !segment.is_empty() {
            count += 1;
            bytes += segment.len();
        }
    }
    out.clear();
    if count == 0 {
        return;
    }
    out.reserve(bytes + count - 1);
    for segment in parts {
        if !segment.is_empty() {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(segment);
        }
    }
}

pub(crate) use {ci_headers, define_open_string_enum, wire_structs, wire_tagged_enum};
