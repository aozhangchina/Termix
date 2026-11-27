//! Termix 拖放扩展 —— 独立安装 / 卸载 / 自检工具（TermixSetup.exe）
//!
//! 新电脑上只要把整个 Termix 目录同步过来，双击本程序即可完成 Copy Hook 注册，
//! 不需要启动 Termix、不需要管理员权限、也不需要手工改注册表。
//!
//! 卸载同样由本程序负责，双击后选「2 卸载」即可：
//!   · 删掉 HKCU 下的 CopyHookHandlers\TermixDrag 与 CLSID 两个键；
//!   · 可选地把 Termix.exe / DLL / .bak 备份移到回收站以释放空间；
//!   · 卸载路径不加载 DLL，所以 DLL 已经被删掉时照样能清干净注册表。
//!
//! 用法：
//!   TermixSetup.exe                    交互菜单：安装 / 卸载 / 检查（双击默认）
//!   TermixSetup.exe --install          直接安装（等同旧版双击行为，脚本可用）
//!   TermixSetup.exe --uninstall        直接卸载：删除注册项并询问是否清理文件
//!   TermixSetup.exe --purge            卸载 + 不再询问，直接清理程序文件
//!   TermixSetup.exe --status           只检查，不改注册表
//!   TermixSetup.exe --restart-explorer 注册后重启资源管理器（会关掉已开窗口）
//!   TermixSetup.exe --quiet            脚本模式，不等待按键、不弹菜单
//!   TermixSetup.exe --yes              跳过重启资源管理器的确认

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use windows::Win32::Foundation::{ERROR_SUCCESS, FARPROC, HMODULE};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::Console::SetConsoleOutputCP;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, RegCloseKey, RegDeleteTreeW, RegOpenKeyExW, RegQueryValueExW,
};
use windows::Win32::UI::Shell::{
    FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_SILENT, ICopyHookW, IsUserAnAdmin,
    SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHFILEOPSTRUCTW, SHFileOperationW,
};
use windows::core::{GUID, PCSTR, PCWSTR};

/// 必须与 shellext/src/lib.rs 的 CLSID_STR 一致（运行时还会向 DLL 求证）
const CLSID: &str = "{5C1B7F4E-2A9D-4C73-9E51-7D3B6A2C4F18}";
const CLSID_GUID: GUID = GUID::from_u128(0x5C1B7F4E_2A9D_4C73_9E51_7D3B6A2C4F18);
const HOOK_KEY: &str = r"Software\Classes\directory\shellex\CopyHookHandlers\TermixDrag";
const CLSID_KEY: &str = r"Software\Classes\CLSID\{5C1B7F4E-2A9D-4C73-9E51-7D3B6A2C4F18}";
const INPROC_KEY: &str =
    r"Software\Classes\CLSID\{5C1B7F4E-2A9D-4C73-9E51-7D3B6A2C4F18}\InProcServer32";

type RegServerFn = unsafe extern "system" fn() -> i32;
type UnregServerFn = unsafe extern "system" fn() -> i32;
type CheckFn = unsafe extern "system" fn() -> u32;
type ClsidFn = unsafe extern "system" fn() -> *const u8;
type LenFn = unsafe extern "system" fn() -> usize;

const BIT_HOOK: u32 = 1;
const BIT_DESC: u32 = 1 << 1;
const BIT_PATH: u32 = 1 << 2;
const BIT_THREAD: u32 = 1 << 3;
const BIT_SELF: u32 = 1 << 4;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Install,
    Uninstall,
    Status,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn human(n: u64) -> String {
    const K: f64 = 1024.0;
    let f = n as f64;
    if f >= K * K * K {
        format!("{:.1} GB", f / (K * K * K))
    } else if f >= K * K {
        format!("{:.1} MB", f / (K * K))
    } else if f >= K {
        format!("{:.0} KB", f / K)
    } else {
        format!("{n} B")
    }
}

// ------------------------------------------------------------ 注册表读写

/// 读 HKCU 下的一个 REG_SZ，仅用于把实际值显示给用户
fn reg_get(key: &str, name: Option<&str>) -> Option<String> {
    unsafe {
        let k = wide(key);
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(k.as_ptr()), 0, KEY_READ, &mut hkey)
            != ERROR_SUCCESS
        {
            return None;
        }
        let n = name.map(wide);
        let p = match &n {
            Some(x) => PCWSTR(x.as_ptr()),
            None => PCWSTR::null(),
        };
        let mut size: u32 = 0;
        if RegQueryValueExW(hkey, p, None, None, None, Some(&mut size)) != ERROR_SUCCESS || size == 0
        {
            let _ = RegCloseKey(hkey);
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        let e = RegQueryValueExW(
            hkey,
            p,
            None,
            None,
            Some(buf.as_mut_ptr()),
            Some(&mut size),
        );
        let _ = RegCloseKey(hkey);
        if e != ERROR_SUCCESS {
            return None;
        }
        let units: Vec<u16> = buf
            .chunks_exact(2)
            .take(size as usize / 2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&c| c != 0)
            .collect();
        Some(String::from_utf16_lossy(&units))
    }
}

fn reg_exists(key: &str) -> bool {
    unsafe {
        let k = wide(key);
        let mut hkey = HKEY::default();
        let ok = RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(k.as_ptr()), 0, KEY_READ, &mut hkey)
            == ERROR_SUCCESS;
        if ok {
            let _ = RegCloseKey(hkey);
        }
        ok
    }
}

fn reg_del_tree(key: &str) {
    unsafe {
        let k = wide(key);
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(k.as_ptr()));
    }
}

fn show_value(label: &str, key: &str, name: Option<&str>) {
    match reg_get(key, name) {
        Some(v) => println!("  {label:<22} {v}"),
        None => println!("  {label:<22} <未设置>"),
    }
}

// ------------------------------------------------------------ 文件工具

/// 读 PE 头里的 Machine 字段，判断 DLL 是 x86 / x64 / ARM64
fn pe_machine(path: &Path) -> Result<(u64, u16), String> {
    let b = std::fs::read(path).map_err(|e| format!("读取失败：{e}"))?;
    if b.len() < 0x40 || &b[..2] != b"MZ" {
        return Err(
            "文件内容不是有效的 DLL（开头没有 MZ 标记）。若目录在 OneDrive 里，请先右键该 DLL →「始终保留在此设备上」，等同步完成再试。"
                .into(),
        );
    }
    let off = u32::from_le_bytes(b[0x3c..0x40].try_into().unwrap()) as usize;
    if off + 6 > b.len() || &b[off..off + 4] != b"PE\0\0" {
        return Err("PE 头损坏或不完整（可能还在同步中）".into());
    }
    let machine = u16::from_le_bytes([b[off + 4], b[off + 5]]);
    Ok((b.len() as u64, machine))
}

fn machine_name(m: u16) -> &'static str {
    match m {
        0x8664 => "x64",
        0x014c => "x86",
        0xaa64 => "ARM64",
        _ => "未知",
    }
}

/// 卸载时可以考虑清理的文件：只碰程序本体与备份，
/// servers.json（服务器列表）、termix.key（密码密钥）是用户数据，永远不碰；
/// 本程序自己正在运行，也不在列表里。
fn binary_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for name in ["Termix.exe", "termix_shellext.dll"] {
        let p = dir.join(name);
        if p.is_file() {
            out.push(p);
        }
    }
    if let Ok(rd) = std::fs::read_dir(dir) {
        let mut baks: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.file_name()
                        .map(|n| n.to_string_lossy().ends_with(".bak"))
                        .unwrap_or(false)
            })
            .collect();
        baks.sort();
        out.extend(baks);
    }
    out
}

/// 移到回收站（FOF_ALLOWUNDO），不是直接删除 —— 万一还要用可以从回收站还原
fn recycle(paths: &[PathBuf]) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    if paths.is_empty() {
        return Ok(());
    }
    let mut from: Vec<u16> = Vec::new();
    for p in paths {
        from.extend(p.as_os_str().encode_wide());
        from.push(0);
    }
    from.push(0); // 双 0 结尾

    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT).0 as u16,
        ..Default::default()
    };
    let rc = unsafe { SHFileOperationW(&mut op) };
    if rc != 0 {
        return Err(format!("SHFileOperationW 返回 {rc}"));
    }
    if op.fAnyOperationsAborted.as_bool() {
        return Err("操作被取消或部分文件被占用".into());
    }
    Ok(())
}

// ------------------------------------------------------------ 交互

fn ask_line(prompt: &str) -> Option<String> {
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    match std::io::stdin().read_line(&mut line) {
        Ok(0) | Err(_) => None, // 非交互（管道/重定向/无控制台）
        _ => Some(line.trim().to_string()),
    }
}

fn ask_yes(prompt: &str) -> bool {
    matches!(ask_line(prompt).as_deref(), Some("y") | Some("Y") | Some("yes") | Some("是"))
}

/// 双击时的主菜单：以前只有「安装」，现在卸载也是一等公民
fn choose_mode() -> Mode {
    println!();
    println!("请选择要执行的操作：");
    println!("  1  安装 / 修复   把拖放扩展注册到 HKCU（可重复运行）");
    println!("  2  卸载          删除注册项，可选清理程序文件");
    println!("  3  仅检查        只显示当前状态，不改动任何东西");
    println!("  0  退出");
    loop {
        match ask_line("输入序号后回车 [1]: ") {
            None => {
                println!("1（非交互输入，按默认安装继续）");
                return Mode::Install;
            }
            Some(s) => match s.as_str() {
                "" | "1" => return Mode::Install,
                "2" => return Mode::Uninstall,
                "3" => return Mode::Status,
                "0" | "q" | "Q" => {
                    println!("已退出，未做任何改动。");
                    std::process::exit(0);
                }
                _ => println!("只能输入 0 / 1 / 2 / 3。"),
            },
        }
    }
}

// ------------------------------------------------------------ DLL / COM

fn sym<T: Copy>(h: HMODULE, name: &'static [u8]) -> Option<T> {
    unsafe {
        let p: FARPROC = GetProcAddress(h, PCSTR(name.as_ptr()));
        p.map(|f| std::mem::transmute_copy(&f))
    }
}

/// 真正按 CLSID 创建一次 COM 对象：这一步能验证 Explorer 也能找到并加载 DLL
fn com_probe() -> Result<(), String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let obj: windows::core::Result<ICopyHookW> =
            CoCreateInstance(&CLSID_GUID, None, CLSCTX_INPROC_SERVER);
        match obj {
            Ok(_) => Ok(()),
            Err(e) => Err(format!("{e}")),
        }
    }
}

fn restart_explorer() {
    println!("  正在重启资源管理器（桌面会闪一下，已打开的文件夹窗口会关闭）…");
    let _ = Command::new("taskkill")
        .args(["/F", "/IM", "explorer.exe"])
        .status();
    std::thread::sleep(Duration::from_millis(900));
    let _ = Command::new("explorer.exe").spawn();
    println!("  已重新启动 explorer.exe");
}

fn help() {
    println!(
        "Termix 拖放扩展 安装 / 卸载 / 注册工具\n\
         \n\
         TermixSetup.exe                    交互菜单：安装 / 卸载 / 检查（双击默认）\n\
         TermixSetup.exe --install          直接安装 / 修复（等同旧版双击）\n\
         TermixSetup.exe --uninstall        直接卸载：删除注册项\n\
         TermixSetup.exe --purge            卸载并直接清理程序文件（不再询问）\n\
         TermixSetup.exe --status           只检查，不改注册表\n\
         TermixSetup.exe --restart-explorer 注册后重启资源管理器\n\
         TermixSetup.exe --yes              跳过重启确认\n\
         TermixSetup.exe --quiet            脚本模式，不等待按键、不弹菜单\n\
         \n\
         也可以让主程序自动处理：直接运行 Termix.exe，或 Termix.exe --register-shellext\n\
         主程序移除注册项：Termix.exe --unregister-shellext"
    );
}

struct Dll {
    handle: HMODULE,
    register: RegServerFn,
    check: CheckFn,
    /// 仅用于确认 DLL 是配套版本；卸载不走这里（DLL 可能已经不存在）
    #[allow(dead_code)]
    unregister: UnregServerFn,
}

fn load_dll(path: &Path) -> Result<Dll, String> {
    let w = wide(&path.display().to_string());
    let handle = unsafe { LoadLibraryW(PCWSTR(w.as_ptr())) }
        .map_err(|e| format!("LoadLibraryW 失败：{e}"))?;
    unsafe {
        let register: Option<RegServerFn> = sym(handle, b"DllRegisterServer\0");
        let unregister: Option<UnregServerFn> = sym(handle, b"DllUnregisterServer\0");
        let check: Option<CheckFn> = sym(handle, b"TermixRegCheck\0");
        let clsid: Option<ClsidFn> = sym(handle, b"TermixClsid\0");
        let len: Option<LenFn> = sym(handle, b"TermixClsidLen\0");
        let (Some(register), Some(unregister), Some(check), Some(clsid), Some(len)) =
            (register, unregister, check, clsid, len)
        else {
            return Err("DLL 缺少必要的导出函数（可能是旧版本），请用同目录的 Termix.exe 重新生成或重新拷贝完整目录".into());
        };
        let ptr = clsid();
        let n = len();
        if ptr.is_null() || n == 0 || n > 256 {
            return Err("DLL 返回的 CLSID 无效".into());
        }
        let got = std::str::from_utf8(std::slice::from_raw_parts(ptr, n))
            .map_err(|_| "DLL 返回的 CLSID 不是 UTF-8".to_string())?;
        if got != CLSID {
            return Err(format!(
                "DLL 的 CLSID 是 {got}，本工具预期 {CLSID}；两者版本不一致，请整套替换文件"
            ));
        }
        println!("  CLSID 校验通过           {got}");
        Ok(Dll {
            handle,
            register,
            check,
            unregister,
        })
    }
}

fn describe_check(mask: u32) {
    if mask == 0 {
        println!("  四项注册值全部正确");
        return;
    }
    println!("  发现 {} 项异常：", mask.count_ones());
    if mask & BIT_HOOK != 0 {
        println!("    · CopyHookHandlers\\TermixDrag 的默认值不是本扩展的 CLSID");
    }
    if mask & BIT_DESC != 0 {
        println!("    · CLSID 项的说明文字缺失");
    }
    if mask & BIT_PATH != 0 {
        println!("    · InProcServer32 指向的 DLL 路径与当前目录不一致（常见于换电脑 / 目录被移动）");
    }
    if mask & BIT_THREAD != 0 {
        println!("    · ThreadingModel 不是 Apartment");
    }
    if mask & BIT_SELF != 0 {
        println!("    · DLL 取不到自身路径（极少见）");
    }
}

// ------------------------------------------------------------ 卸载

fn run_uninstall(dir: &Path, purge: bool, quiet: bool) -> i32 {
    // 卸载不加载 DLL：DLL 被删掉了也得能清干净注册表，而且加载会锁住文件，
    // 后面就没法把 DLL 移到回收站了。
    println!("\n[3] 卸载注册项");
    let had_hook = reg_exists(HOOK_KEY);
    let had_clsid = reg_exists(CLSID_KEY);
    println!(
        "  CopyHookHandlers        {}",
        if had_hook { "已注册" } else { "未注册" }
    );
    println!(
        "  CLSID                   {}",
        if had_clsid { "已注册" } else { "未注册" }
    );

    reg_del_tree(HOOK_KEY);
    reg_del_tree(CLSID_KEY);
    // Explorer 只在收到通知后才重新读 HKCU 里的 Copy Hook
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };

    let gone = !reg_exists(HOOK_KEY) && !reg_exists(CLSID_KEY);
    if gone {
        println!("  ✓ 两个注册项已删除，并已通知资源管理器");
        if had_hook || had_clsid {
            println!("    已打开的文件夹窗口建议关掉重开，拖放回调才会彻底消失");
        }
    } else {
        println!("  ✗ 注册项仍然存在，可能被安全软件拦截");
        println!("    可手动删除：HKCU\\{HOOK_KEY}");
        println!("                HKCU\\{CLSID_KEY}");
    }

    println!("\n[4] 磁盘空间（可选）");
    let files = binary_files(dir);
    let mut freed = 0u64;
    let mut recycled = false;
    if files.is_empty() {
        println!("  目录里没有需要清理的程序文件");
    } else {
        let total: u64 = files
            .iter()
            .map(|f| std::fs::metadata(f).map(|m| m.len()).unwrap_or(0))
            .sum();
        for f in &files {
            let sz = std::fs::metadata(f).map(|m| m.len()).unwrap_or(0);
            println!(
                "  {:<28}{:>10}",
                f.file_name().unwrap_or_default().to_string_lossy(),
                human(sz)
            );
        }
        println!("  {:<28}{:>10}", "合计", human(total));
        println!("  上面只有程序本体和备份；servers.json（服务器列表）、");
        println!("  termix.key（密码密钥）是你的数据，本工具不会动。");
        let go = if purge {
            true
        } else if quiet {
            false
        } else {
            ask_yes(&format!(
                "  把这 {} 个文件移到回收站？[y/N] ",
                files.len()
            ))
        };
        if go {
            match recycle(&files) {
                Ok(()) => {
                    recycled = true;
                    freed = total;
                    println!("  ✓ 已移到回收站，{}，清空回收站后释放", human(total));
                    println!("    需要恢复：从回收站还原这几个文件，再运行本工具选 1 即可");
                }
                Err(e) => {
                    println!("  ✗ 移到回收站失败：{e}");
                    println!("    可以手动删除：{}", dir.display());
                }
            }
        } else {
            println!("  已跳过，文件仍保留在 {}", dir.display());
        }
        println!("  · TermixSetup.exe 自己正在运行，删不掉；不再需要时直接删它");
    }

    println!("\n============================================================");
    if gone {
        println!(" 结论：已卸载。从 Termix 拖到资源管理器/桌面不再可用；");
        println!("       重新运行本工具选 1（或 --install）即可恢复。");
        if recycled {
            println!("  · 程序文件已移入回收站（{}），配置与密钥未动", human(freed));
        } else if !files.is_empty() {
            println!("  · 程序文件仍保留，磁盘空间未释放");
        }
        println!("  · 传文件不受影响：Termix 内部的 SFTP 上传下载照常工作");
    } else {
        println!(" 结论：卸载未完成，请按上面的提示处理后重新运行。");
    }
    println!("============================================================");
    if gone { 0 } else { 1 }
}

// ------------------------------------------------------------ 安装 / 检查

fn run_install(dir: &Path, status_only: bool, restart: bool, yes: bool) -> i32 {
    let dll = dir.join("termix_shellext.dll");
    println!("\n[3] 加载 DLL 并校验导出");
    let loaded = match load_dll(&dll) {
        Ok(v) => v,
        Err(e) => {
            println!("  ✗ {e}");
            return 1;
        }
    };
    let _keep_loaded = loaded.handle;

    println!("\n[4] 当前注册表状态 (HKCU\\Software\\Classes)");
    show_value("Copy Hook → CLSID", HOOK_KEY, None);
    show_value("CLSID 说明", CLSID_KEY, None);
    show_value("InProcServer32", INPROC_KEY, None);
    show_value("ThreadingModel", INPROC_KEY, Some("ThreadingModel"));
    let before = unsafe { (loaded.check)() };
    describe_check(before);

    let mut failed = false;

    if status_only {
        println!("\n[5] --status 模式：不修改注册表");
        if before != 0 {
            failed = true;
        }
    } else {
        println!("\n[5] 注册");
        let hr = unsafe { (loaded.register)() };
        if hr < 0 {
            println!("  ✗ DllRegisterServer 返回 0x{hr:08X}（写 HKCU 失败，可能被安全软件拦截）");
            failed = true;
        } else {
            println!("  ✓ 已写入 4 个注册项并发送 SHCNE_ASSOCCHANGED");
        }
        let after = unsafe { (loaded.check)() };
        if after != 0 {
            println!("  ✗ 复查仍未通过：");
            describe_check(after);
            failed = true;
        } else {
            println!("  ✓ 复查：四项注册值全部正确");
        }
    }

    if !status_only {
        println!("\n[6] COM 加载验证");
        match com_probe() {
            Ok(()) => println!("  ✓ CoCreateInstance 成功，资源管理器可以加载这个 Copy Hook"),
            Err(e) => {
                println!("  ✗ 无法创建 COM 对象：{e}");
                println!("    常见原因：DLL 被安全软件拦截、路径含特殊字符、或 Explorer 缓存未刷新。");
                failed = true;
            }
        }
    }

    if restart && !status_only {
        let confirmed = yes || ask_yes("\n即将重启资源管理器（会关闭所有已打开的文件夹窗口），确认？[y/N] ");
        if confirmed {
            println!();
            restart_explorer();
        } else {
            println!("\n  已跳过重启（已打开的文件夹窗口建议手动关掉重开）。");
        }
    }

    println!("\n============================================================");
    if failed {
        println!(" 结论：未就绪，请按上面的提示处理后重新运行本工具。");
    } else if status_only {
        println!(" 结论：注册状态正常，可以直接使用文件拖拽。");
    } else {
        println!(" 结论：已就绪，可以直接使用文件拖拽。");
        println!("  · 从 Termix 文件列表拖到资源管理器/桌面 = 下载");
        println!("  · 从资源管理器拖进 Termix 窗口 = 上传（这一方向不需要注册表）");
        println!("  · 已打开的资源管理器窗口若没反应，关掉重开，或加 --restart-explorer");
        println!("  · 请勿用管理员身份运行 Termix");
        println!("  · 不需要了：双击本工具选 2，或 TermixSetup.exe --uninstall");
    }
    println!("============================================================");
    if failed { 1 } else { 0 }
}

// ------------------------------------------------------------ 入口

fn main() {
    unsafe {
        let _ = SetConsoleOutputCP(65001);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "/?" || a == "-h") {
        help();
        return;
    }
    let has = |n: &str| args.iter().any(|a| a == n);

    let status_only = has("--status");
    let purge = has("--purge");
    // --unregister 是旧参数名，保留兼容
    let want_uninstall = has("--uninstall") || has("--unregister") || purge;
    let want_install = has("--install") || has("--register");
    let restart = has("--restart-explorer");
    let quiet = has("--quiet");
    let yes = has("--yes");

    println!("============================================================");
    println!(" Termix 拖放扩展 · 安装 / 卸载 / 自检工具");
    println!("============================================================");

    // 没有明确参数时（双击）给菜单，不再一声不吭地直接装；
    // 但 --quiet / 管道输入仍按老行为默认安装，脚本不会卡住。
    let mode = if status_only {
        Mode::Status
    } else if want_uninstall {
        Mode::Uninstall
    } else if want_install || quiet {
        Mode::Install
    } else {
        choose_mode()
    };

    let dir = exe_dir();
    println!("\n[1] 运行环境");
    println!("  程序目录                 {}", dir.display());
    println!(
        "  进程位数                 {} 位",
        if cfg!(target_pointer_width = "64") { "64" } else { "32" }
    );
    let admin = unsafe { IsUserAnAdmin().as_bool() };
    println!("  管理员身份               {}", if admin { "是" } else { "否" });
    if admin {
        println!("  ⚠ 以管理员运行有两个副作用：注册项写进的是提升后账户的 HKCU，");
        println!("    且 UIPI 会阻断拖拽与共享内存通信。请改用普通权限运行本工具和 Termix。");
    }

    let dll = dir.join("termix_shellext.dll");
    println!("\n[2] 文件检查");
    let mut dll_ready = false;
    match if dll.is_file() {
        pe_machine(&dll)
    } else {
        Err(format!("找不到 {}", dll.display()))
    } {
        Ok((size, machine)) => {
            let want64 = cfg!(target_pointer_width = "64");
            let ok_machine = if want64 { machine == 0x8664 } else { machine == 0x014c };
            println!(
                "  {} termix_shellext.dll    {size} 字节，{}{}",
                if ok_machine { "✓" } else { "✗" },
                machine_name(machine),
                if ok_machine { "" } else { "（位数不匹配！）" }
            );
            if ok_machine {
                dll_ready = true;
            } else {
                println!(
                    "    本程序是 {} 位，DLL 是 {}；请换用匹配的版本。",
                    if want64 { "64" } else { "32" },
                    machine_name(machine)
                );
            }
        }
        Err(e) => println!("  ✗ {e}"),
    }
    if !dll_ready && mode != Mode::Uninstall {
        println!("    请把 termix_shellext.dll 放在本程序同一目录（和 Termix.exe 一起同步过来）。");
        finish(1, quiet);
    }
    if !dll_ready {
        println!("    卸载不需要这个文件，继续清理注册表。");
    }
    println!(
        "  {} Termix.exe            {}",
        if dir.join("Termix.exe").is_file() { "✓" } else { "·" },
        if dir.join("Termix.exe").is_file() { "存在" } else { "不在同目录（不影响注册）" }
    );

    let code = match mode {
        Mode::Uninstall => run_uninstall(&dir, purge, quiet),
        // 注意：只看 mode，不能直接用命令行里的 status_only —— 菜单里选 3 也要生效
        Mode::Status => run_install(&dir, true, restart, yes),
        Mode::Install => run_install(&dir, false, restart, yes),
    };
    finish(code, quiet);
}

fn finish(code: i32, quiet: bool) -> ! {
    if !quiet {
        println!("\n按回车键关闭…");
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
    }
    std::process::exit(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machine_names_cover_common_architectures() {
        assert_eq!(machine_name(0x8664), "x64");
        assert_eq!(machine_name(0x014c), "x86");
        assert_eq!(machine_name(0xaa64), "ARM64");
        assert_eq!(machine_name(0x1234), "未知");
    }

    #[test]
    fn pe_machine_parses_x64_and_rejects_placeholder() {
        let p = std::env::temp_dir().join(format!("termix-setup-pe-{}.bin", std::process::id()));
        // OneDrive 占位文件 / 同步未完成：读到的不是 PE
        let _ = std::fs::write(&p, b"not a dll yet");
        assert!(pe_machine(&p).is_err());
        let _ = std::fs::remove_file(&p);

        let mut b = vec![0u8; 0x100];
        b[0] = b'M';
        b[1] = b'Z';
        b[0x3c..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        b[0x40..0x44].copy_from_slice(b"PE\0\0");
        b[0x44..0x46].copy_from_slice(&0x8664u16.to_le_bytes());
        let _ = std::fs::write(&p, &b);
        assert_eq!(pe_machine(&p).unwrap(), (0x100, 0x8664));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn registry_keys_all_reference_the_same_clsid() {
        assert!(CLSID_KEY.contains(CLSID.trim_matches(['{', '}'])));
        assert!(INPROC_KEY.starts_with(CLSID_KEY));
        assert!(HOOK_KEY.contains("CopyHookHandlers"));
        assert!(wide("abc").ends_with(&[0]));
    }

    #[test]
    fn human_sizes_are_readable() {
        assert_eq!(human(512), "512 B");
        assert_eq!(human(2048), "2 KB");
        assert_eq!(human(7 * 1024 * 1024), "7.0 MB");
    }

    /// 清理列表只能包含程序本体，绝不能带上用户数据
    #[test]
    fn binary_files_skips_user_data() {
        let dir = std::env::temp_dir().join(format!("termix-setup-files-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        for n in [
            "Termix.exe",
            "termix_shellext.dll",
            "servers.json",
            "termix.key",
            "TermixSetup.exe",
            "Termix.exe.1.bak",
        ] {
            let _ = std::fs::write(dir.join(n), b"x");
        }
        let names: Vec<String> = binary_files(&dir)
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert!(names.contains(&"Termix.exe".to_string()));
        assert!(names.contains(&"termix_shellext.dll".to_string()));
        assert!(names.contains(&"Termix.exe.1.bak".to_string()));
        assert!(!names.iter().any(|n| n == "servers.json" || n == "termix.key"));
        assert!(!names.iter().any(|n| n == "TermixSetup.exe"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
