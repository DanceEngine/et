//! Aelita 最核心的通用强类型、会话上下文与各协议请求回传数据结构。

mod macros;

pub mod anthropic;
pub mod basic_types;
pub mod context;
pub mod error;
pub mod id;
pub mod openai;
pub mod prompt;
pub mod protocol;

pub use macros::truncate_bytes;
