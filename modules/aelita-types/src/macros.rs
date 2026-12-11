//! 内部序列化宏、构型宏与字符串处理辅助函数。

use std::fmt::{Display, Formatter, Result as FmtResult};

use serde::de::{Error as DeError, Visitor};
use serde::Deserializer;

pub(crate) fn deserialize_try_str<'de, D: Deserializer<'de>, T, E: Display>(
    deserializer: D,
    expecting: &'static str,
    parse: fn(&str) -> Result<T, E>,
) -> Result<T, D::Error> {
    struct TryStrVisitor<T, E>(&'static str, fn(&str) -> Result<T, E>);
    impl<T, E: Display> Visitor<'_> for TryStrVisitor<T, E> {
        type Value = T;
        fn expecting(&self, f: &mut Formatter<'_>) -> FmtResult {
            f.write_str(self.0)
        }
        fn visit_str<Err: DeError>(self, v: &str) -> Result<T, Err> {
            (self.1)(v).map_err(Err::custom)
        }
    }
    deserializer.deserialize_str(TryStrVisitor(expecting, parse))
}

/// 生成线格式结构体：`field?: T` 自动附加 `#[serde(default, skip_serializing_if = "Option::is_none")]`。
macro_rules! wire_struct {
    (@finish [$($header:tt)*] [$($out:tt)*]) => { $($header)* { $($out)* } };
    (@finish [$($header:tt)*] [$($out:tt)*] $(#[$fm:meta])* $fv:vis $fn:ident ? : $ft:ty $(, $($rest:tt)*)?) => {
        $crate::macros::wire_struct!(@finish [$($header)*] [
            $($out)* $(#[$fm])* #[serde(default, skip_serializing_if = "Option::is_none")] $fv $fn: Option<$ft>,
        ] $($($rest)*)?);
    };
    (@finish [$($header:tt)*] [$($out:tt)*] $(#[$fm:meta])* $fv:vis $fn:ident : $ft:ty $(, $($rest:tt)*)?) => {
        $crate::macros::wire_struct!(@finish [$($header)*] [$($out)* $(#[$fm])* $fv $fn: $ft,] $($($rest)*)?);
    };
    ($(#[$m:meta])* no_eq $v:vis struct $n:ident { $($b:tt)* }) => {
        $crate::macros::wire_struct!(@finish [$(#[$m])* #[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)] $v struct $n] [] $($b)*);
    };
    ($(#[$m:meta])* $v:vis struct $n:ident { $($b:tt)* }) => {
        $crate::macros::wire_struct!(@finish [$(#[$m])* #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)] $v struct $n] [] $($b)*);
    };
}

macro_rules! wire_structs {
    () => {};
    ($(#[$m:meta])* no_eq $v:vis struct $n:ident { $($b:tt)* } $($r:tt)*) => {
        $crate::macros::wire_struct!($(#[$m])* no_eq $v struct $n { $($b)* });
        $crate::macros::wire_structs!($($r)*);
    };
    ($(#[$m:meta])* $v:vis struct $n:ident { $($b:tt)* } $($r:tt)*) => {
        $crate::macros::wire_struct!($(#[$m])* $v struct $n { $($b)* });
        $crate::macros::wire_structs!($($r)*);
    };
}

macro_rules! wire_enum {
    (@variants [$($h:tt)*] [$($o:tt)*]) => { $($h)* { $($o)* } };
    (@variants [$($h:tt)*] [$($o:tt)*] $(#[$vm:meta])* $vn:ident { $($b:tt)* } $(, $($r:tt)*)?) => {
        $crate::macros::wire_enum!(@vf [$($h)*] [$($o)*] [$(#[$vm])* $vn] [] [$($($r)*)?] $($b)*);
    };
    (@variants [$($h:tt)*] [$($o:tt)*] $(#[$vm:meta])* $vn:ident ( $($tt:ty),* $(,)? ) $(, $($r:tt)*)?) => {
        $crate::macros::wire_enum!(@variants [$($h)*] [$($o)* $(#[$vm])* $vn($($tt),*), ] $($($r)*)?);
    };
    (@variants [$($h:tt)*] [$($o:tt)*] $(#[$vm:meta])* $vn:ident $(, $($r:tt)*)?) => {
        $crate::macros::wire_enum!(@variants [$($h)*] [$($o)* $(#[$vm])* $vn, ] $($($r)*)?);
    };
    (@vf [$($h:tt)*] [$($o:tt)*] [$($vh:tt)*] [$($fo:tt)*] [$($r:tt)*]) => {
        $crate::macros::wire_enum!(@variants [$($h)*] [$($o)* $($vh)* { $($fo)* }, ] $($r)*);
    };
    (@vf [$($h:tt)*] [$($o:tt)*] [$($vh:tt)*] [$($fo:tt)*] [$($r:tt)*] $(#[$fm:meta])* $fn:ident ? : $ft:ty $(, $($fr:tt)*)?) => {
        $crate::macros::wire_enum!(@vf [$($h)*] [$($o)*] [$($vh)*] [
            $($fo)* $(#[$fm])* #[serde(default, skip_serializing_if = "Option::is_none")] $fn: Option<$ft>,
        ] [$($r)*] $($($fr)*)?);
    };
    (@vf [$($h:tt)*] [$($o:tt)*] [$($vh:tt)*] [$($fo:tt)*] [$($r:tt)*] $(#[$fm:meta])* $fn:ident : $ft:ty $(, $($fr:tt)*)?) => {
        $crate::macros::wire_enum!(@vf [$($h)*] [$($o)*] [$($vh)*] [$($fo)* $(#[$fm])* $fn: $ft,] [$($r)*] $($($fr)*)?);
    };
    ($(#[$m:meta])* no_eq $v:vis enum $n:ident { $($b:tt)* }) => {
        $crate::macros::wire_enum!(@variants [#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)] $(#[$m])* $v enum $n] [] $($b)*);
    };
    ($(#[$m:meta])* $v:vis enum $n:ident { $($b:tt)* }) => {
        $crate::macros::wire_enum!(@variants [#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)] $(#[$m])* $v enum $n] [] $($b)*);
    };
}

macro_rules! impl_with_opt {
    () => {};
    ($(#[$m:meta])* $fn:ident => $f:ident : into $t:ty; $($r:tt)*) => {
        $(#[$m])* #[must_use]
        pub fn $fn(mut self, value: impl Into<$t>) -> Self { self.$f = Some(value.into()); self }
        $crate::macros::impl_with_opt!($($r)*);
    };
    ($(#[$m:meta])* $fn:ident => $f:ident : $t:ty; $($r:tt)*) => {
        $(#[$m])* #[must_use]
        pub fn $fn(mut self, value: $t) -> Self { self.$f = Some(value); self }
        $crate::macros::impl_with_opt!($($r)*);
    };
    ($(#[$m:meta])* $fn:ident = $f:ident : $t:ty; $($r:tt)*) => {
        $(#[$m])* #[must_use]
        pub fn $fn(mut self, value: $t) -> Self { self.$f = value; self }
        $crate::macros::impl_with_opt!($($r)*);
    };
}

pub(crate) use {impl_with_opt, wire_enum, wire_struct, wire_structs};

#[must_use]
pub(crate) const fn is_false(value: &bool) -> bool {
    !*value
}

fn write_non_empty<'a>(out: &mut String, parts: impl Iterator<Item = &'a str> + Clone) {
    let (mut count, mut bytes) = (0_usize, 0_usize);
    for s in parts.clone() {
        if !s.is_empty() {
            count += 1;
            bytes += s.len();
        }
    }
    out.clear();
    if count == 0 {
        return;
    }
    out.reserve(bytes + count - 1);
    for s in parts {
        if !s.is_empty() {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(s);
        }
    }
}

#[must_use]
pub(crate) fn join_non_empty<'a>(parts: impl Iterator<Item = &'a str> + Clone) -> String {
    let mut out = String::new();
    write_non_empty(&mut out, parts);
    out
}

#[must_use]
pub(crate) fn join_non_empty_owned(parts: impl IntoIterator<Item = String>) -> String {
    let mut out = String::new();
    for s in parts {
        if s.is_empty() {
            continue;
        }
        if out.is_empty() {
            out = s;
        } else {
            out.push('\n');
            out.push_str(&s);
        }
    }
    out
}

/// 按 UTF-8 字符边界安全截断字符串至不超过 `max_bytes` 字节。
#[must_use]
pub fn truncate_bytes(s: &str, max_bytes: usize) -> &str {
    s.get(..s.floor_char_boundary(max_bytes)).unwrap_or("")
}
