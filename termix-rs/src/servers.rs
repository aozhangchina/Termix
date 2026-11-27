//! 服务器管理器：配置持久化 + 快速登录
//!
//! 配置存放于 exe 同目录的 servers.json（绿色、可随目录拷走）。
//! 安装到 Program Files / WindowsApps 时该目录普通用户不可写，会自动改用
//! %APPDATA%\Termix（见 Store::dir），保证保存服务器、密码、偏好都能落地。
//! 密码用同目录 termix.key（32 字节随机密钥）做 AES-256-GCM 加密：
//! 密钥和 servers.json 放在同一个 OneDrive 目录里，换电脑只要两者都同步过来
//! 就能直接解开，不再依赖 Windows DPAPI 的「本机 + 本用户」密钥。
//! 旧版 DPAPI 密文仍会尝试读取，读不开会明确提示，而不是假装密码是空的。

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use eframe::egui::{self, Align, Color32, FontId, Layout, RichText, ScrollArea, Vec2};

use crate::theme;

fn def_port() -> u16 {
    22
}

fn def_proto() -> String {
    "ssh".to_string()
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ServerRec {
    pub name: String,
    pub host: String,
    /// 协议：ssh（SFTP）或 ftp
    #[serde(default = "def_proto")]
    pub proto: String,
    #[serde(default = "def_port")]
    pub port: u16,
    pub user: String,
    /// 加密后的密码。两种格式：
    /// - `kx1:<hex>`：用同目录 termix.key 做 AES-256-GCM，可随目录同步到其他电脑
    /// - 纯 hex：旧版 Windows DPAPI 密文，只在本机本用户能解开（仍可读取）
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pass: String,
    #[serde(default)]
    pub save_pass: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

impl ServerRec {
    pub fn label(&self) -> String {
        if self.name.trim().is_empty() {
            format!("{}@{}", self.user, self.host)
        } else {
            self.name.clone()
        }
    }

    pub fn addr(&self) -> String {
        format!("{}@{}:{}", self.user, self.host, self.port)
    }

    pub fn is_ftp(&self) -> bool {
        self.proto.eq_ignore_ascii_case("ftp")
    }

    pub fn proto_label(&self) -> &'static str {
        if self.is_ftp() { "FTP" } else { "SSH" }
    }

    /// 解出明文密码。失败会带出具体原因（缺密钥文件 / 密钥不匹配 / 旧版密文打不开），
    /// 调用方应该把原因显示给用户，别再静默当成"没密码"。
    pub fn password_result(&self) -> Result<String, String> {
        if self.pass.is_empty() {
            Ok(String::new())
        } else {
            keyvault::decrypt(&self.pass)
        }
    }

    /// 这条记录的密码是否存在无法解密的问题
    pub fn password_problem(&self) -> Option<String> {
        if self.pass.is_empty() {
            return None;
        }
        self.password_result().err()
    }
}

pub struct Store {
    pub servers: Vec<ServerRec>,
    pub path: PathBuf,
    /// 最近一次成功连接的服务器名
    pub last: String,
    /// 密码密钥的指纹：让其他电脑知道"这份配置已经绑定了一把密钥"，
    /// termix.key 还没同步到时只能等待，不能另起一把把密码锁死
    pub key_id: String,
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct FileModel {
    #[serde(default)]
    servers: Vec<ServerRec>,
    #[serde(default)]
    last: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    key_id: String,
}

static CONFIG_DIR: OnceLock<PathBuf> = OnceLock::new();

/// 试探目录能不能写：比"看路径像不像 Program Files"可靠，也不破坏绿色版。
/// 用一个临时探针文件，写完立刻删；没有权限时不会留下垃圾。
fn writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".termix-write-{}", std::process::id()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn choose_dir() -> PathBuf {
    // 高级用户 / 自动化测试可以显式指定，优先级最高
    if let Some(p) = std::env::var_os("TERMIX_CONFIG_DIR") {
        let d = PathBuf::from(p);
        let _ = std::fs::create_dir_all(&d);
        return d;
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    // 绿色版：exe 所在目录可写（OneDrive / U 盘 / 任意文件夹）→ 沿用老行为，
    // servers.json + termix.key 仍然可以整包拷走、同步到别的电脑。
    if writable(&exe_dir) {
        return exe_dir;
    }
    // 安装版：Program Files / WindowsApps 不可写 → 每用户配置目录
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let d = base.join("Termix");
    let _ = std::fs::create_dir_all(&d);
    d
}

impl Store {
    /// 配置目录：绿色版用 exe 同目录；安装版（Microsoft Store / MSI / EXE 安装器）
    /// 自动切到 %APPDATA%\Termix，避免写 Program Files 被拒导致功能失效。
    pub fn dir() -> PathBuf {
        CONFIG_DIR.get_or_init(choose_dir).clone()
    }

    pub fn path() -> PathBuf {
        Store::dir().join("servers.json")
    }

    pub fn key_path() -> PathBuf {
        Store::dir().join("termix.key")
    }

    pub fn load() -> Store {
        let path = Store::path();
        let model: FileModel = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Store {
            servers: model.servers,
            path,
            last: model.last,
            key_id: model.key_id,
        }
    }

    pub fn save(&self) -> Result<(), String> {
        self.save_to(&self.path)
    }

    pub fn save_to(&self, path: &std::path::Path) -> Result<(), String> {
        let model = FileModel {
            servers: self.servers.clone(),
            last: self.last.clone(),
            key_id: self.key_id.clone(),
        };
        let text = serde_json::to_string_pretty(&model).map_err(|e| e.to_string())?;
        std::fs::write(path, text).map_err(|e| format!("写入 {} 失败：{e}", path.display()))
    }

    /// 按名称（或 name/host 全等）找一条记录
    pub fn find(&self, key: &str) -> Option<ServerRec> {
        let key = key.trim();
        self.servers
            .iter()
            .find(|r| r.name == key || r.label() == key || r.host == key)
            .cloned()
    }

    /// 追加/覆盖一条记录（供命令行与自动保存使用）
    pub fn upsert(&mut self, rec: ServerRec) -> Result<(), String> {
        match self.servers.iter().position(|r| r.name == rec.name && !rec.name.is_empty()) {
            Some(i) => self.servers[i] = rec,
            None => self.servers.push(rec),
        }
        self.save()
    }
}

/// 管理器窗口状态
pub struct Manager {
    pub open: bool,
    store: Store,
    sel: Option<usize>,
    /// 编辑中的副本（含明文密码，仅内存）
    draft: ServerRec,
    draft_pass: String,
    /// 密码框是否显示明文（切记录时自动收回）
    show_pass: bool,
    status: String,
    status_err: bool,
    /// 密码打不开的服务器名（换电脑 / 密钥丢失时给用户看，别再假装没保存过）
    bad: Vec<String>,
}

impl Manager {
    pub fn new() -> Manager {
        let mut m = Manager {
            open: false,
            store: Store::load(),
            sel: None,
            draft: ServerRec {
                proto: "ssh".into(),
                port: 22,
                ..Default::default()
            },
            draft_pass: String::new(),
            show_pass: false,
            status: String::new(),
            status_err: false,
            bad: Vec::new(),
        };
        m.refresh_bad();
        m
    }

    /// 重新扫描有多少条密码解不开
    fn refresh_bad(&mut self) {
        self.bad = self
            .store
            .servers
            .iter()
            .filter_map(|r| r.password_problem().map(|_| r.label()))
            .collect();
    }

    /// 启动时给外部（顶栏连接 / 快捷登录）用的一次性提示
    pub fn bad_password_notice(&self) -> Option<String> {
        if self.bad.is_empty() {
            None
        } else {
            Some(format!(
                "有 {} 条已保存的密码解不开（{}）：这是旧版 Windows 凭据加密的密码，换电脑后无法恢复。请在顶栏输入密码连接一次（会自动重新保存），或点「管理」选中对应服务器重新输入并保存。",
                self.bad.len(),
                self.bad.join("、")
            ))
        }
    }

    pub fn servers(&self) -> &[ServerRec] {
        &self.store.servers
    }

    /// 命令行快捷登录：按名称查记录
    pub fn find(&self, key: &str) -> Option<ServerRec> {
        self.store.find(key)
    }

    /// 命令行/自动保存：写入一条记录
    pub fn seed(&mut self, rec: ServerRec) -> Result<(), String> {
        self.store.upsert(rec)
    }

    pub fn show(&mut self) {
        self.open = true;
        self.refresh_bad();
        if self.sel.is_none() && !self.store.servers.is_empty() {
            let i = self
                .store
                .servers
                .iter()
                .position(|r| !self.store.last.is_empty() && r.label() == self.store.last)
                .unwrap_or(0);
            self.select(i);
        }
    }

    pub fn config_path(&self) -> &std::path::Path {
        &self.store.path
    }

    fn note(&mut self, msg: impl Into<String>, err: bool) {
        self.status = msg.into();
        self.status_err = err;
    }

    fn select(&mut self, i: usize) {
        self.sel = Some(i);
        // 换一条记录就把明文收回去，别让上一台的密码留在屏幕上
        self.show_pass = false;
        if let Some(rec) = self.store.servers.get(i) {
            self.draft = rec.clone();
            match rec.password_result() {
                Ok(p) => self.draft_pass = p,
                Err(e) => {
                    self.draft_pass.clear();
                    self.note(e, true);
                }
            }
        }
    }

    fn commit(&mut self) -> bool {
        let Some(i) = self.sel else {
            self.note("请先选择一条服务器记录", true);
            return false;
        };
        let mut rec = self.draft.clone();
        if rec.port == 0 {
            rec.port = if rec.is_ftp() { 21 } else { 22 };
        }
        if rec.proto.is_empty() {
            rec.proto = "ssh".into();
        }
        rec.name = rec.name.trim().to_string();
        rec.host = rec.host.trim().to_string();
        rec.user = rec.user.trim().to_string();
        if rec.host.is_empty() || rec.user.is_empty() {
            self.note("主机和用户名不能为空", true);
            return false;
        }
        if rec.save_pass && !self.draft_pass.is_empty() {
            match protect(&self.draft_pass) {
                Ok(v) => rec.pass = v,
                Err(e) => {
                    self.note(e, true);
                    return false;
                }
            }
        } else if !rec.save_pass {
            rec.pass.clear();
        }
        if let Some(slot) = self.store.servers.get_mut(i) {
            *slot = rec;
        }
        match self.store.save() {
            Ok(()) => {
                self.note("已保存", false);
                self.refresh_bad();
                true
            }
            Err(e) => {
                self.note(e, true);
                false
            }
        }
    }

    fn add(&mut self, host: &str, port: &str, user: &str, pass: &str, proto: &str) {
        let ftp = proto.eq_ignore_ascii_case("ftp");
        self.store.servers.push(ServerRec {
            name: if host.is_empty() {
                "新服务器".into()
            } else {
                format!("{user}@{host}")
            },
            host: host.to_string(),
            proto: if ftp { "ftp".into() } else { "ssh".into() },
            port: port
                .parse()
                .unwrap_or(if ftp { 21 } else { 22 }),
            user: user.to_string(),
            save_pass: !pass.is_empty(),
            ..Default::default()
        });
        let i = self.store.servers.len() - 1;
        if !pass.is_empty() {
            match protect(pass) {
                Ok(v) => self.store.servers[i].pass = v,
                Err(e) => {
                    self.store.servers[i].save_pass = false;
                    self.note(e, true);
                }
            }
        }
        self.select(i);
        let _ = self.store.save();
        self.refresh_bad();
        if self.status.is_empty() {
            self.note("已新增，改好后点保存", false);
        }
    }

    /// 打开管理器，并按顶栏当前的 host / user 强制定位到对应记录。
    ///
    /// 以前只在 `sel` 为空时才定位：顶栏已经切到 FTP、管理器却还停在实验室服务器，
    /// 此时输入的密码会被保存进错误的记录（用户遇到的「密码被覆盖」）。
    pub fn open_with(&mut self, host: &str, port: &str, user: &str, pass: &str, proto: &str) {
        if self.store.servers.is_empty() && !host.trim().is_empty() {
            self.add(host.trim(), port, user.trim(), pass, proto);
        }
        self.open = true;
        self.refresh_bad();
        self.select_matching(host.trim(), user.trim());
    }

    /// 按 host+user 选中记录；找不到就清空表单，绝不把上一条的密码留在屏幕上
    pub fn select_matching(&mut self, host: &str, user: &str) {
        match self
            .store
            .servers
            .iter()
            .position(|r| r.host == host && r.user == user)
        {
            Some(i) => self.select(i),
            None => {
                self.sel = None;
                self.draft = ServerRec {
                    proto: "ssh".into(),
                    port: 22,
                    ..Default::default()
                };
                self.draft_pass.clear();
                self.show_pass = false;
                self.status.clear();
            }
        }
    }

    /// 顶栏手输的密码：若对应记录正好密码失效/没保存过，就用新格式补写一次。
    /// 只接管「解不开」的记录，绝不覆盖已经保存好的密码；也避免每次连接都改写文件。
    pub fn adopt_password(
        &mut self,
        host: &str,
        user: &str,
        pass: &str,
    ) -> Result<Option<String>, String> {
        if pass.is_empty() {
            return Ok(None);
        }
        let Some(i) = self
            .store
            .servers
            .iter()
            .position(|r| r.host == host && r.user == user && r.save_pass)
        else {
            return Ok(None);
        };
        let needs_fix = self.store.servers[i].pass.is_empty()
            || self.store.servers[i].password_problem().is_some();
        if !needs_fix {
            return Ok(None);
        }
        let enc = protect(pass)?;
        let label = self.store.servers[i].label();
        self.store.servers[i].pass = enc;
        self.store.save()?;
        self.refresh_bad();
        if self.sel == Some(i) {
            self.draft = self.store.servers[i].clone();
            self.draft_pass = pass.to_string();
        }
        Ok(Some(label))
    }

    /// 记住最近连接
    pub fn mark_last(&mut self, name: &str) {
        self.store.last = name.to_string();
        let _ = self.store.save();
    }

    /// 画窗口；返回 Some(rec) 表示用户要求立刻连接
    pub fn ui(&mut self, ctx: &egui::Context) -> Option<ServerRec> {
        if !self.open {
            return None;
        }
        let mut want: Option<ServerRec> = None;
        let mut open = self.open;

        egui::Window::new("服务器管理器")
            .open(&mut open)
            .default_size(Vec2::new(600.0, 500.0))
            .min_size(Vec2::new(520.0, 420.0))
            .collapsible(false)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.add(egui::Label::new(
                        RichText::new(
                            "双击列表可直接登录；密码由同目录 termix.key 加密，与 servers.json 一起同步即可多电脑共用",
                        )
                        .size(11.0)
                        .color(theme::FAINT),
                    ).wrap());
                });
                if !self.bad.is_empty() {
                    ui.add_space(3.0);
                    ui.add(egui::Label::new(
                        RichText::new(format!(
                            "注意：{} 条已保存的密码解不开（{}）。请在右侧重新输入并保存；若是刚换电脑，先确认 termix.key 已同步过来。",
                            self.bad.len(),
                            self.bad.join("、")
                        ))
                        .size(11.0)
                        .color(theme::ERR),
                    ).wrap());
                }
                ui.add_space(6.0);

                ui.horizontal_top(|ui| {
                    // 左：列表
                    let list_h = (ui.available_height() - 34.0).max(120.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(190.0, list_h),
                        Layout::top_down(Align::Min),
                        |ui| {
                        egui::Frame::new()
                            .fill(Color32::from_rgb(0xf7, 0xf8, 0xfb))
                            .stroke(egui::Stroke::new(1.0_f32, theme::LINE))
                            .corner_radius(6.0)
                            .inner_margin(egui::Margin::symmetric(4, 4))
                            .show(ui, |ui| {
                                ScrollArea::vertical().auto_shrink([false, false]).show(
                                    ui,
                                    |ui| {
                                        ui.set_width(ui.available_width());
                                        if self.store.servers.is_empty() {
                                            ui.label(
                                                RichText::new("暂无服务器")
                                                    .size(11.5)
                                                    .color(theme::FAINT),
                                            );
                                        }
                                        for i in 0..self.store.servers.len() {
                                            let rec = &self.store.servers[i];
                                            let selected = self.sel == Some(i);
                                            let title = rec.label();
                                            let sub = format!("{} · {}", rec.proto_label(), rec.addr());
                                            let resp = ui.selectable_label(
                                                selected,
                                                RichText::new(title).size(12.5),
                                            );
                                            ui.label(
                                                RichText::new(sub).size(10.0).color(theme::FAINT),
                                            );
                                            if resp.clicked() {
                                                self.select(i);
                                            }
                                            if resp.double_clicked() {
                                                self.select(i);
                                                if self.commit() {
                                                    want = self.store.servers.get(i).cloned();
                                                }
                                            }
                                            ui.add_space(2.0);
                                        }
                                    },
                                );
                            });
                    });

                    ui.add_space(8.0);

                    // 右：表单
                    ui.vertical(|ui| {
                        ui.set_width(ui.available_width());
                        let field = |ui: &mut egui::Ui, label: &str, text: &mut String| {
                            ui.horizontal(|ui| {
                                ui.add_sized(
                                    Vec2::new(58.0, 18.0),
                                    egui::Label::new(
                                        RichText::new(label).size(11.5).color(theme::MUTED),
                                    ),
                                );
                                ui.add_sized(
                                    Vec2::new(ui.available_width(), 22.0),
                                    egui::TextEdit::singleline(text)
                                        .font(FontId::proportional(12.5)),
                                );
                            });
                        };

                        if self.sel.is_none() {
                            ui.add_space(20.0);
                            ui.label(
                                RichText::new("未选中记录：从左侧点一条，或点下面「新增」")
                                    .size(12.0)
                                    .color(theme::FAINT),
                            );
                        } else {
                            // 明确写出「正在改哪一台」，避免顶栏与管理器中标的不是同一条
                            ui.add(egui::Label::new(
                                RichText::new(format!(
                                    "正在编辑：{}   {}",
                                    self.draft.label(),
                                    self.draft.addr()
                                ))
                                .size(11.0)
                                .strong()
                                .color(theme::ACCENT),
                            ).wrap());
                            ui.add_space(4.0);
                            field(ui, "名称", &mut self.draft.name);
                            ui.horizontal(|ui| {
                                ui.add_sized(
                                    Vec2::new(58.0, 18.0),
                                    egui::Label::new(
                                        RichText::new("协议").size(11.5).color(theme::MUTED),
                                    ),
                                );
                                let cur = if self.draft.is_ftp() { "FTP" } else { "SSH / SFTP" };
                                egui::ComboBox::from_id_salt("srv_proto")
                                    .selected_text(cur)
                                    .width(110.0)
                                    .show_ui(ui, |ui| {
                                        for (label, key, port) in
                                            [("SSH / SFTP", "ssh", 22u16), ("FTP", "ftp", 21u16)]
                                        {
                                            let on = self.draft.proto == key;
                                            if ui.selectable_label(on, label).clicked() && !on {
                                                self.draft.proto = key.to_string();
                                                // 端口还是另一种协议的默认值就顺手换掉
                                                if self.draft.port == 0
                                                    || self.draft.port == 21
                                                    || self.draft.port == 22
                                                {
                                                    self.draft.port = port;
                                                }
                                            }
                                        }
                                    });
                            });
                            field(ui, "主机", &mut self.draft.host);
                            ui.horizontal(|ui| {
                                ui.add_sized(
                                    Vec2::new(58.0, 18.0),
                                    egui::Label::new(
                                        RichText::new("端口").size(11.5).color(theme::MUTED),
                                    ),
                                );
                                let mut port = self.draft.port.to_string();
                                if ui
                                    .add_sized(
                                        Vec2::new(64.0, 22.0),
                                        egui::TextEdit::singleline(&mut port)
                                            .font(FontId::proportional(12.5)),
                                    )
                                    .changed()
                                {
                                    self.draft.port = port.trim().parse().unwrap_or(22);
                                }
                                ui.checkbox(
                                    &mut self.draft.save_pass,
                                    RichText::new("保存密码").size(11.5),
                                );
                            });
                            field(ui, "用户名", &mut self.draft.user);
                            ui.horizontal(|ui| {
                                ui.add_sized(
                                    Vec2::new(58.0, 18.0),
                                    egui::Label::new(
                                        RichText::new("密码").size(11.5).color(theme::MUTED),
                                    ),
                                );
                                // 从右往左排：小眼睛钉在行尾，剩下的宽度都给输入框
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.add_enabled_ui(self.draft.save_pass, |ui| {
                                        eye_toggle(ui, &mut self.show_pass);
                                    });
                                    ui.add_enabled_ui(self.draft.save_pass, |ui| {
                                        ui.add_sized(
                                            Vec2::new(ui.available_width(), 22.0),
                                            egui::TextEdit::singleline(&mut self.draft_pass)
                                                .password(!self.show_pass)
                                                .font(FontId::proportional(12.5))
                                                .hint_text("勾选「保存密码」后可在这里填写"),
                                        );
                                    });
                                });
                            });
                            field(ui, "备注", &mut self.draft.note);
                        }

                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui.button("新增").clicked() {
                                let i = self.store.servers.len();
                                let ftp = self.draft.is_ftp();
                                self.store.servers.push(ServerRec {
                                    name: "新服务器".into(),
                                    proto: if ftp { "ftp".into() } else { "ssh".into() },
                                    port: if ftp { 21 } else { 22 },
                                    ..Default::default()
                                });
                                self.select(i);
                                self.note("填好主机和用户名后点保存", false);
                            }
                            if ui.button("保存").clicked() {
                                self.commit();
                            }
                            if self.sel.is_some() && ui.button("删除").clicked() {
                                if let Some(i) = self.sel {
                                    self.store.servers.remove(i);
                                    self.sel = if self.store.servers.is_empty() {
                                        None
                                    } else {
                                        Some(i.min(self.store.servers.len() - 1))
                                    };
                                    let _ = self.store.save();
                                    let s = self.sel;
                                    if let Some(s) = s {
                                        self.select(s);
                                    } else {
                                        self.draft = ServerRec {
                                            port: 22,
                                            ..Default::default()
                                        };
                                        self.draft_pass.clear();
                                    }
                                    self.note("已删除", false);
                                }
                            }
                        });

                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            let btn = egui::Button::new(
                                RichText::new("登录这台服务器").size(12.5).color(Color32::WHITE),
                            )
                            .fill(theme::ACCENT)
                            .min_size(Vec2::new(120.0, 26.0));
                            if ui.add_enabled(self.sel.is_some(), btn).clicked() {
                                if self.commit() {
                                    if let Some(i) = self.sel {
                                        want = self.store.servers.get(i).cloned();
                                    }
                                }
                            }
                            if !self.status.is_empty() {
                                let color = if self.status_err {
                                    theme::ERR
                                } else {
                                    theme::OK
                                };
                                ui.label(
                                    RichText::new(&self.status).size(11.0).color(color),
                                );
                            }
                        });
                    });
                });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.add(egui::Label::new(
                        RichText::new(format!("配置文件：{}", self.store.path.display()))
                            .size(9.5)
                            .color(theme::FAINT),
                    ).wrap());
                });
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(keyvault::status_line())
                            .size(9.5)
                            .color(theme::FAINT),
                    );
                    if ui.small_button("重新检测密钥").clicked() {
                        keyvault::forget_key();
                        self.refresh_bad();
                        self.note("已重新读取 termix.key", false);
                    }
                });
            });

        self.open = open;
        want
    }
}

/// 密码可见性开关：画一只小眼睛，点一下在明文/密文之间切换
///
/// 不用字体里的 emoji（各机器字体覆盖不一致，可能画成方块），全部用几何图形手绘。
/// `shown` 是调用方持有的状态，点一次就地取反。
pub fn eye_toggle(ui: &mut egui::Ui, shown: &mut bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(22.0, 22.0), egui::Sense::click());
    if resp.clicked() {
        *shown = !*shown;
    }
    let on = *shown;
    let col = if on { theme::ACCENT } else { theme::MUTED };

    let painter = ui.painter();
    if on || resp.hovered() {
        painter.rect_filled(rect, 4.0, theme::ACCENT_SOFT);
    }

    let c = rect.center();
    let w = 6.0f32;
    let h = 4.4f32;
    const N: usize = 14;
    // 一条弧：sign = -1 上半、+1 下半，两端在 (c.x ± w, c.y) 收成尖角
    let arc = |sign: f32| -> Vec<egui::Pos2> {
        (0..=N)
            .map(|i| {
                let t = i as f32 / N as f32;
                let x = -w + 2.0 * w * t;
                let k = (1.0 - (x / w).powi(2)).max(0.0).sqrt();
                egui::pos2(c.x + x, c.y + sign * h * k)
            })
            .collect()
    };
    let mut pts = arc(-1.0);
    pts.extend(arc(1.0).into_iter().rev());
    painter.add(egui::Shape::closed_line(
        pts,
        egui::Stroke::new(1.1_f32, col),
    ));
    painter.circle_filled(c, 1.6, col);
    if !on {
        // 密文状态：一道斜杠，一眼看出"被遮住了"
        painter.line_segment(
            [
                egui::pos2(c.x - 5.5, c.y + 5.0),
                egui::pos2(c.x + 5.5, c.y - 5.0),
            ],
            egui::Stroke::new(1.2_f32, col),
        );
    }

    resp.on_hover_text(if on { "隐藏密码" } else { "显示密码" })
}

/// 加密一个密码，返回可写入 servers.json 的字符串（带 `kx1:` 前缀）
pub fn protect(pass: &str) -> Result<String, String> {
    keyvault::encrypt(pass)
}

/// 启动时准备好 termix.key：密钥缺失但配置已绑定过密钥时只会报错，不会重建。
/// 首次运行会把密钥指纹写进 servers.json，供其他电脑判断"该等同步还是该报错"。
pub fn ensure_key() -> Result<(), String> {
    let key = keyvault::ensure()?;
    let id = keyvault::fingerprint(&key);
    let mut store = Store::load();
    if store.key_id.is_empty() {
        store.key_id = id;
        store.save()?;
    } else if store.key_id != id {
        return Err(
            "termix.key 与 servers.json 记录的密钥指纹不一致。多半是 OneDrive 同步冲突，或只同步了其中一个文件：请把同一台电脑上的 servers.json 和 termix.key 成对同步过来。"
                .to_string(),
        );
    }
    Ok(())
}

/// 密钥彻底丢失时的自救入口：清空所有已保存密码并重新生成一把密钥。
/// 破坏性操作，只由显式的命令行参数调用。
pub fn reset_key() -> Result<String, String> {
    let path = Store::key_path();
    if path.exists() {
        std::fs::remove_file(&path)
            .map_err(|e| format!("删除旧密钥 {} 失败：{e}", path.display()))?;
    }
    keyvault::forget_key();
    let mut store = Store::load();
    let cleared = store.servers.iter().filter(|r| !r.pass.is_empty()).count();
    for r in &mut store.servers {
        r.pass.clear();
        r.save_pass = false;
    }
    store.key_id.clear();
    // 必须先把配置落盘：否则守卫看到旧的 key_id / kx1 密文会拒绝新建密钥
    store.save()?;
    let key = keyvault::ensure()?;
    store.key_id = keyvault::fingerprint(&key);
    store.save()?;
    Ok(format!(
        "已生成新密钥并清空 {cleared} 条已保存的密码；请重新输入密码，并把 servers.json 与 termix.key 一起同步到其他电脑。"
    ))
}

/// Windows DPAPI：按当前登录用户加密/解密，无需自己管理密钥
mod dpapi {
    use std::ffi::c_void;

    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };

    fn blob(data: &mut [u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_mut_ptr(),
        }
    }

    /// 仅供兼容/测试使用：新密码一律走 keyvault
    #[allow(dead_code)]
    pub fn protect(plain: &str) -> Option<String> {
        let mut input = plain.as_bytes().to_vec();
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        let ok = unsafe {
            CryptProtectData(
                &blob(&mut input),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null::<c_void>(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 || out.pbData.is_null() {
            return None;
        }
        let bytes = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) };
        let hex = to_hex(bytes);
        unsafe {
            LocalFree(out.pbData as *mut c_void);
        }
        Some(hex)
    }

    /// 旧版密文（纯 hex）走这里
    pub fn unprotect(hex: &str) -> Option<String> {
        let mut data = from_hex(hex)?;
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        let ok = unsafe {
            CryptUnprotectData(
                &blob(&mut data),
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null::<c_void>(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 || out.pbData.is_null() {
            return None;
        }
        let bytes = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) };
        let text = String::from_utf8(bytes.to_vec()).ok();
        unsafe {
            LocalFree(out.pbData as *mut c_void);
        }
        text
    }

    pub fn to_hex(data: &[u8]) -> String {
        let mut s = String::with_capacity(data.len() * 2);
        for b in data {
            s.push_str(&format!("{b:02x}"));
        }
        s
    }

    pub fn from_hex(s: &str) -> Option<Vec<u8>> {
        if s.len() % 2 != 0 {
            return None;
        }
        let b = s.as_bytes();
        let mut out = Vec::with_capacity(s.len() / 2);
        let mut i = 0;
        while i < b.len() {
            let hi = (b[i] as char).to_digit(16)?;
            let lo = (b[i + 1] as char).to_digit(16)?;
            out.push((hi * 16 + lo) as u8);
            i += 2;
        }
        Some(out)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn roundtrip() {
            let enc = protect("123456").expect("加密失败");
            assert_ne!(enc, "123456");
            assert_eq!(unprotect(&enc).as_deref(), Some("123456"));
        }
    }
}

/// 可随目录同步的密码密钥（termix.key）+ AES-256-GCM 加解密
///
/// 最关键的一条约束：**解密路径绝不自动新建密钥**。新电脑打开时若 OneDrive
/// 还没把 termix.key 同步过来，一旦顺手生成一把新密钥，已有密文就永久解不开了。
/// 所以只有「配置里还没有 kx1 密文」且用户正在主动保存密码时才允许创建。
mod keyvault {
    use std::path::Path;
    use std::sync::Mutex;

    use aes_gcm::aead::{Aead, Generate, Key, KeyInit};
    use aes_gcm::{Aes256Gcm, Nonce};

    use super::dpapi::{from_hex, to_hex, unprotect};
    use super::Store;

    /// 新格式密文前缀；没有前缀的一律按旧版 DPAPI 密文处理
    const PREFIX: &str = "kx1:";
    const HEADER: &str = "TERMIX-KEY-v1";
    const NONCE_LEN: usize = 12;
    const TAG_LEN: usize = 16;

    /// 成功读到的密钥缓存起来；失败不缓存，方便用户点「重新检测密钥」后重读
    static CACHED: Mutex<Option<[u8; 32]>> = Mutex::new(None);

    pub fn forget_key() {
        if let Ok(mut g) = CACHED.lock() {
            *g = None;
        }
    }

    /// 配置里是否已有新格式密文（文本扫描即可，不必解析 JSON）
    fn has_portable_ciphertexts(dir: &Path) -> bool {
        std::fs::read_to_string(dir.join("servers.json"))
            .map(|s| s.contains(PREFIX))
            .unwrap_or(false)
    }

    /// 配置里是否已经登记过密钥指纹：登记过就说明"该等同步"，不能另起一把
    fn config_has_key_id(dir: &Path) -> bool {
        std::fs::read_to_string(dir.join("servers.json"))
            .map(|s| s.contains("\"key_id\""))
            .unwrap_or(false)
    }

    fn parse_key_file(text: &str) -> Result<[u8; 32], String> {
        let line = text
            .lines()
            .map(str::trim)
            .find(|l| l.len() == 64 && l.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(|| "内容里找不到有效的 32 字节密钥".to_string())?;
        let bytes = from_hex(line).ok_or_else(|| "密钥解析失败".to_string())?;
        let mut key = [0u8; 32];
        key.copy_from_slice(&bytes);
        Ok(key)
    }

    /// OneDrive 同步冲突常会生成 "termix-电脑名.key" 之类的副本
    fn conflict_files(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .ok()
            .map(|it| {
                it.filter_map(|e| {
                    let n = e.ok()?.file_name().to_string_lossy().to_string();
                    let low = n.to_lowercase();
                    (low != "termix.key" && low.starts_with("termix") && low.contains(".key"))
                        .then_some(n)
                })
                .collect()
            })
            .unwrap_or_default()
    }

    fn missing_key_message(dir: &Path) -> String {
        let mut msg = format!(
            "找不到密码密钥文件 {}。请等 OneDrive 同步完成，或从原电脑把 termix.key 拷到本目录；为避免把已有密码锁死，程序不会自动生成新密钥。",
            dir.join("termix.key").display()
        );
        let conflicts = conflict_files(dir);
        if !conflicts.is_empty() {
            msg.push_str(&format!(
                " 检测到可能的同步冲突副本：{}，请确认正确的一份并重命名为 termix.key。",
                conflicts.join("、")
            ));
        }
        msg
    }

    /// 文件层的密钥读取/创建：目录由调用方给出，方便单测覆盖同步冲突场景
    fn load_key_in(dir: &Path, allow_create: bool) -> Result<[u8; 32], String> {
        let path = dir.join("termix.key");
        if path.exists() {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("读取 {} 失败：{e}", path.display()))?;
            return parse_key_file(&text);
        }
        // 关键守卫：配置已绑定密钥（有 kx1 密文或已登记 key_id）却找不到密钥文件时，
        // 宁可报错也不新建——否则新电脑 OneDrive 没同步完就会把老密码永久锁死
        if !allow_create || has_portable_ciphertexts(dir) || config_has_key_id(dir) {
            return Err(missing_key_message(dir));
        }
        // 全新配置才生成：随机 32 字节，和 servers.json 一起放在同步目录里
        let fresh_key = Key::<Aes256Gcm>::generate();
        let mut key = [0u8; 32];
        key.copy_from_slice(&fresh_key);
        let text = format!(
            "{HEADER}\n{}\n\n本文件是 Termix 已保存密码的密钥，请与 servers.json 放在同一目录一起同步。\n请勿删除或公开：拿到本文件和 servers.json 的人可以解开全部已保存密码。\n",
            to_hex(&key)
        );
        std::fs::write(&path, text)
            .map_err(|e| format!("创建 {} 失败：{e}", path.display()))?;
        Ok(key)
    }

    /// `allow_create` 只在启动初始化 / 用户主动保存新密码时为 true；解密一律 false
    fn load_key(allow_create: bool) -> Result<[u8; 32], String> {
        if let Ok(g) = CACHED.lock() {
            if let Some(k) = *g {
                return Ok(k);
            }
        }
        let key = load_key_in(&Store::dir(), allow_create)?;
        if let Ok(mut g) = CACHED.lock() {
            *g = Some(key);
        }
        Ok(key)
    }

    /// 启动时准备好密钥文件（只有真正全新的配置才会创建）
    pub fn ensure() -> Result<[u8; 32], String> {
        load_key(true)
    }

    /// 密钥指纹，只用于比对两把密钥是否相同，不作为任何安全凭证
    pub fn fingerprint(key: &[u8; 32]) -> String {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325; // FNV-1a 64
        for b in key {
            h ^= *b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        format!("{h:016x}")
    }

    fn cipher(key: &[u8; 32]) -> Result<Aes256Gcm, String> {
        Aes256Gcm::new_from_slice(key).map_err(|e| format!("密钥无效：{e}"))
    }

    pub fn encrypt(plain: &str) -> Result<String, String> {
        let key = load_key(true)?;
        encrypt_with(&key, plain)
    }

    /// 不碰文件的纯加密，供单测使用
    fn encrypt_with(key: &[u8; 32], plain: &str) -> Result<String, String> {
        let c = cipher(key)?;
        let nonce = Nonce::generate();
        let ct = c
            .encrypt(&nonce, plain.as_bytes())
            .map_err(|e| format!("密码加密失败：{e}"))?;
        let mut data = nonce.to_vec();
        data.extend_from_slice(&ct);
        Ok(format!("{PREFIX}{}", to_hex(&data)))
    }

    pub fn decrypt(enc: &str) -> Result<String, String> {
        match enc.strip_prefix(PREFIX) {
            Some(hex) => {
                let key = load_key(false)?;
                decrypt_with(&key, hex)
            }
            None => unprotect(enc).ok_or_else(|| {
                "旧版 Windows 凭据加密的密码，换电脑 / 重装 / 换账户后无法解开".to_string()
            }),
        }
    }

    fn decrypt_with(key: &[u8; 32], hex: &str) -> Result<String, String> {
        let data = from_hex(hex).ok_or_else(|| "密码密文格式损坏".to_string())?;
        if data.len() < NONCE_LEN + TAG_LEN {
            return Err("密码密文长度异常".to_string());
        }
        let c = cipher(key)?;
        let nonce: Nonce<_> = data[..NONCE_LEN]
            .try_into()
            .map_err(|_| "密码密文的随机数字段损坏".to_string())?;
        let plain = c.decrypt(&nonce, &data[NONCE_LEN..]).map_err(|_| {
            "密码解不开：termix.key 与 servers.json 不是同一把密钥（可能是同步冲突，或配置文件从别处拷来）"
                .to_string()
        })?;
        String::from_utf8(plain).map_err(|_| "密码内容不是有效文本".to_string())
    }

    pub fn status_line() -> String {
        let p = Store::key_path();
        if !p.exists() {
            format!("密钥文件：{}（缺失，等待同步）", p.display())
        } else {
            match parse_key_file(&std::fs::read_to_string(&p).unwrap_or_default()) {
                Ok(_) => format!("密钥文件：{}（已就绪）", p.display()),
                Err(e) => format!("密钥文件：{}（{e}）", p.display()),
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn portable_roundtrip() {
            let key = [7u8; 32];
            let enc = encrypt_with(&key, "p@ssw0rd 中文").unwrap();
            assert!(enc.starts_with(PREFIX));
            assert!(!enc.contains("p@ssw0rd"));
            assert_eq!(
                decrypt_with(&key, enc.strip_prefix(PREFIX).unwrap()).unwrap(),
                "p@ssw0rd 中文"
            );
        }

        #[test]
        fn different_key_cannot_decrypt() {
            let enc = encrypt_with(&[1u8; 32], "secret").unwrap();
            let hex = enc.strip_prefix(PREFIX).unwrap();
            let err = decrypt_with(&[2u8; 32], hex).unwrap_err();
            assert!(err.contains("不是同一把密钥"), "{err}");
        }

        #[test]
        fn tampered_ciphertext_rejected() {
            let enc = encrypt_with(&[3u8; 32], "secret").unwrap();
            let mut hex = enc.strip_prefix(PREFIX).unwrap().to_string();
            let i = hex.len() - 2;
            hex.replace_range(i..i + 1, if &hex[i..i + 1] == "a" { "b" } else { "a" });
            assert!(decrypt_with(&[3u8; 32], &hex).is_err());
        }

        #[test]
        fn legacy_dpapi_ciphertext_still_readable() {
            let old = super::super::dpapi::protect("legacy-pass").unwrap();
            assert!(!old.starts_with(PREFIX));
            // 旧密文在本机仍应能解开（走文件无关的路径）
            assert_eq!(unprotect(&old).as_deref(), Some("legacy-pass"));
        }

        #[test]
        fn key_file_parser() {
            let key = [0xabu8; 32];
            let good = format!("{HEADER}\n{}\n\n说明文字随便写\n", to_hex(&key));
            assert_eq!(parse_key_file(&good).unwrap(), key);
            assert!(parse_key_file("没有密钥").is_err());
        }

        /// 与部署时写入 servers.json 的指纹算法对齐，避免误判「同步冲突」
        #[test]
        fn fingerprint_matches_known_vector() {
            assert_eq!(fingerprint(&[0u8; 32]), "0c8210784d8af5a5");
        }

        fn temp_dir(tag: &str) -> std::path::PathBuf {
            let dir = std::env::temp_dir().join(format!(
                "termix-keyvault-{}-{tag}",
                std::process::id()
            ));
            let _ = std::fs::create_dir_all(&dir);
            // 只清掉本用例会碰到的文件，不动目录本身
            for n in ["servers.json", "termix.key", "termix-OTHER-PC.key"] {
                let _ = std::fs::remove_file(dir.join(n));
            }
            dir
        }

        /// 最关键的回归：新电脑 OneDrive 还没同步完时，绝不能生成新密钥把老密码锁死
        #[test]
        fn never_creates_key_when_ciphertexts_exist_but_key_missing() {
            let dir = temp_dir("missing");
            std::fs::write(
                dir.join("servers.json"),
                r#"{"servers":[{"pass":"kx1:0011223344"}]}"#,
            )
            .unwrap();
            std::fs::write(dir.join("termix-OTHER-PC.key"), "sync conflict copy").unwrap();

            let err = load_key_in(&dir, true).unwrap_err();
            assert!(err.contains("不会自动生成新密钥"), "{err}");
            assert!(err.contains("termix-OTHER-PC.key"), "{err}");
            assert!(!dir.join("termix.key").exists(), "绝不能新建密钥");
            assert!(load_key_in(&dir, false).is_err());
            assert!(!dir.join("termix.key").exists());
        }

        /// 只登记了 key_id（一台电脑刚生成密钥、另一台还没同步到）时也必须等待同步
        #[test]
        fn key_id_alone_blocks_key_creation() {
            let dir = temp_dir("keyid");
            std::fs::write(
                dir.join("servers.json"),
                r#"{"servers":[],"key_id":"abc123"}"#,
            )
            .unwrap();
            assert!(load_key_in(&dir, true).is_err());
            assert!(!dir.join("termix.key").exists(), "不能另起一把密钥");
            // 密钥同步过来后就正常读取
            let key = [9u8; 32];
            std::fs::write(dir.join("termix.key"), format!("{HEADER}\n{}", to_hex(&key)))
                .unwrap();
            assert_eq!(load_key_in(&dir, false).unwrap(), key);
        }

        /// 全新配置可以建密钥；建好后重复读取一致；用该密钥的密文能被解开
        #[test]
        fn fresh_config_creates_stable_key() {
            let dir = temp_dir("fresh");
            std::fs::write(dir.join("servers.json"), r#"{"servers":[]}"#).unwrap();

            let key = load_key_in(&dir, true).unwrap();
            assert!(dir.join("termix.key").exists());
            let text = std::fs::read_to_string(dir.join("termix.key")).unwrap();
            assert_eq!(parse_key_file(&text).unwrap(), key);
            assert_eq!(load_key_in(&dir, false).unwrap(), key);

            let enc = encrypt_with(&key, "hello 世界").unwrap();
            assert_eq!(
                decrypt_with(&key, enc.strip_prefix(PREFIX).unwrap()).unwrap(),
                "hello 世界"
            );

            // 密钥文件一旦丢失，且配置里已有 kx1 密文，就必须拒绝重建
            std::fs::write(
                dir.join("servers.json"),
                format!(r#"{{"servers":[{{"pass":"{enc}"}}]}}"#),
            )
            .unwrap();
            std::fs::remove_file(dir.join("termix.key")).unwrap();
            assert!(load_key_in(&dir, true).is_err());
            assert!(!dir.join("termix.key").exists());
        }
    }
}

/// 管理器选中项的回归测试：不碰真实配置文件
#[cfg(test)]
mod manager_tests {
    use super::*;

    fn rec(name: &str, host: &str, user: &str) -> ServerRec {
        ServerRec {
            name: name.into(),
            host: host.into(),
            user: user.into(),
            proto: "ssh".into(),
            port: 22,
            pass: String::new(),
            save_pass: true,
            note: String::new(),
        }
    }

    fn mgr(servers: Vec<ServerRec>) -> Manager {
        Manager {
            open: false,
            store: Store {
                servers,
                path: PathBuf::from("unused.json"),
                last: String::new(),
                key_id: String::new(),
            },
            sel: None,
            draft: ServerRec::default(),
            draft_pass: String::new(),
            show_pass: false,
            status: String::new(),
            status_err: false,
            bad: Vec::new(),
        }
    }

    /// 顶栏切到 FTP 后点「管理」，必须显示 FTP 而不是之前选中的实验室服务器
    #[test]
    fn selects_current_host_not_stale_selection() {
        let mut m = mgr(vec![
            rec("实验室", "10.0.0.1", "u1"),
            rec("FTP", "ftp.example", "u2"),
        ]);
        m.sel = Some(0);
        m.draft = m.store.servers[0].clone();
        m.draft_pass = "lab-pass".into();
        m.select_matching("ftp.example", "u2");
        assert_eq!(m.sel, Some(1));
        assert_eq!(m.draft.host, "ftp.example");
        assert_ne!(m.draft_pass, "lab-pass", "不能把实验室的密码带到 FTP 表单");
    }

    /// 顶栏是手工填的、没有对应记录时，绝不能保留上一条的明文密码
    #[test]
    fn unknown_host_clears_draft_password() {
        let mut m = mgr(vec![rec("实验室", "10.0.0.1", "u1")]);
        m.sel = Some(0);
        m.draft_pass = "lab-pass".into();
        m.select_matching("manual-host", "someone");
        assert_eq!(m.sel, None);
        assert!(m.draft_pass.is_empty());
        assert!(m.store.servers[0].name == "实验室");
    }

    #[test]
    fn adopt_password_skips_when_nothing_to_fix() {
        let mut m = mgr(vec![rec("实验室", "10.0.0.1", "u1")]);
        assert_eq!(m.adopt_password("other", "u1", "pw").unwrap(), None);
        assert_eq!(m.adopt_password("10.0.0.1", "u1", "").unwrap(), None);
    }
}

/// 安装版要把配置写到 %APPDATA%，绿色版继续用 exe 同目录；
/// 判据是目录可写性，不能只看"路径里有没有 Program Files"。
#[cfg(test)]
mod config_dir_tests {
    use super::*;

    #[test]
    fn writable_probe_matches_reality() {
        assert!(writable(&std::env::temp_dir()), "临时目录应可写");
        assert!(
            !writable(Path::new("Z:/no-such-termix-drive")),
            "不存在的盘符应判不可写，从而回退到 APPDATA"
        );
    }

    #[test]
    fn chosen_dir_is_always_writable() {
        // 不设环境变量时：绿色版（可写）留在 exe 目录，安装版回退 APPDATA，
        // 无论哪条分支，结果都必须是能写配置的目录。
        let d = choose_dir();
        assert!(d.is_dir(), "配置目录应存在：{}", d.display());
        assert!(writable(&d), "配置目录必须可写：{}", d.display());
    }
}
