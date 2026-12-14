//! 多行编辑器。宿主传入键鼠事件和可视区域，编辑结果保留在各自的文本区中。
// 本文件由 Aelita 从上游终端组件移植并修改，来源与许可见工作区 NOTICE。

#![allow(clippy::new_without_default)]
#![deny(clippy::indexing_slicing)]

pub mod editor;
pub mod key;
pub mod textarea;
pub mod vim;

pub use editor::{
    ApplyEditPlanError, EditBuffer, EditCommand, EditDelta, EditOutcome, EditPlan,
    PostEditCursorAffinity, SingleLineViewport, WordStyle, classify_key_event,
};
pub use textarea::{
    ClipboardProvider, ElementId, ElementKind, InternalClipboard, MouseAction, TextArea,
    TextAreaState, TextElement, TextElementEvent, TextElementEventKind, is_undo_input,
};
pub use vim::{MAX_VIM_COUNT, VimMode, VimState};

use crossterm::event::KeyModifiers;

// On Windows, AltGr arrives as Ctrl+Alt; on other platforms it's composed before reaching us.
#[cfg(target_os = "windows")]
#[inline]
pub fn is_altgr(modifiers: KeyModifiers) -> bool {
    let without_shift = modifiers & !KeyModifiers::SHIFT;
    without_shift == (KeyModifiers::CONTROL | KeyModifiers::ALT)
}

#[cfg(not(target_os = "windows"))]
#[inline]
pub fn is_altgr(_modifiers: KeyModifiers) -> bool {
    false
}
