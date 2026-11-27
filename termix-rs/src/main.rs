//! Termix — Rust 原生 SSH / SFTP 工作台
//! 左侧 SFTP 文件管理，右侧真实终端（无 Electron / WebView）

// release 版按 GUI 子系统链接：双击 exe 不再弹出黑色命令行窗口。
// debug 版保留控制台，方便看 panic 与调试输出。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod editor_syntax;
mod fs_panel;
mod ftp;
mod net;
mod servers;
mod ssh;
mod syntax;
mod term;
mod theme;
mod util;
mod shelldrag;
mod winshell;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align2, Color32, FontFamily, FontId, RichText, Sense, Stroke, StrokeKind, Vec2,
};

use ssh::{Client, Config, Ev, State, SysStats};

use net::{Cmd, ConflictItem, ConflictMode, FileMeta};
use term::Term;

/// 关于窗口 / 文档入口用的元信息（官网三页：主页、更新、帮助）
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const AUTHOR: &str = "张敖";
const HOMEPAGE: &str = "https://dataholdcn.cn/tools/termix/";
const HELP_URL: &str = "https://dataholdcn.cn/tools/termix/help.html";
const UPDATES_URL: &str = "https://dataholdcn.cn/tools/termix/updates.html";
/// 最新版压缩包（关于窗口里的「下载最新版」）
const DOWNLOAD_URL: &str = "https://dataholdcn.cn/tools/termix/termix.zip";
/// 问题反馈板：bug 与建议都走这里，比私信好跟进
const BUGS_URL: &str = "https://lecent.wang/t/bug-report";
/// 上架 Microsoft Store 后把 Partner Center 里的 ProductId 填在这里。
/// 留空 = 便携版（关于按钮指向官网 zip）；填了 = 商店版（按钮改为打开商店页面，
/// 不会在应用内引导到商店外下载，避免认证被判"绕过商店分发"）。
const STORE_PRODUCT_ID: &str = "";

/// 用默认浏览器打开链接。
/// 走 ShellExecuteW 而不是 `cmd /c start`：URL 里的 & 不会被当成命令分隔符。
fn open_url(url: &str) {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{PCWSTR, w};
    let u: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(u.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// 界面偏好：与 servers.json 一样放在 exe 同目录，绿色包整体拷走时一起带走。
/// 只有开关类的小配置，读写失败一律静默回退到默认值，不影响启动。
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Prefs {
    /// 服务器 CPU / 内存监控开关，默认关闭
    #[serde(default)]
    sys_monitor: bool,
}

fn prefs_path() -> PathBuf {
    servers::Store::dir().join("termix-prefs.json")
}

fn load_prefs() -> Prefs {
    std::fs::read(prefs_path())
        .ok()
        .and_then(|b| serde_json::from_slice::<Prefs>(&b).ok())
        .unwrap_or_default()
}

fn save_sys_monitor(on: bool) {
    let p = Prefs { sys_monitor: on };
    if let Ok(text) = serde_json::to_string_pretty(&p) {
        let _ = std::fs::write(prefs_path(), text);
    }
}

/// 连接协议：SSH（内含 SFTP）或明文 FTP
#[derive(Clone, Copy, PartialEq, Eq)]
enum Proto {
    Ssh,
    Ftp,
}

impl Proto {
    fn label(self) -> &'static str {
        match self {
            Proto::Ssh => "SSH / SFTP",
            Proto::Ftp => "FTP",
        }
    }

    fn short(self) -> &'static str {
        match self {
            Proto::Ssh => "SSH",
            Proto::Ftp => "FTP",
        }
    }

    fn default_port(self) -> u16 {
        match self {
            Proto::Ssh => 22,
            Proto::Ftp => 21,
        }
    }

    fn from_key(s: &str) -> Proto {
        if s.eq_ignore_ascii_case("ftp") {
            Proto::Ftp
        } else {
            Proto::Ssh
        }
    }
}

/// 两种会话的壳：界面只调 send / drain / cancel_transfer
enum Conn {
    Ssh(Client),
    Ftp(ftp::Client),
}

impl Conn {
    fn send(&self, cmd: Cmd) {
        match self {
            Conn::Ssh(c) => c.send(cmd),
            Conn::Ftp(c) => c.send(cmd),
        }
    }

    fn drain(&self) -> Vec<Ev> {
        match self {
            Conn::Ssh(c) => c.drain(),
            Conn::Ftp(c) => c.drain(),
        }
    }

    /// 预留：虚拟文件拖拽要用独立的命令发送端
    #[allow(dead_code)]
    fn cmd_sender(&self) -> Option<std::sync::mpsc::Sender<Cmd>> {
        match self {
            Conn::Ssh(c) => Some(c.cmd_sender()),
            // FTP 没有流式读，虚拟拖拽用不了
            Conn::Ftp(_) => None,
        }
    }

    fn cancel_transfer(&self) {
        match self {
            Conn::Ssh(c) => c.cancel_transfer(),
            Conn::Ftp(c) => c.cancel_transfer(),
        }
    }

    /// FTP 操作日志：详细（含每条命令/响应）或简要（只留状态与错误）
    fn set_ftp_verbose(&self, on: bool) {
        if let Conn::Ftp(c) = self {
            c.set_verbose(on);
        }
    }
}

/// 一次正在准备的拖出任务：超时后仍在后台传，传完就登记为"可拖"
struct Toast {
    msg: String,
    error: bool,
    at: Instant,
}

struct Transfer {
    kind: ssh::TxKind,
    name: String,
    frac: f32,
    bytes: u64,
    total: u64,
    done: bool,
    cancelled: bool,
    error: Option<String>,
    /// 已点了中断，等 worker 收尾
    cancelling: bool,
    /// 速率估算（字节/秒），指数平滑
    speed: f64,
    /// 画到界面上的比例：从当前值缓动到 frac，避免 80ms 一次上报造成跳格
    shown: f32,
    sample_at: Instant,
    sample_bytes: u64,
    started: Instant,
    finished_at: Option<Instant>,
}

impl Transfer {
    fn new(kind: ssh::TxKind, name: String) -> Transfer {
        let now = Instant::now();
        Transfer {
            kind,
            name,
            frac: 0.0,
            bytes: 0,
            total: 0,
            done: false,
            cancelled: false,
            error: None,
            cancelling: false,
            speed: 0.0,
            shown: 0.0,
            sample_at: now,
            sample_bytes: 0,
            started: now,
            finished_at: None,
        }
    }

    /// 更新进度并刷新速率估算
    fn update(&mut self, frac: f32, bytes: u64, total: u64) {
        // 已经收尾的记录不再接受上报：晚到的“开始传输”事件会把进度打回 0
        if self.done {
            return;
        }
        let dt = self.sample_at.elapsed().as_secs_f64();
        if dt >= 0.25 {
            let inst = (bytes.saturating_sub(self.sample_bytes)) as f64 / dt;
            self.speed = if self.speed <= 0.0 {
                inst
            } else {
                self.speed * 0.6 + inst * 0.4
            };
            self.sample_at = Instant::now();
            self.sample_bytes = bytes;
        }
        // 只前不后：事件偶发乱序时进度条不能倒着走
        self.bytes = bytes.max(self.bytes);
        if total > 0 {
            self.total = total;
        }
        let f = if self.total > 0 {
            (self.bytes as f32 / self.total as f32).min(1.0)
        } else {
            frac
        };
        self.frac = f.max(self.frac).clamp(0.0, 1.0);
    }

    /// 本次传输耗时：结束的那一刻就冻结，不能跟着界面一直涨
    fn elapsed(&self) -> f64 {
        match self.finished_at {
            Some(f) => f.saturating_duration_since(self.started).as_secs_f64(),
            None => self.started.elapsed().as_secs_f64(),
        }
    }

    /// 平均速度（字节/秒），用于完成态的“平均 x MB/s”
    fn avg_speed(&self) -> f64 {
        let secs = self.elapsed();
        if secs <= 0.05 || self.bytes == 0 {
            return 0.0;
        }
        self.bytes as f64 / secs
    }

    /// 剩余时间（秒），未知时返回 None
    fn eta(&self) -> Option<f64> {
        if self.total == 0 || self.speed <= 1024.0 || self.done {
            return None;
        }
        let left = self.total.saturating_sub(self.bytes) as f64;
        Some(left / self.speed)
    }
}

/// 用时文案：不足 1 秒给一位小数，避免小文件永远显示“0s”
fn fmt_elapsed(secs: f64) -> String {
    if secs < 0.1 {
        "<0.1s".to_string()
    } else if secs < 1.0 {
        format!("{secs:.1}s")
    } else {
        fmt_dur(secs)
    }
}

fn fmt_dur(secs: f64) -> String {
    let s = secs.round() as u64;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}分{}秒", s / 60, s % 60)
    } else {
        format!("{}时{}分", s / 3600, (s % 3600) / 60)
    }
}

/// 自绘进度条：egui 自带的 ProgressBar 文字从左开始且会被裁切，
/// 在浅色面板上背景色也不可见，所以这里自己画（占满可用宽度 + 文字居中）。
/// 文字分两遍画：轨道上灰字 + 填充区里白字（各自裁剪），跨过填充边界也不会花。
fn progress_bar(ui: &mut egui::Ui, frac: f32, fill: Color32, track: Color32, text: &str) {
    let w = ui.available_width();
    let h = 18.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, h), Sense::hover());
    let cr = 5.0;
    ui.painter().rect_filled(rect, cr, track);

    let frac = frac.clamp(0.0, 1.0);
    let fill_w = if frac > 0.0 {
        (rect.width() * frac).max(6.0).min(rect.width())
    } else {
        0.0
    };
    let mut fill_rect = rect;
    fill_rect.max.x = rect.min.x + fill_w;
    if fill_w > 0.0 {
        ui.painter().rect_filled(fill_rect, cr, fill);
    }

    if text.is_empty() {
        return;
    }
    let font = FontId::proportional(11.0);
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), font.clone(), theme::MUTED);
    let pos = rect.center() - galley.size() / 2.0;
    ui.painter()
        .with_clip_rect(rect)
        .text(pos, Align2::LEFT_TOP, text, font.clone(), theme::MUTED);
    if fill_w > 0.0 {
        ui.painter().with_clip_rect(fill_rect).text(
            pos,
            Align2::LEFT_TOP,
            text,
            font,
            Color32::WHITE,
        );
    }
}

/// 一次"是否覆盖"询问的重发参数：用户答完照这个再发一遍真正的传输命令
struct AskCtx {
    upload: bool,
    /// 上传：本地选中的文件/文件夹
    paths: Vec<PathBuf>,
    /// 下载：远端路径与本地目标
    remote: Option<String>,
    local: Option<PathBuf>,
    tag: Option<String>,
}

impl AskCtx {
    fn cmd(&self, mode: ConflictMode) -> Cmd {
        if self.upload {
            Cmd::Upload {
                paths: self.paths.clone(),
                mode,
                ask_id: 0,
            }
        } else {
            Cmd::Download {
                remote: self.remote.clone().unwrap_or_default(),
                local: self.local.clone().unwrap_or_default(),
                tag: self.tag.clone(),
                mode,
                ask_id: 0,
            }
        }
    }
}

/// 排队等待用户回答的冲突提示
struct ConflictUi {
    ctx: AskCtx,
    kind: ssh::TxKind,
    items: Vec<ConflictItem>,
    total: usize,
}

/// 内置文本编辑器：双击 SFTP 文件直接打开，Ctrl+S 写回服务器。
/// 内容整份放在内存里，不落本地临时文件；remote 存绝对路径，
/// 编辑期间就算在文件面板里翻到别的目录，保存也不会写错地方。
struct EditorWin {
    remote: String,
    name: String,
    text: String,
    /// 上次保存（或刚打开）时的内容，用来判断有没有未保存修改
    saved_text: String,
    loading: bool,
    saving: bool,
    /// 读取失败：整个编辑器不可用
    error: Option<String>,
    /// 保存失败：正文还在，只在底部提示
    save_error: Option<String>,
    /// 有未保存修改却要关窗时的二次确认
    ask_discard: bool,
    /// 刚拿到内容，下一帧把焦点交给文本框
    fresh: bool,
    /// 放大到接近满屏（仍然不会超出屏幕）
    maximized: bool,
    /// 排版缓存：文本没变就不用每帧给整篇文件重新着色 / 排版
    galley_cache: std::cell::RefCell<Option<(u64, f32, Arc<egui::Galley>)>>,
}

/// 文本指纹（FNV-1a）：给排版缓存用，比整篇字符串比较便宜
fn text_hash(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

impl EditorWin {
    fn new(remote: String) -> Self {
        EditorWin {
            name: util::basename(&remote),
            remote,
            text: String::new(),
            saved_text: String::new(),
            loading: true,
            saving: false,
            error: None,
            save_error: None,
            ask_discard: false,
            fresh: true,
            maximized: false,
            galley_cache: std::cell::RefCell::new(None),
        }
    }

    fn modified(&self) -> bool {
        self.text != self.saved_text
    }

    /// 远端文件读回来了（或读取失败）
    fn on_content(&mut self, remote: &str, text: String, error: Option<String>) {
        if self.remote != remote {
            return; // 晚到的、属于上一个文件的回包
        }
        self.loading = false;
        self.error = error;
        self.text = text;
        self.saved_text = self.text.clone();
        self.fresh = true;
        self.galley_cache.borrow_mut().take();
    }

    /// 保存回执
    fn on_saved(&mut self, remote: &str, error: Option<String>) {
        if self.remote != remote {
            return;
        }
        self.saving = false;
        match error {
            None => {
                self.saved_text = self.text.clone();
                self.save_error = None;
            }
            Some(e) => self.save_error = Some(e),
        }
    }
}

pub struct App {
    proto: Proto,
    host: String,
    port: String,
    user: String,
    pass: String,
    client: Option<Conn>,
    state: State,
    term: Term,
    fs: fs_panel::FsPanel,
    toasts: Vec<Toast>,
    transfer: Option<Transfer>,
    font_size: f32,
    auto_connect: bool,
    focus_term: bool,
    pending_exec: Option<String>,
    shot_path: Option<PathBuf>,
    frames: u32,
    shot_sent: bool,
    shot_frames: u32,
    /// 自检：连接后注入 Tab 补全按键，验证终端键盘链路
    tab_probe: Option<Instant>,
    tab_stage: u8,
    /// 连上后经过的帧数（自检节奏按帧走，不受建链耗时影响）
    probe_frames: u32,
    /// 自检注入的前缀文本（默认 cd /tm）
    probe_text: String,
    /// 自检注入的 Tab 次数
    probe_tabs: u8,
    /// 自检：把上下行原始字节按可读形式追加到文件
    dump_raw: Option<PathBuf>,
    /// Tab 绑成 menu-complete（原地循环候选，避免每次 Tab 重绘提示行）
    quiet_tab: bool,
    /// FTP 操作日志是否显示协议级命令/响应（可在终端工具栏切换）
    ftp_verbose: bool,
    /// FTP 会话日志的原始字节，供「导出日志」写文件（终端 scrollback 之外也留一份）
    ftp_log: Vec<u8>,
    /// 服务器管理器（配置持久化 + 快速登录）
    srv: servers::Manager,
    /// 命令行：启动即登录的服务器名
    boot_server: Option<String>,
    /// 命令行：写入服务器记录后退出
    seed_name: Option<String>,
    /// 拖拽等待期间被打断的事件，留到下一轮处理
    deferred: Vec<Ev>,
    /// 自检：连上后直接把某个远程文件走一遍拖拽流程
    /// 自检：把指定远程路径暂存到本地（不弹真实拖放）
    drag_test: Vec<String>,
    /// 自检：预先选中若干行（验证多选高亮与批量拖出）
    select_test: Option<String>,
    /// 自检：暂存后真的启动系统拖放（无鼠标按下时会立刻返回）
    drag_ole: bool,
    /// 自检：连上后先进这个目录（上传/下载都落在它里面）
    cd_test: Option<String>,
    /// 自检：连上后下载指定远程文件到暂存目录（验证进度条）
    get_test: Option<String>,
    /// 自检：连上后上传指定本地文件（可重复，验证多文件进度）
    put_test: Vec<PathBuf>,
    /// 自检：传输开始 N 毫秒后自动点一次“中断”
    cancel_after: Option<u64>,
    /// 待回话的覆盖询问（ask_id → 重发参数）
    asks: std::collections::HashMap<u64, AskCtx>,
    ask_seq: u64,
    /// 排队中的同名文件提示
    conflicts: std::collections::VecDeque<ConflictUi>,
    /// 自检：启动后弹一个假的同名提示，方便截图核对样式
    demo_conflict: bool,
    /// 已选择"全部按此处理"后的策略：后续同名一律照办，不再弹窗
    conflict_policy: Option<ConflictMode>,
    /// 确认框里"全部按此处理"的勾选状态（跨帧保留）
    conflict_all: bool,
    /// 服务器 CPU / 内存最近一次快照（仅 SSH 上报；FTP 不显示这一行）
    sys: Option<SysStats>,
    /// 采样总开关：默认关，会话中随时能开 / 能关，关掉就不发任何远程命令
    sys_monitor: bool,
    /// 服务器读不到 /proc（非 Linux 或禁止 exec），收起数值
    sys_bad: bool,
    /// 最后一次成功采样的时间，用于判断数据是否过期
    sys_at: Instant,
    /// 自检：注入一组假的资源占用，方便离线截图核对样式
    sys_demo: bool,
    /// 自检：等终端网格尺寸稳定后（倒数 N 帧）灌入语法高亮演示文本
    syntax_demo_frames: u8,
    /// 自检：改用「带彩色中文 MOTD + Python REPL」的登录现场复现文本
    motd_demo: bool,
    /// 双击 SFTP 文件打开的在线编辑器（None = 没开）
    editor: Option<EditorWin>,
    /// 「关于」窗口是否打开
    about_open: bool,
}

impl App {
    /// 登记一次"要不要覆盖"的询问，返回 ask_id
    fn ask(&mut self, ctx: AskCtx) -> u64 {
        // 正常传完不会回事件，条目会留存；攒太多就清一批，避免长会话里越积越多
        if self.asks.len() > 64 {
            self.asks.clear();
        }
        self.ask_seq += 1;
        let id = self.ask_seq;
        self.asks.insert(id, ctx);
        id
    }

    /// 上传命令：默认先问同名文件
    fn upload_cmd(&mut self, paths: Vec<PathBuf>) -> Cmd {
        self.conflict_policy = None;
        self.conflict_all = false;
        let id = self.ask(AskCtx {
            upload: true,
            paths: paths.clone(),
            remote: None,
            local: None,
            tag: None,
        });
        Cmd::Upload {
            paths,
            mode: ConflictMode::Ask,
            ask_id: id,
        }
    }

    /// 下载命令。
    ///
    /// `check_conflict`：目录下载需要检查目录内的同名文件；单文件的目标由
    /// 系统保存对话框指定，Windows 已经问过一次覆盖，这里就不再重复弹窗。
    fn download_cmd(
        &mut self,
        remote: String,
        local: PathBuf,
        tag: Option<String>,
        check_conflict: bool,
    ) -> Cmd {
        self.conflict_policy = None;
        self.conflict_all = false;
        if !check_conflict {
            return Cmd::Download {
                remote,
                local,
                tag,
                mode: ConflictMode::Overwrite,
                ask_id: 0,
            };
        }
        let id = self.ask(AskCtx {
            upload: false,
            paths: Vec::new(),
            remote: Some(remote.clone()),
            local: Some(local.clone()),
            tag: tag.clone(),
        });
        Cmd::Download {
            remote,
            local,
            tag,
            mode: ConflictMode::Ask,
            ask_id: id,
        }
    }

    /// 同名文件确认框：先问清楚再传，避免默默覆盖
    fn conflict_modal(&mut self, ctx: &egui::Context, cmds: &mut Vec<Cmd>) {
        let Some(front) = self.conflicts.front() else {
            return;
        };
        let upload = front.ctx.upload;
        let kind = front.kind;
        let items = front.items.clone();
        let total = front.total;
        let shown = items.len();
        let queued = self.conflicts.len();
        // 下载：目标已有=本机、本次文件=服务器；上传正好相反
        let (old_label, new_label) = if upload {
            ("服务器上已有", "本机文件")
        } else {
            ("本机已有", "服务器文件")
        };

        let mut answer: Option<ConflictMode> = None;
        let mut cancelled = false;
        let mut apply_all = self.conflict_all;

        let resp = egui::Modal::new(egui::Id::new("termix_conflict")).show(ctx, |ui| {
            ui.set_width(560.0);
            ui.label(
                RichText::new("发现同名文件")
                    .size(16.0)
                    .strong()
                    .color(theme::TEXT),
            );
            ui.add_space(2.0);
            ui.label(
                RichText::new(format!(
                    "{}里已有 {} 个同名文件，要覆盖还是跳过？",
                    if upload { "远端目录" } else { "本地目录" },
                    total
                ))
                .color(theme::MUTED),
            );
            ui.add_space(8.0);

            // 每个冲突文件一张卡片，左右对比两侧的大小和修改时间
            egui::ScrollArea::vertical().max_height(280.0).show(ui, |ui| {
                for (idx, it) in items.iter().enumerate() {
                    egui::Frame::new()
                        .fill(theme::PANEL_2)
                        .stroke(Stroke::new(1.0_f32, theme::LINE_SOFT))
                        .corner_radius(6)
                        .inner_margin(egui::Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                RichText::new(&it.name)
                                    .monospace()
                                    .strong()
                                    .color(theme::TEXT),
                            );
                            ui.add_space(3.0);
                            egui::Grid::new(egui::Id::new(("conflict_meta", idx)))
                                .num_columns(3)
                                .spacing([14.0, 2.0])
                                .show(ui, |ui| {
                                    ui.label(RichText::new("").size(11.0));
                                    ui.label(
                                        RichText::new("大小").size(11.0).color(theme::FAINT),
                                    );
                                    ui.label(
                                        RichText::new("修改时间").size(11.0).color(theme::FAINT),
                                    );
                                    ui.end_row();

                                    ui.label(
                                        RichText::new(old_label).size(11.0).color(theme::MUTED),
                                    );
                                    ui.label(
                                        RichText::new(it.existing.size_text())
                                            .monospace()
                                            .color(theme::TEXT),
                                    );
                                    ui.label(
                                        RichText::new(it.existing.mtime_text())
                                            .monospace()
                                            .color(theme::TEXT),
                                    );
                                    ui.end_row();

                                    ui.label(
                                        RichText::new(new_label).size(11.0).color(theme::MUTED),
                                    );
                                    ui.label(
                                        RichText::new(it.incoming.size_text())
                                            .monospace()
                                            .color(theme::TEXT),
                                    );
                                    ui.label(
                                        RichText::new(it.incoming.mtime_text())
                                            .monospace()
                                            .color(theme::TEXT),
                                    );
                                    ui.end_row();
                                });
                            if let Some((msg, danger)) = it.newer_side() {
                                ui.label(
                                    RichText::new(msg)
                                        .size(11.0)
                                        .color(if danger { theme::ERR } else { theme::FAINT }),
                                );
                            }
                        });
                    ui.add_space(5.0);
                }
            });

            // 计数放在滚动区外，否则滚动到底之前用户看不到「还有 N 个」，
            // 会误以为列表被截断/只有屏幕上这几项
            if total > shown {
                ui.label(
                    RichText::new(format!("还有 {} 个未显示（列表可滚动）", total - shown))
                        .size(11.0)
                        .color(theme::FAINT),
                );
            }
            ui.add_space(6.0);
            ui.separator();

            ui.add_space(8.0);
            ui.checkbox(
                &mut apply_all,
                RichText::new("全部按此操作（本次其余同名文件不再询问）").size(13.0),
            );
            if queued > 1 {
                ui.label(
                    RichText::new(format!("当前还有 {} 个同名提示在排队", queued - 1))
                        .size(12.0)
                        .color(theme::FAINT),
                );
            }

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                let cov = ui.add_sized([86.0, 30.0], egui::Button::new("覆盖"));
                if cov.clicked() {
                    answer = Some(ConflictMode::Overwrite);
                }
                let skipb = ui.add_sized([86.0, 30.0], egui::Button::new("跳过"));
                if skipb.clicked() {
                    answer = Some(ConflictMode::Skip);
                }
                ui.add_space(8.0);
                if ui.add_sized([70.0, 30.0], egui::Button::new("取消")).clicked() {
                    cancelled = true;
                }
            });
        });

        if resp.should_close() && answer.is_none() {
            cancelled = true;
        }

        self.conflict_all = apply_all;

        if cancelled {
            // 取消 = 这一批都不传了，排队的提示一起撤掉
            self.conflicts.clear();
            self.conflict_all = false;
            self.toast(format!("已取消{}", kind.label()), false);
            return;
        }

        if let Some(mode) = answer {
            if let Some(c) = self.conflicts.pop_front() {
                cmds.push(c.ctx.cmd(mode));
            }
            if apply_all {
                // 勾了"全部按此操作"：排队的照办，后面的同名也照办
                self.conflict_policy = Some(mode);
                self.conflict_all = false;
                while let Some(c) = self.conflicts.pop_front() {
                    cmds.push(c.ctx.cmd(mode));
                }
            }
        }
    }
}

impl App {
    fn new() -> App {
        let mut app = App {
            proto: Proto::Ssh,
            host: "10.19.23.100".into(),
            port: "22".into(),
            user: "MrZhang".into(),
            pass: String::new(),
            client: None,
            state: State::Closed {
                msg: "未连接".into(),
            },
            term: Term::new(30, 100),
            fs: fs_panel::FsPanel::new(),
            toasts: Vec::new(),
            transfer: None,
            font_size: 14.0,
            auto_connect: false,
            focus_term: true,
            pending_exec: None,
            shot_path: None,
            frames: 0,
            shot_sent: false,
            shot_frames: 80,
            tab_probe: None,
            tab_stage: 0,
            probe_frames: 0,
            probe_text: "cd /tm".into(),
            probe_tabs: 1,
            dump_raw: None,
            quiet_tab: true,
            ftp_verbose: true,
            ftp_log: Vec::new(),
            srv: servers::Manager::new(),
            boot_server: None,
            seed_name: None,
            deferred: Vec::new(),
            drag_test: Vec::new(),
            select_test: None,
            drag_ole: false,
            cd_test: None,
            get_test: None,
            put_test: Vec::new(),
            asks: std::collections::HashMap::new(),
            ask_seq: 0,
            conflicts: std::collections::VecDeque::new(),
            demo_conflict: false,
            conflict_policy: None,
            conflict_all: false,
            cancel_after: None,
            sys: None,
            sys_monitor: load_prefs().sys_monitor,
            sys_bad: false,
            sys_at: Instant::now(),
            sys_demo: false,
            syntax_demo_frames: 0,
            motd_demo: false,
            about_open: false,
            editor: None,
        };
        // 启动时就把密钥文件准备好（同步到 OneDrive 后其他电脑可直接用）
        if let Err(e) = servers::ensure_key() {
            app.toast(e, true);
        }
        // 把「密码解不开」摆到台面上，别让人以为自己没保存过
        if let Some(msg) = app.srv.bad_password_notice() {
            app.toast(msg, true);
        }
        app
    }

    fn connected(&self) -> bool {
        matches!(self.state, State::Connected { .. })
    }

    /// CPU / 内存监控开关：改状态、清旧数值、通知采样线程、记住偏好。
    /// 关掉之后交互线程连 exec 通道都不会建，状态行也整行收起。
    fn set_sys_monitor(&mut self, on: bool) {
        if self.sys_monitor == on {
            return;
        }
        self.sys_monitor = on;
        // 重新打开时不闪一下上一轮的旧百分比
        self.sys = None;
        self.sys_bad = false;
        self.sys_at = Instant::now();
        save_sys_monitor(on);
        // 已连接就立刻送到交互线程；没连接时由 connect() 下发初值
        if let Some(c) = &self.client {
            c.send(Cmd::SysMonitor(on));
        }
        self.toast(
            if on {
                "已开启 CPU / 内存监控（每 3 秒采样一次）"
            } else {
                "已关闭 CPU / 内存监控，不再向服务器发采样命令"
            },
            false,
        );
    }

    fn toast(&mut self, msg: impl Into<String>, error: bool) {
        let msg = msg.into();
        // 同一条提示短时间内只留一条，避免每次连接都叠一排一样的红框
        if self
            .toasts
            .iter()
            .any(|t| t.msg == msg && t.at.elapsed() < Duration::from_secs(8))
        {
            return;
        }
        self.toasts.push(Toast {
            msg,
            error,
            at: Instant::now(),
        });
        if self.toasts.len() > 4 {
            self.toasts.remove(0);
        }
    }

    fn connect(&mut self) {
        // 换服务器时先清掉上一台的数值，Connecting 事件到达前的那一帧也不显示旧数据
        self.sys = None;
        self.sys_bad = false;
        if self.host.trim().is_empty() || self.user.trim().is_empty() {
            self.toast("请填写主机地址与用户名", true);
            return;
        }
        let host = self.host.trim().to_string();
        let user = self.user.trim().to_string();

        // 顶栏手输的密码若对应一条「密码已失效」的保存记录，顺手用新格式补写一次。
        // 换电脑后旧版密文解不开，用户通常就是直接在顶栏输密码；以前这不会写回
        // servers.json，于是右下角那条提示会一次次出现。
        if !self.pass.is_empty() {
            match self.srv.adopt_password(&host, &user, &self.pass) {
                Ok(Some(label)) => self.toast(
                    format!("「{label}」的密码已重新保存，之后换电脑也能直接用"),
                    false,
                ),
                Err(e) => self.toast(format!("保存密码失败：{e}"), true),
                Ok(None) => {}
            }
        }

        // 顶栏没填密码时，用已保存的密码补上
        if self.pass.is_empty() {
            let saved: Option<(String, Result<String, String>)> = self
                .srv
                .servers()
                .iter()
                .find(|r| r.host == host && r.user == user)
                .map(|r| (r.label(), r.password_result()));
            match saved {
                Some((_, Ok(p))) if !p.is_empty() => self.pass = p,
                Some((label, Err(e))) => self.toast(
                    format!(
                        "「{label}」：{e}。在此输入密码并连接即会自动重新保存，或点「管理」选中这台服务器重新输入并保存。"
                    ),
                    true,
                ),
                _ => {}
            }
        }
        let port = self
            .port
            .trim()
            .parse::<u16>()
            .unwrap_or(self.proto.default_port());
        self.term.clear();
        self.ftp_log.clear();
        self.fs.clear();
        self.fs.follow_avail = self.proto == Proto::Ssh;
        self.transfer = None;
        self.state = State::Connecting;
        if self.proto == Proto::Ftp {
            let banner = format!(
                "\x1b[38;5;111mFTP 操作日志\x1b[0m \x1b[38;5;245m· {}@{}:{} · 命令 / 响应 / 状态 / 传输（工具栏可切换详细或简要、导出日志）\x1b[0m\r\n\r\n",
                user, host, port
            );
            self.term.write(banner.as_bytes());
            self.ftp_log.extend_from_slice(banner.as_bytes());
        }
        let conn = match self.proto {
            Proto::Ssh => Conn::Ssh(Client::spawn(Config {
                host,
                port,
                user,
                pass: self.pass.clone(),
                cols: self.term.cols,
                rows: self.term.rows,
                quiet_tab: self.quiet_tab,
            })),
            Proto::Ftp => Conn::Ftp(ftp::Client::spawn(ftp::Config {
                host,
                port,
                user,
                pass: self.pass.clone(),
            })),
        };
        conn.set_ftp_verbose(self.ftp_verbose);
        // 新会话的采样器默认关闭，把界面当前开关状态作为初值下发给交互线程
        conn.send(Cmd::SysMonitor(self.sys_monitor));
        self.client = Some(conn);
    }

    /// 用服务器记录快速登录
    fn connect_rec(&mut self, rec: &servers::ServerRec) {
        self.proto = Proto::from_key(&rec.proto);
        self.fs.follow_avail = self.proto == Proto::Ssh;
        self.host = rec.host.clone();
        self.port = rec.port.to_string();
        self.user = rec.user.clone();
        // 切换服务器必须重置顶栏密码：以前解不开时不清空，会把上一台的明文密码
        // 留到下一台，看起来就像「A 的密码被 B 覆盖了」
        self.pass = rec.password_result().unwrap_or_default();
        // 管理器选中项跟着当前连接走，点「管理」不会停在别人的记录上
        self.srv.select_matching(&rec.host, &rec.user);
        self.srv.mark_last(&rec.label());
        // 解密失败的提示统一交给 connect 给，避免同一次连接弹两遍
        self.connect();
    }

    /// 拿到拖放目标目录后，把选中的文件直接下载到那里
    ///
    /// 进度走现有的传输面板（显示在 Termix 窗口里，和 FileZilla 一样）。
    fn download_into(&mut self, remotes: &[String], dest: &str) {
        // 外壳扩展回传的可能是「目标目录」，也可能是「含占位目录名的完整目标路径」。
        // shelldrag 已经规范化过一次，这里再兜一层，兼容旧版 DLL。
        let dest = shelldrag::normalize_target(dest, "");
        let p = std::path::Path::new(&dest);
        let dir = if p.is_dir() {
            p.to_path_buf()
        } else {
            p.parent().map(|x| x.to_path_buf()).unwrap_or_default()
        };
        if dir.as_os_str().is_empty() {
            self.toast("拖放目标不是文件夹", true);
            return;
        }
        let n = remotes.len();
        // 拖放目标目录是系统拼出来的，没有保存对话框替我们问覆盖。
        // 以前这里写死 Overwrite，同名文件会被静默覆盖；现在每一项都走 Ask：
        // 无同名直接传，有同名先弹带大小/时间对比的确认框。
        self.conflict_policy = None;
        self.conflict_all = false;
        let mut jobs: Vec<(String, PathBuf, Option<String>, u64)> = Vec::new();
        for (i, remote) in remotes.iter().enumerate() {
            let name = util::basename(remote);
            let local = dir.join(&name);
            let tag = if n > 1 {
                Some(format!("({}/{}) {}", i + 1, n, name))
            } else {
                None
            };
            let ask_id = self.ask(AskCtx {
                upload: false,
                paths: Vec::new(),
                remote: Some(remote.clone()),
                local: Some(local.clone()),
                tag: tag.clone(),
            });
            jobs.push((remote.clone(), local, tag, ask_id));
        }
        {
            let Some(client) = &self.client else {
                self.toast("未连接", true);
                return;
            };
            for (remote, local, tag, ask_id) in jobs {
                client.send(Cmd::Download {
                    remote,
                    local,
                    tag,
                    mode: ConflictMode::Ask,
                    ask_id,
                });
            }
        }
        self.toast(
            format!("已提交 {n} 个文件到 {}；如有同名会先询问", dir.display()),
            false,
        );
    }

    /// 拖拽远程文件/文件夹到资源管理器：先全部下到暂存目录，再交给系统拖放
    ///
    /// 不做任何缓存：每次拖出都从服务器重新下一份。上次拖出的残留会在本次
    /// 同名清理和启动时的过期清理里删掉，所以文件一定是服务器上的当前版本。
    ///
    /// `start_drag = false` 只做暂存（自检用，不弹真实拖放）。
    fn drag_out_files(&mut self, remotes: Vec<String>, start_drag: bool) {
        // 拖出是同步等下载的，目录大到这个量级就别试了（含挂载点/链接时能到 TB 级）
        const DRAG_LIMIT: u64 = 4 * 1024 * 1024 * 1024;

        // 真实拖出：拖出去的只是个占位文件，真正的下载在拿到目标目录后进行
        // （和 FileZilla 同一方案，目标目录由注册的 Copy Hook 外壳扩展回传）
        if start_drag {
            if !shelldrag::available() {
                self.toast("缺少 termix_shellext.dll，无法拖到资源管理器", true);
                return;
            }
            match shelldrag::drag(drag_icon_png()) {
                Ok(Some(dest)) => self.download_into(&remotes, &dest),
                Ok(None) => self.toast(
                    "拖放未完成：已取消，或资源管理器只复制了占位目录（扩展未加载）。\n已重新注册扩展，重开一个资源管理器窗口再试",
                    false,
                ),
                Err(e) => self.toast(e, true),
            }
            return;
        }

        // 没有缓存：每次拖出都重新从服务器下载一份，绝不把以前下载过的副本交出去
        let dir = staging_dir();
        if std::fs::create_dir_all(&dir).is_err() {
            self.toast("无法创建暂存目录", true);
            return;
        }

        // 不同目录下的同名项不能撞在一起，撞了加 (2)(3)
        let mut targets: Vec<(String, PathBuf)> = Vec::new();
        for remote in &remotes {
            let base = util::basename(remote);
            let mut name = base.clone();
            let mut k = 2;
            while targets
                .iter()
                .any(|(_, p)| p.file_name().map(|f| f.to_string_lossy() == name).unwrap_or(false))
            {
                // 扩展名前插序号，别把 a.tar.gz 变成 a.tar (2).gz
                name = match base.rfind('.') {
                    Some(i) if i > 0 => format!("{} ({k}){}", &base[..i], &base[i..]),
                    _ => format!("{base} ({k})"),
                };
                k += 1;
            }
            targets.push((remote.clone(), dir.join(name)));
        }

        // 暂存目录里的同名残留（上次拖的旧版本、远端已删的文件）会让拖出去的内容变脏
        for (_, local) in &targets {
            if local.is_dir() {
                let _ = std::fs::remove_dir_all(local);
            } else if local.exists() {
                let _ = std::fs::remove_file(local);
            }
        }

        let n = targets.len();
        {
            let Some(client) = &self.client else {
                self.toast("未连接", true);
                return;
            };
            for (i, (remote, local)) in targets.iter().enumerate() {
                let tag = if n > 1 {
                    Some(format!("({}/{}) {}", i + 1, n, util::basename(remote)))
                } else {
                    None
                };
                client.send(Cmd::Download {
                    remote: remote.clone(),
                    local: local.clone(),
                    tag,
                    mode: ConflictMode::Overwrite,
                    ask_id: 0,
                });
            }
        }

        // 传输严格按顺序排队，所以第 k 个 done 事件就对应第 k 项。
        // 等待策略：只要有事件进来就继续等（目录要先遍历一遍才出第一条进度，
        // 死等固定时长会在遍历阶段就被判超时），彻底没动静了才放弃。
        //
        // 这里的等待是同步的——按住鼠标的这段时间窗口不重绘，所以等待必须短。
        // 不留缓存，所以一次拖拽要么当场下完，要么就放弃（让用户改用「下载」）。
        // 硬等太久只会让用户觉得"卡死了"，而下完的那几个又凑不成一次完整拖放。
        // 自检（start_drag=false）不走这条路，仍按老的大窗口等满，避免破坏脚本。
        let start = Instant::now();
        let hard = if start_drag {
            Duration::from_millis((1000 + 700 * n as u64).min(4000))
        } else {
            Duration::from_millis((8000 + 3000 * n as u64).min(20000))
        };
        let mut ok: Vec<bool> = vec![false; n];
        let mut fails: Vec<String> = Vec::new();
        let mut done_count = 0usize;
        let mut last_beat = Instant::now();
        let mut seen = false;

        while done_count < n {
            let evs = match &self.client {
                Some(c) => c.drain(),
                None => break,
            };
            if !evs.is_empty() {
                last_beat = Instant::now();
                seen = true;
            }
            for ev in evs {
                match ev {
                    Ev::Data(d) => self.term.write(&d),
                    Ev::Progress {
                        kind,
                        name,
                        frac,
                        done_bytes,
                        total,
                        done,
                        cancelled,
                        error,
                    } => {
                        if done && done_count < n {
                            if cancelled {
                                fails.push(format!("{}：已中断", util::basename(&targets[done_count].0)));
                            } else if let Some(e) = &error {
                                fails.push(format!("{}：{e}", util::basename(&targets[done_count].0)));
                            } else {
                                ok[done_count] = true;
                            }
                            done_count += 1;
                        }
                        self.apply_progress(
                            kind, name, frac, done_bytes, total, done, cancelled, error,
                        );
                    }
                    other => self.deferred.push(other),
                }
            }
            if done_count >= n {
                break;
            }
            if start.elapsed() >= hard {
                break;
            }
            // 总量一眼就看出拖不动，不用等满整个窗口
            if self
                .transfer
                .as_ref()
                .map(|t| !t.done && t.total > DRAG_LIMIT)
                .unwrap_or(false)
            {
                break;
            }
            // 遍历阶段还没有任何进度，宽限 5s；开始传之后 2.5s 没动静就算卡住
            let idle = if seen { 2500 } else { 5000 };
            if last_beat.elapsed() >= Duration::from_millis(idle) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        let ready: Vec<PathBuf> = targets
            .iter()
            .zip(ok.iter())
            .filter(|(_, o)| **o)
            .map(|((_, p), _)| p.clone())
            .collect();

        // 大得离谱的目录（含挂载点/链接时能到 TB 级）：立刻停手，别往本地灌
        if ready.is_empty() && fails.is_empty() {
            let total = self
                .transfer
                .as_ref()
                .filter(|t| !t.done)
                .map(|t| t.total)
                .unwrap_or(0);
            if total > DRAG_LIMIT {
                if let Some(c) = &self.client {
                    c.cancel_transfer();
                }
                let msg = format!(
                    "「{}」共 {}，超出拖出上限 {}，已停止；请用「下载」按钮挑子目录",
                    util::basename(&remotes[0]),
                    util::fmt_size(total, false),
                    util::fmt_size(DRAG_LIMIT, false)
                );
                if start_drag {
                    self.toast(msg, true);
                } else {
                    println!("FAILED {msg}");
                }
                return;
            }
        }

        if !start_drag {
            // 自检：把暂存结果打到 stdout，外部脚本据此校验目录结构
            for p in &ready {
                println!("STAGED {}", p.display());
            }
            if !fails.is_empty() {
                println!("FAILED {}", fails.join("；"));
            }
            return;
        }

        if ready.is_empty() {
            if let Some(e) = fails.first() {
                self.toast(format!("无法拖出：{e}"), true);
                return;
            }
            // 一个都没下完：不再"转后台、下次再拖"（那等于把旧副本当缓存），
            // 直接收手，把刚拉下来的半成品清掉，让用户改用「下载」
            let (total, pct) = match self.transfer.as_ref().filter(|t| !t.done) {
                Some(t) => (t.total, (t.frac * 100.0).round() as i32),
                None => (0, 0),
            };
            if let Some(c) = &self.client {
                c.cancel_transfer();
            }
            cleanup_targets(&targets);
            let msg = if total > 0 {
                format!(
                    "还没下完（{} / {}，{}%）：拖出只能交本地文件，大文件请用「下载」按钮",
                    util::fmt_size(total * pct as u64 / 100, false),
                    util::fmt_size(total, false),
                    pct
                )
            } else {
                "还没下完：拖出只能交本地文件，大文件请用「下载」按钮".to_string()
            };
            self.toast(msg, true);
            return;
        }
        // 只有整批都落地才启动拖放。
        // 半成品一旦开始 OLE 拖放，用户松手时资源管理器只复制已有的那几个，
        // 没下完的就"凭空消失"了——表现就是拖 6 个只出现 2 个。
        // 没下全就这次不拖，也不留"半成品下次接着用"的缓存。
        if !fails.is_empty() || ready.len() < n {
            if let Some(c) = &self.client {
                c.cancel_transfer();
            }
            cleanup_targets(&targets);
            let msg = if fails.is_empty() {
                format!(
                    "只下好了 {}/{}：为避免只拖出一部分，这次不拖出。\n剩下的请用「下载」按钮取（拖出每次都要重新下载，大文件不适合拖）",
                    ready.len(),
                    n
                )
            } else {
                format!(
                    "{} 项没下完（{} 项失败），这次不拖出，避免只拿到一部分；\n请用「下载」按钮逐个取，或修好后重试",
                    n - ready.len(),
                    fails.len()
                )
            };
            self.toast(msg, true);
            return;
        }
        match winshell::start_file_drag(&ready, drag_icon_png()) {
            Ok(()) => println!("DRAGGED {}", ready.len()),
            Err(e) => {
                println!("DRAGFAIL {e}");
                self.toast(e, true);
            }
        }
    }

    fn disconnect(&mut self) {
        if let Some(c) = &self.client {
            // 先让传输循环退出，避免断开后 worker 还卡在读写里
            c.cancel_transfer();
            c.send(Cmd::Disconnect);
        }
        if let Some(t) = &mut self.transfer {
            if !t.done {
                t.done = true;
                t.cancelling = false;
                t.cancelled = true;
                t.finished_at = Some(Instant::now());
            }
        }
        self.client = None;
        self.fs.clear();
        self.state = State::Closed {
            msg: "已手动断开".into(),
        };
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_progress(
        &mut self,
        kind: ssh::TxKind,
        name: String,
        frac: f32,
        done_bytes: u64,
        total: u64,
        done: bool,
        cancelled: bool,
        error: Option<String>,
    ) {
        // 方向或文件名变了、上一条已结束 → 开一条新的进度
        let fresh = match &self.transfer {
            Some(t) => t.done || t.kind != kind || t.name != name,
            None => true,
        };
        if fresh {
            self.transfer = Some(Transfer::new(kind, name.clone()));
        }
        if let Some(t) = &mut self.transfer {
            t.update(frac, done_bytes, total);
            if done {
                t.done = true;
                t.cancelled = cancelled;
                t.cancelling = false;
                t.error = error.clone();
                t.finished_at = Some(Instant::now());
                if cancelled {
                    t.speed = 0.0;
                }
            }
        }

        if let Some(err) = &error {
            self.toast(format!("{name}：{err}"), true);
        } else if cancelled {
            self.toast(format!("{} 已中断：{name}", kind.label()), false);
        } else if done {
            self.toast(format!("{} 完成：{name}", kind.label()), false);
        }
    }

    /// 中断正在进行的传输（点进度条右侧的“中断传输”；Esc 仍然留给终端，vim 里不能抢）
    fn cancel_transfer(&mut self) {
        let Some(t) = &mut self.transfer else { return };
        if t.done || t.cancelling {
            return;
        }
        t.cancelling = true;
        if let Some(c) = &self.client {
            c.cancel_transfer();
        }
    }

    fn drain_events(&mut self) {
        let mut events = std::mem::take(&mut self.deferred);
        if let Some(client) = &self.client {
            events.extend(client.drain());
        }
        if events.is_empty() {
            return;
        }
        let mut closed: Option<String> = None;
        let mut follow_to: Option<String> = None;
        for ev in events {
            match ev {
                Ev::State(s) => {
                    // 换服务器 / 断线时立刻清掉上一台机器的资源数值
                    if !matches!(&s, State::Connected { .. }) {
                        self.sys = None;
                        self.sys_bad = false;
                    }
                    if matches!(&s, State::Connected { .. }) {
                        self.focus_term = true;
                        if self.tab_probe.is_some() {
                            // 自检计时从连上开始，连接慢也不会跳过按键
                            self.tab_probe = Some(Instant::now());
                            self.tab_stage = 0;
                            self.probe_frames = 0;
                        }
                    }
                    if let State::Closed { msg } = &s {
                        closed = Some(msg.clone());
                    }
                    self.state = s;
                }
                Ev::Data(data) => {
                    if let Some(p) = &self.dump_raw {
                        dump_append(p, b"<< ", &data);
                    }
                    if self.proto == Proto::Ftp {
                        self.ftp_log.extend_from_slice(&data);
                        // 防止长会话无限增长，超出后丢掉最早的一段（从下一行开始对齐）
                        if self.ftp_log.len() > 2 * 1024 * 1024 {
                            let cut = self.ftp_log.len() - 2 * 1024 * 1024;
                            let at = self.ftp_log[cut..]
                                .iter()
                                .position(|b| *b == b'\n')
                                .map(|i| cut + i + 1)
                                .unwrap_or(cut);
                            self.ftp_log.drain(..at);
                        }
                    }
                    self.term.write(&data)
                }
                Ev::Dir {
                    path,
                    home,
                    entries,
                } => {
                    // 刚连上、shell 还没上报 OSC 7 之前，先拿主目录当作"终端目录"，
                    // 免得「回到终端目录」一开始无处可回
                    if self.fs.path.is_empty() && self.fs.term_dir.is_empty() {
                        self.fs.term_dir = home.clone();
                    }
                    self.fs.set_dir(path, home, entries)
                }
                Ev::Cwd(path) => {
                    if !path.is_empty() {
                        // 记住终端在哪，面板翻到别处时可以一键跳回来
                        self.fs.term_dir = path.clone();
                        // 终端换了目录 → 左侧 SFTP 跟着跳（可在面板上关掉）
                        if self.fs.follow && path != self.fs.path {
                            follow_to = Some(path);
                        }
                    }
                }
                Ev::Toast { msg, error } => self.toast(msg, error),
                Ev::FileContent {
                    remote,
                    text,
                    error,
                } => {
                    if let Some(ed) = &mut self.editor {
                        ed.on_content(&remote, text, error);
                    }
                }
                Ev::FileSaved { remote, error } => {
                    if let Some(ed) = &mut self.editor {
                        ed.on_saved(&remote, error.clone());
                        match error {
                            None => {
                                let n = ed.name.clone();
                                self.toast(format!("{n} 已保存到服务器"), false);
                            }
                            Some(e) => self.toast(format!("保存失败：{e}"), true),
                        }
                    }
                }
                Ev::Conflict {
                    ask_id,
                    kind,
                    items,
                    total,
                } => {
                    let ctx = self.asks.remove(&ask_id);
                    match (self.conflict_policy, ctx) {
                        // 用户已经选了"全部按此操作"，后续同名不再打扰
                        (Some(mode), Some(ctx)) => {
                            if let Some(c) = &self.client {
                                c.send(ctx.cmd(mode));
                            }
                        }
                        (_, Some(ctx)) => self.conflicts.push_back(ConflictUi {
                            ctx,
                            kind,
                            items,
                            total,
                        }),
                        _ => {}
                    }
                }
                Ev::BatchCancelled { remaining } => {
                    // 屏障收尾：当前文件的 cancelled 进度事件可能还没回来（比如
                    // 点中断时第一个文件都还没开传），这里统一把进度条收尾，
                    // 否则界面会一直停在「正在取消…」。
                    if let Some(t) = &mut self.transfer {
                        if !t.done {
                            t.done = true;
                            t.cancelling = false;
                            t.cancelled = true;
                            t.speed = 0.0;
                            t.finished_at = Some(Instant::now());
                        }
                    }
                    // remaining == 0 时当前文件的 cancelled 进度事件已经提示过了，
                    // 断开连接也会走这个屏障，别再弹一次「已中断」骚扰用户。
                    if remaining > 0 {
                        self.toast(format!("已中断：后续 {remaining} 个文件未传输"), false);
                    }
                }
                Ev::SysStats(v) => {
                    // 关掉开关时可能还有上一轮的在途事件，别让旧数值把状态行又点亮
                    if !self.sys_monitor {
                        continue;
                    }
                    match v {
                        Some(s) => {
                            self.sys = Some(s);
                            self.sys_bad = false;
                            self.sys_at = Instant::now();
                        }
                        None => {
                            self.sys = None;
                            self.sys_bad = true;
                        }
                    }
                }
                Ev::Progress {
                    kind,
                    name,
                    frac,
                    done_bytes,
                    total,
                    done,
                    cancelled,
                    error,
                } => self.apply_progress(kind, name, frac, done_bytes, total, done, cancelled, error),
            }
        }
        if let Some(path) = follow_to {
            if let Some(c) = &self.client {
                c.send(Cmd::List(path));
            }
        }

        if self.connected() {
            if let Some(cmd) = self.pending_exec.take() {
                if let Some(c) = &self.client {
                    c.send(Cmd::Input(format!("{cmd}\r").into_bytes()));
                }
            }
        }

        if let Some(msg) = closed {
            self.client = None;
            self.fs.clear();
            // 编辑器不关（未保存内容不能丢），但要明确告诉用户现在存不了
            if let Some(ed) = &mut self.editor {
                ed.saving = false;
                ed.save_error = Some("连接已断开，无法保存；请重新连接后再按 Ctrl+S".into());
            }
            // 传输中途断线：进度条不能一直挂着
            if let Some(t) = &mut self.transfer {
                if !t.done {
                    t.done = true;
                    t.cancelling = false;
                    t.error = Some("连接已断开".into());
                    t.finished_at = Some(Instant::now());
                }
            }
            self.toast(msg, true);
        }
    }

    /// 内置编辑器窗口：内容来自服务器，Ctrl+S /「保存」直接写回同一个远端路径
    fn editor_ui(&mut self, ctx: &egui::Context, cmds: &mut Vec<Cmd>) {
        let online = self.connected();
        let Some(ed) = &mut self.editor else { return };

        // 窗口尺寸按屏幕的**逻辑点**算并固定住：TextEdit 的期望高度等于整篇
        // 文本的排版高度，几千行会把自动尺寸的 Window 撑出屏幕（标题栏、
        // 按钮全被切掉）。fixed_size + 内部双向滚动才是稳的组合。
        let screen = ctx.screen_rect();
        let (fw, fh) = if ed.maximized { (0.96, 0.95) } else { (0.72, 0.78) };
        let win_w = (screen.width() * fw)
            .clamp(420.0, 1400.0)
            .min((screen.width() - 16.0).max(320.0));
        let win_h = (screen.height() * fh)
            .clamp(260.0, 900.0)
            .min((screen.height() - 16.0).max(240.0));

        let mut show = true;
        let mut save = false;
        let mut close = false;
        let mut discard = false;
        let mut cancel_discard = false;

        egui::Window::new(format!("编辑 {}", ed.name))
            .collapsible(false)
            .fixed_size([win_w, win_h])
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .open(&mut show)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(&ed.remote)
                            .monospace()
                            .size(11.0)
                            .color(theme::MUTED),
                    );
                    ui.with_layout(
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            let hint = if editor_syntax::is_plain(&ed.name, ed.text.len()) {
                                format!("{} · 纯文本", editor_syntax::lang_label(&ed.name))
                            } else {
                                format!("{} · 语法高亮", editor_syntax::lang_label(&ed.name))
                            };
                            ui.label(RichText::new(hint).size(10.5).color(theme::FAINT));
                        },
                    );
                });
                ui.separator();

                if ed.loading {
                    ui.label("正在从服务器读取…");
                } else if let Some(e) = &ed.error {
                    ui.label(RichText::new(e).color(theme::ERR));
                } else {
                    // 正文放在双向滚动区里：几千行、超长行都在窗口内部滚，
                    // 窗口本身不跟着内容长。layouter 负责上色且不换行。
                    let edit_h = (ui.available_height() - 96.0).max(100.0);
                    let fresh = ed.fresh;
                    ed.fresh = false;
                    // 拆字段借用：text 给 TextEdit，cache/name 给 layouter
                    let EditorWin {
                        text,
                        galley_cache,
                        name,
                        ..
                    } = &mut *ed;
                    egui::ScrollArea::both()
                        .auto_shrink([false, false])
                        .max_height(edit_h)
                        .show(ui, |ui| {
                            let mut layouter =
                                |ui: &egui::Ui, s: &str, wrap: f32| -> Arc<egui::Galley> {
                                    let h = text_hash(s);
                                    let mut cache = galley_cache.borrow_mut();
                                    if let Some((oh, ow, g)) = cache.as_ref() {
                                        if *oh == h && (*ow - wrap).abs() < 0.5 {
                                            return g.clone();
                                        }
                                    }
                                    let g = editor_syntax::layout(ui, s, wrap, name.as_str());
                                    *cache = Some((h, wrap, g.clone()));
                                    g
                                };
                            let r = ui.add(
                                egui::TextEdit::multiline(text)
                                    .font(FontId::monospace(13.0))
                                    .code_editor()
                                    .desired_width(f32::INFINITY)
                                    .layouter(&mut layouter),
                            );
                            if fresh {
                                r.request_focus();
                            }
                            // Ctrl+S：只在编辑框持有焦点时接管，免得抢终端的组合键
                            if (r.has_focus() || r.lost_focus())
                                && ui.input(|i| {
                                    i.modifiers.command && i.key_pressed(egui::Key::S)
                                })
                            {
                                save = true;
                            }
                        });
                }

                ui.separator();
                ui.horizontal(|ui| {
                    let can_save = online && !ed.loading && ed.error.is_none() && !ed.saving;
                    let btn = egui::Button::new(
                        RichText::new("保存到服务器 (Ctrl+S)").color(Color32::WHITE),
                    )
                    .fill(theme::ACCENT);
                    if ui.add_enabled(can_save, btn).clicked() {
                        save = true;
                    }
                    if ui.button("关闭").clicked() {
                        close = true;
                    }
                    if ui
                        .button(if ed.maximized { "还原" } else { "放大" })
                        .on_hover_text("在 78% / 95% 屏幕大小之间切换，都不会超出屏幕")
                        .clicked()
                    {
                        ed.maximized = !ed.maximized;
                    }
                    ui.with_layout(
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            ui.label(
                                RichText::new(format!(
                                    "{} 行 · {} 字符",
                                    ed.text.lines().count(),
                                    ed.text.chars().count()
                                ))
                                .size(11.0)
                                .color(theme::FAINT),
                            );
                        },
                    );
                });

                if !ed.loading
                    && ed.error.is_none()
                    && ed.text.len() > editor_syntax::MAX_HIGHLIGHT_BYTES
                {
                    ui.label(
                        RichText::new("文件较大，已关闭语法高亮以保持流畅（编辑与保存不受影响）")
                            .size(10.5)
                            .color(theme::FAINT),
                    );
                }
                if let Some(e) = &ed.save_error {
                    ui.label(RichText::new(format!("✗ {e}")).size(11.0).color(theme::ERR));
                } else if ed.modified() {
                    ui.label(
                        RichText::new("● 有未保存的修改").size(11.0).color(theme::WARN),
                    );
                } else if !ed.loading && ed.error.is_none() {
                    ui.label(
                        RichText::new("✓ 已与服务器同步").size(11.0).color(theme::OK),
                    );
                }

                if ed.ask_discard {
                    ui.separator();
                    ui.label(
                        RichText::new("还有未保存的修改，确定要丢弃吗？").color(theme::ERR),
                    );
                    ui.horizontal(|ui| {
                        if ui.button("丢弃并关闭").clicked() {
                            discard = true;
                        }
                        if ui.button("继续编辑").clicked() {
                            cancel_discard = true;
                        }
                    });
                }
            });

        if cancel_discard {
            if let Some(e) = &mut self.editor {
                e.ask_discard = false;
            }
        }
        if discard {
            self.editor = None;
            return;
        }
        if !show || close {
            if self.editor.as_ref().is_some_and(|e| e.modified()) {
                if let Some(e) = &mut self.editor {
                    e.ask_discard = true;
                }
            } else {
                self.editor = None;
            }
            return;
        }
        if save {
            let Some(e) = &mut self.editor else { return };
            if e.loading || e.error.is_some() || e.saving {
                return;
            }
            if !online {
                e.save_error = Some("未连接服务器，无法保存；请重新连接后再按 Ctrl+S".into());
                return;
            }
            e.saving = true;
            e.save_error = None;
            cmds.push(Cmd::WriteFile {
                remote: e.remote.clone(),
                bytes: e.text.as_bytes().to_vec(),
            });
        }
    }

    /// 「关于」窗口：版本、作者、主页，以及官网三个页面的入口
    fn about_ui(&mut self, ctx: &egui::Context) {
        if !self.about_open {
            return;
        }
        let mut show = true;
        let mut close = false;
        egui::Window::new("关于 Termix")
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .open(&mut show)
            .show(ctx, |ui| {
                ui.set_min_width(372.0);

                ui.horizontal(|ui| {
                    // 品牌方块，和顶栏保持同一套视觉
                    let (logo, _) = ui.allocate_exact_size(Vec2::new(46.0, 46.0), Sense::hover());
                    ui.painter().rect_filled(logo, 12.0, theme::ACCENT);
                    ui.painter().text(
                        logo.center(),
                        Align2::CENTER_CENTER,
                        "_",
                        FontId::monospace(24.0),
                        Color32::WHITE,
                    );
                    ui.add_space(8.0);
                    ui.vertical(|ui| {
                        ui.label(RichText::new("Termix").strong().size(20.0));
                        ui.label(
                            RichText::new("SSH / SFTP / FTP 工作台")
                                .size(11.0)
                                .color(theme::FAINT),
                        );
                    });
                });

                ui.add_space(12.0);
                egui::Grid::new("about_meta")
                    .num_columns(2)
                    .spacing([14.0, 7.0])
                    .show(ui, |ui| {
                        ui.label(RichText::new("版本").size(12.0).color(theme::MUTED));
                        ui.label(
                            RichText::new(format!("v{APP_VERSION}"))
                                .monospace()
                                .size(12.0),
                        );
                        ui.end_row();

                        ui.label(RichText::new("作者").size(12.0).color(theme::MUTED));
                        ui.label(RichText::new(AUTHOR).size(12.0));
                        ui.end_row();

                        ui.label(RichText::new("主页").size(12.0).color(theme::MUTED));
                        ui.horizontal(|ui| {
                            if ui
                                .link(
                                    RichText::new(HOMEPAGE)
                                        .size(12.0)
                                        .color(theme::ACCENT),
                                )
                                .on_hover_text("用默认浏览器打开官网")
                                .clicked()
                            {
                                open_url(HOMEPAGE);
                            }
                            if ui
                                .small_button("复制")
                                .on_hover_text("复制链接")
                                .clicked()
                            {
                                ui.ctx().copy_text(HOMEPAGE.to_string());
                            }
                        });
                        ui.end_row();

                        // 反馈入口放在「关于」里：遇到问题的人第一反应就是点这里
                        ui.label(RichText::new("反馈").size(12.0).color(theme::MUTED));
                        ui.horizontal(|ui| {
                            if ui
                                .link(
                                    RichText::new(BUGS_URL)
                                        .size(12.0)
                                        .color(theme::ACCENT),
                                )
                                .on_hover_text("提交 bug 与建议（lecent.wang 反馈板）")
                                .clicked()
                            {
                                open_url(BUGS_URL);
                            }
                            if ui.small_button("复制").on_hover_text("复制链接").clicked() {
                                ui.ctx().copy_text(BUGS_URL.to_string());
                            }
                        });
                        ui.end_row();
                    });

                ui.add_space(10.0);
                ui.label(
                    RichText::new(
                        "文件拖拽依赖 termix_shellext.dll；登录密码用 AES-256-GCM 加密后保存在本地配置目录。",
                    )
                    .size(10.5)
                    .color(theme::FAINT),
                );

                ui.add_space(12.0);
                ui.separator();
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    // 商店版：直接跳商店页面；便携版：仍指向官网 zip
                    let (dl_label, dl_url, dl_hint) = if STORE_PRODUCT_ID.is_empty() {
                        (
                            "下载最新版",
                            DOWNLOAD_URL.to_string(),
                            DOWNLOAD_URL.to_string(),
                        )
                    } else {
                        (
                            "在 Microsoft Store 查看",
                            format!("ms-windows-store://pdp/?ProductId={STORE_PRODUCT_ID}"),
                            format!("Microsoft Store · {STORE_PRODUCT_ID}"),
                        )
                    };
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(dl_label).size(12.0).color(Color32::WHITE),
                            )
                            .fill(theme::ACCENT),
                        )
                        .on_hover_text(dl_hint.as_str())
                        .clicked()
                    {
                        open_url(&dl_url);
                    }
                    if ui.button(RichText::new("帮助文档").size(12.0)).clicked() {
                        open_url(HELP_URL);
                    }
                    if ui.button(RichText::new("更新日志").size(12.0)).clicked() {
                        open_url(UPDATES_URL);
                    }
                    ui.with_layout(
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            if ui.button(RichText::new("关闭").size(12.0)).clicked() {
                                close = true;
                            }
                        },
                    );
                });
            });
        if !show || close {
            self.about_open = false;
        }
    }

    fn top_bar(&mut self, ctx: &egui::Context) {
        let frame = egui::Frame::new()
            .fill(theme::PANEL)
            .inner_margin(egui::Margin::symmetric(12, 8))
            .stroke(Stroke::new(1.0_f32, theme::LINE));

        egui::TopBottomPanel::top("top")
            .frame(frame)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    // 品牌区
                    let (logo_rect, _) =
                        ui.allocate_exact_size(Vec2::new(26.0, 26.0), Sense::hover());
                    ui.painter().rect_filled(logo_rect, 7.0, theme::ACCENT);
                    ui.painter().text(
                        logo_rect.center(),
                        Align2::CENTER_CENTER,
                        "_",
                        FontId::monospace(14.0),
                        Color32::WHITE,
                    );
                    ui.add_space(2.0);
                    ui.vertical(|ui| {
                        ui.label(RichText::new("Termix").strong().size(14.0));
                        ui.label(
                            RichText::new("SSH / SFTP / FTP 工作台")
                                .size(10.0)
                                .color(theme::FAINT),
                        );
                    });

                    ui.add_space(18.0);

                    let label = |ui: &mut egui::Ui, text: &str| {
                        ui.label(RichText::new(text).size(11.5).color(theme::MUTED));
                    };

                    label(ui, "协议");
                    let mut switched = false;
                    let mut combo = egui::ComboBox::from_id_salt("proto_pick")
                        .selected_text(self.proto.label())
                        .width(96.0);
                    if self.client.is_some() {
                        combo = combo.selected_text(self.proto.label());
                    }
                    ui.add_enabled_ui(self.client.is_none(), |ui| {
                        combo.show_ui(ui, |ui| {
                            for p in [Proto::Ssh, Proto::Ftp] {
                                if ui.selectable_label(self.proto == p, p.label()).clicked()
                                    && self.proto != p
                                {
                                    self.proto = p;
                                    switched = true;
                                }
                            }
                        });
                    });
                    if switched {
                        // 端口只在还是默认值时才跟着切，手填的端口不动
                        let cur = self.port.trim().parse::<u16>().unwrap_or(0);
                        if cur == 0 || cur == 21 || cur == 22 {
                            self.port = self.proto.default_port().to_string();
                        }
                        self.fs.follow_avail = self.proto == Proto::Ssh;
                    }

                    label(ui, "服务器");
                    let list: Vec<servers::ServerRec> = self.srv.servers().to_vec();
                    let cur = list
                        .iter()
                        .position(|r| r.host == self.host.trim() && r.user == self.user.trim());
                    let mut chosen: Option<usize> = None;
                    egui::ComboBox::from_id_salt("srv_pick")
                        .selected_text(match cur {
                            Some(i) => list[i].label(),
                            None if list.is_empty() => "未保存".to_string(),
                            None => "选择…".to_string(),
                        })
                        .width(96.0)
                        .show_ui(ui, |ui| {
                            if list.is_empty() {
                                ui.label(
                                    RichText::new("还没有保存服务器").size(11.0).color(theme::FAINT),
                                );
                            }
                            for (i, r) in list.iter().enumerate() {
                                let text = format!("{}  ·  {}", r.label(), r.addr());
                                if ui.selectable_label(cur == Some(i), text).clicked() {
                                    chosen = Some(i);
                                }
                            }
                        });
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("管理").size(11.5).color(theme::MUTED),
                            )
                            .min_size(Vec2::new(42.0, 24.0)),
                        )
                        .on_hover_text("服务器管理器：新增 / 编辑 / 删除，双击即登录")
                        .clicked()
                    {
                        let proto = match self.proto {
                            Proto::Ssh => "ssh",
                            Proto::Ftp => "ftp",
                        };
                        self.srv
                            .open_with(&self.host, &self.port, &self.user, &self.pass, proto);
                    }
                    if let Some(i) = chosen {
                        let rec = list[i].clone();
                        self.connect_rec(&rec);
                    }

                    label(ui, "主机");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.host)
                            .desired_width(118.0)
                            .font(egui::FontId::proportional(12.5)),
                    );
                    label(ui, "端口");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.port)
                            .desired_width(46.0)
                            .font(egui::FontId::proportional(12.5)),
                    );
                    label(ui, "用户名");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.user)
                            .desired_width(112.0)
                            .font(egui::FontId::proportional(12.5)),
                    );
                    label(ui, "密码");
                    // 主界面一律密文显示：这里在窗口最上方，截图 / 录屏 / 旁人
                    // 一眼就能看到明文，风险远大于「核对粘贴」的便利。
                    // 需要看明文请到「管理」页面里改，那里是独立的编辑面板。
                    let pass = ui.add(
                        egui::TextEdit::singleline(&mut self.pass)
                            .password(true)
                            .desired_width(108.0)
                            .font(egui::FontId::proportional(12.5))
                            .hint_text("登录密码"),
                    );
                    let enter = pass.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));

                    ui.add_space(6.0);
                    if self.client.is_some() {
                        if ui
                            .add(
                                egui::Button::new(RichText::new("断开").size(12.5))
                                    .min_size(Vec2::new(64.0, 28.0)),
                            )
                            .clicked()
                        {
                            self.disconnect();
                        }
                    } else {
                        let btn =
                            egui::Button::new(RichText::new("连接").size(12.5).color(Color32::WHITE))
                                .fill(theme::ACCENT)
                                .min_size(Vec2::new(64.0, 28.0));
                        if ui.add(btn).clicked() || enter {
                            self.connect();
                        }
                    }
                });
            });
    }

    /// 终端最下方的一行服务器资源占用。
    /// FTP 没有远程命令通道，调用方不会画这一行（连「不支持」提示也不显示）。
    /// 返回 true = 用户点了行尾的「✕ 关闭」，调用方据此关掉监控。
    fn sys_bar(&mut self, ui: &mut egui::Ui) -> bool {
        fn size_text(b: u64) -> String {
            const M: f64 = 1024.0 * 1024.0;
            const G: f64 = M * 1024.0;
            if b as f64 >= G {
                let g = b as f64 / G;
                if g >= 100.0 {
                    format!("{g:.0} GB")
                } else if g >= 10.0 {
                    format!("{g:.1} GB")
                } else {
                    format!("{g:.2} GB")
                }
            } else {
                format!("{:.0} MB", b as f64 / M)
            }
        }
        fn load_color(pct: f32) -> Color32 {
            if pct >= 85.0 {
                Color32::from_rgb(0xff, 0x6b, 0x7a)
            } else if pct >= 60.0 {
                Color32::from_rgb(0xf0, 0xb4, 0x29)
            } else {
                Color32::from_rgb(0x3d, 0xd9, 0x8c)
            }
        }

        let h = 24.0;
        let (rect, resp) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), h), Sense::hover());
        let p = ui.painter_at(rect);
        p.rect_filled(rect, 0.0, theme::TERM_HEAD);
        p.line_segment(
            [
                egui::pos2(rect.min.x, rect.min.y + 0.5),
                egui::pos2(rect.max.x, rect.min.y + 0.5),
            ],
            Stroke::new(1.0_f32, Color32::from_rgb(0x2b, 0x32, 0x40)),
        );

        let label_c = Color32::from_rgb(0x8b, 0x96, 0xae);
        let value_c = Color32::from_rgb(0xe9, 0xee, 0xf9);
        let dim_c = Color32::from_rgb(0x6b, 0x74, 0x88);
        let label_font = FontId::proportional(11.0);
        let num_font = FontId::monospace(11.0);
        let y = rect.center().y;
        let mut x = rect.min.x + 12.0;

        // 行尾「✕ 关闭」：不用回头去工具栏找开关，点一下就停掉采样。
        // 后面的数值都按 right 排版，别压到这个按钮上。
        let close_w = 52.0;
        let close_rect = egui::Rect::from_min_size(
            egui::pos2(rect.max.x - close_w - 10.0, rect.min.y),
            egui::vec2(close_w, h),
        );
        let right = close_rect.min.x - 6.0;
        let close = ui.interact(
            close_rect,
            egui::Id::new("termix_sys_bar_close"),
            Sense::click(),
        );
        if close.hovered() {
            p.rect_filled(
                close_rect.shrink(2.0),
                4.0,
                Color32::from_rgb(0x3a, 0x43, 0x54),
            );
        }
        p.text(
            close_rect.center(),
            Align2::CENTER_CENTER,
            "✕ 关闭",
            label_font.clone(),
            if close.hovered() { value_c } else { dim_c },
        );

        let draw_bar = |x: f32, frac: f32, color: Color32| {
            let w = 56.0;
            let r = egui::Rect::from_min_size(egui::pos2(x, y - 3.0), egui::vec2(w, 6.0));
            p.rect_filled(r, 3.0, Color32::from_rgb(0x30, 0x37, 0x46));
            let fw = w * frac.clamp(0.0, 1.0);
            if fw > 0.5 {
                p.rect_filled(
                    egui::Rect::from_min_size(r.min, egui::vec2(fw, 6.0)),
                    3.0,
                    color,
                );
            }
            w
        };

        if self.sys_bad {
            p.text(
                egui::pos2(x, y),
                Align2::LEFT_CENTER,
                "无法读取服务器 CPU / 内存（需要 Linux 且允许 SSH 远程命令）",
                label_font.clone(),
                dim_c,
            );
        } else if let Some(s) = &self.sys {
            let mem_pct = if s.mem_total > 0 {
                (s.mem_used as f32 / s.mem_total as f32 * 100.0).clamp(0.0, 100.0)
            } else {
                0.0
            };
            p.text(
                egui::pos2(x, y),
                Align2::LEFT_CENTER,
                "CPU",
                label_font.clone(),
                label_c,
            );
            x += 32.0;
            x += draw_bar(x, s.cpu_pct.unwrap_or(0.0) / 100.0, load_color(s.cpu_pct.unwrap_or(0.0))) + 8.0;
            let cpu_txt = match s.cpu_pct {
                Some(v) => format!("{v:5.1}%"),
                None => " 采集中".to_string(),
            };
            p.text(
                egui::pos2(x, y),
                Align2::LEFT_CENTER,
                cpu_txt,
                num_font.clone(),
                value_c,
            );
            x += 58.0;

            p.text(
                egui::pos2(x, y),
                Align2::LEFT_CENTER,
                "内存",
                label_font.clone(),
                label_c,
            );
            x += 30.0;
            x += draw_bar(x, mem_pct / 100.0, load_color(mem_pct)) + 8.0;
            p.text(
                egui::pos2(x, y),
                Align2::LEFT_CENTER,
                format!("{mem_pct:5.1}%"),
                num_font.clone(),
                value_c,
            );
            x += 58.0;
            if x + 160.0 < right {
                p.text(
                    egui::pos2(x, y),
                    Align2::LEFT_CENTER,
                    format!("{} / {}", size_text(s.mem_used), size_text(s.mem_total)),
                    num_font.clone(),
                    dim_c,
                );
                if s.cgroup && x + 260.0 < right {
                    p.text(
                        egui::pos2(x + 115.0, y),
                        Align2::LEFT_CENTER,
                        "容器限额",
                        label_font.clone(),
                        dim_c,
                    );
                }
            }
            if self.sys_at.elapsed() > Duration::from_secs(15) && rect.width() > 620.0 {
                p.text(
                    egui::pos2(right, y),
                    Align2::RIGHT_CENTER,
                    "数据更新中…",
                    label_font.clone(),
                    dim_c,
                );
            }
        } else {
            p.text(
                egui::pos2(x, y),
                Align2::LEFT_CENTER,
                "正在采集服务器 CPU / 内存占用…",
                label_font.clone(),
                dim_c,
            );
        }
        let want_close = close.clicked();
        if !close.hovered() {
            resp.on_hover_text(
                "每 3 秒通过独立的 SSH 通道读取 /proc/stat 与 /proc/meminfo；\
                 容器优先采用 cgroup v2 限额。不会在终端里执行任何命令，也不写进终端日志。",
            );
        }
        close.on_hover_text("关闭 CPU / 内存监控：之后不再向服务器发采样命令");
        want_close
    }

    fn status_bar(&mut self, ctx: &egui::Context) {
        let frame = egui::Frame::new()
            .fill(theme::PANEL_2)
            .inner_margin(egui::Margin::symmetric(12, 4))
            .stroke(Stroke::new(1.0_f32, theme::LINE));

        egui::TopBottomPanel::bottom("status")
            .frame(frame)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let (dot, _) = ui.allocate_exact_size(Vec2::new(9.0, 9.0), Sense::hover());
                    let color = match self.state {
                        State::Connected { .. } => theme::OK,
                        State::Connecting => Color32::from_rgb(0xd9, 0x77, 0x06),
                        State::Closed { .. } => theme::FAINT,
                    };
                    ui.painter().circle_filled(dot.center(), 3.5, color);

                    let text = match &self.state {
                        State::Connected { .. } => {
                            format!(
                                "已连接  {} · {}@{}",
                                self.proto.short(),
                                self.user.trim(),
                                self.host.trim()
                            )
                        }
                        State::Connecting => "正在连接…".to_string(),
                        State::Closed { msg } => msg.clone(),
                    };
                    ui.label(RichText::new(text).size(11.5).color(theme::MUTED));

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // 关于：版本 / 作者 / 主页，以及官网「更新」「帮助」入口
                        let link = egui::Button::new(
                            RichText::new("关于").size(11.0).color(theme::MUTED),
                        )
                        .frame(false);
                        if ui
                            .add(link)
                            .on_hover_text(format!("关于 Termix · v{APP_VERSION} · 作者 {AUTHOR}"))
                            .clicked()
                        {
                            self.about_open = true;
                        }
                        ui.add_space(2.0);
                        ui.label(
                            RichText::new(&self.fs.path)
                                .monospace()
                                .size(11.0)
                                .color(theme::FAINT),
                        );
                    });
                });
            });
    }

    /// 传输进度条（上传 / 下载共用），带“中断”按钮
    fn transfer_panel(&mut self, ctx: &egui::Context) {
        // 结束 6 秒后自动收起；正在传输则常驻
        let hide = match &self.transfer {
            Some(t) if t.done => t
                .finished_at
                .map(|f| f.elapsed() > Duration::from_secs(6))
                .unwrap_or(false),
            Some(_) => false,
            None => return,
        };
        if hide {
            self.transfer = None;
            return;
        }

        // 上报约 80ms 一次，直接换数字会一格一格跳；这里缓动到目标值
        let dt = ctx.input(|i| i.stable_dt).clamp(0.0, 0.1);
        if let Some(t) = &mut self.transfer {
            if (t.shown - t.frac).abs() > 0.0005 {
                let k = 1.0 - (-dt * 16.0).exp();
                t.shown += (t.frac - t.shown) * k;
                if (t.frac - t.shown).abs() < 0.002 {
                    t.shown = t.frac;
                }
            }
        }

        let mut cancel_clicked = false;
        let frame = egui::Frame::new()
            .fill(theme::PANEL)
            .inner_margin(egui::Margin::symmetric(12, 6))
            .stroke(Stroke::new(1.0_f32, theme::LINE));

        egui::TopBottomPanel::bottom("transfer")
            .frame(frame)
            .show(ctx, |ui| {
                let Some(t) = &self.transfer else { return };

                ui.horizontal(|ui| {
                    // 方向徽标
                    let (dir_txt, dir_fg) = match t.kind {
                        ssh::TxKind::Upload => ("↑ 上传", Color32::from_rgb(0x0f, 0x7a, 0x8c)),
                        ssh::TxKind::Download => ("↓ 下载", Color32::from_rgb(0x2f, 0x6b, 0xff)),
                    };
                    let badge = egui::Frame::new()
                        .fill(theme::ACCENT_SOFT)
                        .corner_radius(4.0)
                        .inner_margin(egui::Margin::symmetric(6, 2));
                    badge.show(ui, |ui| {
                        ui.label(RichText::new(dir_txt).size(10.5).color(dir_fg));
                    });
                    ui.label(
                        RichText::new(&t.name)
                            .monospace()
                            .size(12.0)
                            .color(theme::TEXT),
                    );

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if t.done {
                            let used = fmt_elapsed(t.elapsed());
                            let (txt, color) = if t.cancelled {
                                (format!("已中断 · 用时 {used}"), theme::WARN)
                            } else if let Some(e) = &t.error {
                                (format!("失败：{e}"), theme::ERR)
                            } else {
                                (format!("已完成 · 用时 {used}"), theme::OK)
                            };
                            ui.label(RichText::new(txt).size(11.0).color(color));
                        } else if t.cancelling {
                            ui.label(RichText::new("正在中断…").size(11.0).color(theme::MUTED));
                        } else {
                            let btn = egui::Button::new(
                                RichText::new("✕ 中断传输").size(11.0).color(theme::ERR),
                            )
                            .fill(Color32::from_rgb(0xfd, 0xf0, 0xf1))
                            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0xf3, 0xc3, 0xc8)))
                            .min_size(Vec2::new(88.0, 22.0));
                            if ui.add(btn).on_hover_text("停止本次传输并删除未完成的文件").clicked() {
                                cancel_clicked = true;
                            }
                        }
                    });
                });

                ui.add_space(3.0);

                // 进度条：四种状态各有配色，文字统一带百分比
                let frac = t.shown;
                let pct = format!("{:.0}%", (t.frac * 100.0).clamp(0.0, 100.0));
                let done_s = util::fmt_size(t.bytes, false);
                let total_s = util::fmt_size(t.total, false);
                let (fill, track, text) = if t.done {
                    if t.cancelled {
                        let body = if t.total > 0 {
                            format!("{pct}   {done_s} / {total_s}")
                        } else {
                            format!("{pct}   已传输 {done_s}")
                        };
                        (theme::WARN, theme::TRACK_WARN, body)
                    } else if t.error.is_some() {
                        let body = if t.total > 0 {
                            format!("{pct}   {done_s} / {total_s}")
                        } else {
                            format!("{pct}   已传输 {done_s}")
                        };
                        (theme::ERR, theme::TRACK_ERR, body)
                    } else {
                        let avg = t.avg_speed();
                        let mut s = format!("100%   {total_s}");
                        if avg >= 1024.0 {
                            s.push_str(&format!(
                                "   平均 {}/s",
                                util::fmt_size(avg as u64, false)
                            ));
                        }
                        (theme::OK, theme::TRACK_OK, s)
                    }
                } else {
                    let mut s = if t.total > 0 {
                        format!("{:.0}%   {done_s} / {total_s}", frac * 100.0)
                    } else {
                        format!("已传输 {done_s}")
                    };
                    if t.speed >= 1024.0 {
                        s.push_str(&format!("   {}/s", util::fmt_size(t.speed as u64, false)));
                    }
                    if let Some(eta) = t.eta() {
                        // 差不到一秒时别显示“剩余 0s”
                        let left = if eta < 1.0 {
                            "<1s".to_string()
                        } else {
                            fmt_dur(eta)
                        };
                        s.push_str(&format!("   剩余 {left}"));
                    }
                    (theme::ACCENT, theme::TRACK, s)
                };
                progress_bar(ui, frac, fill, track, &text);
            });

        if cancel_clicked {
            self.cancel_transfer();
        }
    }

    /// 把整次 FTP 会话的日志导出为纯文本（剥掉终端颜色转义）
    fn export_ftp_log(&mut self) {
        let Some(path) = rfd::FileDialog::new()
            .set_file_name(format!(
                "termix-ftp-{}.log",
                chrono::Local::now().format("%Y%m%d-%H%M%S")
            ))
            .add_filter("日志", &["log", "txt"])
            .save_file()
        else {
            return;
        };
        let head = format!(
            "Termix FTP 操作日志\n服务器：{}@{}:{}\n导出时间：{}\n{}\n\n",
            self.user.trim(),
            self.host.trim(),
            self.port.trim(),
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            "=".repeat(60)
        );
        let body = strip_ansi(&self.ftp_log);
        match std::fs::write(&path, format!("{head}{body}")) {
            Ok(()) => self.toast(format!("日志已导出：{}", path.display()), false),
            Err(e) => self.toast(format!("导出日志失败：{e}"), true),
        }
    }

    fn term_toolbar(&mut self, ui: &mut egui::Ui) -> Option<bool> {
        let mut toggle = None;
        egui::Frame::new()
            .fill(theme::TERM_HEAD)
            .inner_margin(egui::Margin::symmetric(10, 5))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("终端")
                            .size(11.5)
                            .color(Color32::from_rgb(0xcf, 0xd6, 0xe6)),
                    );
                    if self.connected() {
                        let (dot, _) = ui.allocate_exact_size(Vec2::new(8.0, 8.0), Sense::hover());
                        ui.painter().circle_filled(dot.center(), 3.0, theme::OK);
                        ui.label(
                            RichText::new(format!("{}@{}", self.user.trim(), self.host.trim()))
                                .size(10.5)
                                .color(Color32::from_rgb(0x7d, 0x87, 0x9d)),
                        );
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let dark_btn = |text: &str| {
                            egui::Button::new(
                                RichText::new(text)
                                    .size(11.0)
                                    .color(Color32::from_rgb(0xb8, 0xc2, 0xd8)),
                            )
                            .fill(Color32::from_rgb(0x24, 0x2b, 0x38))
                        };
                        if ui.add(dark_btn("清屏")).clicked() {
                            self.term.clear();
                        }
                        if ui.add(dark_btn("复制")).clicked() {
                            self.term.copy_selection(ui.ctx());
                        }
                        if ui
                            .add(dark_btn("粘贴"))
                            .on_hover_text("把剪贴板内容贴进终端（终端里直接点右键也一样）")
                            .clicked()
                        {
                            // 和终端里右键走同一条路：下一帧由终端收 Event::Paste
                            ui.ctx()
                                .send_viewport_cmd(egui::ViewportCommand::RequestPaste);
                            ui.ctx().request_repaint();
                            self.focus_term = true;
                        }
                        if ui.add(dark_btn("A+")).clicked() {
                            self.font_size = (self.font_size + 1.0).min(22.0);
                            self.term.font_size = self.font_size;
                        }
                        if ui.add(dark_btn("A-")).clicked() {
                            self.font_size = (self.font_size - 1.0).max(9.0);
                            self.term.font_size = self.font_size;
                        }
                        if self.proto == Proto::Ssh {
                            // CPU / 内存监控：默认关，连着会话也能随时开、随时关
                            let (fill, fg) = if self.sys_monitor {
                                (
                                    Color32::from_rgb(0x2f, 0x4a, 0x6d),
                                    Color32::from_rgb(0xe8, 0xee, 0xff),
                                )
                            } else {
                                (
                                    Color32::from_rgb(0x24, 0x2b, 0x38),
                                    Color32::from_rgb(0xb8, 0xc2, 0xd8),
                                )
                            };
                            let label = if self.sys_monitor {
                                "资源：开"
                            } else {
                                "资源：关"
                            };
                            let btn = egui::Button::new(
                                RichText::new(label).size(11.0).color(fg),
                            )
                            .fill(fill);
                            if ui
                                .add(btn)
                                .on_hover_text(
                                    "开：每 3 秒通过独立 SSH 通道读取 /proc/stat、/proc/meminfo，\n\
                                     显示服务器 CPU / 内存占用\n\
                                     关：完全不采样，也不显示这一行，终端占满高度\n\
                                     默认关闭，开关状态会被记住",
                                )
                                .clicked()
                            {
                                let next = !self.sys_monitor;
                                self.set_sys_monitor(next);
                            }
                            let label = if self.term.syntax { "语法：开" } else { "语法：关" };
                            if ui
                                .add(dark_btn(label))
                                .on_hover_text(
                                    "只给没有自带颜色的文字补色：命令、选项、字符串、路径、\n\
                                     数字、日志级别、时间、IP/URL、注释；\n\
                                     vim / htop / ls --color 等程序自己的配色原样保留",
                                )
                                .clicked()
                            {
                                self.term.syntax = !self.term.syntax;
                                self.toast(
                                    if self.term.syntax {
                                        "已开启终端语法高亮"
                                    } else {
                                        "已关闭终端语法高亮"
                                    },
                                    false,
                                );
                            }
                        }
                        if self.proto == Proto::Ftp {
                            let label = if self.ftp_verbose {
                                "详细：开"
                            } else {
                                "详细：关"
                            };
                            if ui
                                .add(dark_btn(label))
                                .on_hover_text(
                                    "详细：记录每条 FTP 命令、服务器响应、被动数据连接；\n简要：只保留状态、传输和错误",
                                )
                                .clicked()
                            {
                                self.ftp_verbose = !self.ftp_verbose;
                                if let Some(c) = &self.client {
                                    c.set_ftp_verbose(self.ftp_verbose);
                                }
                                self.toast(
                                    if self.ftp_verbose {
                                        "已开启详细日志"
                                    } else {
                                        "已切换为简要日志"
                                    },
                                    false,
                                );
                            }
                            if ui
                                .add(dark_btn("导出日志"))
                                .on_hover_text("把本次 FTP 会话的完整操作日志存成 .log 文件")
                                .clicked()
                            {
                                self.export_ftp_log();
                            }
                            ui.label(
                                RichText::new("FTP · 操作日志")
                                    .size(10.5)
                                    .color(Color32::from_rgb(0x7d, 0x87, 0x9d)),
                            );
                            return;
                        }
                        // Tab 是原地循环候选还是 bash 默认（列候选 + 重绘提示行）
                        let (fill, fg) = if self.quiet_tab {
                            (
                                Color32::from_rgb(0x2f, 0x4a, 0x6d),
                                Color32::from_rgb(0xe8, 0xee, 0xff),
                            )
                        } else {
                            (
                                Color32::from_rgb(0x24, 0x2b, 0x38),
                                Color32::from_rgb(0xb8, 0xc2, 0xd8),
                            )
                        };
                        let btn = egui::Button::new(
                            RichText::new("Tab循环").size(11.0).color(fg),
                        )
                        .fill(fill);
                        if ui
                            .add(btn)
                            .on_hover_text(
                                "开：Tab 原地循环候选（不刷屏）\n关：bash 默认，每次 Tab 列出候选并重绘提示行",
                            )
                            .clicked()
                        {
                            self.quiet_tab = !self.quiet_tab;
                            toggle = Some(self.quiet_tab);
                        }
                    });
                });
            });
        toggle
    }

    fn toasts_ui(&mut self, ctx: &egui::Context) {
        // 错误提示要留够时间读；普通提示 4 秒
        self.toasts.retain(|t| {
            t.at.elapsed() < Duration::from_secs(if t.error { 9 } else { 4 })
        });
        if self.toasts.is_empty() {
            return;
        }
        egui::Area::new(egui::Id::new("toasts"))
            // 有传输面板时往上抬，别盖住进度和中断按钮
            .anchor(
                Align2::RIGHT_BOTTOM,
                Vec2::new(-18.0, if self.transfer.is_some() { -104.0 } else { -46.0 }),
            )
            .interactable(false)
            .show(ctx, |ui| {
                ui.set_max_width(430.0);
                for t in self.toasts.iter().rev() {
                    let color = if t.error { theme::ERR } else { theme::OK };
                    egui::Frame::new()
                        .fill(Color32::WHITE)
                        .stroke(Stroke::new(1.0_f32, theme::LINE))
                        .corner_radius(8.0)
                        .inner_margin(egui::Margin::symmetric(10, 7))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let (r, _) =
                                    ui.allocate_exact_size(Vec2::new(3.0, 16.0), Sense::hover());
                                ui.painter().rect_filled(r, 1.0, color);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&t.msg).size(12.0).color(theme::TEXT),
                                    )
                                    .wrap(),
                                );
                            });
                        });
                    ui.add_space(4.0);
                }
            });
    }
}

impl App {
    /// 自检用：把按键事件塞进本帧输入，走与真实按键相同的处理链路
    fn pump_probe_keys(&mut self, ctx: &egui::Context) {
        let Some(_start) = self.tab_probe else { return };
        if !self.connected() {
            return;
        }
        self.probe_frames += 1;
        let stage = (self.probe_frames / 45) as u8;
        if stage <= self.tab_stage || stage == 0 {
            return;
        }
        self.tab_stage = stage;
        let tabs = self.probe_tabs.max(1) as u8;
        let ev = if stage == 1 {
            egui::Event::Text(self.probe_text.clone())
        } else if stage <= 1 + tabs {
            egui::Event::Key {
                key: egui::Key::Tab,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::default(),
            }
        } else if stage == 2 + tabs {
            egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::default(),
            }
        } else {
            return;
        };
        ctx.input_mut(|i| i.events.push(ev));
        ctx.request_repaint();
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_events();
        // 离线自检：前几帧终端网格会随窗口尺寸 resize，等稳定后再灌演示文本，
        // 免得写到旧尺寸里被重排截断
        if self.syntax_demo_frames > 0 {
            self.syntax_demo_frames -= 1;
            if self.syntax_demo_frames == 0 {
                let demo = if self.motd_demo { MOTD_DEMO } else { SYNTAX_DEMO };
                self.term.write(demo.as_bytes());
                self.term.syntax = true;
            }
        }
        // 离线截图自检：每帧注入一组固定数值，保证截图里状态行稳定
        if self.sys_demo && self.sys_monitor {
            self.sys = Some(SysStats {
                cpu_pct: Some(37.4),
                mem_used: 8 * 1024 * 1024 * 1024,
                mem_total: 32 * 1024 * 1024 * 1024,
                cgroup: false,
            });
            self.sys_bad = false;
            self.sys_at = Instant::now();
        }
        if let Some(spec) = self.select_test.clone() {
            if !self.fs.entries.is_empty() {
                // 截图期间每帧都摆一次，避免被「跟随终端」切目录清掉
                if self.shot_path.is_none() {
                    self.select_test = None;
                }
                self.fs.selected = spec
                    .split(',')
                    .filter_map(|x| x.trim().parse::<usize>().ok())
                    .filter(|&i| i < self.fs.entries.len())
                    .collect();
                self.fs.selected.sort_unstable();
            }
        }
        if self.demo_conflict && self.frames > 3 {
            self.demo_conflict = false;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let item = |name: &str, a: u64, b: u64, ta: i64, tb: i64| ConflictItem {
                name: name.into(),
                existing: FileMeta { size: Some(a), mtime: Some(ta), is_dir: false },
                incoming: FileMeta { size: Some(b), mtime: Some(tb), is_dir: false },
            };
            self.conflicts.push_back(ConflictUi {
                ctx: AskCtx {
                    upload: true,
                    paths: Vec::new(),
                    remote: None,
                    local: None,
                    tag: None,
                },
                kind: ssh::TxKind::Upload,
                items: vec![
                    item("data/report_2026.xlsx", 1_250_000, 2_480_000, now - 86400 * 5, now - 3600),
                    item("data/raw.csv", 98_304, 98_304, now - 3600, now - 86400 * 2),
                    item("notes.txt", 0, 512, now, now),
                ],
                total: 5,
            });
        }
        if !self.drag_test.is_empty() {
            if self.connected() {
                let remotes = std::mem::take(&mut self.drag_test);
                let ole = self.drag_ole;
                self.drag_out_files(remotes, ole);
            }
        }
        if let Some(path) = self.cd_test.clone() {
            if self.connected() {
                self.cd_test = None;
                if let Some(c) = &self.client {
                    c.send(Cmd::List(path));
                }
            }
        }
        // 自检：直接触发下载 / 上传，用来验证进度条与中断
        if let Some(remote) = self.get_test.clone() {
            if self.connected() {
                self.get_test = None;
                let dir = staging_dir();
                let _ = std::fs::create_dir_all(&dir);
                let local = dir.join(util::basename(&remote));
                if let Some(c) = &self.client {
                    c.send(Cmd::Download {
                        remote,
                        local,
                        tag: None,
                        mode: ConflictMode::Overwrite,
                        ask_id: 0,
                    });
                }
            }
        }
        if !self.put_test.is_empty() && self.connected() {
            let files = std::mem::take(&mut self.put_test);
            if let Some(c) = &self.client {
                c.send(Cmd::Upload {
                    paths: files,
                    mode: ConflictMode::Overwrite,
                    ask_id: 0,
                });
            }
        }
        if let (Some(ms), Some(t)) = (self.cancel_after, &self.transfer) {
            if !t.done && !t.cancelling && t.started.elapsed() >= Duration::from_millis(ms) {
                self.cancel_after = None;
                self.cancel_transfer();
            }
        }
        self.pump_probe_keys(ctx);
        let mut cmds: Vec<Cmd> = Vec::new();

        self.top_bar(ctx);
        self.status_bar(ctx);
        self.transfer_panel(ctx);
        self.conflict_modal(ctx, &mut cmds);

        egui::SidePanel::left("sftp")
            .resizable(true)
            .default_width(430.0)
            .width_range(280.0..=760.0)
            .frame(
                egui::Frame::new()
                    .fill(theme::PANEL)
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .stroke(Stroke::new(1.0_f32, theme::LINE)),
            )
            .show(ctx, |ui| {
                let out = self.fs.ui(ui);
                // 右键菜单的「复制文件名 / 复制路径」：写剪贴板并给个明确回执
                if let Some(text) = &out.copied_text {
                    ui.ctx().copy_text(text.clone());
                    self.toast("已复制到剪贴板", false);
                }
                // 点过文件之后焦点在文件列表上；这时直接敲字应该落到终端，
                // 不然会觉得"键盘失灵了，非要再点一下黑框"
                if self.fs.kb_focused
                    && ui
                        .ctx()
                        .input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Text(_))))
                {
                    self.focus_term = true;
                }
                cmds.extend(out.cmds);
                if let Some(text) = out.insert_text {
                    // 只输入不进回车，用户接着敲参数
                    cmds.push(Cmd::Input(text.into_bytes()));
                    self.focus_term = true;
                }
                if let Some(remotes) = out.drag_out {
                    self.drag_out_files(remotes, true);
                    // DoDragDrop 会启动嵌套消息循环并吞掉真正的 WM_LBUTTONUP。
                    // 不重置的话 egui 会一直以为左键还按着：之后移动鼠标变成
                    // 框选/拖拽，下一次点击也可能失灵。
                    ui.ctx().input_mut(|i| i.pointer = Default::default());
                }
                // 双击单个文件：SFTP 直接在线打开编辑，FTP / 未连接仍按老规矩另存为
                if let Some(remote) = out.open_file {
                    if self.proto == Proto::Ssh && self.connected() {
                        if self.editor.as_ref().is_some_and(|e| e.modified()) {
                            self.toast("请先保存或关闭正在编辑的文件", true);
                        } else {
                            self.editor = Some(EditorWin::new(remote.clone()));
                            cmds.push(Cmd::ReadFile(remote));
                        }
                    } else {
                        let name = util::basename(&remote);
                        if let Some(local) = rfd::FileDialog::new().set_file_name(&name).save_file()
                        {
                            cmds.push(self.download_cmd(remote, local, None, false));
                        }
                    }
                }
                // 多选下载时在进度条上标出序号，和上传保持一致
                let n = out.downloads.len();
                for (i, remote) in out.downloads.into_iter().enumerate() {
                    let name = util::basename(&remote);
                    if let Some(local) = rfd::FileDialog::new().set_file_name(&name).save_file() {
                        let tag = if n > 1 {
                            Some(format!("({}/{}) {}", i + 1, n, name))
                        } else {
                            None
                        };
                        // 目录下载要检查目录内同名；单文件目标由系统保存对话框
                        // 指定，Windows 已经问过覆盖，避免再弹一次
                        let is_dir = self.fs.entries.iter().any(|e| e.name.eq(&name) && e.is_dir);
                        let cmd = self.download_cmd(remote, local, tag, is_dir);
                        cmds.push(cmd);
                    }
                }
                if out.wants_upload {
                    if let Some(files) = rfd::FileDialog::new().pick_files() {
                        if !files.is_empty() {
                            let cmd = self.upload_cmd(files);
                            cmds.push(cmd);
                        }
                    }
                }
                if out.wants_upload_dir {
                    if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                        let cmd = self.upload_cmd(vec![dir]);
                        cmds.push(cmd);
                    }
                }
            });

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::TERM_BG))
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                if let Some(on) = self.term_toolbar(ui) {
                    cmds.push(Cmd::BindTab(on));
                }
                let want_focus = self.focus_term;
                self.focus_term = false;
                // FTP 没有远程命令通道，这一行完全不显示；SSH 断开后或监控关掉后
                // 也收起，让终端占满可用高度。bottom_up 先给底部状态行留位置。
                let show_sys = self.proto == Proto::Ssh
                    && self.sys_monitor
                    && (self.connected() || self.sys_demo);
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                    if show_sys && self.sys_bar(ui) {
                        self.set_sys_monitor(false);
                    }
                    let out = self.term.ui(ui, ctx, want_focus);
                    if let Some((cols, rows)) = out.resized {
                        cmds.push(Cmd::Resize { cols, rows });
                    }
                    if !out.input.is_empty() && self.proto == Proto::Ssh {
                        cmds.push(Cmd::Input(out.input));
                    }
                });
            });

        if self.auto_connect {
            self.auto_connect = false;
            self.connect();
        }

        // 拖入提示：文件/文件夹悬在窗口上时给一层高亮，明确"松开就上传"
        let hovering = ctx.input(|i| i.raw.hovered_files.len());
        if hovering > 0 {
            let screen = ctx.screen_rect();
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Tooltip,
                egui::Id::new("drop_hint"),
            ));
            painter.rect_filled(
                screen,
                0.0,
                Color32::from_rgba_unmultiplied(0x2f, 0x6f, 0xe8, 22),
            );
            let inner = screen.shrink(6.0);
            painter.rect_stroke(
                inner,
                10.0,
                Stroke::new(2.0_f32, theme::ACCENT),
                StrokeKind::Inside,
            );
            painter.text(
                screen.center(),
                Align2::CENTER_CENTER,
                format!("松开即可上传（{hovering} 项，支持文件夹）"),
                FontId::proportional(17.0),
                theme::ACCENT,
            );
        }

        // 拖拽本地文件到窗口 → 上传
        // winit 在 Windows 上用 IDropTarget 接 CF_HDROP，只有真实本机文件才有 path；
        // 从邮件/压缩包里拖出来的「虚拟文件」只有字节流，本地没有路径，传不了。
        let (dropped, virtual_count) = ctx.input(|i| {
            let mut paths = Vec::new();
            let mut virtuals = 0usize;
            for f in &i.raw.dropped_files {
                match &f.path {
                    Some(p) => paths.push(p.clone()),
                    None => virtuals += 1,
                }
            }
            (paths, virtuals)
        });
        // 拖出去时建的占位目录不是真文件（里面永远是空的，几秒后就被清掉）。
        // 把它拖回窗口会被当成上传源，最后只报「读取本地文件失败：找不到路径」，
        // 而且失败任务里显示的还是远端临时名 —— 不如在这里直接挡掉。
        let (dropped, placeholders): (Vec<PathBuf>, Vec<PathBuf>) = dropped
            .into_iter()
            .partition(|p| !shelldrag::is_placeholder(p));

        if !dropped.is_empty() {
            if self.connected() {
                let cmd = self.upload_cmd(dropped);
                cmds.push(cmd);
            } else {
                // 以前这里直接静默丢掉，用户会以为「拖进来没反应」
                self.toast("请先连接服务器，再把文件拖进窗口上传", true);
            }
        } else if !placeholders.is_empty() {
            self.toast(
                "这是 Termix 拖拽用的空白占位目录，不是真实文件；要从服务器取文件请拖到资源管理器",
                true,
            );
        } else if virtual_count > 0 {
            self.toast("这类拖入项没有本地路径（虚拟文件），暂时无法上传", true);
        }

        // 编辑器窗口（Ctrl+S 的写回命令也在这帧一起发出去）
        self.editor_ui(ctx, &mut cmds);

        if let Some(client) = &self.client {
            for cmd in cmds {
                if let (Some(p), Cmd::Input(bytes)) = (&self.dump_raw, &cmd) {
                    dump_append(p, b">> ", bytes);
                }
                client.send(cmd);
            }
            ctx.request_repaint_after(Duration::from_millis(16));
        }

        self.toasts_ui(ctx);

        // 服务器管理器窗口
        if let Some(rec) = self.srv.ui(ctx) {
            self.connect_rec(&rec);
        }

        // 关于窗口
        self.about_ui(ctx);

        // 自检截图：--shot <path.bmp>
        if let Some(path) = self.shot_path.clone() {
            self.frames += 1;
            let img = ctx.input(|i| {
                i.events.iter().find_map(|e| match e {
                    egui::Event::Screenshot { image, .. } => Some(image.clone()),
                    _ => None,
                })
            });
            if let Some(img) = img {
                let dump = path.with_extension("txt");
                let _ = std::fs::write(&dump, self.term.contents());
                let _ = if path.extension().and_then(|e| e.to_str()) == Some("png") {
                    save_png(&img, &path)
                } else {
                    save_bmp(&img, &path)
                };
                self.shot_path = None;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }
            if self.frames > self.shot_frames && !self.shot_sent {
                self.shot_sent = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(
                    egui::UserData::default(),
                ));
            }
            ctx.request_repaint();
        }
    }
}

/// 自检：把原始字节按可读转义追加到文件（<< 下行 / >> 上行）
/// 导出日志用：去掉 SGR 颜色序列和 CR，保留可读文本
fn strip_ansi(bytes: &[u8]) -> String {
    let s = String::from_utf8_lossy(bytes);
    let mut out = String::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\x1b' => {
                if it.peek() == Some(&'[') {
                    it.next();
                    for x in it.by_ref() {
                        if ('@'..='~').contains(&x) {
                            break;
                        }
                    }
                }
            }
            '\r' => {}
            _ => out.push(c),
        }
    }
    out
}

fn dump_append(path: &std::path::Path, prefix: &[u8], data: &[u8]) {
    use std::io::Write;
    let mut s = String::with_capacity(data.len() + 8);
    s.push_str(std::str::from_utf8(prefix).unwrap_or(""));
    for &b in data {
        match b {
            b'\x1b' => s.push_str("\\e"),
            b'\r' => s.push_str("\\r"),
            b'\n' => s.push_str("\\n"),
            b'\t' => s.push_str("\\t"),
            b'\x07' => s.push_str("\\a"),
            0x20..=0x7e => s.push(b as char),
            _ => s.push_str(&format!("\\x{b:02x}")),
        }
    }
    s.push('\n');
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = f.write_all(s.as_bytes());
    }
}

fn crc32(data: &[u8]) -> u32 {    let mut table = [0u32; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        let mut c = i as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
        }
        *slot = c;
    }
    let mut crc = 0xffff_ffffu32;
    for b in data {
        crc = table[((crc ^ *b as u32) & 0xff) as usize] ^ (crc >> 8);
    }
    crc ^ 0xffff_ffff
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for byte in data {
        a = (a + *byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

fn write_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut buf = Vec::with_capacity(4 + data.len());
    buf.extend_from_slice(kind);
    buf.extend_from_slice(data);
    out.extend_from_slice(&crc32(&buf).to_be_bytes());
}

/// 无依赖 PNG 编码（zlib stored 块）
fn save_png(img: &egui::ColorImage, path: &std::path::Path) -> std::io::Result<()> {
    std::fs::write(path, encode_png(img))
}

/// 无依赖 PNG 编码（zlib stored 块），返回字节
fn encode_png(img: &egui::ColorImage) -> Vec<u8> {
    let (w, h) = (img.size[0], img.size[1]);
    let mut raw = Vec::with_capacity((w * 4 + 1) * h);
    for y in 0..h {
        raw.push(0u8);
        for x in 0..w {
            let c = img.pixels[y * w + x];
            raw.extend_from_slice(&[c.r(), c.g(), c.b(), c.a()]);
        }
    }

    let mut z: Vec<u8> = vec![0x78, 0x01];
    let mut pos = 0;
    while pos < raw.len() {
        let len = (raw.len() - pos).min(65535);
        let last = pos + len == raw.len();
        z.push(if last { 1 } else { 0 });
        z.extend_from_slice(&(len as u16).to_le_bytes());
        z.extend_from_slice(&(!(len as u16)).to_le_bytes());
        z.extend_from_slice(&raw[pos..pos + len]);
        pos += len;
    }
    z.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut out: Vec<u8> = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&(w as u32).to_be_bytes());
    ihdr.extend_from_slice(&(h as u32).to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    write_chunk(&mut out, b"IHDR", &ihdr);
    write_chunk(&mut out, b"IDAT", &z);
    write_chunk(&mut out, b"IEND", &[]);
    out
}

/// 拖拽时跟随鼠标的小图标（蓝底 + 白色文件行）
fn drag_icon_png() -> Vec<u8> {
    const S: usize = 44;
    let mut img = egui::ColorImage::new([S, S], Color32::TRANSPARENT);
    let r = 9.0f32;
    for y in 0..S {
        for x in 0..S {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            let cx = fx.clamp(r, S as f32 - r);
            let cy = fy.clamp(r, S as f32 - r);
            if ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt() > r {
                continue;
            }
            let line = (11..=33).contains(&x) && (y == 14 || y == 21 || y == 28 || y == 29);
            img.pixels[y * S + x] = if line { Color32::WHITE } else { theme::ACCENT };
        }
    }
    encode_png(&img)
}

fn save_bmp(img: &egui::ColorImage, path: &std::path::Path) -> std::io::Result<()> {
    let (w, h) = (img.size[0], img.size[1]);
    let row_size = (w * 3 + 3) & !3;
    let data_size = row_size * h;
    let file_size = 54 + data_size;
    let mut out: Vec<u8> = Vec::with_capacity(file_size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(data_size as u32).to_le_bytes());
    for _ in 0..4 {
        out.extend_from_slice(&0u32.to_le_bytes());
    }
    for y in (0..h).rev() {
        let mut row: Vec<u8> = Vec::with_capacity(row_size);
        for x in 0..w {
            let c = img.pixels[y * w + x];
            row.push(c.b());
            row.push(c.g());
            row.push(c.r());
        }
        row.resize(row_size, 0);
        out.extend_from_slice(&row);
    }
    std::fs::write(path, out)
}

/// 拖拽暂存目录：下载好的文件先放这里，再交给资源管理器
/// 清掉这次拖出临时拉下来的本地副本
///
/// 拖出没成功（没下全 / 有失败）时用：既然不留缓存，就别在暂存目录里堆半成品。
fn cleanup_targets(targets: &[(String, PathBuf)]) {
    for (_, local) in targets {
        if local.is_dir() {
            let _ = std::fs::remove_dir_all(local);
        } else if local.exists() {
            let _ = std::fs::remove_file(local);
        }
    }
}

/// 启动时清一遍拖出暂存目录
///
/// 既然不留缓存，上次拖出去的那些副本就没用了；只删 1 小时前的，
/// 避免误伤"资源管理器还在复制"或刚拖出还没用上的文件。
fn purge_staging_old() {
    let dir = staging_dir();
    let Ok(rd) = std::fs::read_dir(&dir) else { return };
    let now = std::time::SystemTime::now();
    for e in rd.flatten() {
        let p = e.path();
        // 旧版本留下的批次日志（现在不做缓存了），直接删
        if p.file_name().map(|n| n == ".termix-staged.txt").unwrap_or(false) {
            let _ = std::fs::remove_file(&p);
            continue;
        }
        let stale = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .map(|d| d.as_secs() > 3600)
            .unwrap_or(false);
        if !stale {
            continue;
        }
        if p.is_dir() {
            let _ = std::fs::remove_dir_all(&p);
        } else {
            let _ = std::fs::remove_file(&p);
        }
    }
}

fn staging_dir() -> PathBuf {
    for key in ["USERPROFILE", "HOME"] {
        if let Ok(home) = std::env::var(key) {
            if !home.is_empty() {
                return PathBuf::from(home).join("Downloads").join("Termix");
            }
        }
    }
    std::env::temp_dir().join("Termix")
}

/// `--syntax-demo` 的离线演示文本：中英混排，覆盖命令、选项、路径、数字、
/// 日志级别、时间、IP、字符串、注释，以及「程序自带 ANSI 颜色不被覆盖」。
const SYNTAX_DEMO: &str = concat!(
    "user@lab:~/project$ ls -la /data\r\n",
    "total 24\r\n",
    "drwxr-xr-x 2 root root 4096 Nov 26 14:30 数据集\r\n",
    "-rw-r--r-- 1 root root 2048 Nov 26 14:31 config.yaml\r\n",
    "user@lab:~/project$ python train.py --epochs 50 --lr 0.001 > run.log 2>&1 &\r\n",
    "2026-11-26 14:32:10 INFO  10.0.1.23 epoch 12 loss=0.4231\r\n",
    "2026-11-26 14:32:11 WARN  retry 3/5 batch_size=32\r\n",
    "2026-11-26 14:32:12 ERROR CUDA out of memory at /usr/local/cuda/lib64\r\n",
    "2026-11-26 14:32:13 OK    saved to \"/data/ckpt/epoch12.pt\"\r\n",
    "# 注释：export PATH=/opt/cuda/bin:$PATH\r\n",
    "中文显示测试：等宽网格里的汉字不会挤在一起，A+ / A- 同样适用\r\n",
    "\x1b[32m[OK]\x1b[0m 这行绿色是程序自带的 ANSI 颜色，语法高亮不会覆盖它\r\n",
);

/// `--motd-demo`：复现用户现场——服务器登录 banner 满屏 ANSI 彩色 +
/// 中文混排，下面接 bash 提示符和 Python REPL。用来核对两件事：
/// 彩色 MOTD 不再把后续命令行的高亮一起关掉；A+/A- 后中文不挤。
const MOTD_DEMO: &str = concat!(
    "\x1b[36mIP Address: 10.19.23.100\x1b[0m\r\n",
    "\x1b[33m软件下载与使用提示：\x1b[0m\r\n",
    "  \x1b[33m1.\x1b[0m 统一软件下载目录：\x1b[32m/home/new/software\x1b[0m\r\n",
    "  \x1b[33m2.\x1b[0m 统一参考序列存放目录：\x1b[32m/home/new/common_data\x1b[0m\r\n",
    "  \x1b[33m3.\x1b[0m 所有普通用户对以上目录仅有读取执行权限，请勿写入/删除。\r\n",
    "  \x1b[33m4.\x1b[0m 如需新增或升级软件/参考文件，请联系管理员操作。\r\n",
    "  \x1b[33m5.\x1b[0m \x1b[32mpython\x1b[0m脚本有\x1b[32mimport\x1b[0m调库需求时，请使用 python3\r\n",
    "\x1b[36m==============================================================\x1b[0m\r\n",
    "\x1b[32mRecent Server Updates:\x1b[0m\r\n",
    "2025-11-11 13:17  Toyo\x1b[32m增添了\x1b[0mroot的ssh服务 IP: 10.19.23.100\r\n",
    "2025-11-11 13:18  Toyo\x1b[32m配置了\x1b[0m命令日志 — cmd.log 并期望定期清理\r\n",
    "2026-06-09 14:02  Toyo在\x1b[32mcommon_data\x1b[0m中补全了一些物种的参考文件\r\n",
    "\x1b[36m==============================================================\x1b[0m\r\n",
    "*** 需要重启系统 ***\r\n",
    "Last login: Thu Nov 26 15:02:16 2026 from 10.19.24.5\r\n",
    "-bash-5.2$ python\r\n",
    "Python 3.12.3 (main, Aug 31 2026, 18:18:26) [GCC 13.3.0] on Linux\r\n",
    "Type \"help\", \"copyright\", \"credits\" or \"license\" for more information.\r\n",
    ">>> a = \"1\"\r\n",
    ">>> print(a)\r\n",
    "1\r\n",
    ">>> \r\n",
);

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();

    let add = |fonts: &mut egui::FontDefinitions, key: &str, path: &str, primary: bool| {
        let Ok(bytes) = std::fs::read(path) else {
            return;
        };
        fonts
            .font_data
            .insert(key.to_string(), Arc::new(egui::FontData::from_owned(bytes)));
        for family in [FontFamily::Monospace, FontFamily::Proportional] {
            if let Some(list) = fonts.families.get_mut(&family) {
                if primary {
                    list.insert(0, key.to_string());
                } else if !list.iter().any(|k| k == key) {
                    list.push(key.to_string());
                }
            }
        }
    };

    // Windows 系统字体：等宽用 Cascadia Mono，中文用黑体补齐
    add(&mut fonts, "mono", "C:/Windows/Fonts/CascadiaMono.ttf", true);
    add(&mut fonts, "cjk", "C:/Windows/Fonts/simhei.ttf", false);
    add(&mut fonts, "cjk2", "C:/Windows/Fonts/msyh.ttc", false);

    ctx.set_fonts(fonts);
}

/// 程序图标：深色终端窗口 + 青色 `>_`
///
/// 像素数据由 `assets/gen_icon.py` 生成（256x256 裸 RGBA），与 `assets/termix.ico`
/// 出自同一张母版，改图标只需重跑脚本，无需再改这里。
fn make_icon() -> egui::IconData {
    const SIZE: u32 = 256;
    let rgba = include_bytes!("../assets/icon-256.rgba").to_vec();
    debug_assert_eq!(rgba.len(), (SIZE * SIZE * 4) as usize);
    egui::IconData {
        rgba,
        width: SIZE,
        height: SIZE,
    }
}

/// 启动时把 Copy Hook 外壳扩展注册进 HKCU（可用 --unregister-shellext 移除）
///
/// 不看标记文件就跳过：标记可能被清理工具删掉、注册表也可能被安全软件回滚。
/// `ensure_registered` 会逐项比对真实注册表值，只有不一致时才写并通知 Explorer。
fn ensure_shellext() {
    if !shelldrag::available() {
        return;
    }
    if let Err(e) = shelldrag::ensure_registered() {
        shelldrag::log(&format!("注册外壳扩展失败：{e}"));
        eprintln!("{e}");
    }
}

/// 无界面的拖放扩展维护入口。
///
/// release 版是 GUI 子系统（`windows_subsystem = "windows"`），println! 用户看不到，
/// 所以结果同时写诊断日志并用系统弹窗显示。
fn shell_ext_cli(action: &str) -> eframe::Result {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MessageBoxW,
    };
    use windows::core::PCWSTR;

    let (title, msg, error) = match action {
        "--unregister-shellext" => {
            shelldrag::unregister();
            let _ = std::fs::remove_file(shelldrag::marker_path());
            (
                "Termix · 卸载拖放扩展",
                "已移除 Copy Hook 注册项。\n\n拖到资源管理器下载将不可用；重新运行 Termix.exe 或 TermixSetup.exe 即可恢复。".to_string(),
                false,
            )
        }
        "--register-shellext" => match shelldrag::ensure_registered() {
            Ok(()) => (
                "Termix · 注册拖放扩展",
                format!(
                    "已注册 Copy Hook 外壳扩展并通知资源管理器。\n\nDLL：{}\n\n若已打开的文件夹窗口没反应，关掉重开一次。",
                    shelldrag::dll_path().display()
                ),
                false,
            ),
            Err(e) => ("Termix · 注册失败", format!("注册失败：\n{e}"), true),
        },
        _ => {
            let (ok, detail) = shelldrag::check();
            (
                "Termix · 拖放扩展自检",
                format!(
                    "{}\n\n{}\n\n{}",
                    if ok { "状态正常，可以直接使用文件拖拽。" } else { "状态未就绪，需要重新注册。" },
                    detail,
                    "重新注册：运行同目录的 TermixSetup.exe，或 Termix.exe --register-shellext"
                ),
                !ok,
            )
        }
    };

    shelldrag::log(&format!("[cli {action}] {msg}"));
    let t: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let m: Vec<u16> = msg.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        MessageBoxW(
            HWND(std::ptr::null_mut()),
            PCWSTR(m.as_ptr()),
            PCWSTR(t.as_ptr()),
            MB_OK | if error { MB_ICONERROR } else { MB_ICONINFORMATION },
        );
    }
    Ok(())
}

/// 静默注册 / 注销：给 Microsoft Store 的静默安装器调用。
/// 安装时不允许弹安装 UI，所以这里绝不 MessageBox；结果写诊断日志，
/// 失败用退出码 1 告诉安装器（Inno Setup 可用 Flags: runhidden 检查）。
fn shell_ext_silent(action: &str) -> eframe::Result {
    let r: Result<(), String> = match action {
        "--register-shellext-silent" => shelldrag::ensure_registered(),
        "--unregister-shellext-silent" => {
            shelldrag::unregister();
            let _ = std::fs::remove_file(shelldrag::marker_path());
            Ok(())
        }
        _ => Err(format!("未知参数 {action}")),
    };
    match r {
        Ok(()) => {
            shelldrag::log(&format!("[silent {action}] ok"));
            Ok(())
        }
        Err(e) => {
            shelldrag::log(&format!("[silent {action}] failed: {e}"));
            std::process::exit(1);
        }
    }
}

fn main() -> eframe::Result {
    // 这几个参数只做维护动作、不开窗口，且必须抢在自动注册之前处理：
    // 否则 "--unregister-shellext" 会先被 ensure_shellext() 重新注册一遍。
    let early: Vec<String> = std::env::args().skip(1).collect();
    if let Some(action) = early.iter().find(|a| {
        matches!(
            a.as_str(),
            "--register-shellext"
                | "--check-shellext"
                | "--unregister-shellext"
                | "--register-shellext-silent"
                | "--unregister-shellext-silent"
        )
    }) {
        return if action.ends_with("-silent") {
            shell_ext_silent(action)
        } else {
            shell_ext_cli(action)
        };
    }
    purge_staging_old();
    ensure_shellext();
    let mut app = App::new();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        let next = |i: usize| args.get(i + 1).cloned().unwrap_or_default();
        match args[i].as_str() {
            "--host" => {
                app.host = next(i);
                i += 2;
            }
            "--port" => {
                app.port = next(i);
                i += 2;
            }
            "--user" => {
                app.user = next(i);
                i += 2;
            }
            "--pass" => {
                app.pass = next(i);
                i += 2;
            }
            "--connect" => {
                app.auto_connect = true;
                i += 1;
            }
            "--proto" => {
                app.proto = Proto::from_key(&next(i));
                if app.port == "22" || app.port == "21" {
                    app.port = app.proto.default_port().to_string();
                }
                app.fs.follow_avail = app.proto == Proto::Ssh;
                i += 2;
            }
            "--send" => {
                app.pending_exec = Some(next(i));
                i += 2;
            }
            "--shot-delay" => {
                let ms: u32 = next(i).parse().unwrap_or(1200);
                app.shot_frames = (ms / 16).max(10);
                i += 2;
            }
            "--no-follow" => {
                app.fs.follow = false;
                i += 1;
            }
            "--no-quiet-tab" => {
                app.quiet_tab = false;
                i += 1;
            }
            // 快捷方式直连：Termix.exe --server 名称
            "--server" => {
                app.boot_server = Some(next(i));
                i += 2;
            }
            // 拖放扩展的维护参数已在 main() 开头提前处理，这里不会再走到
            // termix.key 彻底丢失时的自救：清空已保存密码并重新生成密钥（不启动界面）
            "--reset-key" => match servers::reset_key() {
                Ok(msg) => {
                    println!("{msg}");
                    return Ok(());
                }
                Err(e) => {
                    eprintln!("重置密钥失败：{e}");
                    std::process::exit(1);
                }
            },
            "--manage" => {
                app.srv.show();
                i += 1;
            }
            // 无界面写入一条服务器记录（便于脚本/首次配置）
            "--seed-server" => {
                app.seed_name = Some(next(i));
                i += 2;
            }
            "--tab-test" => {
                app.tab_probe = Some(Instant::now());
                i += 1;
            }
            "--probe-text" => {
                app.probe_text = next(i);
                i += 2;
            }
            "--probe-tabs" => {
                app.probe_tabs = next(i).parse().unwrap_or(1);
                i += 2;
            }
            "--drag-test" => {
                app.drag_test.push(next(i));
                i += 2;
            }
            "--drag-ole" => {
                app.drag_ole = true;
                i += 1;
            }
            "--select-test" => {
                app.select_test = Some(next(i));
                // 自检时别让「跟随终端」把面板拉走
                app.fs.follow = false;
                i += 2;
            }
            "--cd" => {
                app.cd_test = Some(next(i));
                i += 2;
            }
            "--get-test" => {
                app.get_test = Some(next(i));
                i += 2;
            }
            "--put-test" => {
                app.put_test.push(PathBuf::from(next(i)));
                i += 2;
            }
            "--cancel-after" => {
                app.cancel_after = Some(next(i).parse().unwrap_or(1000));
                i += 2;
            }
            "--dump-raw" => {                let p = PathBuf::from(next(i));
                let _ = std::fs::write(&p, b"");
                app.dump_raw = Some(p);
                i += 2;
            }
            "--conflict-demo" => {
                app.demo_conflict = true;
                i += 1;
            }
            // 打开「关于」窗口（命令行也能直接看版本信息）
            "--about" => {
                app.about_open = true;
                i += 1;
            }
            // 自检：不连服务器直接弹出编辑器，方便截图核对版式
            "--edit-demo" => {
                let remote = "/home/MrZhang/R/analysis.R".to_string();
                let mut e = EditorWin::new(remote.clone());
                e.on_content(
                    &remote,
                    "# 读基因型矩阵并做质控\n\
                     library(data.table)\n\
                     \n\
                     geno <- fread(\"CUBIC_1439.hmp.txt\", header = TRUE)\n\
                     maf <- colMeans(geno[, -(1:11)]) / 2\n\
                     keep <- maf > 0.05   # 去掉低频标记\n\
                     if (sum(keep) < 100) stop(\"too few markers\")\n\
                     cat(\"kept:\", sum(keep), \"\\n\")\n"
                        .into(),
                    None,
                );
                app.editor = Some(e);
                i += 1;
            }
            // 自检：塞一份又长又宽的文本，核对窗口不会被内容撑出屏幕
            "--edit-demo-long" => {
                let remote = "/home/MrZhang/R/big_matrix.csv".to_string();
                let mut e = EditorWin::new(remote.clone());
                let mut s = String::from("sample,marker,geno,score,notes\n");
                for i in 0..3000 {
                    s.push_str(&format!(
                        "S{i:05},{},0.641744556,{},\"row with a very long note that keeps going and going and going and going and going\"\n",
                        "M".repeat(60 + i % 40),
                        i % 97
                    ));
                }
                e.on_content(&remote, s, None);
                app.editor = Some(e);
                i += 1;
            }
            "--stats-demo" => {
                // 自检要能离线看到状态行，直接把开关也一起打开（只是内存里的状态，不写偏好文件）
                app.sys_monitor = true;
                app.sys_demo = true;
                i += 1;
            }
            "--syntax-demo" => {
                app.syntax_demo_frames = 4;
                i += 1;
            }
            "--motd-demo" => {
                app.motd_demo = true;
                app.syntax_demo_frames = 4;
                i += 1;
            }
            // 自检：直接指定终端字号，用来核对 A+/A- 放大后中文不挤压
            "--font-size" => {
                let n: f32 = next(i).parse().unwrap_or(14.0);
                app.font_size = n.clamp(9.0, 22.0);
                app.term.font_size = app.font_size;
                i += 2;
            }
            "--shot" => {
                app.shot_path = Some(PathBuf::from(next(i)));
                i += 2;
            }
            _ => i += 1,
        }
    }

    // 写入服务器记录后直接退出（不开窗）
    if let Some(name) = app.seed_name.take() {
        let mut rec = servers::ServerRec {
            name,
            proto: match app.proto {
                Proto::Ssh => "ssh".into(),
                Proto::Ftp => "ftp".into(),
            },
            host: app.host.trim().to_string(),
            port: app.port.trim().parse().unwrap_or(22),
            user: app.user.trim().to_string(),
            save_pass: !app.pass.is_empty(),
            ..Default::default()
        };
        if !app.pass.is_empty() {
            match servers::protect(&app.pass) {
                Ok(v) => rec.pass = v,
                Err(e) => {
                    eprintln!("保存密码失败：{e}");
                    rec.save_pass = false;
                }
            }
        }
        match app.srv.seed(rec) {
            Ok(()) => println!("已写入 {}", app.srv.config_path().display()),
            Err(e) => eprintln!("{e}"),
        }
        return Ok(());
    }

    // 快捷方式直连：--server 名称
    if let Some(name) = app.boot_server.clone() {
        match app.srv.find(&name) {
            Some(rec) => {
                app.proto = Proto::from_key(&rec.proto);
                app.fs.follow_avail = app.proto == Proto::Ssh;
                app.host = rec.host.clone();
                app.port = rec.port.to_string();
                app.user = rec.user.clone();
                match rec.password_result() {
                    Ok(p) if !p.is_empty() => app.pass = p,
                    Err(e) => eprintln!("读取已保存的密码失败：{e}"),
                    _ => {}
                }
                app.auto_connect = true;
            }
            None => eprintln!("找不到服务器记录：{name}"),
        }
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Termix — SSH / SFTP 工作台")
            .with_inner_size([1440.0, 900.0])
            .with_min_inner_size([960.0, 600.0])
            .with_icon(make_icon()),
        ..Default::default()
    };

    eframe::run_native(
        "Termix",
        options,
        Box::new(|cc| {
            install_fonts(&cc.egui_ctx);
            let mut style = (*cc.egui_ctx.style()).clone();
            style.visuals = egui::Visuals::light();
            style.visuals.panel_fill = theme::BG;
            style.visuals.window_fill = theme::PANEL;
            style.visuals.extreme_bg_color = Color32::WHITE;
            style.visuals.selection.bg_fill = theme::ACCENT_SOFT;
            style.spacing.item_spacing = Vec2::new(8.0, 6.0);
            style.spacing.button_padding = Vec2::new(8.0, 4.0);
            cc.egui_ctx.set_style(style);
            Ok(Box::new(app))
        }),
    )
}

#[cfg(test)]
mod log_tests {
    use super::*;

    #[test]
    fn strip_ansi_keeps_timestamp_label_and_text() {
        let raw = "\x1b[38;5;244m09:22:20\x1b[0m  \x1b[38;5;111m命令\x1b[0m  USER alice\r\n";
        assert_eq!(strip_ansi(raw.as_bytes()), "09:22:20  命令  USER alice\n");
    }

    #[test]
    fn strip_ansi_keeps_chinese_and_newlines() {
        let s = "状态  列目录 /中文 完成\r\n下一行\r\n";
        assert_eq!(strip_ansi(s.as_bytes()), "状态  列目录 /中文 完成\n下一行\n");
        assert_eq!(strip_ansi(b"a\r\nb\r\n"), "a\nb\n");
    }
}

/// 内置 SFTP 文本编辑器的状态机（纯逻辑，不需要真的连服务器）
#[cfg(test)]
mod editor_tests {
    use super::*;

    #[test]
    fn editor_tracks_modified_and_saved_state() {
        let mut e = EditorWin::new("/home/u/readme.txt".into());
        assert!(e.loading, "刚打开应处于读取中");
        e.on_content("/home/u/readme.txt", "hello".into(), None);
        assert!(!e.loading);
        assert_eq!(e.name, "readme.txt");
        assert!(!e.modified(), "刚读回来的内容算已同步");

        e.text = "hello world".into();
        assert!(e.modified());
        e.on_saved("/home/u/readme.txt", None);
        assert!(!e.modified(), "保存成功后修改标记要清掉");
        assert!(e.save_error.is_none());

        // 上一个文件的迟到回包不能覆盖当前正在编辑的内容
        e.on_content("/home/u/old.txt", "stale".into(), None);
        assert_eq!(e.text, "hello world");
    }

    #[test]
    fn save_failure_keeps_the_text_editable() {
        let mut e = EditorWin::new("/home/u/readme.txt".into());
        e.on_content("/home/u/readme.txt", "x".into(), None);
        e.text = "y".into();
        e.on_saved("/home/u/readme.txt", Some("permission denied".into()));
        assert_eq!(e.text, "y", "保存失败不能把正文弄丢");
        assert!(e.modified(), "没存成，就仍然算未保存");
        assert!(e.save_error.is_some());
        assert!(e.error.is_none(), "读取错误和保存错误分开：正文不能被错误页顶掉");
    }

    #[test]
    fn read_error_disables_editing() {
        let mut e = EditorWin::new("/home/u/big.bin".into());
        e.on_content("/home/u/big.bin", String::new(), Some("二进制文件".into()));
        assert!(!e.loading);
        assert_eq!(e.error.as_deref(), Some("二进制文件"));
        assert!(!e.modified());
    }
}
