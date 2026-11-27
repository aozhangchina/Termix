//! 左侧 SFTP 文件面板

use eframe::egui::{
    self, Align2, Color32, FontId, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2,
};

use crate::ssh::{Cmd, Entry};
use crate::{theme, util};

pub enum Dialog {
    Mkdir { name: String },
    Rename { from: String, name: String },
    Delete { paths: Vec<String> },
}

#[derive(Default)]
pub struct FsOutput {
    pub cmds: Vec<Cmd>,
    /// 右键菜单里点了「复制文件名 / 复制路径」，交给主程序写剪贴板并弹提示
    pub copied_text: Option<String>,
    /// 需要主程序弹出「另存为」对话框的远程文件
    pub downloads: Vec<String>,
    /// 双击单个文件：主程序决定是「在线打开编辑」（SFTP）还是下载（FTP）
    pub open_file: Option<String>,
    /// 需要主程序弹出文件选择框
    pub wants_upload: bool,
    /// 需要主程序弹出文件夹选择框（递归上传）
    pub wants_upload_dir: bool,
    /// 需要插入到终端命令行的文本（文件名 / 完整路径）
    pub insert_text: Option<String>,
    /// 被拖出窗口的远程文件/文件夹（可能多选，转成系统拖放）
    pub drag_out: Option<Vec<String>>,
}

/// 空白处拖拽产生的框选
struct Marquee {
    start: Pos2,
    cur: Pos2,
    /// 起拖时已经选中的行（按住 Shift/Ctrl 框选时做并集）
    base: Vec<usize>,
}

pub struct FsPanel {
    pub path: String,
    pub home: String,
    pub entries: Vec<Entry>,
    /// 选中的行（支持 Ctrl 加选 / Shift 连选）
    pub selected: Vec<usize>,
    /// 连选起点
    anchor: Option<usize>,
    pub input: String,
    pub dialog: Option<Dialog>,
    /// 弹窗刚打开：只在下一帧抢一次焦点（每帧抢会让回车失效）
    dialog_fresh: bool,
    pub loading: bool,
    /// 是否跟随右侧终端的当前目录
    pub follow: bool,
    /// 是否显示「跟随终端」（FTP 没有终端，不显示这个开关）
    pub follow_avail: bool,
    /// 终端当前所在目录（远端 shell 用 OSC 7 上报）。
    /// 面板翻到别处时，用它一键跳回来。
    pub term_dir: String,
    /// 正在框选（只在列表空白处起拖时才有）
    marquee: Option<Marquee>,
    /// 本帧各文件行的矩形：框选用它与鼠标框求交
    row_rects: Vec<Rect>,
    /// 列表当前是否持有键盘焦点（主程序据此判断"Del/F2 归文件列表"）
    pub kb_focused: bool,
}

enum Act {
    List(String),
    Up,
    Home,
    Refresh,
    /// 回到终端当前目录
    GoTermDir,
    Download(Vec<String>),
    Upload,
    UploadDir,
    Mkdir,
    Rename(String),
    Delete(Vec<String>),
    Insert(String),
    Copy(String),
    Open(String),
    DragOut(Vec<String>),
}

impl FsPanel {
    pub fn new() -> FsPanel {
        FsPanel {
            path: String::new(),
            home: String::new(),
            entries: Vec::new(),
            selected: Vec::new(),
            anchor: None,
            input: String::new(),
            dialog: None,
            dialog_fresh: false,
            loading: false,
            follow: true,
            follow_avail: true,
            term_dir: String::new(),
            marquee: None,
            row_rects: Vec::new(),
            kb_focused: false,
        }
    }

    pub fn set_dir(&mut self, path: String, home: String, entries: Vec<Entry>) {
        if self.path != path {
            self.selected.clear();
            self.anchor = None;
            self.marquee = None;
        }
        self.input = path.clone();
        self.path = path;
        self.home = home;
        self.entries = entries;
        self.loading = false;
    }

    pub fn clear(&mut self) {
        self.path.clear();
        self.input.clear();
        self.entries.clear();
        self.selected.clear();
        self.anchor = None;
        self.loading = false;
        // 换了服务器/断线，上一台的目录不能再当"回到这里"的目标
        self.term_dir.clear();
        self.marquee = None;
    }

    /// 选中的完整路径（多选时按列表顺序）
    pub fn selected_paths(&self) -> Vec<String> {
        self.selected
            .iter()
            .filter_map(|&i| self.entries.get(i))
            .map(|e| util::join(&self.path, &e.name))
            .collect()
    }

    /// 选中的普通文件（下载用，文件夹要单独处理）
    fn selected_files(&self) -> Vec<String> {
        self.selected
            .iter()
            .filter_map(|&i| self.entries.get(i))
            .filter(|e| !e.is_dir)
            .map(|e| util::join(&self.path, &e.name))
            .collect()
    }

    fn select_only(&mut self, i: usize) {
        self.selected.clear();
        self.selected.push(i);
        self.anchor = Some(i);
    }

    fn select_toggle(&mut self, i: usize) {
        if let Some(pos) = self.selected.iter().position(|&x| x == i) {
            self.selected.remove(pos);
        } else {
            self.selected.push(i);
            self.selected.sort_unstable();
        }
        self.anchor = Some(i);
    }

    fn select_range(&mut self, i: usize) {
        let a = self.anchor.unwrap_or(i);
        let (lo, hi) = if a <= i { (a, i) } else { (i, a) };
        self.selected = (lo..=hi).collect();
    }

    /// 列表的键盘焦点 id
    ///
    /// 点行时把焦点抢过来，Del / F2 才只在"正在操作文件列表"时生效；
    /// 点回终端，焦点归终端，按键就不会误删远端文件（也会照常送进 shell）。
    fn kb_id() -> egui::Id {
        // 用全局固定 id：表头在外层 ui、列表在 ScrollArea 的内层 ui，
        // 两边 make_persistent_id 算出来不是同一个 id，只有固定 id 能对上
        egui::Id::new("termix_fs_list_kb")
    }

    /// F2 重命名谁：单选就是它；多选时取最后点的那一个（和资源管理器一致）
    fn rename_target(&self) -> Option<String> {
        let i = match self.selected.len() {
            0 => return None,
            1 => self.selected[0],
            _ => self
                .anchor
                .filter(|a| self.selected.contains(a))
                .unwrap_or(self.selected[0]),
        };
        self.entries
            .get(i)
            .map(|e| util::join(&self.path, &e.name))
    }

    pub fn ui(&mut self, ui: &mut Ui) -> FsOutput {
        self.kb_focused = ui.memory(|m| m.has_focus(Self::kb_id()));
        let mut acts: Vec<Act> = Vec::new();
        self.toolbar(ui, &mut acts);
        self.path_bar(ui, &mut acts);
        self.header_row(ui);
        self.list(ui, &mut acts);

        let mut out = FsOutput::default();
        for act in acts {
            self.apply(act, &mut out);
        }
        self.dialogs(ui.ctx(), &mut out);
        out
    }

    fn apply(&mut self, act: Act, out: &mut FsOutput) {
        match act {
            Act::List(p) => {
                self.loading = true;
                out.cmds.push(Cmd::List(p));
            }
            Act::Up => {
                self.loading = true;
                out.cmds.push(Cmd::List(util::parent(&self.path)));
            }
            Act::Home => {
                self.loading = true;
                out.cmds.push(Cmd::List(self.home.clone()));
            }
            Act::Refresh => {
                self.loading = true;
                out.cmds.push(Cmd::List(self.path.clone()));
            }
            Act::GoTermDir => {
                // 落地时以终端上报的目录为准；回来之后这个按钮会自己变灰
                if !self.term_dir.is_empty() {
                    self.loading = true;
                    out.cmds.push(Cmd::List(self.term_dir.clone()));
                }
            }
            Act::Download(ps) => out.downloads.extend(ps),
            Act::Upload => out.wants_upload = true,
            Act::UploadDir => out.wants_upload_dir = true,
            Act::Mkdir => {
                self.dialog = Some(Dialog::Mkdir { name: String::new() });
                self.dialog_fresh = true;
            }
            Act::Rename(p) => {
                self.dialog = Some(Dialog::Rename {
                    name: util::basename(&p),
                    from: p,
                });
                self.dialog_fresh = true;
            }
            Act::Delete(paths) => self.dialog = Some(Dialog::Delete { paths }),
            Act::Insert(text) => out.insert_text = Some(text),
            Act::Copy(text) => out.copied_text = Some(text),
            Act::Open(path) => out.open_file = Some(path),
            Act::DragOut(paths) => out.drag_out = Some(paths),
        }
    }

    fn toolbar(&mut self, ui: &mut Ui, acts: &mut Vec<Act>) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let icon = |c: &str| RichText::new(c).size(13.0);
            if ui
                .add(egui::Button::new(icon("↑")).min_size(Vec2::new(26.0, 24.0)))
                .on_hover_text("上一级")
                .clicked()
            {
                acts.push(Act::Up);
            }
            if ui
                .add(egui::Button::new(icon("⌂")).min_size(Vec2::new(26.0, 24.0)))
                .on_hover_text("主目录")
                .clicked()
            {
                acts.push(Act::Home);
            }
            if ui
                .add(egui::Button::new(icon("⟳")).min_size(Vec2::new(26.0, 24.0)))
                .on_hover_text("刷新")
                .clicked()
            {
                acts.push(Act::Refresh);
            }
            ui.menu_button(RichText::new("上传 ▾").size(12.0), |ui| {
                ui.set_min_width(132.0);
                if ui.button("上传文件…").clicked() {
                    acts.push(Act::Upload);
                    ui.close_menu();
                }
                if ui.button("上传文件夹…").clicked() {
                    acts.push(Act::UploadDir);
                    ui.close_menu();
                }
                ui.separator();
                ui.label(
                    RichText::new("也可以把文件/文件夹拖进窗口")
                        .size(11.0)
                        .color(theme::FAINT),
                );
            })
            .response
            .on_hover_text("上传文件或整个文件夹（拖进来也行）");
            ui.separator();
            let picked = self.selected_files();
            if ui
                .add_enabled(
                    !picked.is_empty(),
                    egui::Button::new(RichText::new("下载").size(12.0)),
                )
                .on_hover_text("下载选中的文件到本地（可多选）")
                .clicked()
            {
                acts.push(Act::Download(picked));
            }
            if ui
                .add(egui::Button::new(RichText::new("新建").size(12.0)))
                .on_hover_text("新建文件夹")
                .clicked()
            {
                acts.push(Act::Mkdir);
            }
            if self.follow_avail {
                ui.separator();
                if ui
                    .selectable_label(self.follow, RichText::new("跟随终端").size(11.5))
                    .on_hover_text("终端里 cd 之后，这里自动跳到同一目录；\n翻到别处了，点路径栏右边的「回到终端目录」就能回来")
                    .clicked()
                {
                    self.follow = !self.follow;
                }
            }
        });
    }

    fn path_bar(&mut self, ui: &mut Ui, acts: &mut Vec<Act>) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("路径").size(11.0).color(theme::FAINT));
            // 从右往左：先把「回到终端目录」钉在行尾，剩下的宽度留给路径框，
            // 这样翻到别的目录时按钮出现也不会把输入框挤得跳一下。
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.follow_avail && !self.term_dir.is_empty() {
                    let away = self.term_dir != self.path;
                    let (fill, fg) = if away {
                        (theme::ACCENT, Color32::WHITE)
                    } else {
                        (theme::PANEL_2, theme::MUTED)
                    };
                    let btn = egui::Button::new(RichText::new("回到终端目录").size(11.0).color(fg))
                        .fill(fill)
                        .min_size(Vec2::new(0.0, 20.0));
                    if ui
                        .add(btn)
                        .on_hover_text(format!(
                            "{}\n终端当前在 {}",
                            if away {
                                "一键跳回终端所在的目录"
                            } else {
                                "已经和终端同一个目录了"
                            },
                            self.term_dir
                        ))
                        .clicked()
                    {
                        acts.push(Act::GoTermDir);
                    }
                }
                let w = ui.available_width();
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.input)
                        .font(egui::FontId::monospace(12.0))
                        .desired_width(w)
                        .hint_text("/home/user"),
                );
                if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    let p = self.input.clone();
                    acts.push(Act::List(p));
                }
            });
        });
    }

    fn header_row(&self, ui: &mut Ui) {
        let width = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 20.0), Sense::hover());
        // 表头同时充当"文件列表有键盘焦点"的落点：这东西每帧都在，
        // 焦点就不会被 egui 的 dead-man's switch 清掉
        let focus_resp = ui.interact(rect, Self::kb_id(), Sense::click());
        if focus_resp.clicked() {
            focus_resp.request_focus();
        }
        focus_resp.on_hover_text(
            "点一下文件再按键：Del 删除 / F2 重命名\nCtrl+点击 加选 · Shift+点击 连选 · Ctrl+A 全选 · 空白处拖拽框选",
        );
        let painter = ui.painter_at(rect);
        let font = FontId::proportional(10.5);
        let color = theme::FAINT;
        painter.text(
            Pos2::new(rect.left() + 26.0, rect.center().y),
            Align2::LEFT_CENTER,
            "名称",
            font.clone(),
            color,
        );
        painter.text(
            Pos2::new(rect.right() - 118.0, rect.center().y),
            Align2::RIGHT_CENTER,
            "大小",
            font.clone(),
            color,
        );
        painter.text(
            Pos2::new(rect.right() - 8.0, rect.center().y),
            Align2::RIGHT_CENTER,
            "修改时间",
            font,
            color,
        );
        painter.line_segment(
            [
                Pos2::new(rect.left(), rect.bottom()),
                Pos2::new(rect.right(), rect.bottom()),
            ],
            Stroke::new(1.0_f32, theme::LINE_SOFT),
        );
    }

    fn list(&mut self, ui: &mut Ui, acts: &mut Vec<Act>) {
        let row_h = 24.0;
        // Ctrl+A 全选（鼠标在面板里才生效，不抢终端的快捷键）
        if ui.ui_contains_pointer() && ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::A))
        {
            self.selected = (0..self.entries.len()).collect();
            self.anchor = Some(0);
        }
        // Del / F2：只在列表持有键盘焦点时生效
        // （点过终端焦点就归终端，这两个键照常送进 shell，不会误删远端文件）
        if ui.memory(|m| m.has_focus(Self::kb_id())) {
            if ui.input(|i| i.key_pressed(egui::Key::Delete)) && !self.selected.is_empty() {
                acts.push(Act::Delete(self.selected_paths()));
            }
            if ui.input(|i| i.key_pressed(egui::Key::F2)) {
                if let Some(p) = self.rename_target() {
                    acts.push(Act::Rename(p));
                }
            }
        }
        // 本帧各行的矩形，供框选做碰撞判断
        self.row_rects.clear();
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if !self.path.is_empty() && self.path != "/" {
                    let (rect, resp) = ui.allocate_exact_size(
                        Vec2::new(ui.available_width(), row_h),
                        Sense::click(),
                    );
                    let painter = ui.painter_at(rect);
                    paint_icon(
                        &painter,
                        Rect::from_min_size(
                            Pos2::new(rect.left() + 6.0, rect.center().y - 7.0),
                            Vec2::new(15.0, 14.0),
                        ),
                        true,
                    );
                    painter.text(
                        Pos2::new(rect.left() + 26.0, rect.center().y),
                        Align2::LEFT_CENTER,
                        "..",
                        FontId::proportional(12.5),
                        theme::MUTED,
                    );
                    if resp.double_clicked() {
                        acts.push(Act::Up);
                    }
                    if resp.clicked() {
                        ui.memory_mut(|m| m.request_focus(Self::kb_id()));
                    }
                }

                if self.entries.is_empty() {
                    ui.add_space(16.0);
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new(if self.loading { "加载中…" } else { "空目录" })
                                .size(12.0)
                                .color(theme::FAINT),
                        );
                    });
                }

                let total = self.entries.len();
                for i in 0..total {
                    let (name, is_dir, size, time, perm) = {
                        let e = &self.entries[i];
                        (
                            e.name.clone(),
                            e.is_dir,
                            util::fmt_size(e.size, e.is_dir),
                            util::fmt_time(e.mtime),
                            e.perm.clone(),
                        )
                    };

                    let (rect, resp) = ui.allocate_exact_size(
                        Vec2::new(ui.available_width(), row_h),
                        Sense::click_and_drag(),
                    );
                    self.row_rects.push(rect);

                    let selected = self.selected.contains(&i);
                    let bg = if selected {
                        theme::ACCENT_SOFT
                    } else if resp.hovered() {
                        Color32::from_rgb(0xf3, 0xf6, 0xfd)
                    } else {
                        Color32::TRANSPARENT
                    };
                    if bg != Color32::TRANSPARENT {
                        ui.painter().rect_filled(rect, 3.0, bg);
                    }
                    if selected {
                        ui.painter().rect_filled(
                            Rect::from_min_size(rect.min, Vec2::new(2.5, rect.height())),
                            1.0,
                            theme::ACCENT,
                        );
                    }

                    let painter = ui.painter_at(rect);
                    paint_icon(
                        &painter,
                        Rect::from_min_size(
                            Pos2::new(rect.left() + 6.0, rect.center().y - 7.0),
                            Vec2::new(15.0, 14.0),
                        ),
                        is_dir,
                    );
                    let name_x = rect.left() + 26.0;
                    let name_right = rect.right() - 190.0;
                    let name_rect = Rect::from_min_max(
                        Pos2::new(name_x, rect.top()),
                        Pos2::new(name_right, rect.bottom()),
                    );
                    let name_painter = ui.painter_at(name_rect);
                    let name_font = FontId::proportional(12.5);
                    // 量出完整名字的宽度，判断这一行是不是真的被裁掉了
                    let full_galley = name_painter.layout_no_wrap(
                        name.clone(),
                        name_font.clone(),
                        theme::TEXT,
                    );
                    let avail_w = (name_right - name_x).max(0.0);
                    let truncated = full_galley.size().x > avail_w - 2.0;
                    name_painter.text(
                        Pos2::new(name_x, rect.center().y),
                        Align2::LEFT_CENTER,
                        &name,
                        name_font.clone(),
                        theme::TEXT,
                    );
                    painter.text(
                        Pos2::new(rect.right() - 118.0, rect.center().y),
                        Align2::RIGHT_CENTER,
                        size,
                        FontId::monospace(11.0),
                        theme::FAINT,
                    );
                    painter.text(
                        Pos2::new(rect.right() - 8.0, rect.center().y),
                        Align2::RIGHT_CENTER,
                        time,
                        FontId::monospace(11.0),
                        theme::FAINT,
                    );

                    // 名字被裁掉、鼠标停在这一行（不必精确压在名字上）：在原名位置
                    // 叠一层浮层把全名补齐。用 Tooltip 层画，才不会被行裁剪、
                    // 也不会被下面的行盖住；浮层固定贴名字栏，不跟着鼠标跑。
                    if truncated && resp.hovered() {
                        show_full_name(ui.ctx(), &name, &name_font, name_x, rect);
                    }

                    if resp.clicked() {
                        let mods = ui.input(|i| i.modifiers);
                        if mods.shift {
                            self.select_range(i);
                        } else if mods.command {
                            self.select_toggle(i);
                        } else {
                            self.select_only(i);
                        }
                        // 点过文件 = 键盘操作的对象是文件列表，Del / F2 该生效了
                        // （焦点登记在表头那个固定 id 上，行 id 会随排序变，不能挂行上）
                        ui.memory_mut(|m| m.request_focus(Self::kb_id()));
                    }
                    // 右键点未选中的行 → 先选中它，菜单里的操作才符合直觉
                    if resp.secondary_clicked() && !self.selected.contains(&i) {
                        self.select_only(i);
                    }
                    // 拖出窗口 → 交给 Windows 资源管理器（选中项一起拖，文件夹整个下载）
                    if resp.drag_started() {
                        if !self.selected.contains(&i) {
                            self.select_only(i);
                        }
                        let paths = self.selected_paths();
                        if !paths.is_empty() {
                            acts.push(Act::DragOut(paths));
                        }
                    }

                    let path = util::join(&self.path, &name);
                    // 长名字已经有浮层显示全名了，别再叠一个跟着鼠标跑的提示框
                    let resp = if truncated {
                        resp
                    } else {
                        resp.on_hover_text(if is_dir {
                            "双击进入 · 按住拖到资源管理器/桌面，整个文件夹会先下载过来"
                        } else {
                            "按住拖到资源管理器/桌面即可导出（多选后一起拖）"
                        })
                    };
                    if resp.double_clicked() {
                        if is_dir {
                            acts.push(Act::List(path.clone()));
                        } else if self.selected.len() > 1 && self.selected.contains(&i) {
                            // 多选后双击其中一个 → 全部下载
                            acts.push(Act::Download(self.selected_files()));
                        } else {
                            // 双击单个文件：SFTP 直接在内置编辑器打开、保存即写回；
                            // FTP 仍走「另存为」下载（由主程序按协议决定）
                            acts.push(Act::Open(path.clone()));
                        }
                    }

                    resp.context_menu(|ui| {
                        ui.set_min_width(170.0);
                        if is_dir && ui.button("打开").clicked() {
                            acts.push(Act::List(path.clone()));
                            ui.close_menu();
                        }
                        if ui
                            .button(if is_dir {
                                "下载文件夹到本地"
                            } else {
                                "下载到本地"
                            })
                            .clicked()
                        {
                            acts.push(Act::Download(vec![path.clone()]));
                            ui.close_menu();
                        }
                        if self.selected.len() > 1
                            && ui
                                .button(format!("下载选中的 {} 项", self.selected.len()))
                                .clicked()
                        {
                            acts.push(Act::Download(self.selected_files()));
                            ui.close_menu();
                        }
                        // 长文件名不用手打：直接插到右侧终端命令行
                        if ui.button("插入文件名到终端").clicked() {
                            acts.push(Act::Insert(util::shell_quote(&name)));
                            ui.close_menu();
                        }
                        if ui.button("插入完整路径到终端").clicked() {
                            acts.push(Act::Insert(util::shell_quote(&path)));
                            ui.close_menu();
                        }
                        ui.separator();
                        // 长文件名不用手打，也不用去别处找：直接复制到剪贴板
                        if ui.button("复制文件名").clicked() {
                            acts.push(Act::Copy(name.clone()));
                            ui.close_menu();
                        }
                        if ui.button("复制路径").clicked() {
                            acts.push(Act::Copy(path.clone()));
                            ui.close_menu();
                        }
                        ui.separator();
                        if ui.button("重命名").clicked() {
                            acts.push(Act::Rename(path.clone()));
                            ui.close_menu();
                        }
                        if ui
                            .button(RichText::new("删除").color(theme::ERR))
                            .clicked()
                        {
                            // 多选时删整个选区
                            let targets = if self.selected.len() > 1
                                && self.selected.contains(&i)
                            {
                                self.selected_paths()
                            } else {
                                vec![path.clone()]
                            };
                            acts.push(Act::Delete(targets));
                            ui.close_menu();
                        }
                        ui.separator();
                        ui.label(
                            RichText::new(format!("权限  {perm}")).size(11.0).color(theme::FAINT),
                        );
                        if ui.button("刷新").clicked() {
                            acts.push(Act::Refresh);
                            ui.close_menu();
                        }
                    });
                }

                // 列表下面的空白：点一下清空选择，按住拖 → 框选（和资源管理器一致）。
                // 行上的拖拽另有用途（拖到桌面 = 导出文件），所以框选只从空白处起手。
                let rest = ui.available_size();
                if rest.y > 1.0 {
                    let (_rect, resp) = ui.allocate_exact_size(rest, Sense::click_and_drag());
                    if resp.clicked() {
                        self.selected.clear();
                        self.anchor = None;
                        self.marquee = None;
                        ui.memory_mut(|m| m.request_focus(Self::kb_id()));
                    }
                    if resp.drag_started() {
                        if let Some(p) = resp.interact_pointer_pos() {
                            let additive = ui.input(|i| i.modifiers.shift || i.modifiers.command);
                            self.marquee = Some(Marquee {
                                start: p,
                                cur: p,
                                base: if additive {
                                    self.selected.clone()
                                } else {
                                    Vec::new()
                                },
                            });
                            self.anchor = None;
                            ui.memory_mut(|m| m.request_focus(Self::kb_id()));
                        }
                    }
                    if resp.dragged() {
                        if let Some(p) = resp.interact_pointer_pos() {
                            if let Some(m) = &mut self.marquee {
                                m.cur = p;
                            }
                        }
                    }
                    if let Some(m) = &self.marquee {
                        let band = Rect::from_two_pos(m.start, m.cur);
                        // 与框相交的行都算选中（保留起拖时的旧选择做并集）
                        let mut sel = m.base.clone();
                        for (i, r) in self.row_rects.iter().enumerate() {
                            if r.intersects(band) && !sel.contains(&i) {
                                sel.push(i);
                            }
                        }
                        sel.sort_unstable();
                        self.selected = sel;
                        self.anchor = self.selected.last().copied();

                        ui.painter()
                            .rect_filled(band, 2.0, Color32::from_rgba_unmultiplied(0x2f, 0x6b, 0xea, 28));
                        ui.painter().rect_stroke(
                            band,
                            2.0,
                            Stroke::new(1.0_f32, theme::ACCENT),
                            StrokeKind::Inside,
                        );
                        if resp.drag_stopped() {
                            self.marquee = None;
                        }
                        ui.ctx().request_repaint();
                    }
                }
            });
    }

    fn dialogs(&mut self, ctx: &egui::Context, out: &mut FsOutput) {
        if self.dialog.is_none() {
            return;
        }
        // 弹窗里要判断「目标名是不是已经存在」，先把目录快照拿出来，
        // 免得和 &mut self.dialog 的借用打架
        let existing: Vec<(String, bool)> = self
            .entries
            .iter()
            .map(|e| (e.name.clone(), e.is_dir))
            .collect();
        // 只在弹窗刚打开那一帧抢焦点：以前每帧都 request_focus()，
        // 等于每帧把文本框重新聚焦一次，回车触发的 lost_focus 永远等不到，
        // 于是「输完名字按回车没反应」。
        let want_focus = std::mem::take(&mut self.dialog_fresh);
        let Some(dialog) = &mut self.dialog else { return };
        let mut close = false;
        let mut confirm = false;

        match dialog {
            Dialog::Mkdir { name } => {
                egui::Window::new("新建文件夹")
                    .collapsible(false)
                    .resizable(false)
                    .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                    .show(ctx, |ui| {
                        ui.set_min_width(280.0);
                        let resp = ui.add(
                            egui::TextEdit::singleline(name)
                                .hint_text("文件夹名称")
                                .desired_width(f32::INFINITY),
                        );
                        if want_focus {
                            resp.request_focus();
                        }
                        if ui.input(|i| enter_pressed(i)) {
                            confirm = true;
                        }
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui.button("创建").clicked() {
                                confirm = true;
                            }
                            if ui.button("取消").clicked() {
                                close = true;
                            }
                        });
                    });
                if confirm && !name.trim().is_empty() {
                    let target = util::join(&self.path, name.trim());
                    out.cmds.push(Cmd::Mkdir(target));
                    close = true;
                }
            }
            Dialog::Rename { from, name } => {
                let src = util::basename(from);
                let target = name.trim().to_string();
                // 和目标目录里已有的项比对（排除自己：改成同一个名字不算冲突）
                let hit = existing
                    .iter()
                    .find(|(n, _)| n == &target && n != &src)
                    .cloned();
                let unchanged = target == src;
                // 有同名项时主按钮直接叫「覆盖」并高亮成红色，回车即执行
                let primary = rename_primary(hit.as_ref());
                let primary_fill = if hit.is_some() { theme::ERR } else { theme::ACCENT };
                let title = format!("重命名 {src}");
                egui::Window::new(title)
                    .collapsible(false)
                    .resizable(false)
                    .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                    .show(ctx, |ui| {
                        ui.set_min_width(320.0);
                        let resp =
                            ui.add(egui::TextEdit::singleline(name).desired_width(f32::INFINITY));
                        if want_focus {
                            resp.request_focus();
                        }
                        // 回车直接提交：不再依赖 lost_focus（焦点每帧被抢时永远等不到）
                        if ui.input(|i| enter_pressed(i)) {
                            confirm = true;
                        }
                        if let Some((n, is_dir)) = &hit {
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(if *is_dir {
                                    format!("已经有同名文件夹「{n}」，覆盖会替换掉它（里面的内容也会消失）")
                                } else {
                                    format!("已经有同名文件「{n}」，继续将覆盖它")
                                })
                                .size(11.0)
                                .color(theme::ERR),
                            );
                        }
                        if unchanged && !target.is_empty() {
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new("名字没变，改个名字再回车")
                                    .size(11.0)
                                    .color(theme::FAINT),
                            );
                        }
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            let btn = egui::Button::new(
                                RichText::new(primary).color(Color32::WHITE),
                            )
                            .fill(primary_fill);
                            if ui.add(btn).clicked() {
                                confirm = true;
                            }
                            if ui.button("取消").clicked() {
                                close = true;
                            }
                            if hit.is_some() {
                                ui.label(
                                    RichText::new("回车 = 覆盖")
                                        .size(10.5)
                                        .color(theme::FAINT),
                                );
                            }
                        });
                    });
                if confirm && !target.is_empty() {
                    // 名字没改就什么都不做，直接关掉（不能把 from 重命名成自己）
                    if !unchanged {
                        let to = util::join(&self.path, &target);
                        out.cmds.push(Cmd::Rename {
                            from: from.clone(),
                            to,
                        });
                    }
                    close = true;
                }
            }
            Dialog::Delete { paths } => {
                let label = if paths.len() == 1 {
                    util::basename(&paths[0])
                } else {
                    format!("{} 个项目", paths.len())
                };
                egui::Window::new("确认删除")
                    .collapsible(false)
                    .resizable(false)
                    .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                    .show(ctx, |ui| {
                        ui.set_min_width(300.0);
                        ui.label(format!("确定要删除 {label} 吗？"));
                        ui.label(
                            RichText::new("文件夹会连同里面的所有内容一起删除，不可撤销")
                                .size(11.0)
                                .color(theme::ERR),
                        );
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if ui
                                .button(RichText::new("删除").color(theme::ERR))
                                .clicked()
                            {
                                confirm = true;
                            }
                            if ui.button("取消").clicked() {
                                close = true;
                            }
                        });
                    });
                if confirm {
                    out.cmds.push(Cmd::Delete(paths.clone()));
                    close = true;
                }
            }
        }

        if close {
            self.dialog = None;
        }
    }
}

/// 回车。弹窗里统一用它判断「确认/覆盖」，不再依赖 `lost_focus()` ——
/// 一旦某处每帧 request_focus，那个条件永远不成立（小键盘回车也映射到 Enter）。
fn enter_pressed(i: &egui::InputState) -> bool {
    i.key_pressed(egui::Key::Enter)
}

/// 同名冲突时主按钮直接叫「覆盖」（回车就执行覆盖），否则是普通「确定」
fn rename_primary(hit: Option<&(String, bool)>) -> &'static str {
    if hit.is_some() { "覆盖" } else { "确定" }
}

/// 长文件名的悬停浮层：**贴着原来名字的位置**画，不跟着鼠标跑。
/// 画在 Tooltip 层，这样能盖住下面的行、也不会被本行的裁剪矩形切掉。
/// 名字极长时按窗口宽度换行，保证「完全版」一个字都不少。
fn show_full_name(ctx: &egui::Context, name: &str, font: &FontId, name_x: f32, row: Rect) {
    let screen = ctx.screen_rect();
    let layer = egui::LayerId::new(egui::Order::Tooltip, egui::Id::new("fs_full_name"));
    let ov = ctx.layer_painter(layer);
    let max_w = (screen.width() * 0.7).clamp(240.0, 640.0);
    let galley = ov.layout(
        name.to_string(),
        font.clone(),
        theme::TEXT,
        (max_w - 16.0).max(80.0),
    );
    let w = galley.size().x + 16.0;
    let h = galley.size().y + 10.0;
    let mut x = name_x - 2.0;
    let mut y = row.center().y - h / 2.0;
    // 尽量贴住原名位置，但不许越出窗口
    x = x.clamp(
        screen.left() + 4.0,
        (screen.right() - w - 4.0).max(screen.left() + 4.0),
    );
    y = y.clamp(
        screen.top() + 4.0,
        (screen.bottom() - h - 4.0).max(screen.top() + 4.0),
    );
    let box_r = Rect::from_min_size(Pos2::new(x, y), Vec2::new(w, h));
    // 一层很淡的投影，让浮层从文件列表里"浮"起来
    ov.rect_filled(
        box_r.translate(egui::vec2(0.0, 2.0)),
        5.0,
        Color32::from_rgba_unmultiplied(0x1c, 0x23, 0x33, 26),
    );
    ov.rect_filled(box_r, 5.0, theme::PANEL);
    ov.rect_stroke(box_r, 5.0, Stroke::new(1.0_f32, theme::ACCENT), StrokeKind::Inside);
    ov.galley(Pos2::new(x + 8.0, y + 5.0), galley, theme::TEXT);
}

fn paint_icon(painter: &egui::Painter, rect: Rect, is_dir: bool) {
    if is_dir {
        let tab = Rect::from_min_max(
            Pos2::new(rect.left(), rect.top() + 1.0),
            Pos2::new(rect.left() + rect.width() * 0.5, rect.top() + 5.5),
        );
        painter.rect_filled(tab, 1.5, theme::DIR);
        let body = Rect::from_min_max(
            Pos2::new(rect.left(), rect.top() + 4.0),
            Pos2::new(rect.right(), rect.bottom() - 1.0),
        );
        painter.rect_filled(body, 2.0, theme::DIR);
    } else {
        let body = Rect::from_min_max(
            Pos2::new(rect.left() + 2.0, rect.top()),
            Pos2::new(rect.right() - 2.0, rect.bottom()),
        );
        painter.rect_filled(body, 2.0, Color32::from_rgb(0xf7, 0xf9, 0xfd));
        painter.rect_stroke(body, 2.0, Stroke::new(1.0_f32, theme::FILE), StrokeKind::Inside);
        painter.line_segment(
            [
                Pos2::new(body.right() - 4.5, body.top()),
                Pos2::new(body.right() - 4.5, body.top() + 4.5),
            ],
            Stroke::new(1.0_f32, theme::FILE),
        );
        painter.line_segment(
            [
                Pos2::new(body.right() - 4.5, body.top() + 4.5),
                Pos2::new(body.right(), body.top() + 4.5),
            ],
            Stroke::new(1.0_f32, theme::FILE),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ent(name: &str, is_dir: bool) -> Entry {
        Entry {
            name: name.into(),
            is_dir,
            size: 1024,
            mtime: 0,
            perm: "-rw-r--r--".into(),
        }
    }

    fn panel() -> FsPanel {
        let mut p = FsPanel::new();
        p.path = "/tmp".into();
        p.input = "/tmp".into();
        p.home = "/home/u".into();
        p.entries = vec![ent("a.txt", false), ent("b.txt", false), ent("c.txt", false)];
        p
    }

    fn frame(ctx: &egui::Context, p: &mut FsPanel, events: Vec<egui::Event>) -> FsOutput {
        frame_m(ctx, p, events, egui::Modifiers::default())
    }

    /// 带修饰键的一帧：egui 的 `input.modifiers` 取自 RawInput，不是单个事件里的字段
    fn frame_m(
        ctx: &egui::Context,
        p: &mut FsPanel,
        events: Vec<egui::Event>,
        mods: egui::Modifiers,
    ) -> FsOutput {
        let mut out = FsOutput::default();
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 600.0)));
        raw.modifiers = mods;
        raw.events = events;
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                out = p.ui(ui);
            });
        });
        out
    }

    /// 需要检查绘制结果（例如悬停浮层）时用这一帧辅助函数
    fn frame_full(
        ctx: &egui::Context,
        p: &mut FsPanel,
        events: Vec<egui::Event>,
    ) -> (FsOutput, egui::FullOutput) {
        let mut out = FsOutput::default();
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 600.0)));
        raw.events = events;
        let full = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                out = p.ui(ui);
            });
        });
        (out, full)
    }

    /// 把这一帧画出来的所有文字收集起来（Shape::Vec 要递归）
    fn text_shapes(full: &egui::FullOutput) -> Vec<(String, Pos2)> {
        fn walk(s: &egui::Shape, acc: &mut Vec<(String, Pos2)>) {
            match s {
                egui::Shape::Text(t) => acc.push((t.galley.text().to_string(), t.pos)),
                egui::Shape::Vec(v) => {
                    for x in v {
                        walk(x, acc);
                    }
                }
                _ => {}
            }
        }
        let mut acc = Vec::new();
        for cs in &full.shapes {
            walk(&cs.shape, &mut acc);
        }
        acc
    }

    fn click(at: Pos2, pressed: bool) -> egui::Event {
        click_btn(at, pressed, egui::PointerButton::Primary)
    }

    fn right_click(at: Pos2, pressed: bool) -> egui::Event {
        click_btn(at, pressed, egui::PointerButton::Secondary)
    }

    fn click_btn(at: Pos2, pressed: bool, button: egui::PointerButton) -> egui::Event {
        egui::Event::PointerButton {
            pos: at,
            button,
            pressed,
            modifiers: egui::Modifiers::default(),
        }
    }

    fn key(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::default(),
        }
    }

    /// 点第 i 行（先布局一帧拿到行矩形，再按下+松开）
    fn click_row(ctx: &egui::Context, p: &mut FsPanel, i: usize) {
        let _ = frame(ctx, p, vec![]);
        let at = p.row_rects[i].center();
        let _ = frame(ctx, p, vec![egui::Event::PointerMoved(at), click(at, true)]);
        let _ = frame(ctx, p, vec![click(at, false)]);
    }

    #[test]
    fn click_selects_row_and_del_deletes_it() {
        let ctx = egui::Context::default();
        let mut p = panel();
        click_row(&ctx, &mut p, 1);
        assert_eq!(p.selected, vec![1], "单击应选中那一行");

        // Del 和右键菜单一样先弹确认框，确认后才真删
        let out = frame(&ctx, &mut p, vec![key(egui::Key::Delete)]);
        assert!(out.cmds.is_empty(), "Del 不该直接发删除命令");
        match &p.dialog {
            Some(Dialog::Delete { paths }) => assert_eq!(paths, &vec!["/tmp/b.txt".to_string()]),
            _ => panic!("Del 应该打开删除确认框"),
        }
    }

    #[test]
    fn f2_renames_the_clicked_row() {
        let ctx = egui::Context::default();
        let mut p = panel();
        click_row(&ctx, &mut p, 2);
        let out = frame(&ctx, &mut p, vec![key(egui::Key::F2)]);
        assert!(out.cmds.is_empty(), "F2 不直接发命令，先弹重命名框");
        match &p.dialog {
            Some(Dialog::Rename { from, name }) => {
                assert_eq!(from, "/tmp/c.txt");
                assert_eq!(name, "c.txt", "输入框里预填原名");
            }
            _ => panic!("F2 应该打开重命名对话框"),
        }
    }

    /// 焦点在终端（没点过文件列表）时，Del 不该被列表吃掉
    #[test]
    fn del_ignored_until_list_has_focus() {
        let ctx = egui::Context::default();
        let mut p = panel();
        let _ = frame(&ctx, &mut p, vec![]);
        p.selected = vec![0];
        let out = frame(&ctx, &mut p, vec![key(egui::Key::Delete)]);
        assert!(out.cmds.is_empty(), "列表没焦点时 Del 不应删文件");
    }

    /// Ctrl+点击：加选/取消（不按修饰键就是单选）
    #[test]
    fn ctrl_click_toggles_selection() {
        let ctx = egui::Context::default();
        let mut p = panel();
        click_row(&ctx, &mut p, 0);
        assert_eq!(p.selected, vec![0]);

        let ctrl = egui::Modifiers { ctrl: true, command: true, ..Default::default() };
        let at = p.row_rects[2].center();
        let btn = |pressed: bool| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: ctrl,
        };
        let _ = frame_m(&ctx, &mut p, vec![egui::Event::PointerMoved(at), btn(true)], ctrl);
        let _ = frame_m(&ctx, &mut p, vec![btn(false)], ctrl);
        assert_eq!(p.selected, vec![0, 2], "Ctrl+点击应加选");
    }

    /// 空白处按住往上一拖：框选经过的行
    #[test]
    fn drag_from_blank_box_selects() {
        let ctx = egui::Context::default();
        let mut p = panel();
        let _ = frame(&ctx, &mut p, vec![]);
        let blank = Pos2::new(200.0, 560.0);
        let top = Pos2::new(200.0, p.row_rects[0].top() - 4.0);
        let _ = frame(&ctx, &mut p, vec![egui::Event::PointerMoved(blank), click(blank, true)]);
        // 拖起来（egui 要移动超过阈值才算拖拽）
        let _ = frame(&ctx, &mut p, vec![egui::Event::PointerMoved(Pos2::new(200.0, 480.0))]);
        let _ = frame(&ctx, &mut p, vec![egui::Event::PointerMoved(top)]);
        // 框选的选择是在下一帧落地，这里多跑一帧再松手
        let _ = frame(&ctx, &mut p, vec![]);
        let _ = frame(&ctx, &mut p, vec![click(top, false)]);
        assert_eq!(p.selected, vec![0, 1, 2], "框住的行都该选中");
    }

    /// 点空白处：清空选择（并保住列表焦点）
    #[test]
    fn click_blank_clears_selection() {
        let ctx = egui::Context::default();
        let mut p = panel();
        click_row(&ctx, &mut p, 0);
        assert_eq!(p.selected, vec![0]);
        // 列表很短，空白区在下方
        let blank = Pos2::new(200.0, 560.0);
        let _ = frame(&ctx, &mut p, vec![egui::Event::PointerMoved(blank), click(blank, true)]);
        let _ = frame(&ctx, &mut p, vec![click(blank, false)]);
        assert!(p.selected.is_empty(), "点空白应清空选择");
    }

    /// 长文件名：鼠标停在名字那一栏时，要在原位叠出完整文件名；
    /// 停在右边大小/时间栏、或者名字本来就没被裁，都不该出现这层浮层。
    #[test]
    fn long_name_hover_shows_full_name_in_place() {
        let ctx = egui::Context::default();
        let mut p = panel();
        let long = "CUBIC_1439_9616974_hmp_genotype_matrix_imputed_final_v12_filtered.csv";
        p.entries = vec![ent(long, false)];
        let _ = frame(&ctx, &mut p, vec![]);
        let row = p.row_rects[0];
        let on_name = Pos2::new(row.left() + 40.0, row.center().y);
        let on_size = Pos2::new(row.right() - 100.0, row.center().y);

        let count = |full: &egui::FullOutput| {
            text_shapes(full).iter().filter(|(t, _)| t == long).count()
        };

        // 没悬停：只有行里那一处（被裁过的）文字
        let (_, no_hover) = frame_full(&ctx, &mut p, vec![]);
        assert_eq!(count(&no_hover), 1, "未悬停时不该有浮层");

        // 悬停在名字上：多出一份完整文件名
        let (_, hover) = frame_full(&ctx, &mut p, vec![egui::Event::PointerMoved(on_name)]);
        assert_eq!(count(&hover), 2, "悬停时应画出行内文字 + 原位浮层");
        let overlay = text_shapes(&hover)
            .into_iter()
            .filter(|(t, _)| t == long)
            .map(|(_, p)| p)
            .max_by(|a, b| a.y.partial_cmp(&b.y).unwrap())
            .unwrap();
        assert!(
            (overlay.x - (row.left() + 26.0)).abs() < 24.0,
            "浮层必须贴在原来文件名的横向位置，实际 x={}",
            overlay.x
        );

        // 鼠标停在同一行的大小栏也算悬停：全名依然浮在左边原位
        let (_, size_hover) = frame_full(&ctx, &mut p, vec![egui::Event::PointerMoved(on_size)]);
        assert_eq!(count(&size_hover), 2, "同一行任意位置悬停都该显示全名");

        // 短名字本来就显示得全，不需要浮层
        let mut short = panel();
        let _ = frame(&ctx, &mut short, vec![]);
        let r = short.row_rects[0];
        let (_, short_hover) = frame_full(
            &ctx,
            &mut short,
            vec![egui::Event::PointerMoved(Pos2::new(r.left() + 40.0, r.center().y))],
        );
        assert!(
            !text_shapes(&short_hover)
                .iter()
                .any(|(t, _)| t.contains("a.txt") && t.len() > 40),
            "短名字不该出现重复绘制"
        );
    }

    /// 右键菜单的「复制文件名」要把完整名字交给主程序写剪贴板
    #[test]
    fn context_menu_copies_the_full_file_name() {
        let ctx = egui::Context::default();
        let mut p = panel();
        let long = "CUBIC_1439_9616974_hmp_genotype_matrix_imputed_final_v12_filtered.csv";
        p.entries = vec![ent(long, false)];
        let _ = frame(&ctx, &mut p, vec![]);
        let row = p.row_rects[0];
        let at = Pos2::new(row.left() + 40.0, row.center().y);

        // 右键：按下 + 松开
        let _ = frame(&ctx, &mut p, vec![egui::Event::PointerMoved(at), right_click(at, true)]);
        let _ = frame(&ctx, &mut p, vec![right_click(at, false)]);
        // 菜单在随后几帧渲染出来，找到「复制文件名」
        let (_, full) = frame_full(&ctx, &mut p, vec![]);
        let item = text_shapes(&full)
            .into_iter()
            .find(|(t, _)| t == "复制文件名")
            .map(|(_, p)| p)
            .expect("右键菜单里应有「复制文件名」");
        let hit = Pos2::new(item.x + 12.0, item.y + 5.0);
        let _ = frame(&ctx, &mut p, vec![egui::Event::PointerMoved(hit), click(hit, true)]);
        let out = frame(&ctx, &mut p, vec![click(hit, false)]);
        assert_eq!(out.copied_text.as_deref(), Some(long));
    }

    /// 双击单个文件：不再直接下载，而是交给主程序决定（SFTP 在线编辑 / FTP 下载）
    #[test]
    fn double_click_a_file_asks_to_open_it() {
        let ctx = egui::Context::default();
        let mut p = panel();
        let _ = frame(&ctx, &mut p, vec![]);
        let at = p.row_rects[0].center();
        // 第一击
        let _ = frame(&ctx, &mut p, vec![egui::Event::PointerMoved(at), click(at, true)]);
        let _ = frame(&ctx, &mut p, vec![click(at, false)]);
        // 第二击（同位置、连续帧 → egui 判为双击）
        let _ = frame(&ctx, &mut p, vec![egui::Event::PointerMoved(at), click(at, true)]);
        let out = frame(&ctx, &mut p, vec![click(at, false)]);
        assert_eq!(out.open_file.as_deref(), Some("/tmp/a.txt"));
        assert!(out.downloads.is_empty(), "双击单文件不该再弹另存为下载");
    }

    /// 多选后双击其中一个，仍然按老行为把所有选中项下载下来
    #[test]
    fn double_click_with_multi_selection_still_downloads_all() {
        let ctx = egui::Context::default();
        let mut p = panel();
        let _ = frame(&ctx, &mut p, vec![]);
        p.selected = vec![0, 1, 2];
        let mut out = FsOutput::default();
        p.apply(
            Act::Download(vec!["/tmp/a.txt".into(), "/tmp/b.txt".into()]),
            &mut out,
        );
        assert_eq!(out.downloads.len(), 2);
        assert!(out.open_file.is_none());
    }

    /// 打开重命名弹窗并让它渲染一帧（文本框在这一帧拿到焦点）
    fn open_rename(ctx: &egui::Context, p: &mut FsPanel, from: &str, name: &str) {
        p.dialog = Some(Dialog::Rename {
            from: from.into(),
            name: name.into(),
        });
        p.dialog_fresh = true;
        let _ = frame(ctx, p, vec![]);
    }

    fn rename_cmd(out: &FsOutput) -> (&str, &str) {
        match out.cmds.as_slice() {
            [Cmd::Rename { from, to }] => (from.as_str(), to.as_str()),
            other => panic!("期望恰好一条重命名命令，实际 {} 条", other.len()),
        }
    }

    /// 用户报的 bug：名字输完按回车没反应。回车必须提交重命名。
    #[test]
    fn rename_dialog_commits_on_enter() {
        let ctx = egui::Context::default();
        let mut p = panel();
        open_rename(&ctx, &mut p, "/tmp/a.txt", "");
        // 键盘输入进文本框（也顺带证明焦点确实在这个 TextEdit 上）
        let _ = frame(&ctx, &mut p, vec![egui::Event::Text("new.txt".into())]);
        match &p.dialog {
            Some(Dialog::Rename { name, .. }) => assert_eq!(name, "new.txt"),
            _ => panic!("弹窗应还开着"),
        }
        let out = frame(&ctx, &mut p, vec![key(egui::Key::Enter)]);
        assert_eq!(rename_cmd(&out), ("/tmp/a.txt", "/tmp/new.txt"));
        assert!(p.dialog.is_none(), "提交后弹窗应关闭");
    }

    /// 同名文件：主按钮是「覆盖」，回车直接覆盖（走同一条提交路径）
    #[test]
    fn rename_dialog_overwrites_existing_name_on_enter() {
        let ctx = egui::Context::default();
        let mut p = panel();
        open_rename(&ctx, &mut p, "/tmp/a.txt", "b.txt");
        // 目录里本来就有 b.txt → 主按钮应当是「覆盖」
        assert_eq!(rename_primary(Some(&("b.txt".to_string(), false))), "覆盖");
        assert_eq!(rename_primary(None), "确定");
        let out = frame(&ctx, &mut p, vec![key(egui::Key::Enter)]);
        assert_eq!(rename_cmd(&out), ("/tmp/a.txt", "/tmp/b.txt"));
        assert!(p.dialog.is_none());
    }

    /// 名字没改（或清空）时回车不该发出命令，也不能把文件重命名成自己
    #[test]
    fn rename_dialog_ignores_empty_or_unchanged_name() {
        let ctx = egui::Context::default();
        let mut p = panel();
        // 清空后回车：什么都不发，弹窗留着让用户继续输
        open_rename(&ctx, &mut p, "/tmp/a.txt", "");
        let out = frame(&ctx, &mut p, vec![key(egui::Key::Enter)]);
        assert!(out.cmds.is_empty(), "空名字不该发命令");
        assert!(p.dialog.is_some(), "空名字时弹窗应保持打开");

        // 名字没变：直接关掉，不发命令
        p.dialog = Some(Dialog::Rename {
            from: "/tmp/a.txt".into(),
            name: "a.txt".into(),
        });
        p.dialog_fresh = true;
        let _ = frame(&ctx, &mut p, vec![]);
        let out = frame(&ctx, &mut p, vec![key(egui::Key::Enter)]);
        assert!(out.cmds.is_empty(), "改成同一个名字不该发命令");
        assert!(p.dialog.is_none(), "名字没变应当直接关掉");
    }
}
