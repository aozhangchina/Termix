//! 会话层公共类型：SSH(SFTP) 与 FTP 共用同一套命令 / 事件 / 进度上报
//!
//! 这一层不关心底层协议，只描述「界面想要什么」和「后端回来了什么」，
//! ssh.rs 与 ftp.rs 各自实现一个 worker，把同一套 Cmd 翻成自己的协议。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    /// 秒级 Unix 时间戳，0 表示未知
    pub mtime: i64,
    pub perm: String,
}

#[derive(Clone, Debug)]
pub enum State {
    Connecting,
    Connected {
        #[allow(dead_code)]
        home: String,
    },
    Closed { msg: String },
}

/// 部分变体（Stream*）是给"虚拟文件拖拽"预留的，当前拖出改走占位文件方案，先允许未使用
#[allow(dead_code)]
pub enum Cmd {
    /// 终端输入（FTP 模式忽略）
    Input(Vec<u8>),
    /// 终端尺寸变化（FTP 模式忽略）
    Resize { cols: u16, rows: u16 },
    List(String),
    /// 按 worker 当前 cwd 重新列目录（后台传输结束后用它刷新文件面板，
    /// 传输线程不知道界面此刻切到了哪个目录，所以要交给交互线程处理）
    Refresh,
    Mkdir(String),
    Rename { from: String, to: String },
    Delete(Vec<String>),
    /// 内置编辑器：把远端文本文件整份读进内存（仅 SFTP，大小有上限）
    ReadFile(String),
    /// 内置编辑器：把编辑后的文本写回**同一个远端路径**（仅 SFTP）
    /// 带绝对路径，界面此时切到别的目录也不会写错地方
    WriteFile { remote: String, bytes: Vec<u8> },
    Download {
        remote: String,
        local: PathBuf,
        /// 进度条上的显示名（多文件时带 (i/N) 序号）
        tag: Option<String>,
        /// 同名文件的处理方式
        mode: ConflictMode,
        /// 需要回调确认时用（0 = 无需确认）
        ask_id: u64,
    },
    Upload {
        paths: Vec<PathBuf>,
        mode: ConflictMode,
        ask_id: u64,
    },
    /// 切换 Tab 补全方式（仅 SSH）
    BindTab(bool),
    /// 服务器 CPU / 内存采样开关（仅 SSH）：会话中随时可开 / 可关，
    /// 关闭后交互线程不再向服务器发任何采样命令。
    SysMonitor(bool),
    /// 中断整批传输的「屏障」：由 Client::cancel_transfer 追加到命令队列末尾。
    /// worker 按 FIFO 处理，屏障之前排队、还没开始传的文件全部丢弃；
    /// 屏障之后再发起的新任务不受影响（见 CancelGate）。
    CancelTransfer,
    /// 虚拟拖拽：打开远端文件，随后按顺序读
    ///
    /// 拖给资源管理器的是"虚拟文件"，Explorer 边复制边通过这些命令
    /// 现从服务器拉数据，所以本地不需要先有整份文件。
    StreamOpen {
        id: u64,
        remote: String,
        reply: Sender<StreamReply>,
    },
    StreamRead {
        id: u64,
        len: usize,
        reply: Sender<StreamReply>,
    },
    StreamSeek {
        id: u64,
        offset: u64,
        reply: Sender<StreamReply>,
    },
    StreamClose {
        id: u64,
    },
    Disconnect,
}

impl Cmd {
    /// 是否是「传文件」命令：批量取消时要连同队列里的这些一起丢掉
    pub fn is_transfer(&self) -> bool {
        matches!(self, Cmd::Download { .. } | Cmd::Upload { .. })
    }

    /// 这条命令代表多少个待传项目（用于「还有 N 个未传输」提示）
    pub fn transfer_count(&self) -> usize {
        match self {
            Cmd::Upload { paths, .. } => paths.len().max(1),
            Cmd::Download { .. } => 1,
            _ => 0,
        }
    }
}

/* -------------------- 命令分流：交互 / 后台传输 -------------------- */

/// 一条命令该投递到哪条通道。
///
/// 传输跑在独立线程 + 独立连接上，交互命令（终端输入、列目录、增删文件）
/// 走原来的连接，这样传大文件时界面和命令行都不会被卡住。
/// `fallback` 表示后台传输连接建不起来，此时退回单连接顺序传输。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CmdRoute {
    /// 只发给交互线程
    Interactive,
    /// 只发给后台传输线程
    Transfer,
    /// 断开连接要通知两个线程都退出
    Both,
}

pub fn route_cmd(cmd: &Cmd, fallback: bool) -> CmdRoute {
    if matches!(cmd, Cmd::Disconnect) {
        CmdRoute::Both
    } else if !fallback && (cmd.is_transfer() || matches!(cmd, Cmd::CancelTransfer)) {
        CmdRoute::Transfer
    } else {
        CmdRoute::Interactive
    }
}

/// 两个协议的 Client 共用这一份投递逻辑，避免 SSH / FTP 各写一遍而漂移。
pub fn dispatch_cmd(cmd: Cmd, fallback: bool, tx: &Sender<Cmd>, tx_tx: &Sender<Cmd>) {
    // 后台传输线程跑在独立连接上，有自己的 cwd，且只在 Cmd::List 由交互线程
    // 处理时才会更新。界面里双击进子目录只发 Cmd::List 给交互线程的话，传输
    // 线程的 cwd 会一直停在登录时的 home —— 之后拖进来的文件全传到 home，
    // 用户当前目录里的同名文件看起来「选了覆盖也没变」，再下载还是旧的。
    // 这里把每一次列目录同步一份给传输线程（它只更新 cwd，不重复列目录）。
    // fallback 时传输线程已退出，send 直接失败，忽略即可。
    if let Cmd::List(ref path) = cmd {
        let _ = tx_tx.send(Cmd::List(path.clone()));
    }
    match route_cmd(&cmd, fallback) {
        CmdRoute::Transfer => {
            let _ = tx_tx.send(cmd);
        }
        CmdRoute::Interactive => {
            let _ = tx.send(cmd);
        }
        // 断开要通知两个线程都退出并释放各自的连接
        CmdRoute::Both => {
            let _ = tx.send(cmd);
            let _ = tx_tx.send(Cmd::Disconnect);
        }
    }
}

/* ------------------------- 批量取消门闩 ------------------------- */

/// 一次「中断」应该作用于整批文件，而不只是当前正在传的那一个。
///
/// 界面点中断时：原子标志立刻置位（让 worker 在下一个数据块就停），
/// 同时往命令队列追加 `Cmd::CancelTransfer` 作为屏障。因为命令队列是 FIFO，
/// worker 按顺序处理时，屏障之前排队、还没开始传的传输命令一律丢弃；
/// 屏障本身把标志复位并上报丢弃数量；屏障之后的新任务照常执行。
///
/// 这样既不会漏掉「用户取消时已经排好队」的文件，也不会误伤
/// 「取消之后用户重新发起」的传输。
pub struct CancelGate {
    flag: Arc<AtomicBool>,
    dropped: usize,
}

/// `CancelGate` 对一条命令的判决
pub enum Gated {
    /// 正常交给 worker 处理
    Run(Cmd),
    /// 取消屏障之前排队的传输命令，已丢弃
    Dropped,
    /// 取消屏障：本次中断收尾，附带被丢弃的项目数
    Boundary(usize),
}

/// `CancelGate::poll` 的结果：队列空和通道已关闭要分开，否则 worker 不会退出
pub enum GatePoll {
    Item(Gated),
    Empty,
    Closed,
}

impl Default for CancelGate {
    fn default() -> Self {
        Self::new(Arc::new(AtomicBool::new(false)))
    }
}

impl CancelGate {
    pub fn new(flag: Arc<AtomicBool>) -> Self {
        Self { flag, dropped: 0 }
    }

    /// 请求中断：标志置位 + 追加屏障，两步必须一起做，少一步就会漏掉
    /// 队列里还没开始传的文件。Client 与 worker 共用同一个原子标志。
    pub fn cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    pub fn flag(&self) -> Arc<AtomicBool> {
        self.flag.clone()
    }

    /// 判决一条已取出的命令
    pub fn classify(&mut self, cmd: Cmd) -> Gated {
        if matches!(cmd, Cmd::CancelTransfer) {
            let n = std::mem::take(&mut self.dropped);
            self.flag.store(false, Ordering::SeqCst);
            return Gated::Boundary(n);
        }
        if self.cancelled() && cmd.is_transfer() {
            self.dropped += cmd.transfer_count();
            return Gated::Dropped;
        }
        Gated::Run(cmd)
    }

    /// 非阻塞取下一条命令
    pub fn poll(&mut self, rx: &Receiver<Cmd>) -> GatePoll {
        match rx.try_recv() {
            Ok(cmd) => GatePoll::Item(self.classify(cmd)),
            Err(TryRecvError::Empty) => GatePoll::Empty,
            Err(TryRecvError::Disconnected) => GatePoll::Closed,
        }
    }
}

/// 界面线程调用：置位中断标志，并把屏障追加到命令队列末尾。
/// 必须是这两步一起做：只置位会被下一个文件的旧逻辑清掉，只发屏障
/// 又无法让正在传的文件立刻停下。
pub fn request_cancel(flag: &AtomicBool, tx: &Sender<Cmd>) {
    flag.store(true, Ordering::SeqCst);
    let _ = tx.send(Cmd::CancelTransfer);
}

/// 流式读取的应答（一个请求配一个一次性通道）
#[allow(dead_code)]
pub enum StreamReply {
    /// StreamOpen 成功
    Opened,
    /// 读到的一段数据；空表示已到文件尾
    Data(Vec<u8>),
    /// StreamSeek 之后的新位置
    Pos(u64),
    Err(String),
}

pub enum Ev {
    State(State),
    Data(Vec<u8>),
    Dir {
        path: String,
        home: String,
        entries: Vec<Entry>,
    },
    /// 远端 shell 的当前目录变化（来自 OSC 7 上报，仅 SSH）
    Cwd(String),
    Toast {
        msg: String,
        error: bool,
    },
    Progress {
        kind: TxKind,
        name: String,
        frac: f32,
        done_bytes: u64,
        total: u64,
        /// 本次传输结束（成功 / 失败 / 中断）
        done: bool,
        /// 被用户中断
        cancelled: bool,
        error: Option<String>,
    },
    /// 内置编辑器的读取结果：error 为 None 时 text 是远端文件的全文
    FileContent {
        remote: String,
        text: String,
        error: Option<String>,
    },
    /// 内置编辑器的保存结果：error 为 None 表示已写回服务器
    FileSaved {
        remote: String,
        error: Option<String>,
    },
    /// 目标位置有同名文件，等界面决定覆盖还是跳过（本次不传输）
    Conflict {
        ask_id: u64,
        kind: TxKind,
        /// 冲突文件的双方元数据（最多展示十几条，够界面展示）
        items: Vec<ConflictItem>,
        /// 实际冲突总数（可能大于 items.len()）
        total: usize,
    },
    /// 整批传输已中断：屏障之前排队、还没开始传的项目数
    /// （界面用它把「正在取消…」的进度条收尾，并提示取消了多少项）
    BatchCancelled { remaining: usize },
    /// 远端 CPU / 内存占用周期采样（仅 SSH 上报）。
    /// None 表示这台服务器读不到（非 Linux、禁止 exec 等），界面收起数值。
    SysStats(Option<SysStats>),
}

/// 服务器资源占用快照。纯展示数据，不写进终端 scrollback。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SysStats {
    /// CPU 使用率 0..100；None = 还没攒够两次 /proc/stat 采样
    pub cpu_pct: Option<f32>,
    /// 已用内存（字节）
    pub mem_used: u64,
    /// 内存总量（字节）
    pub mem_total: u64,
    /// 内存数值取自 cgroup v2 限额（容器里比 /proc/meminfo 更贴近实际）
    pub cgroup: bool,
}

/// 一个文件的大小 / 修改时间；None 表示取不到（远端不支持或文件不存在）
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FileMeta {
    pub size: Option<u64>,
    /// 秒级 Unix 时间戳
    pub mtime: Option<i64>,
    pub is_dir: bool,
}

/// 一对同名文件的对比信息，用于覆盖确认框
#[derive(Clone, Debug)]
pub struct ConflictItem {
    /// 相对路径形式的文件名
    pub name: String,
    /// 目标位置已有的文件（下载=本机，上传=服务器）
    pub existing: FileMeta,
    /// 本次要写入的文件（下载=服务器，上传=本机）
    pub incoming: FileMeta,
}

impl FileMeta {
    /// 从本机路径读元数据；不存在或读失败返回 None
    pub fn local(p: &std::path::Path) -> Option<FileMeta> {
        let m = std::fs::metadata(p).ok()?;
        let mtime = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64);
        Some(FileMeta {
            size: (!m.is_dir()).then_some(m.len()),
            mtime,
            is_dir: m.is_dir(),
        })
    }

    pub fn size_text(self) -> String {
        match self.size {
            Some(n) => crate::util::fmt_size(n, self.is_dir),
            None if self.is_dir => "—".into(),
            None => "未知".into(),
        }
    }

    pub fn mtime_text(self) -> String {
        match self.mtime {
            Some(s) if s > 0 => {
                use chrono::TimeZone;
                match chrono::Local.timestamp_opt(s, 0).single() {
                    Some(dt) => dt.format("%Y-%m-%d %H:%M").to_string(),
                    None => "未知".into(),
                }
            }
            _ => "未知".into(),
        }
    }
}

impl ConflictItem {
    /// 谁更新（用于确认框里的一行提示）；None 表示信息不足
    /// 返回值：(描述, 是否"目标已有"更新)
    pub fn newer_side(&self) -> Option<(&'static str, bool)> {
        let (a, b) = (self.existing.mtime?, self.incoming.mtime?);
        if a <= 0 || b <= 0 {
            return None;
        }
        // 1 秒内的差异视为相同，避免不同文件系统时间精度造成误判
        if (a - b).abs() <= 1 {
            Some(("修改时间相同", false))
        } else if a > b {
            Some(("目标文件更新，覆盖会丢失较新版本", true))
        } else {
            Some(("本次文件更新", false))
        }
    }
}

/// 传输方向
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TxKind {
    Upload,
    Download,
}

/// 目标已存在同名文件时怎么办
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ConflictMode {
    /// 只检查不下手：发现同名就回 Ev::Conflict，由界面问用户
    Ask,
    /// 直接覆盖
    Overwrite,
    /// 跳过同名文件（其余照传）
    Skip,
}

/// 从一串待传文件名里挑出"目标已存在"的，并附上双方的元数据。
///
/// `probe(name)` 返回 `Some((目标已有, 本次文件))` 表示冲突，`None` 表示不冲突。
/// 只有判定为冲突时才会去取"本次文件"的元数据，因此冲突很少时不会在
/// FTP 控制通道上多刷一堆 SIZE/MDTM；最多保留前 12 条明细。
pub fn collect_conflicts<S>(
    names: impl Iterator<Item = S>,
    mut probe: impl FnMut(&str) -> Option<(FileMeta, FileMeta)>,
) -> (Vec<ConflictItem>, usize)
where
    S: AsRef<str>,
{
    const MAX_ITEMS: usize = 12;
    let mut items: Vec<ConflictItem> = Vec::new();
    let mut total = 0usize;
    for n in names {
        let n = n.as_ref();
        if let Some((existing, incoming)) = probe(n) {
            total += 1;
            if items.len() < MAX_ITEMS {
                items.push(ConflictItem {
                    name: n.to_string(),
                    existing,
                    incoming,
                });
            }
        }
    }
    (items, total)
}

impl TxKind {
    pub fn label(self) -> &'static str {
        match self {
            TxKind::Upload => "上传",
            TxKind::Download => "下载",
        }
    }
}

/// 进度上报器：按 ~80ms 或百分比变化限流，避免刷爆事件通道
pub struct Reporter<'a> {
    pub kind: TxKind,
    pub name: String,
    pub tx: &'a Sender<Ev>,
    pub total: u64,
    pub bytes: u64,
    last_pct: i32,
    last_at: Option<Instant>,
}

impl<'a> Reporter<'a> {
    pub fn new(kind: TxKind, name: String, tx: &'a Sender<Ev>) -> Self {
        Reporter {
            kind,
            name,
            tx,
            total: 0,
            bytes: 0,
            last_pct: -1,
            last_at: None,
        }
    }

    pub fn send(&self, frac: f32, done: bool, cancelled: bool, error: Option<String>) {
        let _ = self.tx.send(Ev::Progress {
            kind: self.kind,
            name: self.name.clone(),
            frac,
            done_bytes: self.bytes,
            total: self.total,
            done,
            cancelled,
            error,
        });
    }

    /// 传输中：更新总量并限流上报
    pub fn tick(&mut self, bytes: u64, total: u64) {
        self.bytes = bytes;
        self.total = total;
        let frac = if total > 0 {
            (bytes as f32 / total as f32).min(1.0)
        } else {
            0.0
        };
        let pct = (frac * 100.0) as i32;
        let due = match self.last_at {
            Some(t) => t.elapsed() >= Duration::from_millis(80),
            None => true,
        };
        if due || pct != self.last_pct {
            self.last_pct = pct;
            self.last_at = Some(Instant::now());
            self.send(frac, false, false, None);
        }
    }

    /// 失败/中断保留已传字节，让进度条停在实际位置
    pub fn finish(&self, bytes: u64, cancelled: bool, error: Option<String>) {
        let frac = if error.is_none() && !cancelled {
            1.0
        } else if self.total > 0 {
            (bytes as f32 / self.total as f32).min(1.0)
        } else {
            0.0
        };
        let _ = self.tx.send(Ev::Progress {
            kind: self.kind,
            name: self.name.clone(),
            frac,
            done_bytes: bytes,
            total: self.total,
            done: true,
            cancelled,
            error,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_meta_reads_size_and_time() {
        let p = std::env::temp_dir().join(format!("termix-meta-{}.bin", std::process::id()));
        let _ = std::fs::write(&p, b"1234567890");
        let m = FileMeta::local(&p).expect("读不到本地元数据");
        assert_eq!(m.size, Some(10));
        assert!(!m.is_dir);
        assert!(m.mtime.unwrap_or(0) > 0);
        assert_eq!(m.size_text(), "10 B");
        assert!(m.mtime_text().contains('-'));
        let _ = std::fs::remove_file(&p);
        assert!(FileMeta::local(&p).is_none());
    }

    #[test]
    fn unknown_meta_is_labeled() {
        let m = FileMeta::default();
        assert_eq!(m.size_text(), "未知");
        assert_eq!(m.mtime_text(), "未知");
        assert_eq!(FileMeta { is_dir: true, ..Default::default() }.size_text(), "—");
    }

    #[test]
    fn newer_side_detects_both_directions() {
        let mk = |mt| FileMeta { mtime: Some(mt), ..Default::default() };
        let item = |a, b| ConflictItem {
            name: "a.txt".into(),
            existing: mk(a),
            incoming: mk(b),
        };
        assert_eq!(item(200, 100).newer_side(), Some(("目标文件更新，覆盖会丢失较新版本", true)));
        assert_eq!(item(100, 200).newer_side(), Some(("本次文件更新", false)));
        assert_eq!(item(100, 100).newer_side(), Some(("修改时间相同", false)));
        assert_eq!(
            ConflictItem { existing: FileMeta::default(), ..item(1, 2) }.newer_side(),
            None
        );
    }

    /// 冲突很多时只保留 12 条明细，且不为不冲突的名字查询元数据
    #[test]
    fn collect_conflicts_caps_metadata_queries() {
        let names: Vec<String> = (0..20).map(|i| format!("f{i}.txt")).collect();
        let mut queried = 0usize;
        let (items, total) = collect_conflicts(names.iter().map(|s| s.as_str()), |n| {
            if n == "f0.txt" {
                return None; // 不冲突
            }
            queried += 1;
            Some((
                FileMeta { size: Some(1), mtime: Some(1), is_dir: false },
                FileMeta { size: Some(2), mtime: Some(2), is_dir: false },
            ))
        });
        assert_eq!(total, 19);
        assert_eq!(items.len(), 12);
        assert_eq!(queried, 19);
        assert_eq!(items[0].name, "f1.txt");
        assert_eq!(items[0].existing.size, Some(1));
        assert_eq!(items[0].incoming.size, Some(2));
    }

    fn dl(name: &str) -> Cmd {
        Cmd::Download {
            remote: name.into(),
            local: PathBuf::from(name),
            tag: None,
            mode: ConflictMode::Overwrite,
            ask_id: 0,
        }
    }

    /// 一次中断要覆盖整批：屏障之前排队、还没开始传的文件全部丢弃，
    /// 屏障复位标志；屏障之后用户重新发起的传输必须照常执行。
    #[test]
    fn cancel_gate_drops_queued_batch_but_keeps_new_transfers() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut gate = CancelGate::default();
        assert!(!gate.cancelled());

        // 模拟界面一次拖 3 个文件：3 条命令瞬间入队
        for n in ["a.txt", "b.txt", "c.txt"] {
            tx.send(dl(n)).unwrap();
        }
        assert!(
            matches!(gate.poll(&rx), GatePoll::Item(Gated::Run(_))),
            "第一个文件要正常开传"
        );

        // 用户点「中断」：标志置位 + 屏障追加在队尾
        request_cancel(&gate.flag, &tx);
        assert!(gate.cancelled());

        assert!(
            matches!(gate.poll(&rx), GatePoll::Item(Gated::Dropped)),
            "b.txt 不该再传"
        );
        assert!(
            matches!(gate.poll(&rx), GatePoll::Item(Gated::Dropped)),
            "c.txt 不该再传"
        );
        match gate.poll(&rx) {
            GatePoll::Item(Gated::Boundary(n)) => assert_eq!(n, 2, "应上报还有 2 个文件未传输"),
            _ => panic!("没读到取消屏障"),
        }
        assert!(!gate.cancelled(), "屏障之后标志必须复位");
        assert!(matches!(gate.poll(&rx), GatePoll::Empty), "队列应已排空");

        // 取消之后重新发起的传输不能被误伤
        tx.send(dl("new.txt")).unwrap();
        assert!(
            matches!(
                gate.poll(&rx),
                GatePoll::Item(Gated::Run(Cmd::Download { remote, .. })) if remote == "new.txt"
            ),
            "取消后新发起的传输被误丢了"
        );
    }

    /// 非传输命令（列目录、终端输入等）不受取消影响，仍按顺序处理
    #[test]
    fn cancel_gate_keeps_non_transfer_commands() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut gate = CancelGate::default();
        request_cancel(&gate.flag, &tx);
        tx.send(Cmd::List("/tmp".into())).unwrap();
        tx.send(Cmd::Upload {
            paths: vec![PathBuf::from("a"), PathBuf::from("b")],
            mode: ConflictMode::Overwrite,
            ask_id: 0,
        })
        .unwrap();
        // 屏障在最前面：本次没有丢弃任何文件
        assert!(matches!(
            gate.poll(&rx),
            GatePoll::Item(Gated::Boundary(0))
        ));
        assert!(matches!(
            gate.poll(&rx),
            GatePoll::Item(Gated::Run(Cmd::List(_)))
        ));
        assert!(matches!(
            gate.poll(&rx),
            GatePoll::Item(Gated::Run(Cmd::Upload { .. }))
        ));
    }

    /// 屏障之前排队的 Upload 按 paths 数量计数，而不是按命令条数
    #[test]
    fn cancel_gate_counts_upload_paths() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut gate = CancelGate::default();
        for i in 0..3 {
            tx.send(Cmd::Upload {
                paths: vec![PathBuf::from(format!("f{i}a")), PathBuf::from(format!("f{i}b"))],
                mode: ConflictMode::Overwrite,
                ask_id: 0,
            })
            .unwrap();
        }
        request_cancel(&gate.flag, &tx);
        let mut dropped = 0;
        while let GatePoll::Item(g) = gate.poll(&rx) {
            if let Gated::Boundary(n) = g {
                dropped = n;
                break;
            }
        }
        assert_eq!(dropped, 6);
    }

    /// 命令通道关闭时 worker 必须能识别，不能当成「队列空」一直空转
    #[test]
    fn cancel_gate_reports_closed_channel() {
        let (tx, rx) = std::sync::mpsc::channel::<Cmd>();
        drop(tx);
        let mut gate = CancelGate::default();
        assert!(matches!(gate.poll(&rx), GatePoll::Closed));
    }

    /// 传输命令必须走后台通道，交互命令必须留在主线程，
    /// 否则传大文件时列目录 / 命令行会被一起卡住。
    #[test]
    fn routes_split_transfer_from_interactive() {
        assert_eq!(route_cmd(&dl("a.txt"), false), CmdRoute::Transfer);
        assert_eq!(
            route_cmd(
                &Cmd::Upload {
                    paths: vec![PathBuf::from("x")],
                    mode: ConflictMode::Overwrite,
                    ask_id: 0
                },
                false
            ),
            CmdRoute::Transfer
        );
        assert_eq!(route_cmd(&Cmd::CancelTransfer, false), CmdRoute::Transfer);

        for c in [
            Cmd::Input(b"ls\r".to_vec()),
            Cmd::List("/tmp".into()),
            Cmd::Refresh,
            Cmd::Mkdir("d".into()),
            Cmd::Resize { cols: 80, rows: 24 },
            Cmd::BindTab(true),
            Cmd::Delete(vec!["x".into()]),
        ] {
            assert_eq!(route_cmd(&c, false), CmdRoute::Interactive);
        }

        assert_eq!(route_cmd(&Cmd::Disconnect, false), CmdRoute::Both);
        assert_eq!(route_cmd(&Cmd::Disconnect, true), CmdRoute::Both);
    }

    /// 后台连接建不起来时，传输退回单连接顺序执行，功能不能丢
    #[test]
    fn fallback_routes_everything_to_interactive() {
        assert_eq!(route_cmd(&dl("a.txt"), true), CmdRoute::Interactive);
        assert_eq!(
            route_cmd(&Cmd::CancelTransfer, true),
            CmdRoute::Interactive
        );
        assert_eq!(route_cmd(&Cmd::Refresh, true), CmdRoute::Interactive);
    }

    /// SSH / FTP 的 Client 共用 dispatch_cmd，验证命令真的落到对应通道
    #[test]
    fn dispatch_delivers_to_the_right_channel() {
        let (tx_i, rx_i) = std::sync::mpsc::channel::<Cmd>();
        let (tx_t, rx_t) = std::sync::mpsc::channel::<Cmd>();

        dispatch_cmd(dl("a.txt"), false, &tx_i, &tx_t);
        assert!(rx_i.try_recv().is_err(), "传输命令不该进交互通道");
        assert!(matches!(rx_t.try_recv(), Ok(Cmd::Download { .. })));

        dispatch_cmd(Cmd::List("/x".into()), false, &tx_i, &tx_t);
        assert!(matches!(rx_i.try_recv(), Ok(Cmd::List(_))));
        // 目录切换必须同步一份给传输线程（它只更新 cwd，不真的列目录）
        assert!(matches!(rx_t.try_recv(), Ok(Cmd::List(p)) if p == "/x"));

        dispatch_cmd(Cmd::Disconnect, false, &tx_i, &tx_t);
        assert!(matches!(rx_i.try_recv(), Ok(Cmd::Disconnect)));
        assert!(matches!(rx_t.try_recv(), Ok(Cmd::Disconnect)));

        // 回退模式：传输命令改走交互通道，不能凭空消失
        dispatch_cmd(dl("b.txt"), true, &tx_i, &tx_t);
        assert!(matches!(rx_i.try_recv(), Ok(Cmd::Download { .. })));
        assert!(rx_t.try_recv().is_err());
    }

    /// 回归：界面切目录后，后台传输线程的目标目录必须跟着变。
    /// 早先 Cmd::List 只发给交互线程，传输线程的 cwd 永远停在 home，
    /// 于是换目录后拖进来的文件全传到 home，当前目录的同名文件看起来
    /// 「选了覆盖也没变」，再下载回来还是旧文件。
    #[test]
    fn list_is_mirrored_to_transfer_channel() {
        let (tx_i, rx_i) = std::sync::mpsc::channel::<Cmd>();
        let (tx_t, rx_t) = std::sync::mpsc::channel::<Cmd>();
        dispatch_cmd(Cmd::List("/home/u/work".into()), false, &tx_i, &tx_t);
        assert!(matches!(rx_i.try_recv(), Ok(Cmd::List(p)) if p == "/home/u/work"));
        assert!(matches!(rx_t.try_recv(), Ok(Cmd::List(p)) if p == "/home/u/work"));

        // 其它交互命令不做镜像，避免把刷新/删除重复执行一遍
        dispatch_cmd(Cmd::Refresh, false, &tx_i, &tx_t);
        assert!(matches!(rx_i.try_recv(), Ok(Cmd::Refresh)));
        assert!(rx_t.try_recv().is_err());
    }
}
