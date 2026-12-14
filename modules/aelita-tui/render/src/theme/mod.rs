//! 主题是调用方传入的只读数据，渲染过程不访问配置文件。
mod dark;
mod light;
pub mod md_style;
mod oscura;
mod rosepine;
mod terminal_default;
mod tokyonight;
pub use tokyonight::{Theme, pulse_brightness, wave_brightness};
