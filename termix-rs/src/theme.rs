//! 统一配色
use egui::Color32;

pub const BG: Color32 = Color32::from_rgb(0xf1, 0xf4, 0xfa);
pub const PANEL: Color32 = Color32::from_rgb(0xff, 0xff, 0xff);
pub const PANEL_2: Color32 = Color32::from_rgb(0xf6, 0xf8, 0xfc);
pub const LINE: Color32 = Color32::from_rgb(0xdd, 0xe3, 0xee);
pub const LINE_SOFT: Color32 = Color32::from_rgb(0xea, 0xee, 0xf6);
pub const TEXT: Color32 = Color32::from_rgb(0x1c, 0x23, 0x33);
pub const MUTED: Color32 = Color32::from_rgb(0x6b, 0x74, 0x88);
pub const FAINT: Color32 = Color32::from_rgb(0x96, 0x9f, 0xb3);
pub const ACCENT: Color32 = Color32::from_rgb(0x2f, 0x6b, 0xff);
pub const ACCENT_SOFT: Color32 = Color32::from_rgb(0xe8, 0xef, 0xff);
pub const OK: Color32 = Color32::from_rgb(0x12, 0xa2, 0x6b);
pub const ERR: Color32 = Color32::from_rgb(0xdc, 0x2f, 0x45);
/// 中断/等待：进度条停在原地时用它，别用接近底色的灰（看着像空条）
pub const WARN: Color32 = Color32::from_rgb(0xd9, 0x77, 0x06);
/// 进度条轨道底（按状态上色，0% 时也能看出是"完成/中断/失败"）
pub const TRACK: Color32 = Color32::from_rgb(0xe9, 0xee, 0xf7);
pub const TRACK_OK: Color32 = Color32::from_rgb(0xe4, 0xf5, 0xec);
pub const TRACK_WARN: Color32 = Color32::from_rgb(0xfd, 0xf1, 0xdd);
pub const TRACK_ERR: Color32 = Color32::from_rgb(0xfc, 0xeb, 0xed);
pub const DIR: Color32 = Color32::from_rgb(0xf0, 0xb4, 0x29);
pub const FILE: Color32 = Color32::from_rgb(0xc2, 0xcc, 0xde);

pub const TERM_BG: Color32 = Color32::from_rgb(0x17, 0x1a, 0x21);
pub const TERM_FG: Color32 = Color32::from_rgb(0xe9, 0xee, 0xf9);
pub const TERM_HEAD: Color32 = Color32::from_rgb(0x1b, 0x1f, 0x28);

/// 16 色基础调色板（Tokyo Night 提亮版）
///
/// 原来的配色在 #171a21 深底上偏灰，8 个常规色对比度普遍只有 4~6:1，
/// 看久了发闷。这里整体把亮度和饱和度各提一档，常规色也能直接当正文用；
/// 0 号（原 2b3240）几乎融进背景，提到 4a5365 保证还算看得见。
const BASE16: [(u8, u8, u8); 16] = [
    (0x4a, 0x53, 0x65),
    (0xff, 0x8c, 0xa2),
    (0xae, 0xdd, 0x82),
    (0xf2, 0xc4, 0x7d),
    (0x8f, 0xb3, 0xff),
    (0xcb, 0xac, 0xff),
    (0x8f, 0xdb, 0xff),
    (0xdd, 0xe4, 0xf5),
    (0x76, 0x81, 0x99),
    (0xff, 0xb8, 0xc6),
    (0xcb, 0xf7, 0xa2),
    (0xff, 0xdc, 0xa8),
    (0xaf, 0xc9, 0xff),
    (0xe1, 0xc9, 0xff),
    (0xc2, 0xf1, 0xff),
    (0xfa, 0xfc, 0xff),
];

/// 256 色索引转 RGB
pub fn ansi_index(idx: u8, bold: bool) -> Color32 {
    if idx < 16 {
        let i = if bold && idx < 8 { idx + 8 } else { idx };
        let (r, g, b) = BASE16[i as usize];
        Color32::from_rgb(r, g, b)
    } else if idx < 232 {
        let n = idx - 16;
        let steps = [0u8, 95, 135, 175, 215, 255];
        let r = steps[(n / 36) as usize % 6];
        let g = steps[(n / 6) as usize % 6];
        let b = steps[(n % 6) as usize];
        Color32::from_rgb(r, g, b)
    } else {
        let v = 8 + (idx - 232) * 10;
        Color32::from_rgb(v, v, v)
    }
}

pub fn term_fg(c: vt100::Color, bold: bool) -> Color32 {
    match c {
        vt100::Color::Default => {
            if bold {
                Color32::WHITE
            } else {
                TERM_FG
            }
        }
        vt100::Color::Idx(i) => ansi_index(i, bold),
        // 真彩色：程序自己挑的颜色，保持原样，只把几乎看不见的极暗色抬一点
        vt100::Color::Rgb(r, g, b) => Color32::from_rgb(lift_dark(r), lift_dark(g), lift_dark(b)),
    }
}

/// 极暗通道抬到底噪之上（<0x30 → 0x30），避免深色主题程序写出"隐形字"
fn lift_dark(v: u8) -> u8 {
    if v < 0x30 {
        0x30 + v / 4
    } else {
        v
    }
}

pub fn term_bg(c: vt100::Color) -> Color32 {
    match c {
        vt100::Color::Default => TERM_BG,
        vt100::Color::Idx(i) => ansi_index(i, false),
        vt100::Color::Rgb(r, g, b) => Color32::from_rgb(r, g, b),
    }
}
