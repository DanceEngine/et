//! 维护数学表达式的读取位置和分组边界。
// 本文件由 Aelita 从上游终端组件移植并修改，来源与许可见工作区 NOTICE。

/// Byte cursor over the TeX source.
pub(super) struct Cursor<'a> {
    pub(super) src: &'a str,
    pub(super) pos: usize,
}

impl<'a> Cursor<'a> {
    pub(super) fn new(src: &'a str) -> Self {
        Self { src, pos: 0 }
    }

    pub(super) fn peek(&self) -> Option<char> {
        self.src.get(self.pos..)?.chars().next()
    }

    pub(super) fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    /// 反斜杠后的字母序列或单个符号构成命令。末尾孤立的反斜杠由调用方原样输出。
    pub(super) fn read_command_name(&mut self) -> Option<&'a str> {
        let start = self.pos;
        if self.bump()?.is_ascii_alphabetic() {
            while self.peek().is_some_and(|c| c.is_ascii_alphabetic()) {
                self.bump();
            }
        }
        self.src.get(start..self.pos)
    }

    /// Skip whitespace (TeX collapses it; meaning comes from commands).
    pub(super) fn skip_ws(&mut self) {
        while self.peek().is_some_and(|c| c.is_whitespace()) {
            self.bump();
        }
    }

    /// Read a balanced `{...}` group body, assuming `{` was already consumed.
    /// Returns the inner source (without braces). Unbalanced input returns the remainder of the source.
    pub(super) fn read_group_body(&mut self) -> Option<&'a str> {
        let start = self.pos;
        let mut depth = 1usize;
        while let Some(ch) = self.bump() {
            match ch {
                '\\' => {
                    // Skip escaped char so `\{`/`\}` don't affect depth.
                    self.bump();
                }
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return self.src.get(start..self.pos - 1);
                    }
                }
                _ => { /* 普通字符不影响括号深度。 */ }
            }
        }
        self.src.get(start..self.pos)
    }

    /// Read the next "atom": a `{...}` group body, a `\command` (returned with backslash), or a single char. Skips leading whitespace.
    pub(super) fn read_atom(&mut self) -> Option<&'a str> {
        self.skip_ws();
        let start = self.pos;
        match self.peek()? {
            '{' => {
                self.bump();
                self.read_group_body()
            }
            '\\' => {
                self.bump();
                let _command = self.read_command_name();
                self.src.get(start..self.pos)
            }
            _ => {
                self.bump();
                self.src.get(start..self.pos)
            }
        }
    }
}
