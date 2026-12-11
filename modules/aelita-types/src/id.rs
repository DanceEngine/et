//! 全项目统一的强类型标识、时间、序号与容量新类型（基于 `nutype`）。

use std::sync::Arc;
use std::time::Duration;

use nutype::nutype;
use url::{ParseError, Url};
use uuid::Uuid;

fn is_non_blank_arc_str(value: &Arc<str>) -> bool {
    !value.trim().is_empty()
}

macro_rules! non_blank_arc_id {
    () => {};
    ($(#[$m:meta])* $n:ident @ url; $($r:tt)*) => {
        non_blank_arc_id!($(#[$m])* $n;);
        impl $n {
            pub fn parse_url(&self) -> Result<Url, ParseError> { Url::parse(self.as_str()) }
        }
        non_blank_arc_id!($($r)*);
    };
    ($(#[$m:meta])* $n:ident @ no_ord; $($r:tt)*) => {
        $(#[$m])*
        #[nutype(validate(predicate = is_non_blank_arc_str), derive(Debug, Clone, PartialEq, Eq, Hash, Display, AsRef, Serialize, Deserialize))]
        pub struct $n(Arc<str>);
        impl $n { #[must_use] pub fn as_str(&self) -> &str { self.as_ref() } }
        non_blank_arc_id!($($r)*);
    };
    ($(#[$m:meta])* $n:ident; $($r:tt)*) => {
        $(#[$m])*
        #[nutype(validate(predicate = is_non_blank_arc_str), derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Display, AsRef, Serialize, Deserialize))]
        pub struct $n(Arc<str>);
        impl $n { #[must_use] pub fn as_str(&self) -> &str { self.as_ref() } }
        non_blank_arc_id!($($r)*);
    };
}

macro_rules! trimmed_string_id {
    ($( $(#[$m:meta])* $n:ident; )+) => {$(
        $(#[$m])*
        #[nutype(sanitize(trim), validate(not_empty), derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Display, AsRef, Serialize, Deserialize))]
        pub struct $n(String);
        impl $n { #[must_use] pub fn as_str(&self) -> &str { self.as_ref() } }
    )+};
}

macro_rules! uuid_id {
    ($( $(#[$m:meta])* $n:ident; )+) => {$(
        $(#[$m])*
        #[nutype(derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Display, AsRef, From, Into, Serialize, Deserialize))]
        pub struct $n(Uuid);
        impl $n { #[must_use] pub fn now_v7() -> Self { Self::new(Uuid::now_v7()) } }
    )+};
}

macro_rules! num_id {
    () => {};
    ($(#[$m:meta])* $n:ident($t:ident) = $d:tt, where($($v:tt)+); $($r:tt)*) => {
        $(#[$m])*
        #[nutype(default = $d, validate($($v)+), derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Display, Into, Serialize, Deserialize))]
        pub struct $n($t);
        num_id!($($r)*);
    };
    ($(#[$m:meta])* $n:ident($t:ident) where($($v:tt)+); $($r:tt)*) => {
        $(#[$m])*
        #[nutype(validate($($v)+), derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Display, Into, Serialize, Deserialize))]
        pub struct $n($t);
        num_id!($($r)*);
    };
    ($(#[$m:meta])* $n:ident($t:ident) = $d:tt; $($r:tt)*) => {
        $(#[$m])*
        #[nutype(default = $d, derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Display, From, Into, Serialize, Deserialize))]
        pub struct $n($t);
        num_id!($($r)*);
    };
    ($(#[$m:meta])* $n:ident($t:ident); $($r:tt)*) => {
        $(#[$m])*
        #[nutype(derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Display, From, Into, Serialize, Deserialize))]
        pub struct $n($t);
        num_id!($($r)*);
    };
}

non_blank_arc_id! {
    ToolName; ToolAlias; ToolCallId; ModelId; EndpointUrl @ url; RequestPath; FileId;
    ModeName; HookName; MimeType; MediaUrl @ url; Namespace;
    PromptSegmentSource; InjectionTag; TaskId; CompactionSummaryText @ no_ord;
}

uuid_id! { SessionId; ResponseId; PromptId; RequestId; MessageId; }

num_id! {
    Timestamp(i64);
    DurationMs(u64) = 0;
    HttpStatusCode(u16) where(greater_or_equal = 100, less_or_equal = 599);
    TurnIndex(u32) = 0;
    TokenCount(u32) = 0;
    ContextWindow(u32) where(greater = 0);
    MaxOutputTokens(u32) where(greater = 0);
    ChannelCapacity(usize) = 64, where(greater = 0);
    ModeRegistrationId(u64);
    SessionPluginRegId(u64);
    ToolRegistrationId(u64);
    HookRegistrationId(u64);
}

impl From<Duration> for DurationMs {
    fn from(d: Duration) -> Self {
        Self::new(u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    }
}

impl From<DurationMs> for Duration {
    fn from(ms: DurationMs) -> Self {
        Duration::from_millis(ms.into_inner())
    }
}

trimmed_string_id! { ProviderMessageId; ModelFingerprint; ContainerId; }
