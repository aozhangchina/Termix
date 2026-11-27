//! FTP（明文，21 端口）会话工作线程
//!
//! 与 ssh.rs 同构：GUI 只发 Cmd、只收 Ev，协议细节全在这个线程里。
//! 控制连接一次只能跑一条命令，所以传输单独用第二条控制连接、独立线程，
//! 界面在传文件时仍能列目录、切路径、追加队列。
//! 没有 shell，所以 Input/Resize/BindTab 一律忽略；终端区在 FTP 模式下当操作日志用。
//!
//! 支持：PASV/EPSV 被动模式、MLSD（拿类型/大小/时间），老服务器退回 LIST 解析，
//! CWD/PWD/MKD/DELE/RMD/RNFR+RNTO、RETR/STOR 带进度与中断。

use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::sync::Arc;
use std::time::Duration;

use chrono::Local;

use crate::net::{
    CancelGate, Cmd, ConflictItem, ConflictMode, Entry, Ev, FileMeta, Gated, GatePoll, Reporter,
    State, TxKind, dispatch_cmd, request_cancel,
};
use crate::util;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
const CTL_TIMEOUT: Duration = Duration::from_secs(30);
/// 传输缓冲：和数据通道读大小一致，128KB 在千兆内网/公网都够用
const BUF: usize = 128 * 1024;

/* --------------------------- 操作日志 --------------------------- */
//
// FTP 没有 shell，终端区就是消息日志。对照 FileZilla 的消息日志面板：
//   [时间] 命令  发送的 FTP 命令（PASSWORD 打码）
//   [时间] 响应  服务器原始响应行（按响应码着色）
//   [时间] 状态 / 传输 / 错误  用户看得懂的操作摘要
// 协议级明细（命令/响应/调试）可在工具栏切到「简要」隐藏，状态与错误始终保留。

#[derive(Clone, Copy)]
enum LogKind {
    Cmd,
    Reply,
    Status,
    Transfer,
    Error,
    Debug,
}

impl LogKind {
    fn label(self) -> &'static str {
        match self {
            LogKind::Cmd => "命令",
            LogKind::Reply => "响应",
            LogKind::Status => "状态",
            LogKind::Transfer => "传输",
            LogKind::Error => "错误",
            LogKind::Debug => "调试",
        }
    }

    /// 256 色索引：和深色终端底色的对比度都够
    fn color(self, code: u16) -> u8 {
        match self {
            LogKind::Cmd => 111,
            LogKind::Reply if code >= 400 => 203,
            LogKind::Reply => 245,
            LogKind::Status => 75,
            LogKind::Transfer => 214,
            LogKind::Error => 203,
            LogKind::Debug => 66,
        }
    }

    /// 简要模式下仍然保留的类别
    fn always(self) -> bool {
        matches!(self, LogKind::Status | LogKind::Transfer | LogKind::Error)
    }
}

/// 服务器响应里可能夹 CR/LF/ESC，直接喂给终端会破坏排版甚至被当成控制序列
fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// 密码绝不进日志：PASS / ACCT 只留动词
fn mask_cmd(line: &str) -> String {
    let verb = line.split_whitespace().next().unwrap_or("");
    if verb.eq_ignore_ascii_case("PASS") || verb.eq_ignore_ascii_case("ACCT") {
        format!("{verb} ******")
    } else {
        line.to_string()
    }
}

fn emit(tx: &Sender<Ev>, verbose: bool, kind: LogKind, code: u16, msg: &str) {
    if !verbose && !kind.always() {
        return;
    }
    let ts = Local::now().format("%H:%M:%S");
    let color = kind.color(code);
    let label = kind.label();
    let text = sanitize(msg);
    let line = format!("\x1b[38;5;244m{ts}\x1b[0m  \x1b[38;5;{color}m{label}\x1b[0m  {text}\r\n");
    let _ = tx.send(Ev::Data(line.into_bytes()));
}

/// 传输摘要里的平均速度
fn speed(bytes: u64, dur: Duration) -> String {
    let secs = dur.as_secs_f64().max(0.001);
    format!("{}/s", util::fmt_size((bytes as f64 / secs) as u64, false))
}

#[derive(Clone)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub pass: String,
}

pub struct Client {
    /// 交互命令（列目录、新建/删除/重命名 …）
    tx: Sender<Cmd>,
    /// 后台传输命令（独立线程 + 第二条控制连接）
    tx_tx: Sender<Cmd>,
    rx: Receiver<Ev>,
    /// 两个线程各用独立的中断标志，避免一方复位屏障影响另一方
    flag_main: Arc<AtomicBool>,
    flag_tx: Arc<AtomicBool>,
    /// 第二条控制连接建不起来时置位：退回交互连接顺序传输
    fallback: Arc<AtomicBool>,
    /// 详细日志开关：UI 线程写、两个 worker 线程读，不用走命令通道
    verbose: Arc<AtomicBool>,
}

impl Client {
    pub fn spawn(cfg: Config) -> Client {
        let (tx_cmd, rx_cmd) = channel::<Cmd>();
        let (tx_txc, rx_txc) = channel::<Cmd>();
        let (tx_ev, rx_ev) = channel::<Ev>();

        let flag_main = Arc::new(AtomicBool::new(false));
        let flag_tx = Arc::new(AtomicBool::new(false));
        let fallback = Arc::new(AtomicBool::new(false));
        let verbose = Arc::new(AtomicBool::new(true));

        let cfg_main = cfg.clone();
        let ev_main = tx_ev.clone();
        let gate_main = CancelGate::new(flag_main.clone());
        let verbose_main = verbose.clone();
        std::thread::Builder::new()
            .name("termix-ftp".into())
            .spawn(move || worker(cfg_main, rx_cmd, ev_main, gate_main, verbose_main))
            .ok();

        let gate_tx = CancelGate::new(flag_tx.clone());
        let tx_verbose = verbose.clone();
        let fb = fallback.clone();
        let main_sender = tx_cmd.clone();
        std::thread::Builder::new()
            .name("termix-ftp-transfer".into())
            .spawn(move || {
                transfer_worker(cfg, rx_txc, tx_ev, gate_tx, main_sender, fb, tx_verbose)
            })
            .ok();

        Client {
            tx: tx_cmd,
            tx_tx: tx_txc,
            rx: rx_ev,
            flag_main,
            flag_tx,
            fallback,
            verbose,
        }
    }

    /// 切换「详细 / 简要」：立即生效，不需要重连
    pub fn set_verbose(&self, on: bool) {
        self.verbose.store(on, Ordering::Relaxed);
    }

    /// 供测试 / UI 状态同步读取；正式界面以 App::ftp_verbose 为准
    #[allow(dead_code)]
    pub fn verbose(&self) -> bool {
        self.verbose.load(Ordering::Relaxed)
    }

    pub fn send(&self, cmd: Cmd) {
        dispatch_cmd(
            cmd,
            self.fallback.load(Ordering::SeqCst),
            &self.tx,
            &self.tx_tx,
        );
    }

    /// 中断传输：两个标志都置位（当前文件立刻停），两条队列各放一道屏障，
    /// 正常模式由传输线程丢弃排队任务，回退模式由交互线程兜底。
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

/* --------------------------- 控制通道 --------------------------- */

struct Reply {
    code: u16,
    text: String,
}

impl Reply {
    fn ok(&self) -> bool {
        self.code < 400
    }
}

struct Ctl {
    w: TcpStream,
    r: BufReader<TcpStream>,
    host: String,
    /// 每条命令/响应直接送终端，不经过 worker，保证顺序和真实交互一致
    tx: Sender<Ev>,
    verbose: Arc<AtomicBool>,
}

impl Ctl {
    fn open(
        cfg: &Config,
        tx: &Sender<Ev>,
        verbose: Arc<AtomicBool>,
    ) -> Result<(Ctl, String), String> {
        let v = verbose.load(Ordering::Relaxed);
        emit(
            tx,
            v,
            LogKind::Status,
            0,
            &format!("正在连接 {}:{} …", cfg.host, cfg.port),
        );
        let s = connect_any(&cfg.host, cfg.port)?;
        let addr = s.peer_addr().map_err(|e| format!("连接异常：{e}"))?;
        emit(
            tx,
            v,
            LogKind::Status,
            0,
            &format!("已建立控制连接 {}", addr),
        );
        s.set_nodelay(true).ok();
        s.set_read_timeout(Some(CTL_TIMEOUT)).ok();
        s.set_write_timeout(Some(CTL_TIMEOUT)).ok();
        let rd = s.try_clone().map_err(|e| format!("初始化连接失败：{e}"))?;
        let mut ctl = Ctl {
            w: s,
            r: BufReader::new(rd),
            host: addr.ip().to_string(),
            tx: tx.clone(),
            verbose: verbose.clone(),
        };

        let banner = ctl.read_reply()?;
        if banner.code != 220 {
            return Err(format!("服务器拒绝连接：{} {}", banner.code, banner.text));
        }

        let u = ctl.cmd(&format!("USER {}", cfg.user))?;
        match u.code {
            230 => {}
            331 => {
                let p = ctl.cmd(&format!("PASS {}", cfg.pass))?;
                if p.code != 230 {
                    return Err(format!("登录失败：{}", p.text.trim()));
                }
            }
            332 => return Err("服务器要求 ACCT 账户信息，暂不支持".into()),
            _ => return Err(format!("登录失败：{}", u.text.trim())),
        }
        emit(
            tx,
            v,
            LogKind::Status,
            0,
            &format!("用户 {} 已登录", cfg.user),
        );

        // 二进制模式；UTF8 有的服务器不认（504），忽略即可
        let _ = ctl.cmd("TYPE I");
        let _ = ctl.cmd("OPTS UTF8 ON");

        let home = ctl.pwd().unwrap_or_else(|_| "/".to_string());
        emit(tx, v, LogKind::Status, 0, &format!("主目录 {home}"));
        Ok((ctl, home))
    }

    fn verbose(&self) -> bool {
        self.verbose.load(Ordering::Relaxed)
    }

    fn note(&self, kind: LogKind, msg: &str) {
        emit(&self.tx, self.verbose(), kind, 0, msg);
    }

    fn read_reply(&mut self) -> Result<Reply, String> {
        let mut text = String::new();
        let mut multi: Option<u16> = None;
        loop {
            let mut raw = Vec::new();
            let n = self
                .r
                .read_until(b'\n', &mut raw)
                .map_err(|e| format!("读取响应失败：{e}"))?;
            if n == 0 {
                return Err("服务器关闭了连接".into());
            }
            let line = String::from_utf8_lossy(&raw)
                .trim_end_matches(['\r', '\n'])
                .to_string();
            let bytes = line.as_bytes();
            let code: u16 = if bytes.len() >= 3 && bytes[..3].iter().all(|b| b.is_ascii_digit()) {
                line[..3].parse().unwrap_or(0)
            } else {
                0
            };
            // 把服务器原始响应行写进日志（多行响应的每一行都留着）
            emit(&self.tx, self.verbose(), LogKind::Reply, code, &line);
            if bytes.len() < 3 || !bytes[..3].iter().all(|b| b.is_ascii_digit()) {
                continue;
            }
            // 第 4 个字符是 '-' 表示多行响应的开始
            let sep = bytes.get(3).copied().unwrap_or(b' ');
            let rest = line.get(4..).unwrap_or("").to_string();

            match multi {
                None => {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&rest);
                    if sep == b'-' {
                        multi = Some(code);
                    } else {
                        return Ok(Reply { code, text });
                    }
                }
                Some(c0) => {
                    if code == c0 && sep == b' ' {
                        return Ok(Reply {
                            code: c0,
                            text,
                        });
                    }
                    if !rest.is_empty() {
                        text.push('\n');
                        text.push_str(&rest);
                    }
                }
            }
        }
    }

    fn cmd(&mut self, line: &str) -> Result<Reply, String> {
        let v = self.verbose();
        emit(&self.tx, v, LogKind::Cmd, 0, &mask_cmd(line));
        if let Err(e) = self.w.write_all(format!("{line}\r\n").as_bytes()) {
            let msg = format!("发送命令失败：{e}");
            emit(&self.tx, v, LogKind::Error, 0, &msg);
            return Err(msg);
        }
        self.w.flush().ok();
        self.read_reply()
    }

    fn pwd(&mut self) -> Result<String, String> {
        let r = self.cmd("PWD")?;
        if !r.ok() {
            return Err(format!("PWD 失败：{}", r.text.trim()));
        }
        Ok(parse_quoted(&r.text).unwrap_or_else(|| "/".into()))
    }

    /// 打开被动模式数据连接
    fn data(&mut self) -> Result<TcpStream, String> {
        // 优先 EPSV：只回端口，NAT 后也能用
        if let Ok(r) = self.cmd("EPSV") {
            if r.code == 229 {
                if let Some(port) = parse_epsv(&r.text) {
                    if let Ok(s) = connect_data(&self.host, port) {
                        self.note(
                            LogKind::Debug,
                            &format!("数据连接 {}:{}（EPSV）", self.host, port),
                        );
                        return Ok(s);
                    }
                    self.note(
                        LogKind::Error,
                        &format!("EPSV 端口 {}:{} 连接失败，改用 PASV", self.host, port),
                    );
                }
            }
        }
        let r = self.cmd("PASV")?;
        if r.code != 227 {
            let msg = format!("服务器不支持被动模式：{} {}", r.code, r.text.trim());
            self.note(LogKind::Error, &msg);
            return Err(msg);
        }
        let (h, port) = match parse_pasv(&r.text) {
            Some(v) => v,
            None => {
                self.note(LogKind::Error, "无法解析 PASV 响应");
                return Err("无法解析 PASV 响应".into());
            }
        };
        // 有些服务器在 NAT 后回私网地址，直接用控制连接的对端 IP 更可靠
        let target = if h.is_empty() || is_private_ip(&h) {
            self.host.clone()
        } else {
            h
        };
        let s = connect_data(&target, port)?;
        self.note(
            LogKind::Debug,
            &format!("数据连接 {target}:{port}（PASV）"),
        );
        Ok(s)
    }
}

/// 逐个尝试解析出来的地址（域名常同时有 IPv4/IPv6，不能只看第一个）
fn connect_any(host: &str, port: u16) -> Result<TcpStream, String> {
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("无法解析主机 {host}：{e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("无法解析主机 {host}"));
    }
    let mut last = String::from("连接失败");
    for addr in &addrs {
        match TcpStream::connect_timeout(addr, CONNECT_TIMEOUT) {
            Ok(s) => return Ok(s),
            Err(e) => last = format!("{addr}：{e}"),
        }
    }
    Err(format!("无法连接 {host}:{port}（{last}）"))
}

fn connect_data(host: &str, port: u16) -> Result<TcpStream, String> {
    let s = connect_any(host, port)?;
    s.set_nodelay(true).ok();
    Ok(s)
}

fn is_private_ip(ip: &str) -> bool {
    let p: Vec<&str> = ip.split('.').collect();
    if p.len() != 4 {
        return false;
    }
    let o0 = p[0].parse::<u16>().unwrap_or(0);
    let o1 = p[1].parse::<u16>().unwrap_or(0);
    o0 == 10 || (o0 == 192 && o1 == 168) || (o0 == 172 && (16..=31).contains(&o1)) || o0 == 127
}

/// `257 "/wwwroot" is the current directory` → /wwwroot（`""` 转义成一个引号）
fn parse_quoted(text: &str) -> Option<String> {
    let start = text.find('"')?;
    let mut out = String::new();
    let mut chars = text[start + 1..].chars().peekable();
    while let Some(c) = chars.next() {
        if c == '"' {
            if chars.peek() == Some(&'"') {
                out.push('"');
                chars.next();
                continue;
            }
            return Some(out);
        }
        out.push(c);
    }
    None
}

/// `229 Entering Extended Passive Mode (|||6446|)` → 6446
fn parse_epsv(text: &str) -> Option<u16> {
    let open = text.find('(')?;
    let close = text[open..].find(')')? + open;
    let inner = &text[open + 1..close];
    let delim = inner.chars().next()?;
    let parts: Vec<&str> = inner.split(delim).filter(|s| !s.is_empty()).collect();
    parts.last()?.parse().ok()
}

/// `227 Entering Passive Mode (1,2,3,4,10,20)` → ("1.2.3.4", 2580)
fn parse_pasv(text: &str) -> Option<(String, u16)> {
    let open = text.find('(')?;
    let close = text[open..].find(')')? + open;
    let nums: Vec<u16> = text[open + 1..close]
        .split(',')
        .filter_map(|s| s.trim().parse().ok())
        .collect();
    if nums.len() != 6 {
        return None;
    }
    let ip = format!("{}.{}.{}.{}", nums[0], nums[1], nums[2], nums[3]);
    let port = nums[4] * 256 + nums[5];
    Some((ip, port))
}

/* --------------------------- 目录解析 --------------------------- */

/// MLSD 一行：`type=file;size=6445;modify=20261109062806;UNIX.mode=0644; index.md`
fn parse_mlsd(line: &str) -> Option<Entry> {
    let (facts, name) = line.split_once(' ')?;
    let name = name.trim();
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    let mut is_dir = false;
    let mut size = 0u64;
    let mut mtime = 0i64;
    let mut perm = String::new();
    for f in facts.split(';') {
        let Some((k, v)) = f.split_once('=') else {
            continue;
        };
        match k.to_ascii_lowercase().as_str() {
            "type" => match v {
                "dir" => is_dir = true,
                "cdir" | "pdir" => return None,
                _ => {}
            },
            "size" | "sizd" => size = v.parse().unwrap_or(0),
            "modify" => mtime = parse_stamp(v),
            "unix.mode" => perm = v.to_string(),
            _ => {}
        }
    }
    Some(Entry {
        name: name.to_string(),
        is_dir,
        size,
        mtime,
        perm,
    })
}

/// `20261109062807`（UTC）→ 秒级时间戳
fn parse_stamp(v: &str) -> i64 {
    use chrono::NaiveDateTime;
    NaiveDateTime::parse_from_str(v.trim(), "%Y%m%d%H%M%S")
        .map(|d| d.and_utc().timestamp())
        .unwrap_or(0)
}

/// 老式 LIST 一行：`drwxr-xr-x 20 1002 www 4096 Nov  9 14:28 name`
fn parse_list_line(line: &str) -> Option<Entry> {
    let perm = line.split_whitespace().next()?;
    if perm.len() < 10 {
        return None; // "total 12" 之类
    }
    if !matches!(
        perm.as_bytes()[0],
        b'-' | b'd' | b'l' | b'c' | b'p' | b's'
    ) {
        return None;
    }
    let fields: Vec<&str> = line.split_whitespace().collect();
    if fields.len() < 9 {
        return None;
    }
    let size: u64 = fields[4].parse().unwrap_or(0);
    // 名字可能带空格：取第 8 个字段之后的所有内容
    let name_start = nth_token_end(line, 8)?;
    let name = line[name_start..].trim();
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    let mtime = parse_list_time(fields[5], fields[6], fields[7]).unwrap_or(0);
    Some(Entry {
        name: name.to_string(),
        is_dir: perm.starts_with('d'),
        size,
        mtime,
        perm: perm.to_string(),
    })
}

/// 第 n 个（1 起）空白分隔字段结束的位置
fn nth_token_end(line: &str, n: usize) -> Option<usize> {
    let mut count = 0;
    let mut in_token = false;
    for (i, c) in line.char_indices() {
        if c.is_whitespace() {
            if in_token {
                count += 1;
                in_token = false;
                if count == n {
                    return Some(i);
                }
            }
        } else {
            in_token = true;
        }
    }
    None
}

fn parse_list_time(mon: &str, day: &str, third: &str) -> Option<i64> {
    use chrono::{Datelike, Local, NaiveDate, TimeZone};
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let m = MONTHS
        .iter()
        .position(|x| x.eq_ignore_ascii_case(&mon[..3.min(mon.len())]))?
        as u32
        + 1;
    let d: u32 = day.parse().ok()?;
    if third.contains(':') {
        let mut hm = third.split(':');
        let h: u32 = hm.next()?.parse().ok()?;
        let mi: u32 = hm.next()?.parse().ok()?;
        let now = Local::now();
        let mut year = now.year();
        let date = NaiveDate::from_ymd_opt(year, m, d)?;
        // 服务器给的是“月日时分”，跨年时会显示未来日期 → 退一年
        if date.ordinal() > now.ordinal() + 1 {
            year -= 1;
        }
        let dt = NaiveDate::from_ymd_opt(year, m, d)?.and_hms_opt(h, mi, 0)?;
        Local.from_local_datetime(&dt).single().map(|x| x.timestamp())
    } else {
        let year: i32 = third.parse().ok()?;
        let dt = NaiveDate::from_ymd_opt(year, m, d)?.and_hms_opt(0, 0, 0)?;
        Local.from_local_datetime(&dt).single().map(|x| x.timestamp())
    }
}

/* --------------------------- worker --------------------------- */

fn worker(
    cfg: Config,
    rx: Receiver<Cmd>,
    tx: Sender<Ev>,
    gate: CancelGate,
    verbose: Arc<AtomicBool>,
) {
    let v = || verbose.load(Ordering::Relaxed);
    let mut w = match Worker::connect(&cfg, &tx, verbose.clone()) {
        Ok(w) => w,
        Err(msg) => {
            emit(&tx, v(), LogKind::Error, 0, &format!("连接失败：{msg}"));
            emit(&tx, v(), LogKind::Status, 0, "会话已结束");
            let _ = tx.send(Ev::State(State::Closed { msg }));
            return;
        }
    };
    w.gate = gate;
    w.run(&rx, &tx);
}

/// 后台传输线程：第二条控制连接 + 独立队列。
///
/// FTP 控制连接同一时刻只能跑一条命令，传输期间连列目录都会被协议本身挡住；
/// 用第二条连接后，交互线程继续用原来的连接列目录 / 切路径 / 增删文件，
/// 互不干扰。连接按需建立，失败则整体回退到单连接顺序传输。
fn transfer_worker(
    cfg: Config,
    rx: Receiver<Cmd>,
    tx: Sender<Ev>,
    mut gate: CancelGate,
    main: Sender<Cmd>,
    fallback: Arc<AtomicBool>,
    verbose: Arc<AtomicBool>,
) {
    let v = || verbose.load(Ordering::Relaxed);
    let mut w: Option<Worker> = None;
    // 界面切换目录时由 dispatch_cmd 同步过来。第二条控制连接按需建立，
    // 可能还没连上，先记着，等 Worker 建好再写进它的 cwd。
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
        // 否则传输连接会一直用登录时的 home 拼上传路径，界面里换目录后
        // 拖进来的文件全落到 home，当前目录的同名文件看起来没被覆盖。
        if let Cmd::List(ref path) = cmd {
            synced_cwd = Some(path.clone());
            if let Some(x) = w.as_mut() {
                x.cwd = util::normalize(path, &x.home);
            }
            continue;
        }

        // 先过门闩：中断屏障之后排队的任务不该再触发一次建连
        let cmd = match gate.classify(cmd) {
            Gated::Dropped => continue,
            Gated::Boundary(remaining) => {
                if remaining > 0 {
                    emit(
                        &tx,
                        v(),
                        LogKind::Error,
                        0,
                        &format!("传输已中断：队列中还有 {remaining} 个文件未传输，已一并取消"),
                    );
                }
                let _ = tx.send(Ev::BatchCancelled { remaining });
                continue;
            }
            Gated::Run(c) => c,
        };
        if !cmd.is_transfer() {
            continue;
        }

        if w.is_none() {
            match Ctl::open(&cfg, &tx, verbose.clone()) {
                Ok((ctl, home)) => {
                    emit(
                        &tx,
                        v(),
                        LogKind::Status,
                        0,
                        "后台传输通道已就绪（独立控制连接，传文件时界面仍可操作）",
                    );
                    let cwd = synced_cwd
                        .as_deref()
                        .map(|p| util::normalize(p, &home))
                        .unwrap_or_else(|| home.clone());
                    w = Some(Worker {
                        ctl,
                        cwd,
                        home,
                        gate: CancelGate::new(gate.flag()),
                        verbose: verbose.clone(),
                    });
                }
                Err(e) => {
                    fallback.store(true, Ordering::SeqCst);
                    let msg = format!("后台传输通道建立失败（{e}），已切换到主连接顺序传输");
                    emit(&tx, v(), LogKind::Error, 0, &msg);
                    let _ = tx.send(Ev::Toast { msg, error: true });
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
            } => {
                w.note(
                    &tx,
                    LogKind::Transfer,
                    &format!("开始下载 {remote} → {}", local.display()),
                );
                w.download(&remote, &local, tag, mode, ask_id, &tx);
            }
            Cmd::Upload {
                paths,
                mode,
                ask_id,
            } => {
                w.note(
                    &tx,
                    LogKind::Transfer,
                    &format!("开始上传 {} 项到 {}", paths.len(), w.cwd),
                );
                w.upload_paths(&paths, mode, ask_id, &tx);
                // 界面此刻可能已切到别的目录，让交互线程按它自己的 cwd 刷新
                let _ = main.send(Cmd::Refresh);
            }
            _ => {}
        }
    }
    // 显式 QUIT，别让第二条控制连接挂着等服务器超时
    if let Some(w) = &mut w {
        let _ = w.ctl.cmd("QUIT");
    }
}

struct Worker {
    ctl: Ctl,
    home: String,
    cwd: String,
    /// 传输门闩：标志与 Client 共用同一个原子量，另负责丢弃排队中的传输命令
    gate: CancelGate,
    verbose: Arc<AtomicBool>,
}

enum TxFail {
    Cancel,
    Err(String),
}

impl Worker {
    fn note(&self, tx: &Sender<Ev>, kind: LogKind, msg: &str) {
        emit(tx, self.verbose.load(Ordering::Relaxed), kind, 0, msg);
    }

    fn connect(cfg: &Config, tx: &Sender<Ev>, verbose: Arc<AtomicBool>) -> Result<Worker, String> {
        let _ = tx.send(Ev::State(State::Connecting));
        let (ctl, home) = Ctl::open(cfg, tx, verbose.clone()).map_err(|e| {
            emit(
                tx,
                verbose.load(Ordering::Relaxed),
                LogKind::Error,
                0,
                &format!("连接失败：{e}"),
            );
            e
        })?;
        let _ = tx.send(Ev::State(State::Connected { home: home.clone() }));
        emit(
            tx,
            verbose.load(Ordering::Relaxed),
            LogKind::Status,
            0,
            &format!(
                "FTP 会话已建立 {}@{}:{}，终端显示操作日志（工具栏可切换详细/简要）",
                cfg.user, cfg.host, cfg.port
            ),
        );
        Ok(Worker {
            ctl,
            cwd: home.clone(),
            home,
            gate: CancelGate::default(),
            verbose,
        })
    }

    fn run(&mut self, rx: &Receiver<Cmd>, tx: &Sender<Ev>) {
        let home = self.home.clone();
        self.list(&home, tx);

        loop {
            // 先把队列排空：中断屏障之前排队、还没开始传的文件要全部丢掉。
            // 一次只 recv_timeout 一条也行，但队列长时逐条走 45 秒分支不划算。
            match self.gate.poll(rx) {
                GatePoll::Item(gated) => {
                    if !self.apply_gated(gated, tx) {
                        return;
                    }
                    continue;
                }
                GatePoll::Empty => {}
                GatePoll::Closed => {
                    self.note(tx, LogKind::Status, "命令通道已关闭，会话结束");
                    return;
                }
            }

            // 45 秒没命令就发个 NOOP：Pure-FTPd 空闲 15 分钟会踢人
            match rx.recv_timeout(Duration::from_secs(45)) {
                Ok(cmd) => {
                    let gated = self.gate.classify(cmd);
                    if !self.apply_gated(gated, tx) {
                        return;
                    }
                }
                Err(RecvTimeoutError::Timeout) => match self.ctl.cmd("NOOP") {
                    Ok(r) if r.ok() => self.note(tx, LogKind::Debug, "空闲保活 NOOP，连接正常"),
                    _ => {
                        self.note(tx, LogKind::Error, "空闲保活失败，FTP 连接已断开");
                        let _ = tx.send(Ev::State(State::Closed {
                            msg: "FTP 连接已断开".into(),
                        }));
                        return;
                    }
                },
                Err(RecvTimeoutError::Disconnected) => {
                    self.note(tx, LogKind::Status, "命令通道已关闭，会话结束");
                    return;
                }
            }
        }
    }

    /// 处理取消门闩的判决；返回 false 表示 worker 结束
    fn apply_gated(&mut self, gated: Gated, tx: &Sender<Ev>) -> bool {
        match gated {
            Gated::Run(cmd) => self.handle(cmd, tx),
            Gated::Dropped => true,
            Gated::Boundary(remaining) => {
                if remaining > 0 {
                    self.note(
                        tx,
                        LogKind::Error,
                        &format!("传输已中断：队列中还有 {remaining} 个文件未传输，已一并取消"),
                    );
                }
                let _ = tx.send(Ev::BatchCancelled { remaining });
                true
            }
        }
    }

    /// 返回 false 表示 worker 结束
    fn handle(&mut self, cmd: Cmd, tx: &Sender<Ev>) -> bool {
        match cmd {
            Cmd::Disconnect => {
                self.note(tx, LogKind::Status, "正在断开 FTP 连接 …");
                let _ = self.ctl.cmd("QUIT");
                self.note(tx, LogKind::Status, "已断开连接");
                let _ = tx.send(Ev::State(State::Closed {
                    msg: "已断开连接".into(),
                }));
                false
            }
            Cmd::List(path) => {
                let target = util::normalize(&path, &self.home);
                self.note(tx, LogKind::Status, &format!("列目录 {target}"));
                self.list(&target, tx);
                true
            }
            Cmd::Refresh => {
                // 后台传输完成后刷新：按当前 cwd，不覆盖界面已切换的目录
                let cwd = self.cwd.clone();
                self.list(&cwd, tx);
                true
            }
            Cmd::Mkdir(path) => {
                let target = util::normalize(&path, &self.home);
                self.note(tx, LogKind::Status, &format!("新建文件夹 {target}"));
                match self.ctl.cmd(&format!("MKD {target}")) {
                    Ok(r) if r.ok() => {
                        self.note(tx, LogKind::Status, &format!("已创建 {target}"));
                        let _ = tx.send(Ev::Toast {
                            msg: format!("已创建 {}", util::basename(&target)),
                            error: false,
                        });
                    }
                    Ok(r) => {
                        let msg = format!("新建文件夹失败：{}", r.text.trim());
                        self.note(tx, LogKind::Error, &msg);
                        let _ = tx.send(Ev::Toast {
                            msg,
                            error: true,
                        });
                    }
                    Err(e) => {
                        let msg = format!("新建文件夹失败：{e}");
                        self.note(tx, LogKind::Error, &msg);
                        let _ = tx.send(Ev::Toast {
                            msg,
                            error: true,
                        });
                    }
                }
                let cwd = self.cwd.clone();
                self.list(&cwd, tx);
                true
            }
            Cmd::Rename { from, to } => {
                let from = util::normalize(&from, &self.home);
                let to = util::normalize(&to, &self.home);
                self.note(tx, LogKind::Status, &format!("重命名 {from} → {to}"));
                let r = self
                    .ctl
                    .cmd(&format!("RNFR {from}"))
                    .and_then(|x| {
                        if x.code == 350 || x.ok() {
                            self.ctl.cmd(&format!("RNTO {to}"))
                        } else {
                            Ok(x)
                        }
                    });
                // 目标已存在时有些服务器会拒绝 RNTO：界面已经问过「覆盖」，
                // 这里先删掉目标再重试一次
                let mut overwrote = false;
                let mut r = r;
                if matches!(&r, Ok(x) if !x.ok()) {
                    let gone = matches!(self.ctl.cmd(&format!("DELE {to}")), Ok(x) if x.ok())
                        || matches!(self.ctl.cmd(&format!("RMD {to}")), Ok(x) if x.ok());
                    if gone {
                        overwrote = true;
                        r = self.ctl.cmd(&format!("RNFR {from}")).and_then(|x| {
                            if x.code == 350 || x.ok() {
                                self.ctl.cmd(&format!("RNTO {to}"))
                            } else {
                                Ok(x)
                            }
                        });
                    }
                }
                match r {
                    Ok(x) if x.ok() => {
                        self.note(tx, LogKind::Status, "重命名成功");
                        let _ = tx.send(Ev::Toast {
                            msg: if overwrote {
                                "重命名成功（已覆盖同名项）".into()
                            } else {
                                "重命名成功".into()
                            },
                            error: false,
                        });
                    }
                    Ok(x) => {
                        let msg = format!("重命名失败：{}", x.text.trim());
                        self.note(tx, LogKind::Error, &msg);
                        let _ = tx.send(Ev::Toast {
                            msg,
                            error: true,
                        });
                    }
                    Err(e) => {
                        let msg = format!("重命名失败：{e}");
                        self.note(tx, LogKind::Error, &msg);
                        let _ = tx.send(Ev::Toast {
                            msg,
                            error: true,
                        });
                    }
                }
                let cwd = self.cwd.clone();
                self.list(&cwd, tx);
                true
            }
            Cmd::Delete(paths) => {
                self.note(tx, LogKind::Status, &format!("删除 {} 项", paths.len()));
                self.delete(&paths, tx);
                true
            }
            Cmd::Download {
                remote,
                local,
                tag,
                mode,
                ask_id,
            } => {
                self.note(
                    tx,
                    LogKind::Transfer,
                    &format!("开始下载 {remote} → {}", local.display()),
                );
                self.download(&remote, &local, tag, mode, ask_id, tx);
                true
            }
            Cmd::Upload {
                paths,
                mode,
                ask_id,
            } => {
                self.note(
                    tx,
                    LogKind::Transfer,
                    &format!("开始上传 {} 项到 {}", paths.len(), self.cwd),
                );
                self.upload_paths(&paths, mode, ask_id, tx);
                let cwd = self.cwd.clone();
                self.list(&cwd, tx);
                true
            }
            // FTP 没有终端，也没有远程命令通道，这些命令直接忽略
            Cmd::Input(_) | Cmd::Resize { .. } | Cmd::BindTab(_) | Cmd::SysMonitor(_) => true,
            // 在线编辑只走 SFTP（界面也只会在 SSH 模式发出），这里礼貌拒绝
            Cmd::ReadFile(remote) => {
                self.note(tx, LogKind::Debug, "拒绝在线编辑：FTP 模式不支持");
                let _ = tx.send(Ev::FileContent {
                    remote,
                    text: String::new(),
                    error: Some("在线编辑目前只支持 SFTP 会话；FTP 请下载后编辑再上传".into()),
                });
                true
            }
            Cmd::WriteFile { remote, .. } => {
                let _ = tx.send(Ev::FileSaved {
                    remote,
                    error: Some("在线编辑目前只支持 SFTP 会话".into()),
                });
                true
            }
            // 虚拟拖拽只支持 SFTP 会话；FTP 侧礼貌拒绝
            Cmd::StreamOpen { reply, .. } => {
                self.note(tx, LogKind::Debug, "拒绝虚拟拖拽：FTP 模式不支持流式读取");
                let _ = reply.send(crate::net::StreamReply::Err(
                    "FTP 模式不支持虚拟拖拽".into(),
                ));
                true
            }
            Cmd::StreamRead { reply, .. } => {
                let _ = reply.send(crate::net::StreamReply::Err(
                    "FTP 模式不支持虚拟拖拽".into(),
                ));
                true
            }
            Cmd::StreamSeek { reply, .. } => {
                let _ = reply.send(crate::net::StreamReply::Err(
                    "FTP 模式不支持虚拟拖拽".into(),
                ));
                true
            }
            Cmd::StreamClose { .. } => true,
            // 屏障由 CancelGate 在 handle 之前拦下，正常不会走到这里
            Cmd::CancelTransfer => true,
        }
    }

    fn list(&mut self, path: &str, tx: &Sender<Ev>) {
        let started = std::time::Instant::now();
        if !path.is_empty() && path != self.cwd {
            match self.ctl.cmd(&format!("CWD {path}")) {
                Ok(r) if r.ok() => {}
                Ok(r) => {
                    let msg = format!("进入目录失败：{}", r.text.trim());
                    self.note(tx, LogKind::Error, &msg);
                    let _ = tx.send(Ev::Toast {
                        msg,
                        error: true,
                    });
                }
                Err(e) => {
                    let msg = format!("进入目录失败：{e}");
                    self.note(tx, LogKind::Error, &msg);
                    let _ = tx.send(Ev::Toast {
                        msg,
                        error: true,
                    });
                }
            }
        }
        let cwd = self.ctl.pwd().unwrap_or_else(|_| path.to_string());
        self.cwd = cwd.clone();

        match self.fetch() {
            Ok(mut entries) => {
                entries.sort_by(|a, b| {
                    b.is_dir
                        .cmp(&a.is_dir)
                        .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                });
                let dirs = entries.iter().filter(|e| e.is_dir).count();
                self.note(
                    tx,
                    LogKind::Status,
                    &format!(
                        "目录 {cwd}：{} 项（{dirs} 个目录 / {} 个文件），{:.2}s",
                        entries.len(),
                        entries.len() - dirs,
                        started.elapsed().as_secs_f64()
                    ),
                );
                let _ = tx.send(Ev::Dir {
                    path: cwd,
                    home: self.home.clone(),
                    entries,
                });
            }
            Err(e) => {
                let msg = format!("列目录失败：{e}");
                self.note(tx, LogKind::Error, &msg);
                let _ = tx.send(Ev::Toast {
                    msg,
                    error: true,
                });
            }
        }
    }

    fn fetch(&mut self) -> Result<Vec<Entry>, String> {
        // MLSD 能直接给类型/大小/时间；不支持时退回 LIST 文本解析
        let mut data = self.ctl.data()?;
        let r = self.ctl.cmd("MLSD")?;
        if r.code >= 400 {
            self.ctl.note(
                LogKind::Debug,
                &format!("MLSD 不被支持（{}），退回 LIST 文本解析", r.code),
            );
            drop(data);
            let mut data = self.ctl.data()?;
            let r = self.ctl.cmd("LIST")?;
            if r.code >= 400 {
                return Err(format!("{} {}", r.code, r.text.trim()));
            }
            let text = read_data_text(&mut data)?;
            drain_final(&mut self.ctl);
            return Ok(text.lines().filter_map(parse_list_line).collect());
        }
        let text = read_data_text(&mut data)?;
        drain_final(&mut self.ctl);
        Ok(text.lines().filter_map(parse_mlsd).collect())
    }

    fn size_of(&mut self, path: &str) -> u64 {
        match self.ctl.cmd(&format!("SIZE {path}")) {
            Ok(r) if r.ok() => r.text.trim().parse().unwrap_or(0),
            _ => 0,
        }
    }

    /// 远端是否已有这个文件（FTP 没有 stat，用 SIZE 探；目录不算冲突）
    fn remote_file_exists(&mut self, remote: &str) -> bool {
        matches!(self.ctl.cmd(&format!("SIZE {remote}")), Ok(r) if r.ok())
    }

    /// 远端文件元数据：SIZE 取大小、MDTM 取修改时间（服务器不支持就留 None）
    fn remote_meta(&mut self, remote: &str) -> Option<FileMeta> {
        let r = self.ctl.cmd(&format!("SIZE {remote}")).ok()?;
        if !r.ok() {
            return None;
        }
        let size = r.text.trim().parse::<u64>().ok();
        let mtime = self.mdtm(remote);
        Some(FileMeta { size, mtime, is_dir: false })
    }

    /// MDTM 返回 `213 YYYYMMDDHHMMSS`（UTC，可能带小数秒）
    fn mdtm(&mut self, remote: &str) -> Option<i64> {
        let r = self.ctl.cmd(&format!("MDTM {remote}")).ok()?;
        if r.code != 213 {
            return None;
        }
        let s = r.text.trim().split('.').next().unwrap_or("");
        chrono::NaiveDateTime::parse_from_str(s, "%Y%m%d%H%M%S")
            .ok()
            .map(|d| d.and_utc().timestamp())
    }

    fn download(
        &mut self,
        remote: &str,
        local: &Path,
        tag: Option<String>,
        mode: ConflictMode,
        ask_id: u64,
        tx: &Sender<Ev>,
    ) {
        // 远程目录 → 递归下载（拖文件夹到资源管理器走这里）
        if self.dir_exists(remote) {
            self.download_dir(remote, local, mode, ask_id, tx);
            return;
        }
        // 单文件的本地目标可能来自保存对话框，也可能是拖放目标目录拼出来的
        // 路径（后者没人问过覆盖）。mode == Ask 时一律在这里兜底检查。
        if mode == ConflictMode::Ask && local.exists() {
            let _ = tx.send(Ev::Conflict {
                ask_id,
                kind: TxKind::Download,
                items: vec![ConflictItem {
                    name: util::basename(remote),
                    existing: FileMeta::local(local).unwrap_or_default(),
                    incoming: self.remote_meta(remote).unwrap_or_default(),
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
        let started = std::time::Instant::now();
        let mut rep = Reporter::new(TxKind::Download, name, tx);
        rep.send(0.0, false, false, None);

        let _ = self.ctl.cmd("TYPE I");
        rep.total = self.size_of(remote);
        self.note(
            tx,
            LogKind::Debug,
            &format!("远端大小 {}", util::fmt_size(rep.total, false)),
        );

        match self.download_into(remote, local, &mut rep) {
            Ok(n) => {
                self.note(
                    tx,
                    LogKind::Transfer,
                    &format!(
                        "下载完成：{} → {}，{}，{:.2}s，{}",
                        remote,
                        local.display(),
                        util::fmt_size(n, false),
                        started.elapsed().as_secs_f64(),
                        speed(n, started.elapsed())
                    ),
                );
                rep.finish(n, false, None);
            }
            Err(TxFail::Cancel) => {
                // 半截留在 .part 里，下次续传；目标文件保持原样
                let seen = rep.bytes;
                self.note(
                    tx,
                    LogKind::Error,
                    &format!("下载已中断：{remote}，已传 {}", util::fmt_size(seen, false)),
                );
                rep.finish(seen, true, None);
            }
            Err(TxFail::Err(e)) => {
                let seen = rep.bytes;
                self.note(tx, LogKind::Error, &format!("下载失败：{remote}：{e}"));
                rep.finish(seen, false, Some(e));
            }
        }
    }

    /// FTP 没有 stat，用 CWD 探一下是不是目录，探完切回原目录
    fn dir_exists(&mut self, remote: &str) -> bool {
        let cur = self.cwd.clone();
        let ok = matches!(self.ctl.cmd(&format!("CWD {remote}")), Ok(r) if r.ok());
        if ok {
            let _ = self.ctl.cmd(&format!("CWD {cur}"));
        }
        ok
    }

    /// 下载整个目录：本地建好目录树，逐个文件传，共用一个进度条
    fn download_dir(
        &mut self,
        remote: &str,
        local: &Path,
        mode: ConflictMode,
        ask_id: u64,
        tx: &Sender<Ev>,
    ) {
        let name = util::basename(remote);

        let (dirs, files) = match self.walk_remote(remote) {
            Ok(v) => v,
            Err(e) => {
                self.note(
                    tx,
                    LogKind::Error,
                    &format!("读取远程目录失败：{remote}：{e}"),
                );
                let _ = tx.send(Ev::Toast {
                    msg: format!("读取远程目录失败：{e}"),
                    error: true,
                });
                return;
            }
        };

        // 先只查同名，不下手（附双方大小/时间）
        if mode == ConflictMode::Ask {
            let (items, total) = crate::net::collect_conflicts(
                files.iter().map(|(rel, _)| rel.as_str()),
                |rel| {
                    let existing = FileMeta::local(&util::to_local(local, rel))?;
                    let incoming = self
                        .remote_meta(&util::join(remote, rel))
                        .unwrap_or_default();
                    Some((existing, incoming))
                },
            );
            if total > 0 {
                self.note(
                    tx,
                    LogKind::Status,
                    &format!("检测到 {total} 个同名文件，等待用户选择覆盖/跳过"),
                );
                let _ = tx.send(Ev::Conflict {
                    ask_id,
                    kind: TxKind::Download,
                    items,
                    total,
                });
                return;
            }
        }

        let files = if mode == ConflictMode::Skip {
            files
                .into_iter()
                .filter(|(rel, _)| !util::to_local(local, rel).exists())
                .collect::<Vec<_>>()
        } else {
            files
        };
        if files.is_empty() && mode == ConflictMode::Skip {
            self.note(tx, LogKind::Status, "同名文件已全部跳过，未下载任何文件");
            let _ = tx.send(Ev::Toast {
                msg: "同名文件已全部跳过".into(),
                error: false,
            });
            return;
        }

        let total: u64 = files.iter().map(|(_, sz)| *sz).sum();
        self.note(
            tx,
            LogKind::Transfer,
            &format!(
                "目录下载 {}：{} 个文件 / {} 个子目录，共 {} → {}",
                remote,
                files.len(),
                dirs.len(),
                util::fmt_size(total, false),
                local.display()
            ),
        );
        let started = std::time::Instant::now();
        let mut rep = Reporter::new(TxKind::Download, format!("{name}/"), tx);
        rep.total = total;
        rep.send(0.0, false, false, None);

        if let Err(e) = std::fs::create_dir_all(local) {
            let msg = format!("创建本地目录失败：{e}");
            self.note(tx, LogKind::Error, &msg);
            rep.finish(0, false, Some(msg));
            return;
        }
        for d in &dirs {
            let _ = std::fs::create_dir_all(util::to_local(local, d));
        }

        let _ = self.ctl.cmd("TYPE I");
        for (rel, _) in &files {
            if self.gate.cancelled() {
                let seen = rep.bytes;
                self.note(
                    tx,
                    LogKind::Error,
                    &format!("目录下载已中断：{}，已传 {}", remote, util::fmt_size(seen, false)),
                );
                rep.finish(seen, true, None);
                return;
            }
            let r = util::join(remote, rel);
            let l = util::to_local(local, rel);
            if let Some(parent) = l.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            match self.download_into(&r, &l, &mut rep) {
                Ok(n) => self.note(
                    tx,
                    LogKind::Debug,
                    &format!("{} → {}（{}）", r, l.display(), util::fmt_size(n, false)),
                ),
                Err(TxFail::Cancel) => {
                    let seen = rep.bytes;
                    self.note(
                        tx,
                        LogKind::Error,
                        &format!("目录下载已中断于 {r}，已传 {}", util::fmt_size(seen, false)),
                    );
                    rep.finish(seen, true, None);
                    return;
                }
                Err(TxFail::Err(e)) => {
                    let seen = rep.bytes;
                    self.note(tx, LogKind::Error, &format!("下载失败：{r}：{e}"));
                    let msg = format!("{}：{e}", util::basename(&r));
                    rep.finish(seen, false, Some(msg));
                    return;
                }
            }
        }
        self.note(
            tx,
            LogKind::Transfer,
            &format!(
                "目录下载完成：{} 个文件，{}，{:.2}s，{}",
                files.len(),
                util::fmt_size(total, false),
                started.elapsed().as_secs_f64(),
                speed(total, started.elapsed())
            ),
        );
        rep.finish(total, false, None);
    }

    /// 递归列远程目录：(相对目录, (相对文件, 大小))，父目录排在子目录前
    fn walk_remote(&mut self, root: &str) -> Result<(Vec<String>, Vec<(String, u64)>), String> {
        let saved = self.cwd.clone();
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        let r = self.walk_into(root, "", &mut dirs, &mut files);
        // 无论成败都切回原目录，别让后续操作跑偏
        let _ = self.ctl.cmd(&format!("CWD {saved}"));
        r?;
        Ok((dirs, files))
    }

    fn walk_into(
        &mut self,
        dir: &str,
        rel: &str,
        dirs: &mut Vec<String>,
        files: &mut Vec<(String, u64)>,
    ) -> Result<(), String> {
        let r = self
            .ctl
            .cmd(&format!("CWD {dir}"))
            .map_err(|e| format!("进入目录失败：{e}"))?;
        if !r.ok() {
            return Err(format!("进入目录失败：{}", r.text.trim()));
        }
        let mut entries = self.fetch()?;
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        for e in entries {
            if e.name == "." || e.name == ".." {
                continue;
            }
            let child = if rel.is_empty() {
                e.name.clone()
            } else {
                format!("{rel}/{}", e.name)
            };
            if e.is_dir {
                dirs.push(child.clone());
                self.walk_into(&util::join(dir, &e.name), &child, dirs, files)?;
            } else {
                files.push((child, e.size));
            }
        }
        Ok(())
    }

    /// 传一个远程文件到本地（字节数累加到 rep）
    fn download_into(
        &mut self,
        remote: &str,
        local: &Path,
        rep: &mut Reporter,
    ) -> Result<u64, TxFail> {
        let base = rep.bytes;
        let size = if rep.total > 0 {
            rep.total
        } else {
            self.size_of(remote)
        };
        let sig = util::resume_sig(self.mdtm(remote), size);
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
        // 上次改名失败留下的完整 .part 若被直接 rename 成目标，用户选了
        // 覆盖、下载回来却还是旧内容。只有严格小于才续传。
        let mut offset = util::resume_offset(part_len, size);
        if offset == 0 && part_len > 0 {
            let _ = std::fs::remove_file(&part);
        }
        util::clean_local_parts(
            local.parent().unwrap_or_else(|| Path::new(".")),
            &name,
            &part_name,
        );
        if offset > 0 && base == 0 {
            let _ = rep.tx.send(Ev::Toast {
                msg: format!("{}：从 {} 处续传", name, util::fmt_size(offset, false)),
                error: false,
            });
        }

        let _ = self.ctl.cmd("TYPE I");
        if offset > 0 {
            match self.ctl.cmd(&format!("REST {offset}")) {
                Ok(r) if r.code == 350 || r.ok() => {}
                _ => {
                    // 服务器不支持 REST：这份 .part 不能接上去，从头重来
                    offset = 0;
                    let _ = std::fs::remove_file(&part);
                }
            }
        }
        let mut data = self.ctl.data().map_err(TxFail::Err)?;
        let r = self
            .ctl
            .cmd(&format!("RETR {remote}"))
            .map_err(TxFail::Err)?;
        if r.code >= 400 {
            // 数据连接已经开着，关掉它再报错
            drop(data);
            return Err(TxFail::Err(format!("打开远程文件失败：{}", r.text.trim())));
        }
        let mut out = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(offset > 0)
            .truncate(offset == 0)
            .open(&part)
            .map_err(|e| TxFail::Err(format!("创建临时文件失败：{e}")))?;
        let mut buf = vec![0u8; BUF];
        let mut done = 0u64;
        // 续传恰好接到文件末尾时循环一次都不会进，先报一次进度
        if offset > 0 {
            rep.tick(base + offset, rep.total);
        }
        loop {
            if self.gate.cancelled() {
                drop(data);
                abort_transfer(&mut self.ctl);
                return Err(TxFail::Cancel);
            }
            let n = match data.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) => {
                    drop(data);
                    abort_transfer(&mut self.ctl);
                    return Err(TxFail::Err(format!("读取数据失败：{e}")));
                }
            };
            out.write_all(&buf[..n])
                .map_err(|e| TxFail::Err(format!("写入临时文件失败：{e}")))?;
            done += n as u64;
            rep.tick(base + offset + done, rep.total);
        }
        out.flush().ok();
        drop(data);
        match self.ctl.read_reply() {
            Ok(r) if r.ok() => {}
            Ok(r) => return Err(TxFail::Err(format!("下载未完成：{}", r.text.trim()))),
            Err(e) => return Err(TxFail::Err(e)),
        }
        // 整份到手才改名，中断只留下 .part；下载改名必须走本地文件系统
        util::finalize_local_download(&part, local)
            .map_err(|e| TxFail::Err(format!("保存文件失败：{e}")))?;
        Ok(offset + done)
    }

    /// 上传一批本地路径：文件直接传，文件夹递归展开
    fn upload_paths(
        &mut self,
        locals: &[PathBuf],
        mode: ConflictMode,
        ask_id: u64,
        tx: &Sender<Ev>,
    ) -> bool {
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

        // 先只查同名：把冲突清单（含远端 / 本机双方大小与时间）丢回界面
        if mode == ConflictMode::Ask {
            let _ = self.ctl.cmd("TYPE I");
            let cwd = self.cwd.clone();
            let (items, total) = crate::net::collect_conflicts(
                jobs.iter().map(|(_, rel)| rel.as_str()),
                |rel| {
                    let existing = self.remote_meta(&util::join(&cwd, rel))?;
                    let incoming = jobs
                        .iter()
                        .find(|(_, r)| r == rel)
                        .and_then(|(p, _)| FileMeta::local(p))
                        .unwrap_or_default();
                    Some((existing, incoming))
                },
            );
            if total > 0 {
                self.note(
                    tx,
                    LogKind::Status,
                    &format!("检测到 {total} 个同名文件，等待用户选择覆盖/跳过"),
                );
                let _ = tx.send(Ev::Conflict {
                    ask_id,
                    kind: TxKind::Upload,
                    items,
                    total,
                });
                return true;
            }
        }

        // 选择"跳过"：远端已存在的文件不传，文件夹照建
        let jobs = if mode == ConflictMode::Skip {
            let _ = self.ctl.cmd("TYPE I");
            let cwd = self.cwd.clone();
            jobs.into_iter()
                .filter(|(_, rel)| !self.remote_file_exists(&util::join(&cwd, rel)))
                .collect::<Vec<_>>()
        } else {
            jobs
        };

        // 目录按层级先序建，已存在的忽略
        for d in &dirs {
            let abs = util::join(&self.cwd, d);
            let _ = self.ctl.cmd(&format!("MKD {abs}"));
            self.ctl.note(LogKind::Debug, &format!("确保远端目录存在 {abs}"));
        }
        if jobs.is_empty() {
            let msg = if mode == ConflictMode::Skip && !dirs.is_empty() {
                "同名文件已全部跳过"
            } else if !dirs.is_empty() {
                "已创建空文件夹"
            } else {
                "同名文件已全部跳过"
            };
            self.note(tx, LogKind::Status, msg);
            let _ = tx.send(Ev::Toast {
                msg: msg.into(),
                error: false,
            });
            return true;
        }

        // 单个文件夹：整个目录共用一条进度条（和下载文件夹对称）
        if locals.len() == 1 && locals[0].is_dir() {
            return self.upload_dir(&locals[0], &jobs, tx);
        }

        let n = jobs.len();
        let multi = locals.len() > 1;
        for (i, (local, rel)) in jobs.iter().enumerate() {
            let remote = util::join(&self.cwd, rel);
            let label = if multi {
                format!("({}/{}) {}", i + 1, n, rel)
            } else {
                rel.to_string()
            };
            if !self.upload(local, &remote, label, tx) {
                return false;
            }
        }
        true
    }

    /// 上传整个文件夹：字节数累加成一条进度条
    fn upload_dir(
        &mut self,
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
        self.note(
            tx,
            LogKind::Transfer,
            &format!(
                "目录上传 {} → {}：{} 个文件，共 {}",
                local.display(),
                self.cwd,
                jobs.len(),
                util::fmt_size(total, false)
            ),
        );
        let started = std::time::Instant::now();
        let mut rep = Reporter::new(TxKind::Upload, format!("{name}/"), tx);
        rep.total = total;
        rep.send(0.0, false, false, None);

        for (p, rel) in jobs {
            if self.gate.cancelled() {
                let seen = rep.bytes;
                self.note(tx, LogKind::Error, "目录上传已中断");
                rep.finish(seen, true, None);
                return false;
            }
            let remote = util::join(&self.cwd, rel);
            match self.upload_into(p, &remote, &mut rep) {
                Ok(n) => self.note(
                    tx,
                    LogKind::Debug,
                    &format!("{} → {}（{}）", p.display(), remote, util::fmt_size(n, false)),
                ),
                Err(TxFail::Cancel) => {
                    let seen = rep.bytes;
                    self.note(
                        tx,
                        LogKind::Error,
                        &format!("目录上传已中断于 {rel}，已传 {}", util::fmt_size(seen, false)),
                    );
                    rep.finish(seen, true, None);
                    return false;
                }
                Err(TxFail::Err(e)) => {
                    let seen = rep.bytes;
                    self.note(tx, LogKind::Error, &format!("上传失败：{rel}：{e}"));
                    let msg = format!("{}：{e}", util::basename(&remote));
                    rep.finish(seen, false, Some(msg));
                    return false;
                }
            }
        }
        self.note(
            tx,
            LogKind::Transfer,
            &format!(
                "目录上传完成：{} 个文件，{}，{:.2}s，{}",
                jobs.len(),
                util::fmt_size(total, false),
                started.elapsed().as_secs_f64(),
                speed(total, started.elapsed())
            ),
        );
        rep.finish(total, false, None);
        true
    }

    /// 返回 true 表示正常传完（false = 被中断，调用方应停止后续文件）
    fn upload(&mut self, local: &Path, remote: &str, name: String, tx: &Sender<Ev>) -> bool {
        let started = std::time::Instant::now();
        let mut rep = Reporter::new(TxKind::Upload, name, tx);
        rep.total = std::fs::metadata(local).map(|m| m.len()).unwrap_or(0);
        rep.send(0.0, false, false, None);
        self.note(
            tx,
            LogKind::Transfer,
            &format!(
                "上传 {} → {}（{}）",
                local.display(),
                remote,
                util::fmt_size(rep.total, false)
            ),
        );

        match self.upload_into(local, remote, &mut rep) {
            Ok(n) => {
                self.note(
                    tx,
                    LogKind::Transfer,
                    &format!(
                        "上传完成：{}，{}，{:.2}s，{}",
                        remote,
                        util::fmt_size(n, false),
                        started.elapsed().as_secs_f64(),
                        speed(n, started.elapsed())
                    ),
                );
                rep.finish(n, false, None);
                true
            }
            Err(TxFail::Cancel) => {
                // .part 留在远端，下次续传；旧的目标文件不碰
                let seen = rep.bytes;
                self.note(tx, LogKind::Error, &format!("上传已中断：{remote}"));
                rep.finish(seen, true, None);
                false
            }
            Err(TxFail::Err(e)) => {
                let seen = rep.bytes;
                self.note(tx, LogKind::Error, &format!("上传失败：{remote}：{e}"));
                rep.finish(seen, false, Some(e));
                false
            }
        }
    }

    /// 传一个本地文件到远端（字节数累加到 rep）
    fn upload_into(
        &mut self,
        local: &Path,
        remote: &str,
        rep: &mut Reporter,
    ) -> Result<u64, TxFail> {
        let base = rep.bytes;
        let mut input = std::fs::File::open(local)
            .map_err(|e| TxFail::Err(format!("读取本地文件失败：{e}")))?;
        let meta = input.metadata().ok();
        let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let mtime = meta
            .as_ref()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64);
        let sig = util::resume_sig(mtime, size);
        let part_name = util::part_name(&util::basename(remote), sig, true);
        let part = util::join(&util::parent(remote), &part_name);
        let part_len = self.size_of(&part);
        // 「已经完整」的远端 .part 一律用 STOR 从头重传（会截断），
        // 绝不直接改名：那通常是上次 RNTO 失败的残留，内容可能是旧版本。
        let offset = util::resume_offset(part_len, size);
        if offset > 0 {
            input
                .seek(SeekFrom::Start(offset))
                .map_err(|e| TxFail::Err(format!("定位本地文件失败：{e}")))?;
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

        let _ = self.ctl.cmd("TYPE I");
        if offset > 0 {
            // 有的服务器要求 APPE 前先 REST；不支持就忽略，APPE 本身就是追加
            let _ = self.ctl.cmd(&format!("REST {offset}"));
        }
        let mut data = self.ctl.data().map_err(TxFail::Err)?;
        let verb = if offset > 0 { "APPE" } else { "STOR" };
        let r = self
            .ctl
            .cmd(&format!("{verb} {part}"))
            .map_err(TxFail::Err)?;
        if r.code >= 400 {
            drop(data);
            return Err(TxFail::Err(format!(
                "创建远程临时文件失败：{}",
                r.text.trim()
            )));
        }
        let mut buf = vec![0u8; BUF];
        let mut done = 0u64;
        loop {
            if self.gate.cancelled() {
                drop(data);
                abort_transfer(&mut self.ctl);
                return Err(TxFail::Cancel);
            }
            let n = match input.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) => {
                    drop(data);
                    abort_transfer(&mut self.ctl);
                    return Err(TxFail::Err(format!("读取本地文件失败：{e}")));
                }
            };
            if let Err(e) = data.write_all(&buf[..n]) {
                drop(data);
                abort_transfer(&mut self.ctl);
                return Err(TxFail::Err(format!("写入数据失败：{e}")));
            }
            done += n as u64;
            rep.tick(base + offset + done, rep.total);
        }
        data.flush().ok();
        drop(data);
        match self.ctl.read_reply() {
            Ok(r) if r.ok() => {}
            Ok(r) => return Err(TxFail::Err(format!("上传未完成：{}", r.text.trim()))),
            Err(e) => return Err(TxFail::Err(e)),
        }
        // 整份传完才改名为目标文件；中断时远端只留下 .part，不碰旧文件。
        // 部分 FTP 服务器不允许 RNTO 覆盖已存在的文件（ProFTPD 默认如此），
        // 这时「选了覆盖」却什么都没变、下载回来还是旧文件。先 DELE 目标
        // 再改一次，用户已在冲突框里确认过覆盖，删旧文件是允许的。
        let r1 = self
            .ctl
            .cmd(&format!("RNFR {part}"))
            .map_err(TxFail::Err)?;
        if r1.code != 350 {
            return Err(TxFail::Err(format!(
                "保存远程文件失败：{}",
                r1.text.trim()
            )));
        }
        let mut r2 = self
            .ctl
            .cmd(&format!("RNTO {remote}"))
            .map_err(TxFail::Err)?;
        if !r2.ok() {
            let _ = self.ctl.cmd(&format!("DELE {remote}"));
            let again = self
                .ctl
                .cmd(&format!("RNFR {part}"))
                .map_err(TxFail::Err)?;
            if again.code == 350 {
                r2 = self
                    .ctl
                    .cmd(&format!("RNTO {remote}"))
                    .map_err(TxFail::Err)?;
            }
        }
        if !r2.ok() {
            return Err(TxFail::Err(format!(
                "保存远程文件失败：{}（临时文件 {part} 已保留，可重试续传）",
                r2.text.trim()
            )));
        }
        Ok(offset + done)
    }

    fn delete(&mut self, paths: &[String], tx: &Sender<Ev>) {
        let mut ok = 0usize;
        let mut errs: Vec<String> = Vec::new();
        for p in paths {
            let p = util::normalize(p, &self.home);
            let r = self.ctl.cmd(&format!("DELE {p}"));
            let deleted = match &r {
                Ok(x) if x.ok() => true,
                // 目录 DELE 会 550，换 RMD 再来一次
                _ => matches!(self.ctl.cmd(&format!("RMD {p}")), Ok(x) if x.ok()),
            };
            if deleted {
                ok += 1;
                self.note(tx, LogKind::Status, &format!("已删除 {p}"));
            } else {
                let why = match r {
                    Ok(x) => x.text.trim().to_string(),
                    Err(e) => e,
                };
                self.note(tx, LogKind::Error, &format!("删除失败 {p}：{why}"));
                errs.push(format!("{}：{}", util::basename(&p), why));
            }
        }
        self.note(
            tx,
            LogKind::Status,
            &format!("删除完成：成功 {ok} 项，失败 {} 项", errs.len()),
        );
        if ok > 0 {
            let _ = tx.send(Ev::Toast {
                msg: format!("已删除 {ok} 项"),
                error: false,
            });
        }
        if let Some(e) = errs.first() {
            let _ = tx.send(Ev::Toast {
                msg: format!("删除失败 {e}"),
                error: true,
            });
        }

        // 当前目录被删掉的话回退上级
        let gone = matches!(self.ctl.cmd(&format!("CWD {}", self.cwd)), Ok(r) if r.code >= 400);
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
}

/// 传输被中断后收拾控制通道：先吃掉数据中止的响应，再发 ABOR 对齐
fn abort_transfer(ctl: &mut Ctl) {
    let _ = ctl.read_reply();
    let _ = ctl.cmd("ABOR");
}

/// 读完数据连接上的全部文本
fn read_data_text(data: &mut TcpStream) -> Result<String, String> {
    let mut raw = Vec::new();
    data.read_to_end(&mut raw)
        .map_err(|e| format!("读取目录数据失败：{e}"))?;
    Ok(String::from_utf8_lossy(&raw).to_string())
}

/// 数据读完后再吃掉一条 226
fn drain_final(ctl: &mut Ctl) {
    let _ = ctl.read_reply();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /* ---------------- 操作日志（不依赖网络） ---------------- */

    #[test]
    fn log_masks_secrets_and_sanitizes_control_chars() {
        assert_eq!(mask_cmd("PASS s3cr3t"), "PASS ******");
        assert_eq!(mask_cmd("pass abc"), "pass ******");
        assert_eq!(mask_cmd("ACCT 42"), "ACCT ******");
        assert_eq!(mask_cmd("USER alice"), "USER alice");
        assert_eq!(mask_cmd("CWD /中文 目录"), "CWD /中文 目录");
        // CR/LF/TAB/ESC 都会被替换成空格，中文和可见字符保留
        assert_eq!(sanitize("a\r\nb\x1b[31m\tc"), "a  b [31m c");
        assert_eq!(sanitize("状态：/中文"), "状态：/中文");
    }

    #[test]
    fn log_reply_color_follows_code() {
        let (tx, rx) = channel::<Ev>();
        emit(&tx, true, LogKind::Reply, 200, "200 ok");
        emit(&tx, true, LogKind::Reply, 550, "550 denied");
        drop(tx);
        let lines: Vec<String> = rx
            .iter()
            .filter_map(|e| match e {
                Ev::Data(b) => Some(String::from_utf8_lossy(&b).to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("38;5;245m"), "{}", lines[0]);
        assert!(lines[1].contains("38;5;203m"), "{}", lines[1]);
    }

    #[test]
    fn log_verbose_switch_filters_protocol_lines_only() {
        let (tx, rx) = channel::<Ev>();
        emit(&tx, true, LogKind::Cmd, 0, "USER alice");
        emit(&tx, true, LogKind::Reply, 550, "550 Permission denied");
        emit(&tx, true, LogKind::Status, 0, "已连接");
        // 简要模式：命令/响应/调试都不写，状态/传输/错误仍然保留
        emit(&tx, false, LogKind::Cmd, 0, "NOOP");
        emit(&tx, false, LogKind::Reply, 200, "200 ok");
        emit(&tx, false, LogKind::Debug, 0, "数据连接");
        emit(&tx, false, LogKind::Error, 0, "失败原因");
        emit(&tx, false, LogKind::Transfer, 0, "上传完成");
        drop(tx);
        let lines: Vec<String> = rx
            .iter()
            .filter_map(|e| match e {
                Ev::Data(b) => Some(String::from_utf8_lossy(&b).to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(lines.len(), 5, "实际日志：{lines:?}");
        let all = lines.concat();
        for want in ["USER alice", "550 Permission denied", "已连接", "失败原因", "上传完成"] {
            assert!(all.contains(want), "缺少 {want}：{all}");
        }
        for bad in ["NOOP", "200 ok", "数据连接"] {
            assert!(!all.contains(bad), "简要模式泄漏了 {bad}：{all}");
        }
        assert!(lines.iter().all(|l| l.ends_with("\r\n") && l.contains(':')));
        assert!(lines[0].contains("38;5;111m"), "命令应为蓝色：{}", lines[0]);
    }

    #[test]
    fn client_verbose_flag_is_shared_with_worker() {
        let c = Client::spawn(Config {
            host: "127.0.0.1".into(),
            port: 1, // 没有监听，worker 会立刻失败退出，不影响开关本身
            user: "x".into(),
            pass: "y".into(),
        });
        assert!(c.verbose(), "默认必须是详细日志");
        c.set_verbose(false);
        assert!(!c.verbose());
        c.set_verbose(true);
        assert!(c.verbose());
    }

    /// 日志字节喂进真正的 vt100 终端：验证颜色序列和 CRLF 不会破坏排版
    #[test]
    fn log_lines_render_in_terminal() {
        let (tx, rx) = channel::<Ev>();
        emit(&tx, true, LogKind::Cmd, 0, "USER alice");
        emit(&tx, true, LogKind::Reply, 230, "230 logged in");
        emit(&tx, true, LogKind::Transfer, 0, "下载完成 1.2 MB");
        drop(tx);
        let mut t = crate::term::Term::new(24, 100);
        for e in rx.iter() {
            if let Ev::Data(b) = e {
                t.write(&b);
            }
        }
        let screen = t.contents();
        for want in ["USER alice", "230 logged in", "下载完成 1.2 MB"] {
            assert!(screen.contains(want), "终端里看不到 {want}：\n{screen}");
        }
        let nonempty = screen.lines().filter(|l| !l.trim().is_empty()).count();
        assert_eq!(nonempty, 3, "日志被折行或吞掉了：\n{screen}");
        assert!(!screen.contains('\x1b'), "ANSI 序列没有被引擎吃掉：\n{screen}");
    }

    /// 本地假 FTP 服务器：验证握手全过程都写进终端日志、密码不泄漏、
    /// 且运行中切到「简要」后立刻不再写协议级命令。
    #[test]
    fn ctl_open_logs_full_handshake_without_password() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("无法监听本地端口");
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            s.write_all(b"220 mock ready\r\n").unwrap();
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let verb = line
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_uppercase();
                let reply: &[u8] = match verb.as_str() {
                    "USER" => b"331 password required\r\n",
                    "PASS" => b"230 logged in\r\n",
                    "PWD" => b"257 \"/home\" is the current directory\r\n",
                    _ => b"200 ok\r\n",
                };
                if s.write_all(reply).is_err() {
                    break;
                }
            }
        });

        let (tx, rx) = channel::<Ev>();
        let cfg = Config {
            host: "127.0.0.1".into(),
            port,
            user: "tester".into(),
            pass: "s3cr3t-pw".into(),
        };
        let verbose = Arc::new(AtomicBool::new(true));
        let (mut ctl, home) = Ctl::open(&cfg, &tx, verbose.clone()).expect("握手失败");
        assert_eq!(home, "/home");
        verbose.store(false, Ordering::Relaxed);
        ctl.cmd("NOOP").expect("NOOP 失败");
        drop(ctl);
        drop(tx);
        server.join().unwrap();

        let all: String = rx
            .iter()
            .filter_map(|e| match e {
                Ev::Data(b) => Some(String::from_utf8_lossy(&b).to_string()),
                _ => None,
            })
            .collect();
        for want in [
            "正在连接 127.0.0.1:",
            "已建立控制连接",
            "220 mock ready",
            "USER tester",
            "PASS ******",
            "331 password required",
            "230 logged in",
            "用户 tester 已登录",
            "主目录 /home",
        ] {
            assert!(all.contains(want), "日志缺少 {want}：\n{all}");
        }
        assert!(!all.contains("s3cr3t-pw"), "密码泄漏到日志：\n{all}");
        assert!(!all.contains("NOOP"), "切到简要后仍写入了协议命令：\n{all}");
    }

    struct H {
        c: Client,
        buf: Vec<Ev>,
    }

    impl H {
        fn new(cfg: Config) -> H {
            H {
                c: Client::spawn(cfg),
                buf: Vec::new(),
            }
        }

        fn mark(&self) -> usize {
            self.buf.len()
        }

        fn drain(&mut self) {
            let evs = self.c.drain();
            self.buf.extend(evs);
        }

        /// 只看 mark 之后新到的事件，避免被上一条命令的旧事件骗过
        fn wait_from<F: Fn(&[Ev]) -> bool>(&mut self, mark: usize, pred: F, ms: u64) -> bool {
            let t0 = Instant::now();
            loop {
                self.drain();
                if pred(&self.buf[mark..]) {
                    return true;
                }
                if t0.elapsed().as_millis() as u64 > ms {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    fn cfg() -> Option<Config> {
        let pass = std::env::var("TERMIX_FTP_PASS").ok()?;
        if pass.is_empty() {
            return None;
        }
        Some(Config {
            host: std::env::var("TERMIX_FTP_HOST").unwrap_or_else(|_| "dataholdcn.cn".into()),
            port: std::env::var("TERMIX_FTP_PORT")
                .ok()
                .and_then(|p| p.parse().ok())
                .unwrap_or(21),
            user: std::env::var("TERMIX_FTP_USER").unwrap_or_else(|_| "dataholdcn_cn".into()),
            pass,
        })
    }

    fn last_dir(evs: &[Ev]) -> Option<(String, Vec<Entry>)> {
        evs.iter().rev().find_map(|e| match e {
            Ev::Dir { path, entries, .. } => Some((path.clone(), entries.clone())),
            _ => None,
        })
    }

    fn has(evs: &[Ev], path: &str, name: &str) -> bool {
        last_dir(evs)
            .map(|(p, es)| p == path && es.iter().any(|e| e.name == name))
            .unwrap_or(false)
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
    fn ftp_dir_roundtrip() {
        let Some(cfg) = cfg() else {
            println!("跳过：未设置 TERMIX_FTP_PASS");
            return;
        };
        let mut h = H::new(cfg);
        assert!(
            h.wait_from(
                0,
                |evs| matches!(
                    evs.iter().rev().find(|e| matches!(e, Ev::State(_))),
                    Some(Ev::State(State::Connected { .. }))
                ),
                20000
            ),
            "FTP 连接/登录失败"
        );
        assert!(h.wait_from(0, |evs| last_dir(evs).is_some(), 20000), "列目录失败");

        let tag = std::process::id().to_string();
        // 直接传到当前目录（FTP 登录后就是根），省掉一层容器目录
        let name = format!("termix_ftp_dir_{tag}");
        let dir = format!("/{name}");

        // 本地一棵树：两级子目录 + 空目录 + 中文名
        let root = std::env::temp_dir().join(&name);
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub/deep")).unwrap();
        std::fs::create_dir_all(root.join("空目录")).unwrap();
        std::fs::write(root.join("a.txt"), b"alpha\n").unwrap();
        std::fs::write(root.join("sub/b.txt"), vec![b'f'; 200_000]).unwrap();
        std::fs::write(root.join("sub/deep/c.txt"), b"deep\n").unwrap();

        let m = h.mark();
        h.c.send(Cmd::Upload { paths: vec![root.clone()], mode: ConflictMode::Overwrite, ask_id: 0 });
        assert!(
            h.wait_from(m, |evs| progress_done(evs, &format!("{name}/")) == Some(true), 60000),
            "目录上传失败"
        );
        println!("ftp dir upload ok");

        let back = std::env::temp_dir().join(format!("back_{tag}"));
        let _ = std::fs::remove_dir_all(&back);
        let m = h.mark();
        h.c.send(Cmd::Download {
            remote: dir.clone(),
            local: back.clone(),
            tag: None,
            mode: ConflictMode::Overwrite,
            ask_id: 0,
        });
        assert!(
            h.wait_from(m, |evs| progress_done(evs, &format!("{name}/")) == Some(true), 60000),
            "目录下载失败"
        );
        assert_eq!(std::fs::read(back.join("a.txt")).unwrap(), b"alpha\n".to_vec());
        assert_eq!(
            std::fs::read(back.join("sub/b.txt")).unwrap(),
            vec![b'f'; 200_000]
        );
        assert_eq!(
            std::fs::read(back.join("sub/deep/c.txt")).unwrap(),
            b"deep\n".to_vec()
        );
        assert!(back.join("空目录").is_dir(), "空目录没有建出来");
        println!("ftp dir download ok（内容一致）");

        // 清理：先删文件再删目录（FTP 不递归删）
        let m = h.mark();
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
        h.c.send(Cmd::List("/".into()));
        assert!(
            h.wait_from(
                m,
                |evs| last_dir(evs)
                    .map(|(p, es)| p == "/" && !es.iter().any(|e| e.name == name))
                    .unwrap_or(false),
                20000
            ),
            "目录清理失败"
        );
        println!("ftp dir cleanup ok");

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&back);
        h.c.send(Cmd::Disconnect);
    }

    #[test]
    #[ignore]
    fn ftp_roundtrip() {
        let Some(cfg) = cfg() else {
            println!("跳过：未设置 TERMIX_FTP_PASS");
            return;
        };
        let mut h = H::new(cfg);

        assert!(
            h.wait_from(
                0,
                |evs| matches!(
                    evs.iter().rev().find(|e| matches!(e, Ev::State(_))),
                    Some(Ev::State(State::Connected { .. }))
                ),
                20000
            ),
            "FTP 连接/登录失败"
        );
        assert!(h.wait_from(0, |evs| last_dir(evs).is_some(), 20000), "列目录失败");
        let (home, _) = last_dir(&h.buf).unwrap();
        println!("已连接，主目录 {home}");

        let name = format!("termix_ftp_{}", std::process::id());
        let dir = util::join(&home, &name);
        let m = h.mark();
        h.c.send(Cmd::Mkdir(dir.clone()));
        assert!(h.wait_from(m, |evs| has(evs, &home, &name), 20000), "新建目录失败");
        println!("mkdir ok: {dir}");

        let m = h.mark();
        h.c.send(Cmd::List(dir.clone()));
        assert!(
            h.wait_from(m, |evs| last_dir(evs).map(|(p, _)| p == dir).unwrap_or(false), 20000),
            "进入目录失败"
        );

        // 上传：内容带规律性数据，回传后逐字节比对
        let payload: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let local = std::env::temp_dir().join("termix_ftp_up.bin");
        std::fs::write(&local, &payload).unwrap();
        let m = h.mark();
        h.c.send(Cmd::Upload { paths: vec![local.clone()], mode: ConflictMode::Overwrite, ask_id: 0 });
        assert!(
            h.wait_from(m, |evs| progress_done(evs, "上传") == Some(true)
                || progress_done(evs, "termix_ftp_up.bin") == Some(true)
                || has(evs, &dir, "termix_ftp_up.bin"),
                30000),
            "上传失败"
        );
        println!("upload ok");

        let back = std::env::temp_dir().join("termix_ftp_down.bin");
        let _ = std::fs::remove_file(&back);
        let m = h.mark();
        h.c.send(Cmd::Download {
            remote: util::join(&dir, "termix_ftp_up.bin"),
            local: back.clone(),
            tag: Some("下载校验".into()),
            mode: ConflictMode::Overwrite,
            ask_id: 0,
        });
        assert!(
            h.wait_from(m, |evs| progress_done(evs, "下载校验") == Some(true), 30000),
            "下载失败"
        );
        assert_eq!(std::fs::read(&back).unwrap(), payload, "下载内容与上传不一致");
        println!("download ok（{} 字节一致）", payload.len());

        let m = h.mark();
        h.c.send(Cmd::Rename {
            from: util::join(&dir, "termix_ftp_up.bin"),
            to: util::join(&dir, "termix_ftp_renamed.bin"),
        });
        assert!(
            h.wait_from(m, |evs| has(evs, &dir, "termix_ftp_renamed.bin"), 20000),
            "重命名失败"
        );
        println!("rename ok");

        let m = h.mark();
        h.c.send(Cmd::Delete(vec![util::join(&dir, "termix_ftp_renamed.bin")]));
        assert!(
            h.wait_from(
                m,
                |evs| last_dir(evs).map(|(p, es)| p == dir
                    && !es.iter().any(|e| e.name.starts_with("termix_ftp_")))
                    .unwrap_or(false),
                20000
            ),
            "删除文件后目录没刷新"
        );
        println!("delete file ok");

        let m = h.mark();
        h.c.send(Cmd::Delete(vec![dir.clone()]));
        assert!(
            h.wait_from(
                m,
                |evs| last_dir(evs)
                    .map(|(p, es)| p == home && !es.iter().any(|e| e.name == name))
                    .unwrap_or(false),
                20000
            ),
            "删除目录失败"
        );
        println!("delete dir ok");

        h.c.send(Cmd::Disconnect);
        println!("disconnect ok");
    }

    /// 回归：拖到本机的**单文件**遇到同名时，必须先弹冲突框并附上双方
    /// 大小/修改时间，绝不能直接覆盖（旧版 download_into 写死 Overwrite）。
    /// 用本地假 FTP 服务器走真实 Ctl::open + Worker::download 链路验证。
    #[test]
    fn single_file_download_reports_conflict_with_both_metas() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("无法监听本地端口");
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            s.write_all(b"220 mock ready\r\n").unwrap();
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let verb = line
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_uppercase();
                let reply: &[u8] = match verb.as_str() {
                    "USER" => b"331 password required\r\n",
                    "PASS" => b"230 logged in\r\n",
                    "PWD" => b"257 \"/home\" is the current directory\r\n",
                    "CWD" => b"550 not a directory\r\n",
                    "SIZE" => b"213 4096\r\n",
                    "MDTM" => b"213 20261125140300\r\n",
                    _ => b"200 ok\r\n",
                };
                if s.write_all(reply).is_err() {
                    break;
                }
            }
        });

        let dir = std::env::temp_dir().join(format!("termix-conflict-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let local = dir.join("a.txt");
        std::fs::write(&local, b"1234567890").unwrap();

        let (tx, rx) = channel::<Ev>();
        let cfg = Config {
            host: "127.0.0.1".into(),
            port,
            user: "tester".into(),
            pass: "pw".into(),
        };
        let verbose = Arc::new(AtomicBool::new(false));
        let (ctl, home) = Ctl::open(&cfg, &tx, verbose.clone()).expect("握手失败");
        assert_eq!(home, "/home");
        let mut w = Worker {
            ctl,
            home: home.clone(),
            cwd: home,
            gate: CancelGate::default(),
            verbose,
        };
        w.download("/home/a.txt", &local, None, ConflictMode::Ask, 42, &tx);
        drop(w);
        drop(tx);
        server.join().unwrap();

        let evs: Vec<Ev> = rx.into_iter().collect();
        let (ask_id, kind, items, total) = evs
            .iter()
            .find_map(|e| match e {
                Ev::Conflict { ask_id, kind, items, total } => {
                    Some((*ask_id, *kind, items.clone(), *total))
                }
                _ => None,
            })
            .expect("同名文件没有触发冲突事件：会被静默覆盖");
        assert_eq!(ask_id, 42);
        assert_eq!(kind, TxKind::Download);
        assert_eq!(total, 1);
        let it = &items[0];
        assert_eq!(it.name, "a.txt");
        assert_eq!(it.existing.size, Some(10), "本机已有文件大小");
        assert!(it.existing.mtime.unwrap_or(0) > 0, "本机已有文件时间");
        assert_eq!(it.incoming.size, Some(4096), "服务器文件大小（SIZE）");
        let want = chrono::NaiveDateTime::parse_from_str("20261125140300", "%Y%m%d%H%M%S")
            .unwrap()
            .and_utc()
            .timestamp();
        assert_eq!(it.incoming.mtime, Some(want), "服务器文件时间（MDTM）");
        assert!(
            !evs.iter().any(|e| matches!(e, Ev::Progress { done: true, .. })),
            "等用户回答期间不应真的下载"
        );
        assert_eq!(
            std::fs::read(&local).unwrap(),
            b"1234567890",
            "等待确认时原文件被覆盖了"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 回归：多文件排队时点「中断」，不只是当前文件停，队列里还没开始传的
    /// 后续文件也必须一起取消（旧版每个 download 开头都会清掉中断标志）。
    /// 用本地假 FTP 服务器搭真实 Worker，按 worker 命令循环的顺序驱动取消门闩。
    #[test]
    fn queued_downloads_are_cancelled_together() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("无法监听本地端口");
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            s.write_all(b"220 mock ready\r\n").unwrap();
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let verb = line.split_whitespace().next().unwrap_or("").to_ascii_uppercase();
                let reply: &[u8] = match verb.as_str() {
                    "USER" => b"331 password required\r\n",
                    "PASS" => b"230 logged in\r\n",
                    "PWD" => b"257 \"/home\" is the current directory\r\n",
                    _ => b"200 ok\r\n",
                };
                if s.write_all(reply).is_err() {
                    break;
                }
            }
        });

        let dir = std::env::temp_dir().join(format!("termix-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let (tx, rx) = channel::<Ev>();
        let cfg = Config {
            host: "127.0.0.1".into(),
            port,
            user: "tester".into(),
            pass: "pw".into(),
        };
        let verbose = Arc::new(AtomicBool::new(false));
        let (ctl, home) = Ctl::open(&cfg, &tx, verbose.clone()).expect("握手失败");
        let mut w = Worker {
            ctl,
            home: home.clone(),
            cwd: home,
            gate: CancelGate::default(),
            verbose,
        };

        let (cmd_tx, cmd_rx) = channel::<Cmd>();
        for i in 0..4 {
            cmd_tx
                .send(Cmd::Download {
                    remote: format!("/home/f{i}.txt"),
                    local: dir.join(format!("f{i}.txt")),
                    tag: None,
                    mode: ConflictMode::Overwrite,
                    ask_id: 0,
                })
                .unwrap();
        }
        // 模拟用户点中断（worker 此时正在处理第 1 条命令）
        assert!(matches!(w.gate.poll(&cmd_rx), GatePoll::Item(Gated::Run(_))));
        request_cancel(&w.gate.flag(), &cmd_tx);
        // 屏障之后再来的命令不能被误伤
        cmd_tx.send(Cmd::Input(b"x".to_vec())).unwrap();
        drop(cmd_tx);

        let mut boundaries = Vec::new();
        let mut ran = 0usize;
        loop {
            match w.gate.poll(&cmd_rx) {
                GatePoll::Item(g) => {
                    if let Gated::Boundary(n) = &g {
                        boundaries.push(*n);
                    }
                    if matches!(g, Gated::Run(_)) {
                        ran += 1;
                    }
                    assert!(w.apply_gated(g, &tx), "命令处理失败");
                }
                GatePoll::Empty | GatePoll::Closed => break,
            }
        }
        assert_eq!(boundaries, vec![3], "应上报还有 3 个文件未传输");
        assert_eq!(ran, 1, "屏障之后的非传输命令应照常处理");
        assert!(!w.gate.cancelled(), "屏障之后标志必须复位");

        drop(w);
        drop(tx);
        server.join().unwrap();
        let evs: Vec<Ev> = rx.into_iter().collect();
        assert!(
            evs.iter().any(|e| matches!(e, Ev::BatchCancelled { remaining: 3 })),
            "界面收不到批量取消事件，进度条会一直停在「正在取消…」"
        );
        assert!(
            !evs.iter().any(|e| matches!(e, Ev::Progress { .. })),
            "排队中的文件竟然真的开始传输了"
        );
        for i in 0..4 {
            assert!(!dir.join(format!("f{i}.txt")).exists(), "f{i}.txt 被写了");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn mtime_of_mock_file() -> i64 {
        chrono::NaiveDateTime::parse_from_str("20261125140300", "%Y%m%d%H%M%S")
            .unwrap()
            .and_utc()
            .timestamp()
    }

    /// 回归：上次中断留下 4 字节 .part 后，再次下载必须只拉剩下 6 字节，
    /// 完成后改名为目标文件，且不能残留临时文件。
    #[test]
    fn resumed_download_fetches_only_remaining_bytes() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let data_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let data_port = data_listener.local_addr().unwrap().port();

        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            s.write_all(b"220 mock ready\r\n").unwrap();
            let mut rest = None;
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let verb = line
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_uppercase();
                match verb.as_str() {
                    "USER" => {
                        s.write_all(b"331 password required\r\n").unwrap();
                    }
                    "PASS" => {
                        s.write_all(b"230 logged in\r\n").unwrap();
                    }
                    "PWD" => {
                        s.write_all(b"257 \"/home\" is the current directory\r\n").unwrap();
                    }
                    "CWD" => {
                        s.write_all(b"550 not a directory\r\n").unwrap();
                    }
                    "SIZE" => {
                        s.write_all(b"213 10\r\n").unwrap();
                    }
                    "MDTM" => {
                        s.write_all(b"213 20261125140300\r\n").unwrap();
                    }
                    "TYPE" => {
                        s.write_all(b"200 type set\r\n").unwrap();
                    }
                    "REST" => {
                        rest = Some(line.trim().to_string());
                        s.write_all(b"350 restart accepted\r\n").unwrap();
                    }
                    "EPSV" => {
                        s.write_all(
                            format!("229 Entering Extended Passive Mode (|||{data_port}|)\r\n")
                                .as_bytes(),
                        )
                        .unwrap();
                    }
                    "RETR" => {
                        s.write_all(b"150 opening data connection\r\n").unwrap();
                        let (mut d, _) = data_listener.accept().unwrap();
                        d.write_all(b"567890").unwrap();
                        drop(d);
                        s.write_all(b"226 transfer complete\r\n").unwrap();
                    }
                    _ => {
                        s.write_all(b"200 ok\r\n").unwrap();
                    }
                }
            }
            rest
        });

        let dir = std::env::temp_dir().join(format!("termix-resume-dl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let local = dir.join("a.bin");
        let sig = util::resume_sig(Some(mtime_of_mock_file()), 10);
        let part = local.with_file_name(util::part_name("a.bin", sig, false));
        std::fs::write(&part, b"1234").unwrap();

        let (tx, _rx) = channel::<Ev>();
        let verbose = Arc::new(AtomicBool::new(false));
        let cfg = Config {
            host: "127.0.0.1".into(),
            port,
            user: "tester".into(),
            pass: "pw".into(),
        };
        let (ctl, home) = Ctl::open(&cfg, &tx, verbose.clone()).unwrap();
        let mut w = Worker {
            ctl,
            home: home.clone(),
            cwd: home,
            gate: CancelGate::default(),
            verbose,
        };
        w.download("/home/a.bin", &local, None, ConflictMode::Ask, 7, &tx);
        drop(w);

        let rest = server.join().unwrap();
        assert_eq!(rest.as_deref(), Some("REST 4"), "没有从第 4 字节续传");
        assert_eq!(std::fs::read(&local).unwrap(), b"1234567890");
        assert!(!part.exists(), "成功后临时文件应被改名，不该残留");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 回归：上传续传必须用 APPE 追加剩余字节，并在传完后 RNFR/RNTO 改名；
    /// 中途只应该收到后 6 字节，不能把目标文件从头覆盖。
    #[test]
    fn resumed_upload_appends_and_renames() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let data_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let data_port = data_listener.local_addr().unwrap().port();

        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            s.write_all(b"220 mock ready\r\n").unwrap();
            let (mut got, mut rnto, mut appe) = (Vec::new(), None, None);
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let verb = line
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_uppercase();
                match verb.as_str() {
                    "USER" => {
                        s.write_all(b"331 password required\r\n").unwrap();
                    }
                    "PASS" => {
                        s.write_all(b"230 logged in\r\n").unwrap();
                    }
                    "PWD" => {
                        s.write_all(b"257 \"/home\" is the current directory\r\n").unwrap();
                    }
                    "SIZE" => {
                        s.write_all(b"213 4\r\n").unwrap();
                    }
                    "TYPE" => {
                        s.write_all(b"200 type set\r\n").unwrap();
                    }
                    "REST" => {
                        s.write_all(b"350 restart accepted\r\n").unwrap();
                    }
                    "EPSV" => {
                        s.write_all(
                            format!("229 Entering Extended Passive Mode (|||{data_port}|)\r\n")
                                .as_bytes(),
                        )
                        .unwrap();
                    }
                    "APPE" => {
                        appe = Some(line.trim().to_string());
                        s.write_all(b"150 opening data connection\r\n").unwrap();
                        let (mut d, _) = data_listener.accept().unwrap();
                        let mut buf = [0u8; 128];
                        loop {
                            match d.read(&mut buf) {
                                Ok(0) => break,
                                Ok(n) => got.extend_from_slice(&buf[..n]),
                                Err(_) => break,
                            }
                        }
                        drop(d);
                        s.write_all(b"226 transfer complete\r\n").unwrap();
                    }
                    "RNFR" => {
                        s.write_all(b"350 ready for RNTO\r\n").unwrap();
                    }
                    "RNTO" => {
                        rnto = Some(line.trim().to_string());
                        s.write_all(b"250 renamed\r\n").unwrap();
                    }
                    _ => {
                        s.write_all(b"200 ok\r\n").unwrap();
                    }
                }
            }
            (got, rnto, appe)
        });

        let dir = std::env::temp_dir().join(format!("termix-resume-ul-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let local = dir.join("a.bin");
        std::fs::write(&local, b"1234567890").unwrap();

        let (tx, _rx) = channel::<Ev>();
        let verbose = Arc::new(AtomicBool::new(false));
        let cfg = Config {
            host: "127.0.0.1".into(),
            port,
            user: "tester".into(),
            pass: "pw".into(),
        };
        let (ctl, home) = Ctl::open(&cfg, &tx, verbose.clone()).unwrap();
        let mut w = Worker {
            ctl,
            home: home.clone(),
            cwd: home,
            gate: CancelGate::default(),
            verbose,
        };
        w.upload(&local, "/home/a.bin", "a.bin".into(), &tx);
        drop(w);

        let (got, rnto, appe) = server.join().unwrap();
        assert_eq!(got, b"567890".to_vec(), "续传只应发送剩余 6 字节");
        assert!(
            appe.unwrap_or_default().starts_with("APPE /home/a.bin.termix-part-u"),
            "续传必须用 APPE 写临时文件"
        );
        assert_eq!(rnto.as_deref(), Some("RNTO /home/a.bin"), "完成后要改名到目标");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 一条控制连接的 mock 会话：支持「文件」判目录失败、目录列举、
    /// 以及故意拖慢 600ms 的下载（用来观察交互命令能否穿插进来）。
    /// 每条控制连接拥有自己的数据监听端口，互不抢连接。
    fn nonblock_mock_ctl(mut s: std::net::TcpStream) {
        // Windows 上从非阻塞 listener accept 出的 socket 会继承非阻塞标志，
        // 那样 read_line 立刻返回 0、会话直接结束。这里显式改回阻塞。
        s.set_nonblocking(false).unwrap();
        let dl = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dport = dl.local_addr().unwrap().port();
        let mut r = BufReader::new(s.try_clone().unwrap());
        s.write_all(b"220 mock ready\r\n").unwrap();
        let mut cwd = String::from("/home");
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            let parts: Vec<&str> = line.split_whitespace().collect();
            let verb = parts.first().copied().unwrap_or("").to_ascii_uppercase();
            let arg = parts.get(1).copied().unwrap_or("");
            match verb.as_str() {
                "USER" => s.write_all(b"331 password required\r\n").unwrap(),
                "PASS" => s.write_all(b"230 logged in\r\n").unwrap(),
                "PWD" => s
                    .write_all(format!("257 \"{cwd}\" is the current directory\r\n").as_bytes())
                    .unwrap(),
                "CWD" => {
                    if arg.ends_with(".bin") {
                        // 让 dir_exists("*.bin") 判为「不是目录」，走单文件下载
                        s.write_all(b"550 not a directory\r\n").unwrap();
                    } else {
                        cwd = arg.to_string();
                        s.write_all(b"250 ok\r\n").unwrap();
                    }
                }
                "SIZE" => s.write_all(b"213 64\r\n").unwrap(),
                "MDTM" => s.write_all(b"213 20261125140300\r\n").unwrap(),
                "EPSV" => s
                    .write_all(
                        format!("229 Entering Extended Passive Mode (|||{dport}|)\r\n").as_bytes(),
                    )
                    .unwrap(),
                "MLSD" => {
                    s.write_all(b"150 opening data connection\r\n").unwrap();
                    let (mut d, _) = dl.accept().unwrap();
                    d.write_all(b"type=file;size=64;modify=20261125140300; a.bin\r\n")
                        .unwrap();
                    drop(d);
                    s.write_all(b"226 transfer complete\r\n").unwrap();
                }
                "RETR" => {
                    s.write_all(b"150 opening data connection\r\n").unwrap();
                    // 模拟大文件：这段时间里交互线程必须仍然能响应列目录
                    std::thread::sleep(Duration::from_millis(600));
                    let (mut d, _) = dl.accept().unwrap();
                    d.write_all(&vec![b'x'; 64]).unwrap();
                    drop(d);
                    s.write_all(b"226 transfer complete\r\n").unwrap();
                }
                "QUIT" => {
                    s.write_all(b"221 bye\r\n").unwrap();
                    break;
                }
                _ => s.write_all(b"200 ok\r\n").unwrap(),
            }
        }
    }

    /// 回归：传输跑在独立控制连接上时，下载进行中界面仍能立刻列目录，
    /// 旧的单线程实现会把这些命令全堵在命令队列里等传完。
    #[test]
    fn interactive_commands_are_not_blocked_by_transfer() {
        use std::sync::atomic::AtomicUsize;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let conns = Arc::new(AtomicUsize::new(0));

        let stop_s = stop.clone();
        let conns_s = conns.clone();
        let server = std::thread::spawn(move || {
            while !stop_s.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((s, _)) => {
                        conns_s.fetch_add(1, Ordering::SeqCst);
                        std::thread::spawn(move || nonblock_mock_ctl(s));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let c = Client::spawn(Config {
            host: "127.0.0.1".into(),
            port,
            user: "tester".into(),
            pass: "pw".into(),
        });

        // 先等初始化列目录完成，之后的事件才是本轮关心的
        let mut evs: Vec<Ev> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            evs.extend(c.drain());
            if evs.iter().any(|e| matches!(e, Ev::Dir { .. })) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            evs.iter().any(|e| matches!(e, Ev::Dir { .. })),
            "初始化列目录都没返回"
        );

        let dir = std::env::temp_dir().join(format!("termix-nonblock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let local = dir.join("a.bin");
        let queued = dir.join("b.bin");

        c.send(Cmd::Download {
            remote: "a.bin".into(),
            local: local.clone(),
            tag: None,
            mode: ConflictMode::Overwrite,
            ask_id: 0,
        });
        // 下载已开始（RETR 要 600ms），此刻同时切目录 + 往队列追加第二个文件
        std::thread::sleep(Duration::from_millis(120));
        c.send(Cmd::List("/during_transfer".into()));
        c.send(Cmd::Download {
            remote: "b.bin".into(),
            local: queued.clone(),
            tag: None,
            mode: ConflictMode::Overwrite,
            ask_id: 0,
        });

        let deadline = Instant::now() + Duration::from_secs(8);
        let mut dir_at = None;
        let mut done_at = None;
        loop {
            let batch = c.drain();
            let base = evs.len();
            for (i, e) in batch.iter().enumerate() {
                if dir_at.is_none() && matches!(e, Ev::Dir { .. }) {
                    dir_at = Some(base + i);
                }
                if done_at.is_none() && matches!(e, Ev::Progress { done: true, .. }) {
                    done_at = Some(base + i);
                }
            }
            evs.extend(batch);
            if local.exists() && queued.exists() && dir_at.is_some() && done_at.is_some() {
                break;
            }
            if Instant::now() > deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        c.send(Cmd::Disconnect);
        stop.store(true, Ordering::SeqCst);
        let _ = server.join();

        assert_eq!(conns.load(Ordering::SeqCst), 2, "传输没有走第二条控制连接");
        assert!(dir_at.is_some(), "下载期间列目录没有返回");
        assert!(done_at.is_some(), "下载没有完成");
        assert!(
            dir_at.unwrap() < done_at.unwrap(),
            "列目录被下载阻塞了：Dir@{} 晚于下载完成@{}",
            dir_at.unwrap(),
            done_at.unwrap()
        );
        assert!(local.exists(), "第一个文件没落盘");
        assert!(queued.exists(), "传输中追加到队列的第二个文件没有执行");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 服务器只允许一条控制连接时，后台通道建不起来，必须自动回退到
    /// 主连接顺序传输——功能不能丢（只是这时传文件会占用交互线程）。
    #[test]
    fn transfer_falls_back_when_second_connection_is_refused() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            drop(listener); // 之后第二条控制连接直接被拒
            nonblock_mock_ctl(s);
        });

        let c = Client::spawn(Config {
            host: "127.0.0.1".into(),
            port,
            user: "tester".into(),
            pass: "pw".into(),
        });

        let mut evs: Vec<Ev> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            evs.extend(c.drain());
            if evs.iter().any(|e| matches!(e, Ev::Dir { .. })) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            evs.iter().any(|e| matches!(e, Ev::Dir { .. })),
            "初始化列目录都没返回"
        );

        let dir = std::env::temp_dir().join(format!("termix-fallback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let local = dir.join("a.bin");
        c.send(Cmd::Download {
            remote: "a.bin".into(),
            local: local.clone(),
            tag: None,
            mode: ConflictMode::Overwrite,
            ask_id: 0,
        });

        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            evs.extend(c.drain());
            if local.exists() || Instant::now() > deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        c.send(Cmd::Disconnect);
        let _ = server.join();

        assert!(local.exists(), "回退后文件没有传下来");
        assert!(
            evs.iter().any(|e| matches!(
                e,
                Ev::Toast { msg, error: true } if msg.contains("后台传输通道建立失败")
            )),
            "回退时没有给出明确提示"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
