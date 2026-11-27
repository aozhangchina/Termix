//! 终端控件：vt100 解析 + egui 绘制 + 键盘映射

use std::num::NonZeroU16;

use eframe::egui::{
    self, Align2, Color32, FontId, Key, Modifiers, Pos2, Rect, Sense, Stroke, Ui, Vec2,
};

use crate::theme;

#[derive(Clone, Copy)]
struct Sel {
    anchor: (u16, u16),
    head: (u16, u16),
}

impl Sel {
    fn ordered(&self) -> ((u16, u16), (u16, u16)) {
        if (self.anchor.0, self.anchor.1) <= (self.head.0, self.head.1) {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }
}

pub struct Term {
    parser: vt100::Parser,
    pub rows: u16,
    pub cols: u16,
    pub font_size: f32,
    /// 叠加式语法高亮（只作用于没有自带 ANSI 颜色的文字）
    pub syntax: bool,
    scroll: usize,
    sel: Option<Sel>,
    /// 收到 BEL 的时刻（远端以此提示"没有唯一候选"），用屏幕轻闪代替听不到的响铃
    bell_at: Option<std::time::Instant>,
}

#[derive(Default)]
pub struct Output {
    pub input: Vec<u8>,
    pub resized: Option<(u16, u16)>,
}

impl Term {
    pub fn new(rows: u16, cols: u16) -> Term {
        Term {
            parser: vt100::Parser::new(nz(rows), nz(cols), 20_000),
            rows,
            cols,
            font_size: 14.0,
            syntax: true,
            scroll: 0,
            sel: None,
            bell_at: None,
        }
    }

    pub fn write(&mut self, bytes: &[u8]) {
        // BEL 交给解析器没有视觉效果，单独抽出来做可视闪屏
        if bytes.contains(&0x07) {
            self.bell_at = Some(std::time::Instant::now());
            let filtered: Vec<u8> = bytes.iter().copied().filter(|b| *b != 0x07).collect();
            self.parser.process(&filtered);
        } else {
            self.parser.process(bytes);
        }
    }

    pub fn contents(&self) -> String {
        self.parser.screen().contents()
    }

    pub fn clear(&mut self) {
        self.parser = vt100::Parser::new(nz(self.rows), nz(self.cols), 20_000);
        self.scroll = 0;
        self.sel = None;
    }

    pub fn scroll_up(&mut self, lines: usize) {
        self.scroll = (self.scroll + lines).min(self.parser.screen().scrollback_capacity());
        self.parser.screen_mut().set_scrollback(self.scroll);
    }

    pub fn scroll_to_bottom(&mut self) {
        self.scroll = 0;
        self.parser.screen_mut().set_scrollback(0);
    }

    pub fn ui(&mut self, ui: &mut Ui, ctx: &egui::Context, want_focus: bool) -> Output {
        let font_id = FontId::monospace(self.font_size);
        // 用一串字符取平均，避免单个字形的 bearing / 亚像素取整带来误差。
        // A-/A+ 每帧都会重算，字号变了网格立刻跟着变。
        let ascii = ui.painter().layout_no_wrap(
            "MMMMMMMM".to_string(),
            font_id.clone(),
            Color32::WHITE,
        );
        // 中文走 fallback 字体（黑体 / 雅黑）。Cascadia Mono 字母宽约 0.6em，
        // 黑体汉字是 1.0em：中文占 2 格却只有 1.67 格宽，直接左对齐就会
        // 「汉字后面空一块、英文又紧贴着汉字」，看着像挤成一团。
        let cjk = ui.painter().layout_no_wrap(
            "中文测试".to_string(),
            font_id.clone(),
            Color32::WHITE,
        );
        let ascii_w = ascii.size().x / 8.0;
        let cjk_w = cjk.size().x / 4.0;
        // 2*cw >= 中文字宽，保证 ASCII 与中文共用同一网格时谁都不越界
        let cw = ascii_w.max(cjk_w / 2.0).max(1.0);
        // 行高给 CJK 留足余量：黑体字形几乎占满 em box，只 +1px 时放大字号
        // 后上下两行汉字笔画会贴在一起。
        let ch = ascii
            .size()
            .y
            .max(cjk.size().y)
            .max(self.font_size * 1.25)
            .max(1.0)
            + 2.0;

        let avail = ui.available_size();
        let (rect, resp) = ui.allocate_exact_size(avail, Sense::click_and_drag());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, theme::TERM_BG);

        let pad = Vec2::new(6.0, 4.0);
        let origin = rect.min + pad;
        let usable_w = (rect.width() - pad.x * 2.0).max(cw * 10.0);
        let usable_h = (rect.height() - pad.y * 2.0).max(ch * 4.0);

        let cols = (usable_w / cw).floor().max(10.0) as u16;
        let rows = (usable_h / ch).floor().max(4.0) as u16;

        let mut out = Output::default();
        if cols != self.cols || rows != self.rows {
            self.cols = cols;
            self.rows = rows;
            self.parser.set_size(nz(rows), nz(cols));
            self.scroll = 0;
            out.resized = Some((cols, rows));
        }

        // 滚轮：翻看历史
        if resp.hovered() {
            let dy = ui.input(|i| i.smooth_scroll_delta.y);
            if dy.abs() > 0.5 {
                let lines = (dy.abs() / ch / 3.0).ceil() as usize;
                if dy > 0.0 {
                    self.scroll_up(lines);
                } else {
                    let n = self.scroll.saturating_sub(lines);
                    self.scroll = n;
                    self.parser.screen_mut().set_scrollback(n);
                }
            }
        }

        self.paint(&painter, origin, cw, ch, &font_id, resp.has_focus());

        // 视觉响铃：远端 BEL（Tab 没有唯一候选 / 非法按键）在本程序里听不到，
        // 用一次极轻的蓝闪代替，避免用户以为按键没生效而反复按 Tab
        if let Some(t) = self.bell_at {
            const BELL: f32 = 0.20;
            let age = t.elapsed().as_secs_f32();
            if age < BELL {
                let a = (1.0 - age / BELL).clamp(0.0, 1.0);
                painter.rect_filled(
                    rect,
                    0.0,
                    Color32::from_rgba_unmultiplied(0x7a, 0xa8, 0xff, (a * 30.0) as u8),
                );
                ui.ctx().request_repaint();
            } else {
                self.bell_at = None;
            }
        }

        // 鼠标划选
        if resp.drag_started() || resp.clicked() {
            if let Some(p) = resp.interact_pointer_pos() {
                let cell = self.cell_at(p, origin, cw, ch);
                self.sel = Some(Sel { anchor: cell, head: cell });
            }
        }
        if resp.dragged() {
            if let Some(p) = resp.interact_pointer_pos() {
                let cell = self.cell_at(p, origin, cw, ch);
                if let Some(sel) = &mut self.sel {
                    sel.head = cell;
                }
            }
        }
        if resp.clicked() || want_focus {
            resp.request_focus();
        }

        // 右键：直接把剪贴板贴进来（Windows 终端的老习惯，省掉 Ctrl+V）
        //
        // egui 没有同步读剪贴板的接口，走 RequestPaste：eframe 在本帧结束后读一次
        // 剪贴板，把文本塞成 Event::Paste 放进下一帧的输入队列，随后由 collect_input
        // 统一处理——bracketed paste（多行不被 shell 逐行执行）等逻辑和 Ctrl+V 完全一致。
        // 顺带抢焦点：否则粘贴事件到了，终端却因为没焦点而收不到输入。
        if resp.secondary_clicked() {
            resp.request_focus();
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::RequestPaste);
            // 空闲时不会自动重绘，主动要一帧去取那个 Paste 事件
            ui.ctx().request_repaint();
        }

        if resp.has_focus() {
            // Tab / 方向键必须交给终端（Tab 补全、行内移动光标），
            // 否则 egui 会把它们当成焦点导航，事件到不了 shell。
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(
                    resp.id,
                    egui::EventFilter {
                        tab: true,
                        horizontal_arrows: true,
                        vertical_arrows: true,
                        // Esc 交给终端（vim 等要用），别让它退出焦点
                        escape: true,
                    },
                );
            });
            out.input = self.collect_input(ctx);
        }

        out
    }

    fn cell_at(&self, p: Pos2, origin: Pos2, cw: f32, ch: f32) -> (u16, u16) {
        let col = ((p.x - origin.x) / cw).floor().max(0.0) as u16;
        let row = ((p.y - origin.y) / ch).floor().max(0.0) as u16;
        (row.min(self.rows - 1), col.min(self.cols - 1))
    }

    fn paint(
        &self,
        painter: &egui::Painter,
        origin: Pos2,
        cw: f32,
        ch: f32,
        font: &FontId,
        focused: bool,
    ) {
        let screen = self.parser.screen();
        let default_bg = theme::TERM_BG;

        // 全屏 TUI（vim / htop / less / mc）会切到 alternate screen，整帧不叠加。
        //
        // 早先这里按「整屏 ANSI 彩色占比 > 25%」判 TUI：登录 MOTD 满屏带色时，
        // 整屏（包括随后所有命令行）都被关掉高亮，用户输入永远白字——这正是
        // 「语法高亮没出现」的根因。现在：
        //   * 整屏判据只看 alternate_screen，这是 TUI 的可靠标志；
        //   * 彩色密集的**单行**由 highlight_row 单独跳过，不连累其他行；
        //   * 已带 ANSI 前景色的格子在 highlight_row 里置 '\0'，逐个跳过。
        let hl_on = self.syntax && !screen.alternate_screen();

        let cell_rect = |row: u16, col: u16, w: f32| {
            Rect::from_min_size(
                Pos2::new(origin.x + col as f32 * cw, origin.y + row as f32 * ch),
                Vec2::new(w, ch),
            )
        };

        // 1) 背景色块（按行合并同色）
        for row in 0..self.rows {
            let mut col = 0u16;
            while col < self.cols {
                let Some(cell) = screen.cell(row, col) else { break };
                let bg = theme::term_bg(cell.bgcolor());
                if bg == default_bg {
                    col += 1;
                    continue;
                }
                let start = col;
                while col < self.cols {
                    match screen.cell(row, col) {
                        Some(c) if theme::term_bg(c.bgcolor()) == bg => col += 1,
                        _ => break,
                    }
                }
                painter.rect_filled(
                    cell_rect(row, start, (col - start) as f32 * cw),
                    0.0,
                    bg,
                );
            }
        }

        // 2) 选中区域
        if let Some(sel) = self.sel {
            if sel.anchor != sel.head {
                let (start, end) = sel.ordered();
                let hl = Color32::from_rgba_unmultiplied(0x6e, 0xa8, 0xfe, 70);
                for row in start.0..=end.0 {
                    let c0 = if row == start.0 { start.1 } else { 0 };
                    let c1 = if row == end.0 { end.1 } else { self.cols - 1 };
                    if c1 < c0 {
                        continue;
                    }
                    painter.rect_filled(cell_rect(row, c0, (c1 - c0 + 1) as f32 * cw), 0.0, hl);
                }
            }
        }

        // 3) 文字（ASCII 连续同色合并成一段，宽字符单独绘制）
        for row in 0..self.rows {
            // 逐行算一次高亮色；占位/已有 ANSI 色的格子在 highlight_row 里
            // 变成 '\0'，既不参与分词也不会被染色，列号始终对齐
            let row_hl = if hl_on {
                Some(highlight_row(screen, row, self.cols))
            } else {
                None
            };
            let mut run: Option<(u16, String, Color32)> = None;
            let flush = |run: &mut Option<(u16, String, Color32)>| {
                if let Some((start, text, color)) = run.take() {
                    if !text.is_empty() {
                        painter.text(
                            Pos2::new(origin.x + start as f32 * cw, origin.y + row as f32 * ch),
                            Align2::LEFT_TOP,
                            text,
                            font.clone(),
                            color,
                        );
                    }
                }
            };

            let mut col = 0u16;
            while col < self.cols {
                let Some(cell) = screen.cell(row, col) else { break };
                if cell.is_wide_continuation() {
                    col += 1;
                    continue;
                }
                let text = cell.contents();
                if text.is_empty() {
                    flush(&mut run);
                    col += 1;
                    continue;
                }
                let base_fg = theme::term_fg(cell.fgcolor(), cell.bold());
                // 只有程序没指定颜色的格子才用叠加色；vim / ls --color 原样保留
                let fg = match &row_hl {
                    Some(v) if matches!(cell.fgcolor(), vt100::Color::Default) => {
                        v[col as usize].unwrap_or(base_fg)
                    }
                    _ => base_fg,
                };
                let wide = cell.is_wide() || text.chars().count() > 1;

                if wide {
                    flush(&mut run);
                    // 宽字符/emoji 实际渲染宽度可能超过它占的格子数，
                    // 缩放一下避免压到后一格。
                    let max_w = if cell.is_wide() { 2.0 * cw } else { cw };
                    let draw_font = fit_font(painter, text, font, max_w);
                    // 汉字比 2 格窄（0.6em 的字母 × 2 = 1.2em > 汉字 1.0em），
                    // 左对齐会让汉字后面空一块、英文又紧贴汉字。这里按实测
                    // 字形宽度居中，前后留白均匀，A+/A- 放大后也不会挤在一起。
                    let glyph_w = painter
                        .layout_no_wrap(text.to_string(), draw_font.clone(), Color32::WHITE)
                        .size()
                        .x;
                    let pad = ((max_w - glyph_w) * 0.5).max(0.0);
                    painter.text(
                        Pos2::new(
                            origin.x + col as f32 * cw + pad,
                            origin.y + row as f32 * ch,
                        ),
                        Align2::LEFT_TOP,
                        text,
                        draw_font,
                        fg,
                    );
                } else {
                    match &mut run {
                        Some((_, t, c)) if *c == fg => t.push_str(text),
                        _ => {
                            flush(&mut run);
                            run = Some((col, text.to_string(), fg));
                        }
                    }
                }
                col += 1;
            }
            flush(&mut run);
        }

        // 4) 光标
        if self.scroll == 0 && !screen.hide_cursor() {
            let (cr, cc) = screen.cursor_position();
            if cr < self.rows && cc < self.cols {
                let r = cell_rect(cr, cc, cw);
                let color = Color32::from_rgb(0x6e, 0xa8, 0xfe);
                if focused {
                    painter.rect_filled(
                        Rect::from_min_size(r.min + Vec2::new(0.0, 1.0), Vec2::new(2.0, ch - 2.0)),
                        1.0,
                        color,
                    );
                } else {
                    painter.rect_stroke(
                        r.shrink(0.5),
                        0.0,
                        Stroke::new(1.0_f32, color.gamma_multiply(0.6)),
                        egui::StrokeKind::Inside,
                    );
                }
            }
        }
    }

    fn selection_text(&self) -> String {
        let Some(sel) = self.sel else {
            return String::new();
        };
        let (start, end) = sel.ordered();
        let screen = self.parser.screen();
        let mut out = String::new();
        for row in start.0..=end.0 {
            let c0 = if row == start.0 { start.1 } else { 0 };
            let c1 = if row == end.0 { end.1 } else { self.cols - 1 };
            let mut line = String::new();
            for col in c0..=c1 {
                if let Some(cell) = screen.cell(row, col) {
                    if cell.is_wide_continuation() {
                        continue;
                    }
                    let t = cell.contents();
                    if t.is_empty() {
                        line.push(' ');
                    } else {
                        line.push_str(t);
                    }
                }
            }
            out.push_str(line.trim_end());
            if row != end.0 {
                out.push('\n');
            }
        }
        out
    }

    fn collect_input(&mut self, ctx: &egui::Context) -> Vec<u8> {
        let app_cursor = self.parser.screen().application_cursor();
        let bracketed = self.parser.screen().bracketed_paste();
        let events = ctx.input(|i| i.events.clone());
        let mut out: Vec<u8> = Vec::new();

        for ev in events {
            match ev {
                egui::Event::Text(t) => {
                    if t.chars().any(|c| !c.is_control()) {
                        out.extend_from_slice(t.as_bytes());
                    }
                }
                egui::Event::Paste(s) => {
                    if bracketed {
                        out.extend_from_slice(b"\x1b[200~");
                        out.extend_from_slice(s.as_bytes());
                        out.extend_from_slice(b"\x1b[201~");
                    } else {
                        out.extend_from_slice(s.as_bytes());
                    }
                }
                egui::Event::Copy | egui::Event::Cut => {
                    let text = self.selection_text();
                    if text.is_empty() {
                        out.push(0x03); // 无选中内容时 Ctrl+C = SIGINT
                    } else {
                        ctx.copy_text(text);
                        self.sel = None;
                    }
                }
                egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => {
                    // Ctrl+Shift+C 复制
                    if (modifiers.ctrl || modifiers.command)
                        && modifiers.shift
                        && key == Key::C
                    {
                        let text = self.selection_text();
                        if !text.is_empty() {
                            ctx.copy_text(text);
                            self.sel = None;
                        }
                        continue;
                    }
                    if let Some(bytes) = key_to_bytes(key, modifiers, app_cursor) {
                        out.extend_from_slice(&bytes);
                    }
                }
                _ => {}
            }
        }

        if !out.is_empty() {
            self.scroll_to_bottom();
        }
        out
    }

    pub fn copy_selection(&mut self, ctx: &egui::Context) {
        let text = self.selection_text();
        if !text.is_empty() {
            ctx.copy_text(text);
            self.sel = None;
        }
    }
}

fn ctrl_byte(key: Key) -> Option<u8> {
    use Key as K;
    Some(match key {
        K::Space => 0,
        K::OpenBracket => 27,
        K::Backslash => 28,
        K::CloseBracket => 29,
        K::A => 1,
        K::B => 2,
        K::C => 3,
        K::D => 4,
        K::E => 5,
        K::F => 6,
        K::G => 7,
        K::H => 8,
        K::I => 9,
        K::J => 10,
        K::K => 11,
        K::L => 12,
        K::M => 13,
        K::N => 14,
        K::O => 15,
        K::P => 16,
        K::Q => 17,
        K::R => 18,
        K::S => 19,
        K::T => 20,
        K::U => 21,
        K::V => 22,
        K::W => 23,
        K::X => 24,
        K::Y => 25,
        K::Z => 26,
        _ => return None,
    })
}

fn key_to_bytes(key: Key, m: Modifiers, app_cursor: bool) -> Option<Vec<u8>> {
    use Key as K;
    let ctrl = m.ctrl || m.command;
    let s = |t: &str| Some(t.as_bytes().to_vec());

    // 带修饰的方向键 / 编辑键
    let mod_code = if m.ctrl { 5 } else if m.alt { 3 } else if m.shift { 2 } else { 0 };
    match key {
        K::ArrowUp if mod_code != 0 => return s(&format!("\x1b[1;{mod_code}A")),
        K::ArrowDown if mod_code != 0 => return s(&format!("\x1b[1;{mod_code}B")),
        K::ArrowRight if mod_code != 0 => return s(&format!("\x1b[1;{mod_code}C")),
        K::ArrowLeft if mod_code != 0 => return s(&format!("\x1b[1;{mod_code}D")),
        _ => {}
    }

    match key {
        K::Enter => s("\r"),
        K::Tab => {
            if m.shift {
                s("\x1b[Z")
            } else {
                s("\t")
            }
        }
        K::Backspace => s("\x7f"),
        K::Escape => s("\x1b"),
        K::Delete => s("\x1b[3~"),
        K::Insert => s("\x1b[2~"),
        K::Home => s(if app_cursor { "\x1bOH" } else { "\x1b[H" }),
        K::End => s(if app_cursor { "\x1bOF" } else { "\x1b[F" }),
        K::PageUp => s("\x1b[5~"),
        K::PageDown => s("\x1b[6~"),
        K::ArrowUp => s(if app_cursor { "\x1bOA" } else { "\x1b[A" }),
        K::ArrowDown => s(if app_cursor { "\x1bOB" } else { "\x1b[B" }),
        K::ArrowRight => s(if app_cursor { "\x1bOC" } else { "\x1b[C" }),
        K::ArrowLeft => s(if app_cursor { "\x1bOD" } else { "\x1b[D" }),
        K::F1 => s("\x1bOP"),
        K::F2 => s("\x1bOQ"),
        K::F3 => s("\x1bOR"),
        K::F4 => s("\x1bOS"),
        K::F5 => s("\x1b[15~"),
        K::F6 => s("\x1b[17~"),
        K::F7 => s("\x1b[18~"),
        K::F8 => s("\x1b[19~"),
        K::F9 => s("\x1b[20~"),
        K::F10 => s("\x1b[21~"),
        K::F11 => s("\x1b[23~"),
        K::F12 => s("\x1b[24~"),
        _ => {
            if ctrl {
                if let Some(b) = ctrl_byte(key) {
                    return Some(vec![b]);
                }
            }
            None
        }
    }
}

/// 把一行的终端格子摊成按列对齐的字符切片：
/// 宽字符的续列、已带 ANSI 颜色的格子都用 '\0' 占位，空格格填 ' '。
fn highlight_row(screen: &vt100::Screen, row: u16, cols: u16) -> Vec<Option<Color32>> {
    // 这一行自带配色太密（彩色登录 banner、TUI 的一整条状态栏）就跳过叠加，
    // 免得把人家配色弄花。只跳过本行，屏幕上其他行照常高亮。
    let (mut printable, mut colored) = (0usize, 0usize);
    for col in 0..cols {
        let Some(c) = screen.cell(row, col) else { continue };
        if c.contents().is_empty() || c.is_wide_continuation() {
            continue;
        }
        printable += 1;
        if !matches!(c.fgcolor(), vt100::Color::Default)
            || !matches!(c.bgcolor(), vt100::Color::Default)
        {
            colored += 1;
        }
    }
    if printable == 0 || colored * 4 > printable {
        return vec![None; cols as usize];
    }

    let mut chars = Vec::with_capacity(cols as usize);
    for col in 0..cols {
        let Some(c) = screen.cell(row, col) else {
            chars.push(' ');
            continue;
        };
        if c.is_wide_continuation() || !matches!(c.fgcolor(), vt100::Color::Default) {
            chars.push('\0');
            continue;
        }
        chars.push(c.contents().chars().next().unwrap_or(' '));
    }
    crate::syntax::highlight(&chars)
}

/// 字形宽度超过它占的格子时按比例缩小字号，杜绝和相邻格子挤在一起
fn fit_font(painter: &egui::Painter, text: &str, font: &FontId, max_w: f32) -> FontId {
    let w = painter
        .layout_no_wrap(text.to_string(), font.clone(), Color32::WHITE)
        .size()
        .x;
    if w <= max_w + 0.5 {
        return font.clone();
    }
    let scale = (max_w / w).clamp(0.6, 1.0);
    FontId {
        size: font.size * scale,
        family: font.family.clone(),
    }
}

fn nz(v: u16) -> NonZeroU16 {
    NonZeroU16::new(v.max(1)).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain() -> Modifiers {
        Modifiers::default()
    }

    #[test]
    fn basic_keys() {
        assert_eq!(key_to_bytes(Key::Enter, plain(), false).unwrap(), b"\r");
        assert_eq!(key_to_bytes(Key::Tab, plain(), false).unwrap(), b"\t");
        assert_eq!(key_to_bytes(Key::Backspace, plain(), false).unwrap(), b"\x7f");
        assert_eq!(key_to_bytes(Key::Escape, plain(), false).unwrap(), b"\x1b");
        assert_eq!(key_to_bytes(Key::ArrowUp, plain(), false).unwrap(), b"\x1b[A");
        assert_eq!(key_to_bytes(Key::ArrowUp, plain(), true).unwrap(), b"\x1bOA");
        assert_eq!(key_to_bytes(Key::Delete, plain(), false).unwrap(), b"\x1b[3~");
        assert_eq!(key_to_bytes(Key::F5, plain(), false).unwrap(), b"\x1b[15~");
    }

    #[test]
    fn bell_is_stripped_and_flagged() {
        let mut t = Term::new(24, 80);
        t.write(b"ab\x07cd");
        assert!(t.bell_at.is_some(), "BEL 应触发可视响铃");
        assert!(
            t.contents().contains("abcd"),
            "BEL 不应留在屏幕内容里: {:?}",
            t.contents()
        );
    }

    #[test]
    fn ctrl_keys() {
        let ctrl = Modifiers { ctrl: true, ..Default::default() };
        assert_eq!(key_to_bytes(Key::C, ctrl, false).unwrap(), vec![0x03]);
        assert_eq!(key_to_bytes(Key::D, ctrl, false).unwrap(), vec![0x04]);
        assert_eq!(key_to_bytes(Key::A, ctrl, false).unwrap(), vec![0x01]);
        assert_eq!(key_to_bytes(Key::Z, ctrl, false).unwrap(), vec![0x1a]);
        // Ctrl+方向键
        assert_eq!(key_to_bytes(Key::ArrowLeft, ctrl, false).unwrap(), b"\x1b[1;5D");
    }

    /// 右键粘贴的时序：右键当帧只是发出 RequestPaste 并抢焦点，
    /// 剪贴板内容由 eframe 在本帧结束后读出来、作为 Event::Paste 落到下一帧。
    /// 这里把这几步拆成逐帧的合成输入，验证"焦点还在 + 内容能进终端"。
    ///
    /// 注意开头的空帧不是凑数：egui 的 hover / 点击要拿上一帧注册的控件矩形来判断，
    /// 少这一帧，按下事件就落不到终端上（右键自然也不会触发）。
    #[test]
    fn right_click_then_paste_reaches_shell() {
        let ctx = egui::Context::default();
        let mut term = Term::new(10, 40);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 200.0));
        let at = Pos2::new(60.0, 60.0);

        let run = |ctx: &egui::Context, term: &mut Term, input: egui::RawInput| -> Output {
            let mut out = Output::default();
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    out = term.ui(ui, ctx, false);
                });
            });
            out
        };

        let raw = |events: Vec<egui::Event>| {
            let mut r = egui::RawInput::default();
            r.screen_rect = Some(screen);
            r.events = events;
            r
        };
        let btn = |pressed: bool| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: Modifiers::default(),
        };

        // 0) 先布一帧，让终端把自己的矩形注册出去
        let _ = run(&ctx, &mut term, raw(vec![]));
        // 1) 右键按下
        let _ = run(&ctx, &mut term, raw(vec![egui::Event::PointerMoved(at), btn(true)]));
        // 2) 右键松开：这时终端应该抢到焦点，并向宿主请求粘贴
        let out2 = run(&ctx, &mut term, raw(vec![btn(false)]));
        assert!(out2.input.is_empty(), "右键本身不该往 shell 送字节");
        assert!(
            ctx.memory(|m| m.focused()).is_some(),
            "右键后终端要拿到焦点，否则下一帧的粘贴事件收不到"
        );
        // 3) eframe 把剪贴板内容塞进下一帧
        let out3 = run(&ctx, &mut term, raw(vec![egui::Event::Paste("echo hi".into())]));
        assert_eq!(out3.input, b"echo hi".to_vec(), "右键后终端应收到剪贴板内容");
    }

    /// A+/A- 全量程（9~22 号）里，两格必须放得下一个汉字，行高也要给
    /// CJK 字形留足余量。早先只按 "M" 取格宽、行高只 +1px，放大后中文
    /// 会顶到相邻格子 / 上下两行笔画贴在一起。
    #[test]
    fn grid_fits_cjk_glyph_at_every_zoom_level() {
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 200.0)));
        let mut results: Vec<(f32, f32, f32, f32, f32)> = Vec::new();
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                for size in [9.0, 12.0, 14.0, 18.0, 20.0, 22.0] {
                    let f = FontId::monospace(size);
                    let a = ui.painter().layout_no_wrap(
                        "MMMMMMMM".to_string(),
                        f.clone(),
                        Color32::WHITE,
                    );
                    let z = ui.painter().layout_no_wrap(
                        "中文测试".to_string(),
                        f,
                        Color32::WHITE,
                    );
                    results.push((
                        size,
                        a.size().x / 8.0,
                        a.size().y,
                        z.size().x / 4.0,
                        z.size().y,
                    ));
                }
            });
        });
        assert_eq!(results.len(), 6);
        for (size, aw, ah, zw, zh) in results {
            let cw = aw.max(zw / 2.0).max(1.0);
            let ch = ah.max(zh).max(size * 1.25).max(1.0) + 2.0;
            assert!(2.0 * cw + 0.01 >= zw, "{size} 号：两格放不下汉字 cw={cw}, zw={zw}");
            assert!(ch > zh + 1.0, "{size} 号：行高没给汉字留余量 ch={ch}, zh={zh}");
            assert!((2.0 * cw - zw) * 0.5 >= 0.0, "{size} 号：居中偏移为负");
        }
    }

    /// 登录 MOTD 满屏带色时，旧实现按「整屏彩色占比」把整块屏幕判成 TUI，
    /// 于是后面所有命令行都不高亮（用户看到 print 永远白字）。现在彩色只
    /// 影响本行，Python 命令行仍然必须着色。
    #[test]
    fn colored_motd_does_not_disable_highlight_on_later_lines() {
        let mut t = Term::new(6, 80);
        t.write(b"\x1b[31m\x1b[32m\x1b[33m\x1b[34m\x1b[35m\x1b[36mCOLORFUL BANNER 12345\x1b[0m\r\n");
        t.write(b">>> print(a)\r\n");
        let row0 = highlight_row(t.parser.screen(), 0, 80);
        assert!(row0.iter().all(|x| x.is_none()), "彩色 banner 行本身跳过叠加");
        let row1 = highlight_row(t.parser.screen(), 1, 80);
        assert!(row1[4].is_some(), "banner 之后的 python 命令行仍要高亮");
        assert_eq!(row1.len(), 80, "高亮数组按列对齐");
    }

    /// 中文宽字符 + 数字混排时，高亮数组仍按列对齐，续列与中文不着色
    #[test]
    fn highlight_row_keeps_columns_aligned_with_cjk() {
        let mut t = Term::new(4, 40);
        t.write("ERROR 中文 42\r\n".as_bytes());
        let hl = highlight_row(t.parser.screen(), 0, 40);
        assert_eq!(hl.len(), 40);
        assert!(hl[0].is_some(), "ERROR 应被着色");
        // '中' 在 col6（wide），col7 是续列；'文' 在 col8，col9 是续列
        assert_eq!(hl[6], None, "中文本身不参与着色规则");
        assert_eq!(hl[7], None, "宽字符续列不能被染色");
        assert_eq!(hl[9], None, "宽字符续列不能被染色");
        assert!(hl[11].is_some(), "数字 42 应被着色");
    }
}
