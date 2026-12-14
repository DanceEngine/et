//! 终端排版和主题。输入只包含文本、颜色、区域和交互位置。
pub mod color;
pub mod diff;
pub mod line_utils;
pub mod scrollbar;
pub mod theme;
pub use aelita_tui_text as width;
pub mod wrapping;
pub use theme::Theme;

pub mod agent_status;
pub mod context_bar;
pub mod dock;
pub mod layout;
pub mod overlay;
pub mod progress;
pub mod search;
pub mod terminal_output;
pub mod turn_status;
