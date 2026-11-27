//! SSH / SFTP 会话工作线程
//!
//! 设计：两条独立连接、两个线程。
//! - 交互线程：终端 shell + 列目录 / 增删文件 / 资源采样，40ms 超时轮询；
//! - 传输线程：独立的 Session + SFTP，专门跑下载 / 上传队列。
//! 这样传大文件时，命令行输入、切换目录、往队列里追加任务都不会排队等待。
//! 传输连接按需建立（第一次真正传文件时才登录），建不起来时自动回退到
//! 交互连接顺序传输，保证至少能传。

use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::time::{Duration, Instant};

use ssh2::{OpenFlags, OpenType, Session, Sftp};

use crate::util;

pub use crate::net::{
    CancelGate, Cmd, ConflictItem, ConflictMode, Entry, Ev, FileMeta, Gated, GatePoll, Reporter,
    State, StreamReply, SysStats, TxKind, dispatch_cmd, request_cancel,
};

const POLL_MS: u32 = 40;
const OP_TIMEOUT_MS: u32 = 20_000;
/// 内置文本编辑器的上限：再大就走「下载 → 编辑 → 上传」，别拖死交互线程
const MAX_EDIT_BYTES: u64 = 8 * 1024 * 1024;

/// 资源占用采样间隔
const SYS_EVERY: Duration = Duration::from_secs(3);
/// 采样通道的会话超时：比交互轮询长（exec 要等服务器应答），但设了上限，
/// 且只在终端本轮无输出时才采样，绝不拖住正在刷屏的 shell。
const SYS_TIMEOUT_MS: u32 = 600;
/// 一条命令把 CPU 累计计数、内存、容器限额全带回来。
/// 用 echo 作分节标记，避免 cat 多个文件时数值错位；解析按行首关键字取。
const SYS_CMD: &str = "cat /proc/stat /proc/meminfo 2>/dev/null; echo __TMX_CG__; cat /sys/fs/cgroup/memory.current /sys/fs/cgroup/memory.max 2>/dev/null";

/// /proc/stat 首行累计计数：idle 与 total 用来算两次采样之间的占用率
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct CpuTick {
    idle: u64,
    total: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct MemSnap {
    used: u64,
    total: u64,
    /// 数值来自 cgroup v2 限额（容器），不是 /proc/meminfo
    cgroup: bool,
}

/// 只在同一条 SSH 连接上另开一个 exec channel 取样：不新建连接、不用密码再认证，
/// 也不会往交互终端里灌任何命令或回显。
struct SysSampler {
    next: Instant,
    prev: Option<CpuTick>,
    fails: u32,
    unavailable: bool,
    /// 默认关闭：只有界面显式打开后才建 exec 通道采样。
    /// 关掉时 tick 直接返回，服务器那边不会有任何额外命令。
    enabled: bool,
}

impl Default for SysSampler {
    fn default() -> Self {
        Self {
            // 刚连上先让 shell 起来，别和启动脚本抢输出
            next: Instant::now() + Duration::from_millis(800),
            prev: None,
            fails: 0,
            unavailable: false,
            enabled: false,
        }
    }
}

impl SysSampler {
    /// 界面开关：关 → 完全不采样；开 → 重新攒两次 /proc/stat 计数。
    /// 必须丢掉旧的 CPU 计数，否则重新打开后第一个百分比会把停机
    /// 期间的空闲时间算进去，显示成一个假的低占用。
    fn set_enabled(&mut self, on: bool) {
        if self.enabled == on {
            return;
        }
        self.enabled = on;
        self.prev = None;
        self.fails = 0;
        self.unavailable = false;
        // 打开后稍等一下再采第一帧，避开 shell 启动脚本的输出；
        // 关闭时这个值用不上，但重置一下能让「再打开」的行为一致。
        self.next = Instant::now() + Duration::from_millis(300);
    }

    /// 只在终端本轮无输出时调用
    fn tick(&mut self, sess: &Session, tx: &Sender<Ev>) {
        if !self.enabled || Instant::now() < self.next {
            return;
        }
        self.next = Instant::now() + SYS_EVERY;

        // set_timeout 是会话级的：采样期间临时放宽，用完立刻还原成 40ms 轮询
        let old_timeout = sess.timeout();
        sess.set_timeout(SYS_TIMEOUT_MS);
        let text = exec_capture(sess, SYS_CMD);
        sess.set_timeout(old_timeout);

        let Some((cpu, mem)) = text.as_deref().and_then(parse_sys) else {
            self.fail(tx);
            return;
        };
        self.fails = 0;
        self.unavailable = false;
        let cpu_pct = self.prev.and_then(|p| delta_cpu_pct(p, cpu));
        self.prev = Some(cpu);
        let _ = tx.send(Ev::SysStats(Some(SysStats {
            cpu_pct,
            mem_used: mem.used,
            mem_total: mem.total,
            cgroup: mem.cgroup,
        })));
    }

    fn fail(&mut self, tx: &Sender<Ev>) {
        // 采样断了就丢掉上一次计数，否则恢复后第一个百分比会算进停机时间
        self.prev = None;
        self.fails += 1;
        if self.fails >= 3 {
            if !self.unavailable {
                self.unavailable = true;
                let _ = tx.send(Ev::SysStats(None));
            }
            // 明确告知一次即可，之后降频重试，别每 3 秒白建一条通道
            self.next = Instant::now() + Duration::from_secs(30);
        }
    }
}

/// 在一条临时 channel 上执行命令并读到 EOF；失败一律返回 None（绝不弹错打扰用户）
fn exec_capture(sess: &Session, cmd: &str) -> Option<String> {
    let mut ch = sess.channel_session().ok()?;
    ch.exec(cmd).ok()?;
    let mut out: Vec<u8> = Vec::new();
    let mut buf = [0u8; 8192];
    let deadline = Instant::now() + Duration::from_millis(1500);
    loop {
        match ch.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
                if out.len() > 64 * 1024 {
                    return None;
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if Instant::now() >= deadline {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

fn parse_sys(text: &str) -> Option<(CpuTick, MemSnap)> {
    Some((parse_cpu(text)?, parse_mem(text)?))
}

/// 只取 "cpu " 汇总行（忽略 cpu0/cpu1…），字段取前 8 个：
/// user nice system idle iowait irq softirq steal
fn parse_cpu(text: &str) -> Option<CpuTick> {
    let line = text.lines().find(|l| l.starts_with("cpu "))?;
    let nums: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .take(8)
        .map(|s| s.parse().unwrap_or(0))
        .collect();
    if nums.len() < 4 {
        return None;
    }
    let idle = nums[3] + nums.get(4).copied().unwrap_or(0); // idle + iowait
    let total = nums.iter().sum();
    (total > 0).then_some(CpuTick { idle, total })
}

fn delta_cpu_pct(prev: CpuTick, now: CpuTick) -> Option<f32> {
    let dt = now.total.checked_sub(prev.total)?;
    let di = now.idle.checked_sub(prev.idle)?;
    if dt == 0 {
        return None;
    }
    Some(((dt - di) as f32 / dt as f32 * 100.0).clamp(0.0, 100.0))
}

/// 内存优先用 cgroup v2 限额（容器里 /proc/meminfo 是宿主机的），
/// 否则 MemAvailable；老内核没有 MemAvailable 时退回 free+buffers+cached。
fn parse_mem(text: &str) -> Option<MemSnap> {
    let (mut total, mut buffers, mut cached) = (0u64, 0u64, 0u64);
    let (mut avail, mut free) = (None, None);
    let mut in_cg = false;
    let mut cg: Vec<u64> = Vec::new();

    for line in text.lines() {
        let l = line.trim();
        if l == "__TMX_CG__" {
            in_cg = true;
            continue;
        }
        if in_cg {
            if let Ok(v) = l.parse::<u64>() {
                cg.push(v);
            }
            continue;
        }
        let mut it = l.split_whitespace();
        let key = it.next().unwrap_or("");
        let bytes = it
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0)
            * 1024;
        match key {
            "MemTotal:" => total = bytes,
            "MemAvailable:" => avail = Some(bytes),
            "MemFree:" => free = Some(bytes),
            "Buffers:" => buffers = bytes,
            "Cached:" => cached = bytes,
            _ => {}
        }
    }

    if cg.len() >= 2 {
        let (cur, max) = (cg[0], cg[1]);
        // 极大的值代表没设限额，别拿它当总量；cur > max 说明数据错位
        if max > 0 && max < (1u64 << 60) && cur <= max {
            return Some(MemSnap {
                used: cur,
                total: max,
                cgroup: true,
            });
        }
    }
    if total == 0 {
        return None;
    }
    let used = match avail {
        Some(a) => total.saturating_sub(a),
        None => free
            .map(|f| total.saturating_sub(f + buffers + cached))
            .unwrap_or(total),
    };
    Some(MemSnap {
        used: used.min(total),
        total,
        cgroup: false,
    })
}

/// 改 Tab 补全行为的 bind 命令串（会话级，不写任何 dotfile）
///
/// readline 默认的 `complete`：没有唯一候选时先响铃，再按一次就把候选列表
/// 整段打印并把“提示符 + 当前命令行”重绘一遍——每次 Tab 都多一段，看着像复制行。
/// `menu-complete` 改成原地把当前词替换成下一个候选，反复 Tab 循环，不刷屏。
fn tab_bind_line(on: bool) -> String {
    if on {
        r#"bind '"\C-i":menu-complete'; bind '"\e[Z":menu-complete-backward'"#.to_string()
    } else {
        r#"bind '"\C-i":complete'; bind '"\e[Z":complete-backward'"#.to_string()
    }
}

/// 注入行末尾的自清片段：把本行从 bash 历史里删掉。
///
/// 只靠「前置空格」不够——服务器没设 `HISTCONTROL=ignorespace` 时，这串
/// shell 集成命令会被记进历史，用户按 ↑ 第一条就是一堆 PROMPT_COMMAND/bind。
/// 这里先确认最后一条历史确实是本行（带 OSC 7 特征串），再用 `$HISTCMD`
/// 删掉自己；若空格规则已生效、本行压根没进历史，就什么都不做，
/// 绝不误删用户自己的历史命令。
const HIST_CLEANUP: &str = r#"; case "$(history 1 2>/dev/null)" in *'033]7;file://'*) history -d "$HISTCMD" 2>/dev/null ;; esac"#;

/// 连接后注入的 bash 初始化命令，整行发一次（便于回显过滤整段吞掉）。
fn shell_init_script(quiet_tab: bool) -> String {
    let mut s = concat!(
        " PROMPT_COMMAND='printf \"\\033]7;file://%s%s\\a\" \"${HOSTNAME:-h}\" \"$PWD\";'",
        "\"$PROMPT_COMMAND\""
    )
    .to_string();
    if quiet_tab {
        s.push_str("; ");
        s.push_str(&tab_bind_line(true));
    }
    s.push_str(HIST_CLEANUP);
    s
}

#[derive(Clone)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub pass: String,
    pub cols: u16,
    pub rows: u16,
    /// 连接后把 Tab 绑成 menu-complete（原地循环候选，不刷屏）
    pub quiet_tab: bool,
}

pub struct Client {
    /// 交互命令（终端输入、列目录、增删文件 …）
    tx: Sender<Cmd>,
    /// 后台传输命令（独立线程 + 独立 SSH 连接）
    tx_tx: Sender<Cmd>,
    rx: Receiver<Ev>,
    /// 两个线程各用独立的中断标志：任何一方复位自己的屏障都不会
    /// 影响另一方丢弃排队任务（共享一个标志会互相「提前复位」）
    flag_main: Arc<AtomicBool>,
    flag_tx: Arc<AtomicBool>,
    /// 后台传输连接建不起来时置位：退回交互连接顺序传输，功能不丢
    fallback: Arc<AtomicBool>,
}

impl Client {
    pub fn spawn(cfg: Config) -> Client {
        let (tx_cmd, rx_cmd) = channel::<Cmd>();
        let (tx_txc, rx_txc) = channel::<Cmd>();
        let (tx_ev, rx_ev) = channel::<Ev>();

        let flag_main = Arc::new(AtomicBool::new(false));
        let flag_tx = Arc::new(AtomicBool::new(false));
        let fallback = Arc::new(AtomicBool::new(false));

        let cfg_main = cfg.clone();
        let ev_main = tx_ev.clone();
        let gate_main = CancelGate::new(flag_main.clone());
        std::thread::Builder::new()
            .name("termix-ssh".into())
            .spawn(move || worker(cfg_main, rx_cmd, ev_main, gate_main))
            .ok();

        let gate_tx = CancelGate::new(flag_tx.clone());
        let fb = fallback.clone();
        let main_sender = tx_cmd.clone();
        std::thread::Builder::new()
            .name("termix-ssh-transfer".into())
            .spawn(move || transfer_worker(cfg, rx_txc, tx_ev, gate_tx, main_sender, fb))
            .ok();

        Client {
            tx: tx_cmd,
            tx_tx: tx_txc,
            rx: rx_ev,
            flag_main,
            flag_tx,
            fallback,
        }
    }

    pub fn send(&self, cmd: Cmd) {
        dispatch_cmd(
            cmd,
            self.fallback.load(Ordering::SeqCst),
            &self.tx,
            &self.tx_tx,
        );
    }

    /// 克隆交互通道发送端：虚拟拖拽的 IStream 在自己的回调里要用它取数据
    /// （Stream* 命令必须走交互线程，不能进传输队列）
    pub fn cmd_sender(&self) -> Sender<Cmd> {
        self.tx.clone()
    }

    /// 中断正在进行的上传/下载。
    /// 两个标志都置位（当前文件在下一个数据块立刻停），并给两条队列各放
    /// 一道屏障：正常模式由传输线程丢弃排队任务，回退模式由交互线程兜底。
    pub fn cancel_transfer(&self) {
        request_cancel(&self.flag_main, &self.tx);
        request_cancel(&self.flag_tx, &self.tx_tx);
    }

    pub fn drain(&self) -> Vec<Ev> {
        let mut out = Vec::new();
        loop {
            match self.rx.try_recv() {
                Ok(ev) => out.push(ev),
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }
        out
    }
}

fn worker(cfg: Config, rx: Receiver<Cmd>, tx: Sender<Ev>, gate: CancelGate) {
    let mut w = match Worker::connect(&cfg, &tx, true) {
        Ok(w) => w,
        Err(msg) => {
            let _ = tx.send(Ev::State(State::Closed { msg }));
            return;
        }
    };
    w.gate = gate;
    w.run(&rx, &tx);
}

/// 后台传输线程：一条独立的 SSH 连接 + 独立的 SFTP 会话，按顺序消费传输队列。
///
/// 交互线程继续用原来的 shell 连接服务终端与文件面板，两者互不阻塞。
/// 连接按需建立：只有真正要传文件时才登录（避免每次连接都白白多开一条会话）。
/// 建连失败（服务器限制并发会话等）时整体回退到交互连接顺序传输。
fn transfer_worker(
    cfg: Config,
    rx: Receiver<Cmd>,
    tx: Sender<Ev>,
    mut gate: CancelGate,
    main: Sender<Cmd>,
    fallback: Arc<AtomicBool>,
) {
    let mut w: Option<Worker> = None;
    // 界面切换目录时由 dispatch_cmd 同步过来。传输连接是按需建立的，可能还没
    // 连上，先记着，等 Worker 建好再写进它的 cwd。
    let mut synced_cwd: Option<String> = None;
    loop {
        let cmd = match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(c) => c,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if matches!(cmd, Cmd::Disconnect) {
            break;
        }

        // 只同步目标目录：不建连、不列目录、不过取消门闩。
        // 否则传输线程会一直用登录时的 home 拼上传路径，界面里换目录后
        // 拖进来的文件全落到 home，当前目录的同名文件看起来没被覆盖。
        if let Cmd::List(ref path) = cmd {
            synced_cwd = Some(path.clone());
            if let Some(x) = w.as_mut() {
                x.cwd = util::normalize(path, &x.home);
            }
            continue;
        }

        // 先按门闩判决：中断屏障之后排队的任务不该再触发一次建连
        let gated = gate.classify(cmd);
        let cmd = match gated {
            Gated::Dropped => continue,
            Gated::Boundary(remaining) => {
                let _ = tx.send(Ev::BatchCancelled { remaining });
                continue;
            }
            Gated::Run(c) => c,
        };
        if !cmd.is_transfer() {
            continue;
        }

        if w.is_none() {
            match Worker::connect(&cfg, &tx, false) {
                Ok(mut x) => {
                    // 与门闩共用中断标志，传输循环里每块数据都会检查它
                    x.gate = CancelGate::new(gate.flag());
                    // 建连之前界面可能已经切过目录
                    if let Some(c) = &synced_cwd {
                        x.cwd = util::normalize(c, &x.home);
                    }
                    w = Some(x);
                }
                Err(e) => {
                    fallback.store(true, Ordering::SeqCst);
                    let _ = tx.send(Ev::Toast {
                        msg: format!("后台传输通道建立失败（{e}），已切换到主连接顺序传输"),
                        error: true,
                    });
                    // 把这条任务交回交互线程执行，别让它凭空消失
                    let _ = main.send(cmd);
                    return;
                }
            }
        }

        let w = w.as_mut().unwrap();
        match cmd {
            Cmd::Download {
                remote,
                local,
                tag,
                mode,
                ask_id,
            } => w.download(&remote, &local, tag, mode, ask_id, &tx),
            Cmd::Upload {
                paths,
                mode,
                ask_id,
            } => {
                w.upload_paths(&paths, mode, ask_id, &tx);
                // 界面此刻可能已切到别的目录，让交互线程按它自己的 cwd 刷新
                let _ = main.send(Cmd::Refresh);
            }
            _ => {}
        }
    }
}

struct Worker {
    sess: Session,
    chan: ssh2::Channel,
    sftp: Sftp,
    home: String,
    cwd: String,
    /// shell 就绪前先缓存输入，避免回车被启动脚本吞掉
    ready: bool,
    /// 是否已注入 shell 集成（让远端在提示符前上报 cwd）
    injected: bool,
    /// 注入命令的回显：按内容匹配后从输出里吞掉
    skip_pat: Vec<u8>,
    skip_pos: usize,
    queued: Vec<u8>,
    last_data_at: Option<std::time::Instant>,
    /// 最近一段输出（用于判断 prompt 是否已出现）
    last_tail: Vec<u8>,
    connected_at: std::time::Instant,
    /// OSC 序列跨数据块时的残留
    osc_carry: Vec<u8>,
    /// Tab 是否绑成 menu-complete（原地循环候选）
    quiet_tab: bool,
    /// 传输门闩：标志与 Client 共用同一个原子量，另负责丢弃排队中的传输命令
    gate: CancelGate,
    /// 虚拟拖拽正在读的文件句柄（id → 句柄 + 已读位置）
    streams: std::collections::HashMap<u64, StreamFile>,
    /// 服务器 CPU / 内存周期采样
    sys: SysSampler,
}

struct StreamFile {
    file: ssh2::File,
    pos: u64,
}

impl Worker {
    /// `emit_state`：只有交互线程要上报 Connecting/Connected，后台传输线程的
    /// 第二条连接不能覆盖界面的连接状态与 home 目录。
    fn connect(cfg: &Config, tx: &Sender<Ev>, emit_state: bool) -> Result<Worker, String> {
        if emit_state {
            let _ = tx.send(Ev::State(State::Connecting));
        }

        let addr = format!("{}:{}", cfg.host, cfg.port);
        let tcp = TcpStream::connect(&addr).map_err(|e| format!("无法连接 {addr}：{e}"))?;
        tcp.set_nodelay(true).ok();

        let mut sess = Session::new().map_err(|e| format!("初始化 SSH 失败：{e}"))?;
        sess.set_tcp_stream(tcp);
        sess.handshake().map_err(|e| format!("SSH 握手失败：{e}"))?;
        sess.userauth_password(&cfg.user, &cfg.pass)
            .map_err(|_| "认证失败：用户名或密码不正确".to_string())?;
        if !sess.authenticated() {
            return Err("认证失败：服务器未接受该登录方式".into());
        }
        // 建链阶段使用宽松超时，进入交互后再切换到 40ms 轮询
        sess.set_timeout(OP_TIMEOUT_MS);

        let mut chan = sess.channel_session().map_err(|e| format!("打开会话失败：{e}"))?;
        chan.request_pty(
            "xterm-256color",
            None,
            Some((cfg.cols as u32, cfg.rows as u32, 0, 0)),
        )
        .ok();
        chan.shell().map_err(|e| format!("启动 shell 失败：{e}"))?;

        let sftp = sess.sftp().map_err(|e| format!("初始化 SFTP 失败：{e}"))?;

        let home = {
            sess.set_timeout(OP_TIMEOUT_MS);
            let r = sftp.realpath(Path::new("."));
            sess.set_timeout(POLL_MS);
            match r {
                Ok(p) => p.to_string_lossy().to_string(),
                Err(_) => "/".to_string(),
            }
        };

        sess.set_timeout(POLL_MS);
        if emit_state {
            let _ = tx.send(Ev::State(State::Connected { home: home.clone() }));
        }

        Ok(Worker {
            sess,
            chan,
            sftp,
            cwd: home.clone(),
            home,
            ready: false,
            injected: false,
            skip_pat: Vec::new(),
            skip_pos: 0,
            queued: Vec::new(),
            last_data_at: None,
            last_tail: Vec::new(),
            connected_at: std::time::Instant::now(),
            osc_carry: Vec::new(),
            quiet_tab: cfg.quiet_tab,
            gate: CancelGate::default(),
            streams: std::collections::HashMap::new(),
            sys: SysSampler::default(),
        })
    }

    fn run(&mut self, rx: &Receiver<Cmd>, tx: &Sender<Ev>) {
        // 首次进入即列出主目录
        let home = self.home.clone();
        self.list(&home, tx);

        let mut buf = vec![0u8; 32 * 1024];
        loop {
            // 1) 处理来自界面的命令（经取消门闩：中断时丢弃排队中的后续传输）
            loop {
                match self.gate.poll(rx) {
                    GatePoll::Item(gated) => {
                        if !self.apply_gated(gated, tx) {
                            let _ = self.sess.disconnect(None, "bye", None);
                            let _ = tx.send(Ev::State(State::Closed {
                                msg: "已断开连接".into(),
                            }));
                            return;
                        }
                    }
                    GatePoll::Empty => break,
                    GatePoll::Closed => return,
                }
            }

            // 2) 读取终端输出（有数据就读干净）
            let mut idle = true;
            loop {
                match self.chan.read(&mut buf) {
                    Ok(0) => {
                        let _ = tx.send(Ev::State(State::Closed {
                            msg: "远程会话已结束".into(),
                        }));
                        return;
                    }
                    Ok(n) => {
                        idle = false;
                        self.last_data_at = Some(std::time::Instant::now());
                        self.last_tail = buf[..n].iter().rev().take(160).rev().copied().collect();

                        // 注入命令的回显：按内容匹配，匹配多少丢多少，绝不多吞
                        let mut data: &[u8] = &buf[..n];
                        if self.skip_pos < self.skip_pat.len() {
                            let mut k = 0;
                            let mut mismatch = false;
                            while k < data.len() && self.skip_pos < self.skip_pat.len() {
                                if data[k] == self.skip_pat[self.skip_pos] {
                                    k += 1;
                                    self.skip_pos += 1;
                                } else {
                                    mismatch = true;
                                    break;
                                }
                            }
                            if self.skip_pos >= self.skip_pat.len() {
                                // 整段匹配完成，顺手吞掉回车回显
                                if data[k..].starts_with(b"\r\n") {
                                    k += 2;
                                } else if data[k..].starts_with(b"\n") {
                                    k += 1;
                                }
                                self.skip_pos = self.skip_pat.len();
                            } else if mismatch {
                                // 没有更多回显，剩下的照常显示
                                self.skip_pos = self.skip_pat.len();
                            }
                            data = &data[k..];
                        }
                        if data.is_empty() {
                            if n < buf.len() {
                                break;
                            }
                            continue;
                        }

                        // 剥掉 shell 上报 cwd 的 OSC 7 序列，不显示在终端里
                        let (clean, cwd) = split_osc7(&mut self.osc_carry, data);
                        if !clean.is_empty() {
                            let _ = tx.send(Ev::Data(clean));
                        }
                        if let Some(p) = cwd {
                            let _ = tx.send(Ev::Cwd(p));
                        }
                        if n < buf.len() {
                            break;
                        }
                    }
                    Err(ref e)
                        if e.kind() == ErrorKind::TimedOut || e.kind() == ErrorKind::WouldBlock =>
                    {
                        break;
                    }
                    Err(e) => {
                        let _ = tx.send(Ev::State(State::Closed {
                            msg: format!("连接中断：{e}"),
                        }));
                        return;
                    }
                }
            }
            // 输出安静且已到提示符，才注入 shell 集成（提前写入会被 readline 重绘两遍）
            if !self.ready {
                let quiet = self
                    .last_data_at
                    .map(|t| t.elapsed() > Duration::from_millis(150))
                    .unwrap_or(false);
                if (quiet && looks_like_prompt(&self.last_tail))
                    || self.connected_at.elapsed() > Duration::from_millis(4000)
                {
                    self.mark_ready(tx);
                }
            }
            if idle {
                // 终端这一轮没数据，才做资源采样：采样期间会话超时会临时放宽
                self.sys.tick(&self.sess, tx);
                std::thread::sleep(Duration::from_millis(3));
            }
        }
    }

    /// 处理取消门闩的判决；返回 false 表示需要关闭会话
    fn apply_gated(&mut self, gated: Gated, tx: &Sender<Ev>) -> bool {
        match gated {
            Gated::Run(cmd) => self.handle(cmd, tx),
            Gated::Dropped => true,
            Gated::Boundary(remaining) => {
                let _ = tx.send(Ev::BatchCancelled { remaining });
                true
            }
        }
    }

    /// 返回 false 表示需要关闭会话
    fn handle(&mut self, cmd: Cmd, tx: &Sender<Ev>) -> bool {
        match cmd {
            Cmd::Input(data) => {
                if !self.ready {
                    self.queued.extend_from_slice(&data);
                } else if !self.write_input(&data, tx) {
                    return false;
                }
            }
            Cmd::BindTab(on) => {
                if self.ready {
                    let line = tab_bind_line(on);
                    // 回显按内容吞掉，终端里不留痕
                    self.skip_pat = line.as_bytes().to_vec();
                    self.skip_pos = 0;
                    if !self.write_input(format!("{line}\r").as_bytes(), tx) {
                        return false;
                    }
                }
            }
            // CPU / 内存采样开关：只改交互线程里的采样器状态，不碰终端，
            // 断开 / 重连时也各自独立（新会话默认关闭，由界面重新下发）。
            Cmd::SysMonitor(on) => self.sys.set_enabled(on),
            Cmd::Resize { cols, rows } => {
                self.sess.set_timeout(OP_TIMEOUT_MS);
                let _ = self.chan.request_pty_size(cols as u32, rows as u32, None, None);
                self.sess.set_timeout(POLL_MS);
            }
            Cmd::List(path) => {
                let target = util::normalize(&path, &self.home);
                self.list(&target, tx);
            }
            Cmd::Refresh => {
                // 后台传输完成后刷新：按当前 cwd，不覆盖界面已切换的目录
                let cwd = self.cwd.clone();
                self.list(&cwd, tx);
            }
            Cmd::Mkdir(path) => {
                let target = util::normalize(&path, &self.home);
                self.sess.set_timeout(OP_TIMEOUT_MS);
                let r = self.sftp.mkdir(Path::new(&target), 0o755);
                self.sess.set_timeout(POLL_MS);
                match r {
                    Ok(_) => {
                        let _ = tx.send(Ev::Toast {
                            msg: format!("已创建 {}", util::basename(&target)),
                            error: false,
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(Ev::Toast {
                            msg: format!("新建文件夹失败：{e}"),
                            error: true,
                        });
                    }
                }
                let cwd = self.cwd.clone();
                self.list(&cwd, tx);
            }
            Cmd::Rename { from, to } => {
                self.sess.set_timeout(OP_TIMEOUT_MS);
                // ssh2 的 rename(.., None) 自带 OVERWRITE|ATOMIC，多数服务器能直接覆盖；
                // 少数服务器不认这些标志，目标已存在时会失败 —— 界面里已经明确问过
                // 「覆盖」，这里就先删掉目标再改名一次。
                let mut r = self.sftp.rename(Path::new(&from), Path::new(&to), None);
                let mut overwrote = false;
                if r.is_err() {
                    if let Ok(st) = self.sftp.lstat(Path::new(&to)) {
                        let is_dir = st.perm.unwrap_or(0) & 0o170000 == 0o040000;
                        let removed = if is_dir {
                            self.sftp.rmdir(Path::new(&to)).is_ok()
                        } else {
                            self.sftp.unlink(Path::new(&to)).is_ok()
                        };
                        if removed {
                            overwrote = true;
                            r = self.sftp.rename(Path::new(&from), Path::new(&to), None);
                        }
                    }
                }
                self.sess.set_timeout(POLL_MS);
                match r {
                    Ok(_) => {
                        let _ = tx.send(Ev::Toast {
                            msg: if overwrote {
                                format!("{} 已重命名，并覆盖了同名项", util::basename(&from))
                            } else {
                                "重命名成功".into()
                            },
                            error: false,
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(Ev::Toast {
                            msg: format!("重命名失败：{e}"),
                            error: true,
                        });
                    }
                }
                let cwd = self.cwd.clone();
                self.list(&cwd, tx);
            }
            Cmd::Delete(paths) => {
                self.delete(&paths, tx);
            }
            Cmd::ReadFile(remote) => self.read_text(&remote, tx),
            Cmd::WriteFile { remote, bytes } => self.write_text(&remote, &bytes, tx),
            Cmd::Download {
                remote,
                local,
                tag,
                mode,
                ask_id,
            } => {
                self.download(&remote, &local, tag, mode, ask_id, tx);
            }
            Cmd::Upload {
                paths,
                mode,
                ask_id,
            } => {
                self.upload_paths(&paths, mode, ask_id, tx);
                let cwd = self.cwd.clone();
                self.list(&cwd, tx);
            }
            // 虚拟拖拽：打开 / 顺读 / 定位 / 关闭
            Cmd::StreamOpen { id, remote, reply } => {
                self.sess.set_timeout(OP_TIMEOUT_MS);
                let r = self.sftp.open(Path::new(&remote));
                self.sess.set_timeout(POLL_MS);
                match r {
                    Ok(file) => {
                        self.streams.insert(id, StreamFile { file, pos: 0 });
                        let _ = reply.send(StreamReply::Opened);
                    }
                    Err(e) => {
                        let _ = reply.send(StreamReply::Err(format!("打开失败：{e}")));
                    }
                }
            }
            Cmd::StreamRead { id, len, reply } => {
                // 交互态只给 40ms 超时，读一大块必然超时，这里临时放开
                self.sess.set_timeout(OP_TIMEOUT_MS);
                let mut buf = vec![0u8; len.max(1)];
                let r = match self.streams.get_mut(&id) {
                    Some(sf) => sf.file.read(&mut buf).map(|n| {
                        buf.truncate(n);
                        sf.pos += n as u64;
                        buf
                    }),
                    None => Err(std::io::Error::other("流已关闭")),
                };
                self.sess.set_timeout(POLL_MS);
                let _ = reply.send(match r {
                    Ok(data) => StreamReply::Data(data),
                    Err(e) => StreamReply::Err(format!("读取失败：{e}")),
                });
            }
            Cmd::StreamSeek { id, offset, reply } => {
                self.sess.set_timeout(OP_TIMEOUT_MS);
                let r = match self.streams.get_mut(&id) {
                    Some(sf) => sf.file.seek(std::io::SeekFrom::Start(offset)).map(|p| {
                        sf.pos = p;
                        p
                    }),
                    None => Err(std::io::Error::other("流已关闭")),
                };
                self.sess.set_timeout(POLL_MS);
                let _ = reply.send(match r {
                    Ok(p) => StreamReply::Pos(p),
                    Err(e) => StreamReply::Err(format!("定位失败：{e}")),
                });
            }
            Cmd::StreamClose { id } => {
                self.streams.remove(&id);
            }
            // 屏障由 CancelGate 在 handle 之前拦下，正常不会走到这里
            Cmd::CancelTransfer => {}
            Cmd::Disconnect => return false,
        }
        true
    }

    /// shell 到提示符了：注入 shell 集成，再放行缓存的按键
    fn mark_ready(&mut self, tx: &Sender<Ev>) {
        if self.ready {
            return;
        }
        self.ready = true;
        let mut payload: Vec<u8> = Vec::new();
        if !self.injected {
            self.injected = true;
            // 让 bash 在每次打印提示符前用 OSC 7 上报 cwd（左侧面板跟随目录），
            // 顺带把 Tab 改成 menu-complete（原地循环候选，不刷屏）。
            // 末尾带自清片段，避免这条集成命令留在历史里被 ↑ 翻出来。
            let script = format!("{}\r", shell_init_script(self.quiet_tab));
            payload.extend_from_slice(script.as_bytes());
            // 记录回显内容，收到后吞掉，避免终端顶部多一行初始化命令
            self.skip_pat = script.trim_end_matches('\r').as_bytes().to_vec();
            self.skip_pos = 0;
        }
        // 注入与缓存按键合并成一次写入，避免第二次写在窗口满时丢失
        if !self.queued.is_empty() {
            payload.extend_from_slice(&self.queued);
            self.queued.clear();
        }
        if !payload.is_empty() && !self.write_input(&payload, tx) {
            let _ = tx.send(Ev::Toast {
                msg: "初始化 shell 集成失败".into(),
                error: true,
            });
        }
    }

    fn write_input(&mut self, data: &[u8], tx: &Sender<Ev>) -> bool {
        // 注意：不要调用 Channel::flush()——ssh2 里它等价于丢弃接收缓冲。
        // write 返回已写字节数，按剩余长度续写不会重复。
        self.sess.set_timeout(OP_TIMEOUT_MS);
        let mut rest = data;
        let mut stalls = 0;
        let mut ok = true;
        while !rest.is_empty() {
            match self.chan.write(rest) {
                Ok(0) => break,
                Ok(n) => {
                    rest = &rest[n..];
                    stalls = 0;
                }
                Err(ref e)
                    if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut =>
                {
                    stalls += 1;
                    if stalls > 300 {
                        let _ = tx.send(Ev::Toast {
                            msg: "终端输入发送超时，请重试".into(),
                            error: true,
                        });
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        self.sess.set_timeout(POLL_MS);
        ok
    }

    fn list(&mut self, path: &str, tx: &Sender<Ev>) {
        self.sess.set_timeout(OP_TIMEOUT_MS);
        let r = self.sftp.readdir(Path::new(path));
        self.sess.set_timeout(POLL_MS);

        match r {
            Ok(items) => {
                let mut entries: Vec<Entry> = items
                    .into_iter()
                    .filter_map(|(p, st)| {
                        let name = p.file_name()?.to_string_lossy().to_string();
                        let mode = st.perm.unwrap_or(0);
                        let is_dir = mode & 0o170000 == 0o040000;
                        Some(Entry {
                            name,
                            is_dir,
                            size: st.size.unwrap_or(0),
                            mtime: st.mtime.unwrap_or(0) as i64,
                            perm: util::fmt_perm(mode),
                        })
                    })
                    .collect();
                entries.sort_by(|a, b| {
                    b.is_dir
                        .cmp(&a.is_dir)
                        .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                });
                self.cwd = path.to_string();
                let _ = tx.send(Ev::Dir {
                    path: path.to_string(),
                    home: self.home.clone(),
                    entries,
                });
            }
            Err(e) => {
                let _ = tx.send(Ev::Toast {
                    msg: format!("无法打开 {path}：{e}"),
                    error: true,
                });
                let cwd = self.cwd.clone();
                let _ = tx.send(Ev::Dir {
                    path: cwd.clone(),
                    home: self.home.clone(),
                    entries: Vec::new(),
                });
            }
        }
    }

    /// 内置编辑器：把远端文本文件整份读进内存（带大小与二进制检查）
    fn read_text(&mut self, remote: &str, tx: &Sender<Ev>) {
        self.sess.set_timeout(OP_TIMEOUT_MS);
        let r: Result<String, String> = (|| {
            let st = self
                .sftp
                .stat(Path::new(remote))
                .map_err(|e| format!("打开失败：{e}"))?;
            if st.perm.unwrap_or(0) & 0o170000 == 0o040000 {
                return Err("这是文件夹，不能当文本打开".into());
            }
            let size = st.size.unwrap_or(0);
            if size > MAX_EDIT_BYTES {
                return Err(format!(
                    "文件有 {}，超过在线编辑上限 {}；请下载后编辑再上传",
                    util::fmt_size(size, false),
                    util::fmt_size(MAX_EDIT_BYTES, false)
                ));
            }
            let mut f = self
                .sftp
                .open(Path::new(remote))
                .map_err(|e| format!("打开失败：{e}"))?;
            let mut buf = Vec::new();
            f.read_to_end(&mut buf)
                .map_err(|e| format!("读取失败：{e}"))?;
            if buf.len() as u64 > MAX_EDIT_BYTES {
                return Err("读取后超过大小上限；请下载后编辑再上传".into());
            }
            if buf.contains(&0) {
                return Err("看起来是二进制文件，编辑器只处理文本；请改用下载".into());
            }
            Ok(String::from_utf8_lossy(&buf).into_owned())
        })();
        self.sess.set_timeout(POLL_MS);
        let ev = match r {
            Ok(text) => Ev::FileContent {
                remote: remote.to_string(),
                text,
                error: None,
            },
            Err(e) => Ev::FileContent {
                remote: remote.to_string(),
                text: String::new(),
                error: Some(e),
            },
        };
        let _ = tx.send(ev);
    }

    /// 内置编辑器：写回服务器。先写临时文件再改名，中途失败不毁原文件。
    fn write_text(&mut self, remote: &str, bytes: &[u8], tx: &Sender<Ev>) {
        self.sess.set_timeout(OP_TIMEOUT_MS);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let part = format!("{remote}.termix-edit-{}-{stamp}", std::process::id());
        // 改名覆盖等于换了一个新文件，会把原文件的权限位丢掉（脚本的 +x 尤其要紧）
        let old_perm = self
            .sftp
            .stat(Path::new(remote))
            .ok()
            .and_then(|s| s.perm)
            .map(|m| m & 0o7777);
        let r: Result<(), String> = (|| {
            let mut f = self
                .sftp
                .create(Path::new(&part))
                .map_err(|e| format!("创建临时文件失败：{e}"))?;
            f.write_all(bytes)
                .map_err(|e| format!("写入失败：{e}"))?;
            f.flush().map_err(|e| format!("刷新失败：{e}"))?;
            drop(f);
            if let Some(mode) = old_perm {
                let st = ssh2::FileStat {
                    size: None,
                    uid: None,
                    gid: None,
                    perm: Some(mode),
                    atime: None,
                    mtime: None,
                };
                let _ = self.sftp.setstat(Path::new(&part), st);
            }
            // ssh2 的 None 带 OVERWRITE|ATOMIC，多数服务器能直接覆盖；
            // 个别服务器不认，就删掉目标再改一次（内容已在临时文件里）
            self.sftp
                .rename(Path::new(&part), Path::new(remote), None)
                .or_else(|_| {
                    self.sftp.unlink(Path::new(remote)).ok();
                    self.sftp.rename(Path::new(&part), Path::new(remote), None)
                })
                .map(|_| ())
                .map_err(|e| format!("覆盖原文件失败：{e}（内容仍保存在 {part}）"))
        })();
        if r.is_ok() {
            // 成功时清掉可能因竞态残留的同名临时文件
            let _ = self.sftp.unlink(Path::new(&part));
        }
        self.sess.set_timeout(POLL_MS);
        let error = r.err();
        let _ = tx.send(Ev::FileSaved {
            remote: remote.to_string(),
            error,
        });
        let cwd = self.cwd.clone();
        self.list(&cwd, tx);
    }

    fn delete(&mut self, paths: &[String], tx: &Sender<Ev>) {
        let mut ok = 0usize;
        let mut items = 0usize;
        let mut dirs = 0usize;
        let mut fails: Vec<String> = Vec::new();
        for p in paths {
            // 递归删除是有破坏力的：根目录、以及形如 "/" "//" 的路径一律拒绝
            if p.trim_end_matches('/').is_empty() {
                fails.push("/：不允许删除根目录".into());
                continue;
            }
            let path = Path::new(p);
            self.sess.set_timeout(OP_TIMEOUT_MS);
            let is_dir = self
                .sftp
                .lstat(path)
                .map(|s| s.perm.unwrap_or(0) & 0o170000 == 0o040000)
                .unwrap_or(false);
            let before = fails.len();
            let n = rm_tree(&SftpTree(&self.sftp), path, 0, &mut fails);
            self.sess.set_timeout(POLL_MS);
            if fails.len() == before {
                ok += 1;
                items += n;
                if is_dir {
                    dirs += 1;
                }
            }
        }
        // 一个文件夹可能带着几千个文件，失败项按条堆会把提示撑爆
        let shown = if fails.len() > 3 {
            format!("{}；…共 {} 项失败", fails[..3].join("；"), fails.len())
        } else {
            fails.join("；")
        };
        if !fails.is_empty() {
            let _ = tx.send(Ev::Toast {
                msg: format!("删除失败：{shown}"),
                error: true,
            });
        }
        if ok > 0 {
            let msg = if items > ok {
                format!("已删除 {ok} 项（连同 {} 个文件/子目录）", items - ok)
            } else if dirs > 0 {
                format!("已删除 {ok} 项（含 {dirs} 个空目录）")
            } else {
                format!("已删除 {ok} 项")
            };
            let _ = tx.send(Ev::Toast {
                msg,
                error: false,
            });
        }

        // 若当前目录被删除，回退到上级目录
        self.sess.set_timeout(OP_TIMEOUT_MS);
        let gone = self.sftp.lstat(Path::new(&self.cwd)).is_err();
        self.sess.set_timeout(POLL_MS);
        if gone {
            let up = util::parent(&self.cwd);
            let _ = tx.send(Ev::Toast {
                msg: "当前目录已删除，已返回上级目录".into(),
                error: false,
            });
            self.list(&up, tx);
        } else {
            let cwd = self.cwd.clone();
            self.list(&cwd, tx);
        }
    }

    fn download(
        &self,
        remote: &str,
        local: &Path,
        tag: Option<String>,
        mode: ConflictMode,
        ask_id: u64,
        tx: &Sender<Ev>,
    ) {
        // 远程目录 → 递归下载（拖文件夹到资源管理器、整目录下载都走这里）
        self.sess.set_timeout(OP_TIMEOUT_MS);
        let is_dir = self
            .sftp
            .stat(Path::new(remote))
            .map(|s| s.is_dir())
            .unwrap_or(false);
        self.sess.set_timeout(POLL_MS);
        if is_dir {
            self.download_dir(remote, local, mode, ask_id, tx);
            return;
        }
        // 单文件的本地目标有两种来源：保存对话框（系统已问过覆盖）和拖放目标目录
        // 拼出来的路径（没有任何人问过）。后者必须在这里兜底，否则会静默覆盖。
        if mode == ConflictMode::Ask && local.exists() {
            let _ = tx.send(Ev::Conflict {
                ask_id,
                kind: TxKind::Download,
                items: vec![ConflictItem {
                    name: util::basename(remote),
                    existing: FileMeta::local(local).unwrap_or_default(),
                    incoming: self.remote_meta(remote),
                }],
                total: 1,
            });
            return;
        }
        if mode == ConflictMode::Skip && local.exists() {
            let _ = tx.send(Ev::Toast {
                msg: "同名文件已跳过".into(),
                error: false,
            });
            return;
        }

        let name = tag.unwrap_or_else(|| util::basename(remote));
        let mut rep = Reporter::new(TxKind::Download, name, tx);
        rep.send(0.0, false, false, None);

        match self.download_into(remote, local, &mut rep) {
            Ok(n) => rep.finish(n, false, None),
            Err(TxFail::Cancel) => {
                // 半截数据留在 .part 里，下次续传；目标文件保持原样
                let seen = rep.bytes;
                rep.finish(seen, true, None);
            }
            Err(TxFail::Err(e)) => {
                let seen = rep.bytes;
                rep.finish(seen, false, Some(e));
            }
        }
    }

    /// 下载一个远程目录：建好本地目录树，再逐个文件传；整个目录共用一条进度条
    fn download_dir(
        &self,
        remote: &str,
        local: &Path,
        mode: ConflictMode,
        ask_id: u64,
        tx: &Sender<Ev>,
    ) {
        let name = util::basename(remote);

        self.sess.set_timeout(OP_TIMEOUT_MS);
        let tree = self.walk_remote(remote);
        self.sess.set_timeout(POLL_MS);
        let (dirs, files) = match tree {
            Ok(v) => v,
            Err(e) => {
                let _ = tx.send(Ev::Toast {
                    msg: format!("读取远程目录失败：{e}"),
                    error: true,
                });
                return;
            }
        };

        // 先只查同名，不下手：把冲突清单（含双方大小/时间）丢回界面
        if mode == ConflictMode::Ask {
            let (items, total) = crate::net::collect_conflicts(
                files.iter().map(|(rel, _)| rel.as_str()),
                |rel| {
                    let existing = FileMeta::local(&util::to_local(local, rel))?;
                    Some((existing, self.remote_meta(&util::join(remote, rel))))
                },
            );
            if total > 0 {
                let _ = tx.send(Ev::Conflict {
                    ask_id,
                    kind: TxKind::Download,
                    items,
                    total,
                });
                return;
            }
        }

        // 选择"跳过"：已存在的本地文件整体剔除，进度按剩下的总量算
        let files = if mode == ConflictMode::Skip {
            files
                .into_iter()
                .filter(|(rel, _)| !util::to_local(local, rel).exists())
                .collect::<Vec<_>>()
        } else {
            files
        };
        if files.is_empty() && mode == ConflictMode::Skip {
            let _ = tx.send(Ev::Toast {
                msg: "同名文件已全部跳过".into(),
                error: false,
            });
            return;
        }

        let total: u64 = files.iter().map(|(_, sz)| *sz).sum();
        let mut rep = Reporter::new(TxKind::Download, format!("{name}/"), tx);
        rep.total = total;
        rep.send(0.0, false, false, None);

        if let Err(e) = std::fs::create_dir_all(local) {
            rep.finish(0, false, Some(format!("创建本地目录失败：{e}")));
            return;
        }
        for d in &dirs {
            let _ = std::fs::create_dir_all(util::to_local(local, d));
        }

        for (rel, _) in &files {
            if self.gate.cancelled() {
                let seen = rep.bytes;
                rep.finish(seen, true, None);
                return;
            }
            let r = util::join(remote, rel);
            let l = util::to_local(local, rel);
            if let Some(parent) = l.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            match self.download_into(&r, &l, &mut rep) {
                Ok(_) => {}
                Err(TxFail::Cancel) => {
                    let seen = rep.bytes;
                    rep.finish(seen, true, None);
                    return;
                }
                Err(TxFail::Err(e)) => {
                    let seen = rep.bytes;
                    rep.finish(seen, false, Some(format!("{}：{e}", util::basename(&r))));
                    return;
                }
            }
        }
        rep.finish(total, false, None);
    }

    /// 传一个远程文件到本地（字节数累加到 rep，目录传输时多个文件共用一个进度条）
    fn download_into(&self, remote: &str, local: &Path, rep: &mut Reporter) -> Result<u64, TxFail> {
        let base = rep.bytes;
        self.sess.set_timeout(OP_TIMEOUT_MS);
        let stat = self.sftp.stat(Path::new(remote)).ok();
        self.sess.set_timeout(POLL_MS);
        let total = stat.as_ref().and_then(|s| s.size).unwrap_or(0);
        let sig = util::resume_sig(
            stat.as_ref().and_then(|s| s.mtime.map(|v| v as i64)),
            total,
        );
        let name = local
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| util::basename(remote));
        let part_name = util::part_name(&name, sig, false);
        let part = local.with_file_name(&part_name);
        let part_len = std::fs::metadata(&part)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .unwrap_or(0);
        // 「已经完整」的 .part 一律从头重传，绝不直接改名。
        // 上一版用 part_len <= total：上次改名失败留下的完整 .part 会被
        // 原封不动 rename 成目标，用户选了覆盖、下载回来却还是旧内容。
        let offset = util::resume_offset(part_len, total);
        if offset == 0 && part_len > 0 {
            let _ = std::fs::remove_file(&part);
        }
        util::clean_local_parts(
            local.parent().unwrap_or_else(|| Path::new(".")),
            &name,
            &part_name,
        );
        if rep.total == 0 {
            rep.total = total;
        }
        if offset > 0 && base == 0 {
            let _ = rep.tx.send(Ev::Toast {
                msg: format!("{}：从 {} 处续传", name, util::fmt_size(offset, false)),
                error: false,
            });
        }

        self.sess.set_timeout(0); // 传输期间不设超时，大文件更稳
        let r = (|| -> Result<u64, TxFail> {
            let mut rf = self
                .sftp
                .open(Path::new(remote))
                .map_err(|e| fail(format!("打开远程文件失败：{e}")))?;
            if offset > 0 {
                rf.seek(SeekFrom::Start(offset))
                    .map_err(|e| fail(format!("定位远程文件失败：{e}")))?;
            }
            let mut lf = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .append(offset > 0)
                .truncate(offset == 0)
                .open(&part)
                .map_err(|e| fail(format!("创建临时文件失败：{e}")))?;
            let mut buf = vec![0u8; 128 * 1024];
            let mut done = 0u64;
            // 续传恰好接到文件末尾时（offset == total）循环一次都不会进，
            // 先报一次进度，别让进度条停在 0%。
            if offset > 0 {
                rep.tick(base + offset, rep.total);
            }
            loop {
                if self.gate.cancelled() {
                    return Err(TxFail::Cancel);
                }
                let n = rf.read(&mut buf).map_err(|e| fail(format!("读取失败：{e}")))?;
                if n == 0 {
                    break;
                }
                lf.write_all(&buf[..n])
                    .map_err(|e| fail(format!("写入临时文件失败：{e}")))?;
                done += n as u64;
                rep.tick(base + offset + done, rep.total);
            }
            lf.flush().ok();
            Ok(offset + done)
        })();
        self.sess.set_timeout(POLL_MS);

        // 只在整份文件到手后才替换目标。
        // 下载的 .part 是**本地**文件，必须用 std::fs::rename；早先误抄了
        // 上传收尾的 sftp.rename，把 C:\Users\...\xxx.termix-part-* 当远端
        // 路径发给服务器，必然 SSH_FX_NO_SUCH_FILE(2) →「保存文件失败」。
        if r.is_ok() {
            util::finalize_local_download(&part, local)
                .map_err(|e| fail(format!("保存文件失败：{e}")))?;
        }
        r
    }

    /// 递归列远程目录：(相对目录列表, (相对文件, 大小) 列表)，父目录排在子目录前
    fn walk_remote(&self, root: &str) -> Result<(Vec<String>, Vec<(String, u64)>), String> {
        fn go(
            sftp: &Sftp,
            dir: &str,
            rel: &str,
            dirs: &mut Vec<String>,
            files: &mut Vec<(String, u64)>,
        ) -> Result<(), String> {
            let mut items = sftp
                .readdir(Path::new(dir))
                .map_err(|e| format!("列目录失败：{e}"))?;
            items.sort_by_key(|(p, _)| p.file_name().map(|n| n.to_owned()));
            for (path, stat) in items {
                let Some(name) = path.file_name().map(|n| n.to_string_lossy().to_string()) else {
                    continue;
                };
                if name == "." || name == ".." {
                    continue;
                }
                let child = if rel.is_empty() {
                    name.clone()
                } else {
                    format!("{rel}/{name}")
                };
                if stat.is_dir() {
                    dirs.push(child.clone());
                    go(sftp, &util::join(dir, &name), &child, dirs, files)?;
                } else if stat.is_file() {
                    files.push((child, stat.size.unwrap_or(0)));
                }
            }
            Ok(())
        }

        let mut dirs = Vec::new();
        let mut files = Vec::new();
        go(&self.sftp, root, "", &mut dirs, &mut files)?;
        Ok((dirs, files))
    }

    /// 上传一批本地路径：文件直接传，文件夹递归展开；被中断就停下后续文件
    /// 远端是否已有这个文件（目录不算冲突：文件夹按合并处理）
    /// 远端文件大小 / 修改时间（取不到就是全 None）
    fn remote_meta(&self, remote: &str) -> FileMeta {
        self.sess.set_timeout(OP_TIMEOUT_MS);
        let st = self.sftp.stat(Path::new(remote));
        self.sess.set_timeout(POLL_MS);
        match st {
            Ok(s) => FileMeta {
                size: s.size,
                mtime: s.mtime.map(|v| v as i64),
                is_dir: s.is_dir(),
            },
            Err(_) => FileMeta::default(),
        }
    }

    fn remote_file_exists(&self, remote: &str) -> bool {
        self.sess.set_timeout(OP_TIMEOUT_MS);
        let r = self
            .sftp
            .stat(Path::new(remote))
            .map(|s| !s.is_dir())
            .unwrap_or(false);
        self.sess.set_timeout(POLL_MS);
        r
    }

    fn upload_paths(
        &self,
        locals: &[PathBuf],
        mode: ConflictMode,
        ask_id: u64,
        tx: &Sender<Ev>,
    ) -> bool {
        // 摊平成文件列表，文件夹里的文件带上相对路径
        let mut jobs: Vec<(PathBuf, String)> = Vec::new();
        let mut dirs: Vec<String> = Vec::new();
        for local in locals {
            let base = local
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "file".into());
            if local.is_dir() {
                match util::collect_tree(local) {
                    Ok((ds, fs_)) => {
                        // 顶层文件夹本身也要建出来（空文件夹只有它自己）
                        dirs.push(base.clone());
                        for d in ds {
                            dirs.push(format!("{base}/{d}"));
                        }
                        for (p, rel) in fs_ {
                            jobs.push((p, format!("{base}/{rel}")));
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Ev::Toast {
                            msg: e,
                            error: true,
                        });
                    }
                }
            } else {
                jobs.push((local.clone(), base));
            }
        }

        // 先只查同名：把冲突清单（含本机 / 远端双方大小与时间）丢回界面
        if mode == ConflictMode::Ask {
            let cwd = self.cwd.clone();
            let (items, total) = crate::net::collect_conflicts(
                jobs.iter().map(|(_, rel)| rel.as_str()),
                |rel| {
                    let existing = self.remote_meta(&util::join(&cwd, rel));
                    if existing.is_dir || existing.size.is_none() {
                        return None;
                    }
                    let incoming = jobs
                        .iter()
                        .find(|(_, r)| r == rel)
                        .and_then(|(p, _)| FileMeta::local(p))
                        .unwrap_or_default();
                    Some((existing, incoming))
                },
            );
            if total > 0 {
                let _ = tx.send(Ev::Conflict {
                    ask_id,
                    kind: TxKind::Upload,
                    items,
                    total,
                });
                return true;
            }
        }

        // 选择"跳过"：把远端已存在的文件从任务里摘掉（文件夹照建，好让其余文件有地方放）
        let jobs = if mode == ConflictMode::Skip {
            jobs.into_iter()
                .filter(|(_, rel)| !self.remote_file_exists(&util::join(&self.cwd, rel)))
                .collect::<Vec<_>>()
        } else {
            jobs
        };
        if jobs.is_empty() && mode == ConflictMode::Skip {
            if !dirs.is_empty() {
                self.sess.set_timeout(OP_TIMEOUT_MS);
                for d in &dirs {
                    let _ = self
                        .sftp
                        .mkdir(Path::new(&util::join(&self.cwd, d)), 0o755);
                }
                self.sess.set_timeout(POLL_MS);
            }
            let _ = tx.send(Ev::Toast {
                msg: "同名文件已全部跳过".into(),
                error: false,
            });
            return true;
        }

        // 先把目录建好（已存在会报错，忽略）
        if !dirs.is_empty() {
            self.sess.set_timeout(OP_TIMEOUT_MS);
            for d in &dirs {
                let _ = self
                    .sftp
                    .mkdir(Path::new(&util::join(&self.cwd, d)), 0o755);
            }
            self.sess.set_timeout(POLL_MS);
        }

        if jobs.is_empty() {
            if !dirs.is_empty() {
                let _ = tx.send(Ev::Toast {
                    msg: "已创建空文件夹".into(),
                    error: false,
                });
            }
            return true;
        }

        // 单个文件夹：整个目录共用一条进度条（和下载文件夹对称）
        if locals.len() == 1 && locals[0].is_dir() {
            return self.upload_dir(&locals[0], &jobs, tx);
        }

        // 拖进来一堆东西时每个文件一条，带 (i/N) 序号
        let n = jobs.len();
        let multi = locals.len() > 1;
        for (i, (local, rel)) in jobs.iter().enumerate() {
            let remote = util::join(&self.cwd, rel);
            let label = if multi {
                format!("({}/{}) {rel}", i + 1, n)
            } else {
                rel.clone()
            };
            if !self.upload(local, &remote, label, tx) {
                return false;
            }
        }
        true
    }

    /// 上传整个文件夹：字节数累加成一条进度条
    fn upload_dir(
        &self,
        local: &Path,
        jobs: &[(PathBuf, String)],
        tx: &Sender<Ev>,
    ) -> bool {
        let name = local
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "folder".into());
        let total: u64 = jobs
            .iter()
            .map(|(p, _)| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0))
            .sum();
        let mut rep = Reporter::new(TxKind::Upload, format!("{name}/"), tx);
        rep.total = total;
        rep.send(0.0, false, false, None);

        for (p, rel) in jobs {
            if self.gate.cancelled() {
                let seen = rep.bytes;
                rep.finish(seen, true, None);
                return false;
            }
            let remote = util::join(&self.cwd, rel);
            match self.upload_into(p, &remote, &mut rep) {
                Ok(_) => {}
                Err(TxFail::Cancel) => {
                    let _ = self.sftp.unlink(Path::new(&remote));
                    let seen = rep.bytes;
                    rep.finish(seen, true, None);
                    return false;
                }
                Err(TxFail::Err(e)) => {
                    let _ = self.sftp.unlink(Path::new(&remote));
                    let seen = rep.bytes;
                    rep.finish(seen, false, Some(format!("{}：{e}", util::basename(&remote))));
                    return false;
                }
            }
        }
        rep.finish(total, false, None);
        true
    }

    /// 返回 true 表示正常传完（false = 被中断，调用方应停止后续文件）
    fn upload(&self, local: &Path, remote: &str, name: String, tx: &Sender<Ev>) -> bool {
        let mut rep = Reporter::new(TxKind::Upload, name, tx);
        rep.total = std::fs::metadata(local).map(|m| m.len()).unwrap_or(0);
        rep.send(0.0, false, false, None);

        match self.upload_into(local, remote, &mut rep) {
            Ok(n) => {
                rep.finish(n, false, None);
                true
            }
            Err(TxFail::Cancel) => {
                // 半截数据在远端 .part 里，留着给下次续传。
                // 早先这里 unlink(remote) 删的是**目标文件**：上传一失败就把
                // 服务器上的旧版本弄丢了，必须只碰 .part、绝不碰目标。
                let seen = rep.bytes;
                rep.finish(seen, true, None);
                false
            }
            Err(TxFail::Err(e)) => {
                // 同上：不要删目标文件，错误信息带上完整路径方便定位
                let seen = rep.bytes;
                rep.finish(seen, false, Some(format!("{remote}：{e}")));
                false
            }
        }
    }

    /// 传一个本地文件到远端（字节数累加到 rep）
    fn upload_into(&self, local: &Path, remote: &str, rep: &mut Reporter) -> Result<u64, TxFail> {
        let base = rep.bytes;
        let mut lf = std::fs::File::open(local).map_err(|e| {
            fail(format!(
                "读取本地文件失败：{}（{e}）；如果是从拖拽占位目录上传的，重新拖一次即可",
                local.display()
            ))
        })?;
        let meta = lf.metadata().ok();
        let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let mtime = meta
            .as_ref()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64);
        let sig = util::resume_sig(mtime, size);
        let part_name = util::part_name(&util::basename(remote), sig, true);
        let part = util::join(&util::parent(remote), &part_name);

        self.sess.set_timeout(OP_TIMEOUT_MS);
        let part_len = self
            .sftp
            .stat(Path::new(&part))
            .ok()
            .and_then(|s| s.size)
            .unwrap_or(0);
        // 同一目标下签名不同的旧临时文件清掉，免得远端越堆越多
        let prefix = format!("{}.termix-part-", util::basename(remote));
        if let Ok(items) = self.sftp.readdir(Path::new(&util::parent(remote))) {
            for (p, _) in items {
                let n = util::basename(&p.to_string_lossy());
                if n.starts_with(&prefix) && n != part_name {
                    let _ = self.sftp.unlink(&p);
                }
            }
        }
        self.sess.set_timeout(POLL_MS);

        // 「已经完整」的远端 .part 一律从头重传（create 会截断），
        // 绝不直接改名：那通常是上次改名失败的残留，内容可能是旧版本。
        let offset = util::resume_offset(part_len, size);
        if offset > 0 {
            lf.seek(SeekFrom::Start(offset))
                .map_err(|e| fail(format!("定位本地文件失败：{e}")))?;
            if base == 0 {
                let _ = rep.tx.send(Ev::Toast {
                    msg: format!(
                        "{}：从 {} 处续传",
                        util::basename(remote),
                        util::fmt_size(offset, false)
                    ),
                    error: false,
                });
            }
        }

        self.sess.set_timeout(0);
        let r = (|| -> Result<u64, TxFail> {
            let mut rf = if offset > 0 {
                // 不截断：接着上次写
                self.sftp.open_mode(
                    Path::new(&part),
                    OpenFlags::WRITE | OpenFlags::CREATE,
                    0o644,
                    OpenType::File,
                )
            } else {
                self.sftp.create(Path::new(&part))
            }
            .map_err(|e| fail(format!("创建远程临时文件失败：{e}")))?;
            if offset > 0 {
                rf.seek(SeekFrom::Start(offset))
                    .map_err(|e| fail(format!("定位远程临时文件失败：{e}")))?;
            }
            let mut buf = vec![0u8; 128 * 1024];
            let mut done = 0u64;
            loop {
                if self.gate.cancelled() {
                    return Err(TxFail::Cancel);
                }
                let n = lf
                    .read(&mut buf)
                    .map_err(|e| fail(format!("读取失败：{e}")))?;
                if n == 0 {
                    break;
                }
                rf.write_all(&buf[..n])
                    .map_err(|e| fail(format!("写入远程临时文件失败：{e}")))?;
                done += n as u64;
                rep.tick(base + offset + done, rep.total);
            }
            rf.flush().ok();
            Ok(offset + done)
        })();
        self.sess.set_timeout(POLL_MS);

        // 整份传完才改名为目标文件；中断时远端只留下 .part，不会毁掉旧文件
        if r.is_ok() {
            self.sess.set_timeout(OP_TIMEOUT_MS);
            // ssh2 的 rename(.., None) 实际带 OVERWRITE|ATOMIC|NATIVE，绝大多数
            // 服务器能直接覆盖。个别服务器不认这些标志，先删目标再改一次
            // （用户已在冲突框里确认过覆盖，删旧文件是允许的）。
            let renamed = self
                .sftp
                .rename(Path::new(&part), Path::new(remote), None)
                .or_else(|_| {
                    self.sftp.unlink(Path::new(remote)).ok();
                    self.sftp.rename(Path::new(&part), Path::new(remote), None)
                });
            // 覆盖自检：目标必须存在、且大小与本地源文件一致。改名被服务器
            // 静默拒绝 / 落到别处时立刻报错，别让用户以为传完了、下载回来
            // 才发现还是旧文件。
            let check = (|| -> Result<(), TxFail> {
                renamed.map_err(|e| fail(format!("保存远程文件失败：{e}")))?;
                let want = std::fs::metadata(local).ok().map(|m| m.len());
                let got = self
                    .sftp
                    .stat(Path::new(remote))
                    .ok()
                    .and_then(|s| s.size);
                if let Some(w) = want {
                    if got != Some(w) {
                        return Err(fail(format!(
                            "覆盖未生效：{remote} 当前 {}，应为 {}",
                            util::fmt_size(got.unwrap_or(0), false),
                            util::fmt_size(w, false)
                        )));
                    }
                }
                Ok(())
            })();
            self.sess.set_timeout(POLL_MS);
            check?;
        }
        r
    }
}


/// 传输失败原因：用户中断 vs 真实错误
enum TxFail {
    Cancel,
    Err(String),
}

fn fail(msg: String) -> TxFail {
    TxFail::Err(msg)
}

/// 粗略判断输出末尾是否已经到 shell 提示符（以 `$`/`#`/`%`/`❯` 结尾）
fn looks_like_prompt(tail: &[u8]) -> bool {
    let s = String::from_utf8_lossy(tail);
    let mut clean = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\x1b' {
            clean.push(c);
            continue;
        }
        match it.next() {
            Some('[') => {
                for n in it.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&n) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(n) = it.next() {
                    if n == '\x07' {
                        break;
                    }
                    if n == '\x1b' {
                        it.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    matches!(
        clean.trim_end().chars().last(),
        Some('$') | Some('#') | Some('%') | Some('❯')
    )
}

/// 从终端输出流中剥离 OSC 7（`ESC ] 7 ; file://host/path BEL|ST`）并解析出目录。
/// 返回 (可显示的字节, 目录)。跨数据块被截断的序列会留在 `carry` 里等下一批。
fn split_osc7(carry: &mut Vec<u8>, chunk: &[u8]) -> (Vec<u8>, Option<String>) {
    let mut buf = std::mem::take(carry);
    buf.extend_from_slice(chunk);

    let mut out = Vec::with_capacity(buf.len());
    let mut cwd: Option<String> = None;
    let mut i = 0;

    while i < buf.len() {
        if buf[i] != 0x1b {
            out.push(buf[i]);
            i += 1;
            continue;
        }
        // 裸 ESC 在块尾：可能后面还有 ] 7 ;，留给下一批
        if i + 1 >= buf.len() {
            break;
        }
        if buf[i + 1] != b']' || i + 2 >= buf.len() {
            out.push(buf[i]);
            i += 1;
            continue;
        }
        if buf[i + 2] != b'7' {
            // 其它 OSC（如设置标题），原样放行
            out.push(buf[i]);
            i += 1;
            continue;
        }
        // 规范格式是 ESC ] 7 ; file://host/path
        if i + 3 >= buf.len() {
            break;
        }
        if buf[i + 3] != b';' {
            out.push(buf[i]);
            i += 1;
            continue;
        }

        // 找终止符 BEL 或 ST(ESC \)
        let mut j = i + 4;
        let mut end: Option<(usize, usize)> = None;
        while j < buf.len() {
            if buf[j] == 0x07 {
                end = Some((j, 1));
                break;
            }
            if buf[j] == 0x1b {
                if j + 1 >= buf.len() {
                    break;
                }
                if buf[j + 1] == b'\\' {
                    end = Some((j, 2));
                    break;
                }
            }
            j += 1;
        }

        match end {
            Some((p, len)) => {
                // 同一批里可能有多次上报（如连续执行多条命令），取最新的一次
                if let Some(dir) = parse_osc7(&buf[i + 4..p]) {
                    cwd = Some(dir);
                }
                i = p + len;
            }
            // 序列不完整：剩下的留到下一批
            None => break,
        }
    }

    carry.extend_from_slice(&buf[i..]);
    if carry.len() > 8192 {
        // 防御：异常数据不要无限增长
        out.append(carry);
    }
    (out, cwd)
}

fn parse_osc7(payload: &[u8]) -> Option<String> {
    let s = String::from_utf8_lossy(payload);
    let rest = s.strip_prefix("file://")?;
    // 跳过 host（可能为空）
    let idx = rest.find('/')?;
    let path = &rest[idx..];
    Some(percent_decode(path))
}

fn percent_decode(s: &str) -> String {
    if !s.contains('%') {
        return s.to_string();
    }
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).ok();
            if let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

// ---------------------------------------------------------------- 递归删除

/// 递归删除只需要四个动作：判断是不是目录、列子项、删文件、删空目录。
/// 抽成 trait 是为了能用内存假文件系统把后序遍历真正跑一遍（见文末单测）。
trait TreeFs {
    fn is_dir(&self, path: &Path) -> Result<bool, String>;
    fn children(&self, path: &Path) -> Result<Vec<PathBuf>, String>;
    fn unlink(&self, path: &Path) -> Result<(), String>;
    fn rmdir(&self, path: &Path) -> Result<(), String>;
}

/// SFTP 版的四个动作。用 `lstat` 判断类型：符号链接按文件 unlink，
/// 不会跟着链接钻进别的目录里删东西。
struct SftpTree<'a>(&'a Sftp);

impl TreeFs for SftpTree<'_> {
    fn is_dir(&self, path: &Path) -> Result<bool, String> {
        let st = self.0.lstat(path).map_err(|e| e.to_string())?;
        Ok(st.perm.unwrap_or(0) & 0o170000 == 0o040000)
    }

    fn children(&self, path: &Path) -> Result<Vec<PathBuf>, String> {
        let items = self.0.readdir(path).map_err(|e| e.to_string())?;
        Ok(items
            .into_iter()
            .map(|(p, _)| p)
            .filter(|p| {
                // 个别服务器会把 . / .. 也列出来
                !matches!(
                    p.file_name().map(|n| n.to_string_lossy().to_string()).as_deref(),
                    Some(".") | Some("..")
                )
            })
            .collect())
    }

    fn unlink(&self, path: &Path) -> Result<(), String> {
        self.0.unlink(path).map(|_| ()).map_err(|e| e.to_string())
    }

    fn rmdir(&self, path: &Path) -> Result<(), String> {
        self.0.rmdir(path).map(|_| ()).map_err(|e| e.to_string())
    }
}

/// 递归删除一个条目，返回连带删掉的条目数（文件 + 目录）。
///
/// 以前对目录直接 `rmdir`，而 SFTP 的 RMDIR 只对**空目录**有效：上传一个
/// 文件夹后想删掉，服务器只回一个笼统的 `SFTP(4) failure`，看着就是
/// 「删不掉，也没说为什么」。这里自己后序遍历：先删子项，最后删空目录。
///
/// 某个子项删不掉时保留父目录（rmdir 必然失败），只记一条失败原因，不重复报错。
fn rm_tree<F: TreeFs>(fs: &F, path: &Path, depth: usize, fails: &mut Vec<String>) -> usize {
    let name = util::basename(&path.to_string_lossy());
    if depth > 64 {
        fails.push(format!("{name}：目录层级超过 64 层，可能是指向自身的符号链接"));
        return 0;
    }
    let is_dir = match fs.is_dir(path) {
        Ok(v) => v,
        Err(e) => {
            fails.push(format!("{name}（{e}）"));
            return 0;
        }
    };
    if !is_dir {
        return match fs.unlink(path) {
            Ok(()) => 1,
            Err(e) => {
                fails.push(format!("{name}（{e}）"));
                0
            }
        };
    }

    let kids = match fs.children(path) {
        Ok(v) => v,
        Err(e) => {
            // 列不出内容就没法清空，父目录也会跟着删不掉
            fails.push(format!("{name}（无法列出目录内容：{e}）"));
            return 0;
        }
    };
    let mut n = 0usize;
    let mut child_failed = false;
    for kid in kids {
        let before = fails.len();
        n += rm_tree(fs, &kid, depth + 1, fails);
        if fails.len() > before {
            child_failed = true;
        }
    }
    if child_failed {
        // 里面还有删不掉的，rmdir 必然失败，别再叠一条噪音
        return n;
    }
    match fs.rmdir(path) {
        Ok(()) => n + 1,
        Err(e) => {
            fails.push(format!("{name}（{e}）"));
            n
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_init_script_removes_itself_from_history() {
        let s = shell_init_script(true);
        assert!(s.starts_with(' '), "前置空格保留，兼容 ignoreboth");
        assert!(s.contains("PROMPT_COMMAND="), "OSC 7 仍要注入");
        assert!(s.contains("menu-complete"), "Tab 绑定仍要注入");
        assert!(s.contains("history -d \"$HISTCMD\""), "必须自清历史");
        assert!(s.contains("033]7;file://"), "自清前要确认最后一条是本行");
        // 只删自己，不是无条件 history -d（否则会误删用户上一条命令）
        assert!(s.contains("case \"$(history 1"));
    }

    #[test]
    fn shell_init_script_cleans_history_even_without_tab_binding() {
        let s = shell_init_script(false);
        assert!(!s.contains("menu-complete"));
        assert!(s.contains("PROMPT_COMMAND="));
        assert!(s.contains("history -d \"$HISTCMD\""));
    }

    #[test]
    fn osc7_is_stripped_and_parsed() {
        let mut carry = Vec::new();
        let (out, cwd) = split_osc7(&mut carry, b"hi\x1b]7;file://host/tmp/a\x07there");
        assert_eq!(out, b"hithere".to_vec());
        assert_eq!(cwd.as_deref(), Some("/tmp/a"));
        assert!(carry.is_empty());
    }

    #[test]
    fn osc7_across_chunks() {
        let mut carry = Vec::new();
        let (out, cwd) = split_osc7(&mut carry, b"abc\x1b]7;file://h/");
        assert_eq!(out, b"abc".to_vec(), "不完整序列不应显示");
        assert!(cwd.is_none());

        let (out2, cwd2) = split_osc7(&mut carry, b"var/log\x1b\\def");
        assert_eq!(out2, b"def".to_vec());
        assert_eq!(cwd2.as_deref(), Some("/var/log"));
    }

    #[test]
    fn osc7_percent_decoded() {
        let mut carry = Vec::new();
        let (_, cwd) = split_osc7(&mut carry, "\x1b]7;file://h/tmp/中文 目录\x07".as_bytes());
        assert_eq!(cwd.as_deref(), Some("/tmp/中文 目录"));

        let mut carry = Vec::new();
        let (_, cwd) = split_osc7(&mut carry, b"\x1b]7;file://h/a%20b%2Fc\x07");
        assert_eq!(cwd.as_deref(), Some("/a b/c"));
    }

    pub(super) fn dir_has(evs: &[Ev], name: &str) -> bool {
        evs.iter().any(|e| match e {
            Ev::Dir { entries, .. } => entries.iter().any(|x| x.name == name),
            _ => false,
        })
    }

    pub(super) fn last_dir(evs: &[Ev]) -> Option<String> {
        evs.iter().rev().find_map(|e| match e {
            Ev::Dir { path, .. } => Some(path.clone()),
            _ => None,
        })
    }

    pub(super) struct Harness {
        pub c: Client,
        pub buf: Vec<Ev>,
    }

    impl Harness {
        pub fn wait<F: Fn(&[Ev]) -> bool>(&mut self, pred: F, ms: u64) -> bool {
            let start = std::time::Instant::now();
            while start.elapsed() < Duration::from_millis(ms) {
                for ev in self.c.drain() {
                    self.buf.push(ev);
                }
                if pred(&self.buf) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            false
        }
    }

    /// 在线编辑端到端验证（需要真实服务器）：
    /// cargo test --release sftp_edit_roundtrip -- --ignored --nocapture
    /// 只会在 /tmp 下建一个临时文本文件，跑完删掉。
    #[test]
    #[ignore]
    fn sftp_edit_roundtrip() {
        let host = std::env::var("TERMIX_TEST_HOST").unwrap_or_else(|_| "10.19.23.100".into());
        let user = std::env::var("TERMIX_TEST_USER").unwrap_or_else(|_| "MrZhang".into());
        let pass = std::env::var("TERMIX_TEST_PASS").unwrap_or_else(|_| "123456".into());
        let remote = format!("/tmp/termix_edit_{}.txt", std::process::id());
        let want_path = remote.clone();

        let mut h = Harness {
            c: Client::spawn(Config {
                host,
                port: 22,
                user,
                pass,
                cols: 100,
                rows: 30,
                quiet_tab: false,
            }),
            buf: Vec::new(),
        };
        assert!(h.wait(|evs| evs.iter().any(|e| matches!(e, Ev::State(State::Connected { .. }))), 15000), "连不上服务器");

        // 写回（文件原本不存在，走 create → rename 覆盖分支）
        h.c.send(Cmd::WriteFile {
            remote: remote.clone(),
            bytes: b"hello from termix editor\n".to_vec(),
        });
        assert!(
            h.wait(
                |evs| evs.iter().any(|e| matches!(
                    e,
                    Ev::FileSaved { remote: r, error: None } if r == &want_path
                )),
                15000
            ),
            "写回服务器失败"
        );

        // 再读回来，内容必须一致
        let want = "hello from termix editor\n".to_string();
        h.c.send(Cmd::ReadFile(remote.clone()));
        assert!(
            h.wait(
                |evs| evs.iter().any(|e| matches!(
                    e,
                    Ev::FileContent { remote: r, text, error: None }
                        if r == &want_path && text == &want
                )),
                15000
            ),
            "读回来的内容不一致"
        );

        h.c.send(Cmd::Delete(vec![remote]));
        h.c.send(Cmd::Disconnect);
        println!("edit roundtrip ok");
    }

    /// 真实服务器端到端测试：cargo test -- --ignored --nocapture
    #[test]
    #[ignore]
    fn sftp_roundtrip() {
        let host = std::env::var("TERMIX_TEST_HOST").unwrap_or_else(|_| "10.19.23.100".into());
        let user = std::env::var("TERMIX_TEST_USER").unwrap_or_else(|_| "MrZhang".into());
        let pass = std::env::var("TERMIX_TEST_PASS").unwrap_or_else(|_| "123456".into());

        let mut h = Harness {
            c: Client::spawn(Config {
                host,
                port: 22,
                user,
                pass,
                cols: 100,
                rows: 30,
                quiet_tab: false,
            }),
            buf: Vec::new(),
        };

        assert!(
            h.wait(|evs| evs.iter().any(|e| matches!(e, Ev::Dir { .. })), 15000),
            "首次列目录超时"
        );
        let home = last_dir(&h.buf).unwrap();
        println!("已连接，主目录 {home}");
        assert!(
            h.buf.iter().any(|e| matches!(e, Ev::State(State::Connected { .. }))),
            "未收到连接成功事件"
        );

        let dir = format!("/tmp/termix_rs_{}", std::process::id());
        let base = dir.rsplit('/').next().unwrap().to_string();
        h.c.send(Cmd::Mkdir(dir.clone()));
        std::thread::sleep(Duration::from_millis(600));
        h.c.send(Cmd::List("/tmp".into()));
        assert!(h.wait(|evs| last_dir(evs).as_deref() == Some("/tmp") && dir_has(evs, &base), 8000), "新建文件夹失败");
        println!("mkdir ok: {dir}");

        h.c.send(Cmd::List(dir.clone()));
        assert!(
            h.wait(|evs| last_dir(evs).as_deref() == Some(dir.as_str()), 8000),
            "进入目录失败"
        );

        let local = std::env::temp_dir().join("termix_rs_upload.txt");
        let payload = format!("termix rust upload {}\n", std::process::id());
        std::fs::write(&local, &payload).unwrap();
        h.c.send(Cmd::Upload { paths: vec![local.clone()], mode: ConflictMode::Overwrite, ask_id: 0 });
        assert!(h.wait(|evs| dir_has(evs, "termix_rs_upload.txt"), 15000), "上传失败");
        println!("upload ok");

        let back = std::env::temp_dir().join("termix_rs_download.txt");
        h.buf.clear();
        h.c.send(Cmd::Download {
            remote: format!("{dir}/termix_rs_upload.txt"),
            local: back.clone(),
            tag: None,
            mode: ConflictMode::Overwrite,
            ask_id: 0,
        });
        let done_ok = h.wait(
            |evs| {
                evs.iter().rev().find_map(|e| match e {
                    Ev::Progress { done: true, error, name, .. } if name.contains("upload") => {
                        Some(error.is_none())
                    }
                    _ => None,
                }).unwrap_or(false)
            },
            15000,
        );
        if !done_ok {
            for e in h.buf.iter() {
                if let Ev::Progress { name, done, error, .. } = e {
                    println!("  progress: {name} done={done} err={error:?}");
                }
            }
        }
        assert!(done_ok, "下载失败");
        assert_eq!(std::fs::read_to_string(&back).unwrap(), payload, "下载内容不一致");
        println!("download ok");

        h.c.send(Cmd::Rename {
            from: format!("{dir}/termix_rs_upload.txt"),
            to: format!("{dir}/renamed.txt"),
        });
        assert!(h.wait(|evs| dir_has(evs, "renamed.txt"), 8000), "重命名失败");
        println!("rename ok");

        h.c.send(Cmd::Delete(vec![format!("{dir}/renamed.txt"), dir.clone()]));
        std::thread::sleep(Duration::from_millis(800));
        h.c.send(Cmd::List("/tmp".into()));
        assert!(
            h.wait(|evs| last_dir(evs).as_deref() == Some("/tmp") && !dir_has(evs, &base), 10000),
            "删除失败"
        );
        println!("delete ok");

        let _ = std::fs::remove_file(local);
        let _ = std::fs::remove_file(back);
        h.c.send(Cmd::Disconnect);
    }
    /// 同名文件三种处理方式：Ask 只报不下手、Skip 保持原内容、Overwrite 覆盖
    #[test]
    #[ignore]
    fn upload_conflict_modes() {
        let host = std::env::var("TERMIX_TEST_HOST").unwrap_or_else(|_| "10.19.23.100".into());
        let user = std::env::var("TERMIX_TEST_USER").unwrap_or_else(|_| "MrZhang".into());
        let pass = std::env::var("TERMIX_TEST_PASS").unwrap_or_else(|_| "123456".into());

        let mut h = Harness {
            c: Client::spawn(Config {
                host,
                port: 22,
                user,
                pass,
                cols: 100,
                rows: 30,
                quiet_tab: false,
            }),
            buf: Vec::new(),
        };
        assert!(
            h.wait(|evs| evs.iter().any(|e| matches!(e, Ev::State(State::Connected { .. }))), 20000),
            "连接超时"
        );

        let dir = format!("/tmp/termix_cf_{}", std::process::id());
        h.c.send(Cmd::Mkdir(dir.clone()));
        std::thread::sleep(Duration::from_millis(800));
        h.c.send(Cmd::List(dir.clone()));
        assert!(h.wait(|evs| last_dir(evs).as_deref() == Some(dir.as_str()), 8000));

        // 只看"名字包含 needle 的最后一条进度事件"
        let done = |evs: &[Ev], needle: &str| -> Option<bool> {
            evs.iter().rev().find_map(|e| match e {
                Ev::Progress { name, done, .. } if name.contains(needle) => Some(*done),
                _ => None,
            })
        };

        let local = std::env::temp_dir().join(format!("termix_cf_{}.txt", std::process::id()));
        let name = local.file_name().unwrap().to_string_lossy().to_string();
        let remote = format!("{dir}/{name}");

        // 1) 首次上传（无同名）→ 正常传完
        std::fs::write(&local, "AAA").unwrap();
        h.c.send(Cmd::Upload {
            paths: vec![local.clone()],
            mode: ConflictMode::Ask,
            ask_id: 11,
        });
        assert!(
            h.wait(|evs| done(evs, &name) == Some(true), 20000),
            "首次上传失败"
        );
        println!("首次上传 OK");

        // 2) 再传一次 Ask → 只回冲突事件，不传
        let n0 = h.buf.len();
        h.c.send(Cmd::Upload {
            paths: vec![local.clone()],
            mode: ConflictMode::Ask,
            ask_id: 22,
        });
        assert!(
            h.wait(
                |evs| evs[n0..]
                    .iter()
                    .any(|e| matches!(e, Ev::Conflict { ask_id: 22, total, .. } if *total == 1)),
                20000
            ),
            "没有检测到同名冲突"
        );
        println!("冲突检测 OK");

        // 3) Skip：本地改成 BBB，远端应仍是 AAA
        std::fs::write(&local, "BBB").unwrap();
        let n1 = h.buf.len();
        h.c.send(Cmd::Upload {
            paths: vec![local.clone()],
            mode: ConflictMode::Skip,
            ask_id: 0,
        });
        assert!(
            h.wait(
                |evs| evs[n1..].iter().any(|e| matches!(e, Ev::Toast { msg, .. } if msg.contains("跳过"))),
                20000
            ),
            "跳过没有提示"
        );
        let back = std::env::temp_dir().join(format!("termix_cf_back_{}.txt", std::process::id()));
        h.c.send(Cmd::Download {
            remote: remote.clone(),
            local: back.clone(),
            tag: None,
            mode: ConflictMode::Overwrite,
            ask_id: 0,
        });
        assert!(
            h.wait(|evs| done(evs, "termix_cf_back") == Some(true), 20000)
                || h.wait(|_evs| std::fs::metadata(&back).is_ok(), 2000),
            "回读失败"
        );
        std::thread::sleep(Duration::from_millis(400));
        let got = std::fs::read_to_string(&back).unwrap_or_default();
        assert_eq!(got.trim(), "AAA", "跳过时远端内容被改动了");
        println!("跳过 OK（远端仍是 AAA）");

        // 4) Overwrite：远端应变成 BBB
        h.c.send(Cmd::Upload {
            paths: vec![local.clone()],
            mode: ConflictMode::Overwrite,
            ask_id: 0,
        });
        assert!(
            h.wait(|evs| done(evs, &name) == Some(true), 20000),
            "覆盖上传失败"
        );
        std::thread::sleep(Duration::from_millis(500));
        let _ = std::fs::remove_file(&back);
        h.c.send(Cmd::Download {
            remote: remote.clone(),
            local: back.clone(),
            tag: None,
            mode: ConflictMode::Overwrite,
            ask_id: 0,
        });
        h.wait(|_| false, 2500);
        let got2 = std::fs::read_to_string(&back).unwrap_or_default();
        assert_eq!(got2.trim(), "BBB", "覆盖后内容不对");
        println!("覆盖 OK（远端变成 BBB）");

        // 清理
        h.c.send(Cmd::Delete(vec![remote.clone()]));
        std::thread::sleep(Duration::from_millis(600));
        h.c.send(Cmd::List("/tmp".into()));
        std::thread::sleep(Duration::from_millis(400));
        h.c.send(Cmd::Input(format!("rmdir {dir}\n").into_bytes()));
        std::thread::sleep(Duration::from_millis(400));
        let _ = std::fs::remove_file(&local);
        let _ = std::fs::remove_file(&back);
        println!("清理完成");
    }

}

#[cfg(test)]
mod dir_tests {
    use super::*;
    use std::path::PathBuf;

    fn wait(h: &mut tests::Harness, pred: impl Fn(&[Ev]) -> bool, ms: u64) -> bool {
        h.wait(pred, ms)
    }

    fn progress_done(evs: &[Ev], needle: &str) -> Option<bool> {
        evs.iter().rev().find_map(|e| match e {
            Ev::Progress {
                done: true,
                error,
                name,
                ..
            } if name.contains(needle) => Some(error.is_none()),
            _ => None,
        })
    }

    /// 目录上传 / 下载：整棵树建目录、逐文件传、内容逐字节一致
    #[test]
    #[ignore]
    fn sftp_dir_roundtrip() {
        let host = std::env::var("TERMIX_TEST_HOST").unwrap_or_else(|_| "10.19.23.100".into());
        let user = std::env::var("TERMIX_TEST_USER").unwrap_or_else(|_| "MrZhang".into());
        let pass = std::env::var("TERMIX_TEST_PASS").unwrap_or_else(|_| "123456".into());

        let mut h = tests::Harness {
            c: Client::spawn(Config {
                host,
                port: 22,
                user,
                pass,
                cols: 100,
                rows: 30,
                quiet_tab: false,
            }),
            buf: Vec::new(),
        };
        assert!(
            h.wait(|evs| evs.iter().any(|e| matches!(e, Ev::Dir { .. })), 15000),
            "首次列目录超时"
        );

        // 本地造一棵树：两级子目录 + 空目录 + 中文名
        let tag = std::process::id().to_string();
        let root = std::env::temp_dir().join(format!("termix_dir_{tag}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub/deep")).unwrap();
        std::fs::create_dir_all(root.join("空目录")).unwrap();
        std::fs::write(root.join("a.txt"), b"alpha\n").unwrap();
        std::fs::write(root.join("sub/b.txt"), vec![b'b'; 300_000]).unwrap();
        std::fs::write(root.join("sub/deep/c.txt"), b"deep\n").unwrap();
        let name = format!("termix_dir_{tag}");

        h.c.send(Cmd::List("/tmp".into()));
        let _ = wait(&mut h, |evs| tests::last_dir(evs).as_deref() == Some("/tmp"), 8000);

        h.buf.clear();
        h.c.send(Cmd::Upload { paths: vec![root.clone()], mode: ConflictMode::Overwrite, ask_id: 0 });
        assert!(
            wait(&mut h, |evs| progress_done(evs, &format!("{name}/")) == Some(true), 60000),
            "目录上传失败"
        );
        println!("dir upload ok");

        // 下载回来比对
        let back = std::env::temp_dir().join(format!("termix_dir_back_{tag}"));
        let _ = std::fs::remove_dir_all(&back);
        h.buf.clear();
        h.c.send(Cmd::Download {
            remote: format!("/tmp/{name}"),
            local: back.clone(),
            tag: None,
            mode: ConflictMode::Overwrite,
            ask_id: 0,
        });
        assert!(
            wait(&mut h, |evs| progress_done(evs, &format!("{name}/")) == Some(true), 60000),
            "目录下载失败"
        );
        assert_eq!(
            std::fs::read(back.join("a.txt")).unwrap(),
            b"alpha\n".to_vec(),
            "a.txt 不一致"
        );
        assert_eq!(
            std::fs::read(back.join("sub/b.txt")).unwrap(),
            vec![b'b'; 300_000],
            "sub/b.txt 不一致"
        );
        assert_eq!(
            std::fs::read(back.join("sub/deep/c.txt")).unwrap(),
            b"deep\n".to_vec(),
            "deep/c.txt 不一致"
        );
        assert!(back.join("空目录").is_dir(), "空目录没有建出来");
        println!("dir download ok（内容一致）");

        // 清理：先删文件再删目录
        let dir = format!("/tmp/{name}");
        h.c.send(Cmd::Delete(vec![
            format!("{dir}/a.txt"),
            format!("{dir}/sub/b.txt"),
            format!("{dir}/sub/deep/c.txt"),
            format!("{dir}/sub/deep"),
            format!("{dir}/sub"),
            format!("{dir}/空目录"),
            dir.clone(),
        ]));
        std::thread::sleep(Duration::from_millis(900));
        // 删除是逐条发的，可能还没全删完；清空缓冲后重列几次，别被旧列表骗了
        h.buf.clear();
        let mut gone = false;
        for _ in 0..5 {
            h.buf.clear();
            h.c.send(Cmd::List("/tmp".into()));
            if wait(
                &mut h,
                |evs| tests::last_dir(evs).as_deref() == Some("/tmp") && !tests::dir_has(evs, &name),
                3000,
            ) {
                gone = true;
                break;
            }
        }
        assert!(gone, "目录清理失败");
        println!("dir cleanup ok");

        let _ = std::fs::remove_dir_all(PathBuf::from(&root));
        let _ = std::fs::remove_dir_all(PathBuf::from(&back));
        h.c.send(Cmd::Disconnect);
    }
}

#[cfg(test)]
mod input_tests {
    use super::*;

    #[test]
    #[ignore]
    fn input_roundtrip() {
        let c = Client::spawn(Config {
            host: "10.19.23.100".into(),
            port: 22,
            user: "MrZhang".into(),
            pass: "123456".into(),
            cols: 100,
            rows: 30,
            quiet_tab: false,
        });
        let mut buf = String::new();
        let start = std::time::Instant::now();
        let mut sent = false;
        while start.elapsed() < Duration::from_secs(10) {
            for ev in c.drain() {
                if let Ev::Data(d) = ev {
                    buf.push_str(&String::from_utf8_lossy(&d));
                }
            }
            if !sent && start.elapsed() > Duration::from_millis(1200) {
                c.send(Cmd::Input(b"echo INPUT_MARK_$((6*7))\r".to_vec()));
                sent = true;
                println!("-- sent input --");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        println!("=== 收到的原始数据（末尾）===");
        let tail: String = buf.chars().rev().take(600).collect::<String>().chars().rev().collect();
        println!("{tail:?}");
        assert!(buf.contains("INPUT_MARK_42"), "未收到命令输出");
    }
}

#[cfg(test)]
mod cwd_tests {
    use super::*;

    #[test]
    #[ignore]
    fn cwd_reported() {
        let c = Client::spawn(Config {
            host: "10.19.23.100".into(),
            port: 22,
            user: "MrZhang".into(),
            pass: "123456".into(),
            cols: 100,
            rows: 30,
            quiet_tab: false,
        });
        let start = std::time::Instant::now();
        let mut raw = Vec::new();
        let mut cwds: Vec<String> = Vec::new();
        let mut sent = false;
        while start.elapsed() < Duration::from_secs(9) {
            for ev in c.drain() {
                match ev {
                    Ev::Data(d) => raw.extend_from_slice(&d),
                    Ev::Cwd(p) => cwds.push(p),
                    _ => {}
                }
            }
            if !sent && start.elapsed() > Duration::from_millis(4000) {
                c.send(Cmd::Input(b"cd /tmp\r".to_vec()));
                sent = true;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        let text = String::from_utf8_lossy(&raw).to_string();
        println!("CWD 事件: {cwds:?}");
        println!("原始输出里含 OSC7 序列: {}", text.contains("\u{1b}]7;"));
        println!("--- 终端尾部 ---");
        let tail: String = text.chars().rev().take(300).collect::<String>().chars().rev().collect();
        println!("{tail:?}");
    }

    const STAT_LINE_A: &str = "cpu  0 0 0 1000 0 0 0 0 0 0\ncpu0 0 0 0 1000\nintr 9 9\n";
    const STAT_LINE_B: &str = "cpu  50 0 0 1050 0 0 0 0 0 0\n";

    #[test]
    fn sys_sampler_is_off_by_default_and_resets_when_reenabled() {
        let mut s = SysSampler::default();
        assert!(!s.enabled, "默认不采样，连上服务器也不发远程命令");

        // 假装之前采过一轮、还连着失败过几次
        s.set_enabled(true);
        s.prev = Some(CpuTick { idle: 100, total: 200 });
        s.fails = 3;
        s.unavailable = true;
        s.set_enabled(false);
        assert!(!s.enabled);

        // 再次打开必须清掉旧计数，否则首帧百分比会把停机时间算进去
        s.set_enabled(true);
        assert!(s.enabled);
        assert!(s.prev.is_none(), "重新打开要从第一次采样重新攒 delta");
        assert_eq!(s.fails, 0);
        assert!(!s.unavailable, "重新打开要允许再次上报失败状态");
    }

    #[test]
    fn sys_cpu_reads_aggregate_line_and_delta() {
        let a = parse_cpu(STAT_LINE_A).expect("汇总行应能解析");
        let b = parse_cpu(STAT_LINE_B).expect("第二次采样应能解析");
        assert_eq!(a.total, 1000, "cpu0 单行不能被误当成汇总行");
        assert_eq!(a.idle, 1000);
        assert_eq!(delta_cpu_pct(a, b), Some(50.0));
        // 计数倒退（服务器重启 /proc 计数）时不能算出负数或 >100%
        assert!(delta_cpu_pct(b, a).is_none());
    }

    #[test]
    fn sys_mem_uses_available() {
        let text = format!(
            "{STAT_LINE_A}MemTotal:       16384000 kB\nMemFree:         1000000 kB\nMemAvailable:    4000000 kB\nBuffers:          100000 kB\nCached:           500000 kB\n__TMX_CG__\n"
        );
        let m = parse_mem(&text).unwrap();
        assert!(!m.cgroup);
        assert_eq!(m.total, 16_384_000 * 1024);
        assert_eq!(m.used, (16_384_000 - 4_000_000) * 1024);
    }

    #[test]
    fn sys_mem_falls_back_without_available() {
        let text = format!(
            "{STAT_LINE_A}MemTotal: 1000 kB\nMemFree: 100 kB\nBuffers: 50 kB\nCached: 150 kB\nSwapCached: 999 kB\n__TMX_CG__\n"
        );
        let m = parse_mem(&text).unwrap();
        assert_eq!(m.used, 700 * 1024, "SwapCached 不能混进 Cached");
    }

    #[test]
    fn sys_mem_prefers_cgroup_limit_in_container() {
        let text = format!(
            "{STAT_LINE_A}MemTotal:       16384000 kB\nMemAvailable:    4000000 kB\n__TMX_CG__\n2147483648\n4294967296\n"
        );
        let m = parse_mem(&text).unwrap();
        assert!(m.cgroup);
        assert_eq!(m.used, 2_147_483_648);
        assert_eq!(m.total, 4_294_967_296);
    }

    #[test]
    fn sys_rejects_unlimited_or_missing_data() {
        // cgroup 没限额（memory.max = max）时退回 /proc/meminfo
        let text = format!(
            "{STAT_LINE_A}MemTotal: 1000 kB\nMemAvailable: 400 kB\n__TMX_CG__\n123\nmax\n"
        );
        let m = parse_mem(&text).unwrap();
        assert!(!m.cgroup);
        assert_eq!(m.used, 600 * 1024);

        // 非 Linux（没有 /proc）不能硬凑一份数值出来
        assert!(parse_sys("__TMX_CG__\n").is_none());
        assert!(parse_sys("").is_none());
        assert!(parse_sys("MemTotal: 1000 kB\n").is_none(), "缺 CPU 计数不算有效快照");
    }

    /// 假文件系统：`nodes` 里 value 表示是不是目录；`deny` 里的路径模拟权限不足
    struct FakeFs {
        nodes: std::collections::BTreeMap<PathBuf, bool>,
        deny: std::collections::BTreeSet<PathBuf>,
        log: std::cell::RefCell<Vec<String>>,
    }

    impl FakeFs {
        fn new(items: &[(&str, bool)]) -> Self {
            FakeFs {
                nodes: items
                    .iter()
                    .map(|(p, d)| (PathBuf::from(*p), *d))
                    .collect(),
                deny: std::collections::BTreeSet::new(),
                log: std::cell::RefCell::new(Vec::new()),
            }
        }
        fn refuse(mut self, paths: &[&str]) -> Self {
            self.deny = paths.iter().map(PathBuf::from).collect();
            self
        }
    }

    impl TreeFs for FakeFs {
        fn is_dir(&self, path: &Path) -> Result<bool, String> {
            self.nodes
                .get(path)
                .copied()
                .ok_or_else(|| "no such file".to_string())
        }
        fn children(&self, path: &Path) -> Result<Vec<PathBuf>, String> {
            if self.deny.contains(path) {
                return Err("permission denied".into());
            }
            Ok(self
                .nodes
                .keys()
                .filter(|p| p.parent() == Some(path))
                .cloned()
                .collect())
        }
        fn unlink(&self, path: &Path) -> Result<(), String> {
            if self.deny.contains(path) {
                return Err("permission denied".into());
            }
            self.log.borrow_mut().push(format!("unlink {}", path.display()));
            Ok(())
        }
        fn rmdir(&self, path: &Path) -> Result<(), String> {
            if self.deny.contains(path) {
                return Err("permission denied".into());
            }
            self.log.borrow_mut().push(format!("rmdir {}", path.display()));
            Ok(())
        }
    }

    /// 上传的文件夹删不掉的那个 bug：RMDIR 只能删空目录，必须先清子项
    #[test]
    fn rm_tree_deletes_children_before_the_folder_itself() {
        let fs = FakeFs::new(&[
            ("/home/u/en", true),
            ("/home/u/en/a.txt", false),
            ("/home/u/en/sub", true),
            ("/home/u/en/sub/b.txt", false),
            ("/home/u/en/sub/deep", true),
            ("/home/u/en/sub/deep/c.txt", false),
            ("/home/u/keep.txt", false),
        ]);
        let mut fails = Vec::new();
        let n = rm_tree(&fs, Path::new("/home/u/en"), 0, &mut fails);
        assert!(fails.is_empty(), "不该有失败：{fails:?}");
        assert_eq!(n, 6, "3 个文件 + 3 个目录");

        let log = fs.log.borrow();
        // 后序：所有 unlink 在 rmdir 之前，且父目录排在子目录之后
        let first_rmdir = log
            .iter()
            .position(|s| s.starts_with("rmdir"))
            .expect("应该有 rmdir");
        assert!(
            log[..first_rmdir].iter().all(|s| s.starts_with("unlink")),
            "文件必须全部先删掉：{log:?}"
        );
        let pos = |p: &str| log.iter().position(|s| s.ends_with(p)).unwrap();
        assert!(pos("/home/u/en/sub/deep") < pos("/home/u/en/sub"));
        assert!(pos("/home/u/en/sub") < pos("/home/u/en"));
        // 目标之外的文件一个都不能碰
        assert!(!log.iter().any(|s| s.ends_with("/home/u/keep.txt")));
    }

    /// 某个文件删不掉时：父目录不能强行 rmdir（必然失败），只报一条原因
    #[test]
    fn rm_tree_keeps_parent_when_a_child_fails() {
        let fs = FakeFs::new(&[
            ("/home/u/en", true),
            ("/home/u/en/a.txt", false),
            ("/home/u/en/locked.txt", false),
        ])
        .refuse(&["/home/u/en/locked.txt"]);
        let mut fails = Vec::new();
        let n = rm_tree(&fs, Path::new("/home/u/en"), 0, &mut fails);
        assert_eq!(n, 1, "只删掉了 a.txt");
        assert_eq!(fails.len(), 1, "不该为父目录再叠一条：{fails:?}");
        assert!(fails[0].contains("locked.txt"));
        let log = fs.log.borrow();
        assert!(
            !log.iter().any(|s| s.ends_with("/home/u/en")),
            "父目录不该被 rmdir"
        );
    }

    /// 列不出目录内容时也要说清是哪一层，并且不误删任何东西
    #[test]
    fn rm_tree_reports_unreadable_folder() {
        let fs = FakeFs::new(&[("/home/u/en", true), ("/home/u/en/sub", true)])
            .refuse(&["/home/u/en/sub"]);
        let mut fails = Vec::new();
        rm_tree(&fs, Path::new("/home/u/en"), 0, &mut fails);
        assert_eq!(fails.len(), 1);
        assert!(fails[0].contains("sub"), "{fails:?}");
        assert!(fs.log.borrow().is_empty(), "什么都没能删");
    }

    /// 符号链接环 / 恶意深目录：超深就停手，别把栈打穿
    #[test]
    fn rm_tree_stops_at_depth_limit() {
        let fs = FakeFs::new(&[("/a/b/c/d", true)]);
        let mut fails = Vec::new();
        rm_tree(&fs, Path::new("/a/b/c/d"), 65, &mut fails);
        assert_eq!(fails.len(), 1);
        assert!(fails[0].contains("64"));
        assert!(fs.log.borrow().is_empty());
    }
}

