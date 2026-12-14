//! 按调用方给定的终端色彩能力转换语法高亮颜色。
// 本文件由 Aelita 从上游终端组件移植并修改，来源与许可见工作区 NOTICE。

use anstyle::{Ansi256Color, AnsiColor, Color, RgbColor};

/// The level of color support detected for the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Hash)]
pub enum ColorLevel {
    /// No color support (monochrome terminals)
    None,
    /// Basic 16-color ANSI support (colors 0-15)
    Basic,
    /// 256-color support (colors 0-255)
    Ansi256,
    /// 24-bit truecolor RGB support (16 million colors)
    #[default]
    TrueColor,
}

impl ColorLevel {
    /// Returns true if at least basic color is supported.
    pub fn has_color(self) -> bool {
        self >= Self::Basic
    }

    /// Returns true if 256-color mode is supported.
    pub fn has_256(self) -> bool {
        self >= Self::Ansi256
    }

    /// Returns true if 24-bit truecolor is supported.
    pub fn has_truecolor(self) -> bool {
        self >= Self::TrueColor
    }
}

/// 每次渲染显式传入颜色级别，多个终端可独立选择配色。
pub fn adapt_color(color: Color, level: ColorLevel) -> Option<Color> {
    match level {
        ColorLevel::None => None,
        ColorLevel::TrueColor => Some(color),
        ColorLevel::Ansi256 => Some(match color {
            Color::Rgb(rgb) => Color::Ansi256(rgb_to_ansi256(rgb)),
            other => other,
        }),
        ColorLevel::Basic => Some(match color {
            Color::Rgb(rgb) => Color::Ansi(rgb_to_ansi16(rgb)),
            Color::Ansi256(idx) => Color::Ansi(ansi256_to_ansi16(idx)),
            Color::Ansi(ansi) => Color::Ansi(ansi),
        }),
    }
}

pub fn polarity_safe_syntax_ansi(r: u8, g: u8, b: u8) -> Option<AnsiColor> {
    let max = r.max(g).max(b) as i32;
    let min = r.min(g).min(b) as i32;
    let chroma = max - min;
    if chroma < 40 {
        return None;
    }
    let (ri, gi, bi) = (r as i32, g as i32, b as i32);
    let h = if max == ri {
        let mut h = (gi - bi) * 60 / chroma;
        if h < 0 {
            h += 360;
        }
        h
    } else if max == gi {
        (bi - ri) * 60 / chroma + 120
    } else {
        (ri - gi) * 60 / chroma + 240
    };
    // Magenta starts at 255° so Tokyo Night purple (#bb9af7, ~261°) lands Magenta rather than Blue; pure blues (~221°) stay Blue
    Some(match h {
        0..30 | 330..=360 => AnsiColor::Red,
        30..90 => AnsiColor::Yellow,
        90..150 => AnsiColor::Green,
        150..210 => AnsiColor::Cyan,
        210..255 => AnsiColor::Blue,
        _ => AnsiColor::Magenta,
    })
}

/// 保留文本修饰，仅转换前景色和背景色。
pub fn adapt_style(style: anstyle::Style, level: ColorLevel) -> anstyle::Style {
    let fg = style
        .get_fg_color()
        .and_then(|color| adapt_color(color, level));
    let bg = style
        .get_bg_color()
        .and_then(|color| adapt_color(color, level));
    style.fg_color(fg).bg_color(bg)
}

/// Convert an RGB color to the closest ANSI 256-color palette entry.
pub fn rgb_to_ansi256(rgb: RgbColor) -> Ansi256Color {
    anstyle_lossy::rgb_to_xterm(rgb)
}

/// Convert an RGB color to the closest basic ANSI 16-color.
pub fn rgb_to_ansi16(rgb: RgbColor) -> AnsiColor {
    anstyle_lossy::rgb_to_ansi(rgb, anstyle_lossy::palette::VGA)
}

/// Convert an ANSI 256-color to the closest basic ANSI 16-color.
pub fn ansi256_to_ansi16(idx: Ansi256Color) -> AnsiColor {
    anstyle_lossy::xterm_to_ansi(idx, anstyle_lossy::palette::VGA)
}
