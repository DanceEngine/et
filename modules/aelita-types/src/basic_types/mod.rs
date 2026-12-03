//! 协议无关的通用内容块与工具调用原语。

mod audio;
mod content;
mod file;
mod image;
mod text;
mod thinking;
mod tool;
mod video;

pub use audio::Audio;
pub use content::ContentBlock;
pub use file::File;
pub use image::{Base64Image, Image, ImageDetail, ImageMediaType, ImageSource};
pub use text::Text;
pub use thinking::Thinking;
pub use tool::{
    ToolCallResult, ToolChoice, ToolDenialSource, ToolExecOutput, ToolInput, ToolSpec, ToolUse,
    sanitize_tool_arguments,
};
pub use video::Video;
