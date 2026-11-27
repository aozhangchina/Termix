//! 拖到资源管理器：占位目录 + Copy Hook 外壳扩展（和 FileZilla 同一方案）
//!
//! 参考 <https://svn.filezilla-project.org/svn/FileZilla3/trunk/src/interface/dndobjects.cpp>
//! 与 `src/fzshellext/shellext.cpp`：
//!
//! 1. 在临时目录里建一个**空的占位目录** `termix-drag-<pid>-<时间戳>-<序号>`；
//! 2. 用普通的 CF_HDROP 把它拖出去（所以拖拽瞬间完成，多大都不卡）；
//! 3. 用户在资源管理器松手 → 系统要复制这个目录 → 回调我们注册的
//!    Copy Hook（`termix_shellext.dll`）；
//! 4. 扩展核对源路径后，把**目标目录**写进共享内存并返回 IDNO 拦下复制；
//! 5. 我们读完目标目录，把真正的文件直接下载到那里（进度在 Termix 里）。
//!
//! 本模块负责准备占位目录、维护共享内存、注册/卸载外壳扩展。

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, FALSE, HANDLE};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MapViewOfFile, PAGE_READWRITE, UnmapViewOfFile,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegDeleteTreeW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::System::Threading::{
    CreateMutexW, OpenMutexW, ReleaseMutex, SYNCHRONIZATION_ACCESS_RIGHTS, WaitForSingleObject,
};
use windows::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};

/// 注册表里的 CLSID（必须与 shellext/src/lib.rs 一致）
const CLSID: &str = "{5C1B7F4E-2A9D-4C73-9E51-7D3B6A2C4F18}";
/// 共享内存 / 互斥量名字（必须与 DLL 一致）
const MAP_NAME: &str = "Local\\TermixDragMap";
const MUTEX_NAME: &str = "Local\\TermixDragMutex";

const MAP_SIZE: usize = 4096;
const MAX_CHARS: usize = 512;
const OFF_VERSION: usize = 0;
const OFF_STATE: usize = 1;
const OFF_PATH: usize = 2;
const STATE_IDLE: u8 = 0;
const STATE_DRAGGING: u8 = 1;
const STATE_MATCHED: u8 = 2;
const STATE_MISMATCH: u8 = 3;
const PROTOCOL_VERSION: u8 = 1;

const MUTEX_RIGHTS: SYNCHRONIZATION_ACCESS_RIGHTS = SYNCHRONIZATION_ACCESS_RIGHTS(0x0010_0001);

/// 占位目录名前缀（DLL 用它快速筛掉无关的复制）
const DUMMY_PREFIX: &str = "termix-drag-";

/// 判断一个路径是不是拖出去时建的临时占位目录。
///
/// 占位目录里永远是空的，而且拖拽结束后会被清掉；如果用户又把它拖回
/// Termix 窗口，就会变成一次注定失败的上传（本地路径很快就没了）。
pub fn is_placeholder(p: &std::path::Path) -> bool {
    p.file_name()
        .map(|n| n.to_string_lossy().starts_with(DUMMY_PREFIX))
        .unwrap_or(false)
}

/// 每次拖拽都用不同的占位目录名，避免上一次拖拽的延迟回调串到这一次
static DRAG_SEQ: AtomicU64 = AtomicU64::new(0);
/// 每个进程至少通知 Explorer 一次，即使注册表项本来就是对的
static SHELL_NOTIFIED: AtomicBool = AtomicBool::new(false);

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 外壳扩展 DLL 的路径（与 exe 同目录）
pub fn dll_path() -> PathBuf {
    exe_dir().join("termix_shellext.dll")
}

/// 注册标记文件：内容为 DLL 路径，避免每次启动都去刷新 shell 关联
pub fn marker_path() -> PathBuf {
    std::env::temp_dir().join("termix-shellext.reg")
}

/// 主程序侧诊断日志（和 DLL 写同一个文件，便于一次看全链路）
pub fn log(msg: &str) {
    use std::io::Write;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(std::env::temp_dir().join("termix-shellext.log"))
    {
        let _ = writeln!(f, "{stamp} [termix] {msg}");
    }
}

/// DLL 存在才算可用
pub fn available() -> bool {
    dll_path().is_file()
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// ---------------------------------------------------------------- 注册表

/// 写一个 REG_SZ 值（直接走 Win32 API，不依赖 reg.exe）
fn reg_set(key_path: &str, value_name: Option<&str>, data: &str) -> bool {
    unsafe {
        let path = wide(key_path);
        let mut hkey = HKEY::default();
        let err = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(path.as_ptr()),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        );
        if err != windows::Win32::Foundation::ERROR_SUCCESS {
            log(&format!("reg_set 建键失败 {key_path}: {err:?}"));
            return false;
        }
        let value = wide(data);
        let name = value_name.map(wide);
        let name_ptr = match &name {
            Some(n) => PCWSTR(n.as_ptr()),
            None => PCWSTR::null(),
        };
        let bytes = std::slice::from_raw_parts(value.as_ptr() as *const u8, value.len() * 2);
        let err = RegSetValueExW(hkey, name_ptr, 0, REG_SZ, Some(bytes));
        let _ = RegCloseKey(hkey);
        err == windows::Win32::Foundation::ERROR_SUCCESS
    }
}

/// 读一个 REG_SZ 值（用于判断注册项是否仍然正确）
fn reg_get(key_path: &str, value_name: Option<&str>) -> Option<String> {
    unsafe {
        let path = wide(key_path);
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(path.as_ptr()),
            0,
            KEY_READ,
            &mut hkey,
        ) != windows::Win32::Foundation::ERROR_SUCCESS
        {
            return None;
        }
        let name = value_name.map(wide);
        let name_ptr = match &name {
            Some(n) => PCWSTR(n.as_ptr()),
            None => PCWSTR::null(),
        };
        let mut size: u32 = 0;
        let e1 = RegQueryValueExW(hkey, name_ptr, None, None, None, Some(&mut size));
        if e1 != windows::Win32::Foundation::ERROR_SUCCESS || size == 0 {
            let _ = RegCloseKey(hkey);
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        let e2 = RegQueryValueExW(
            hkey,
            name_ptr,
            None,
            None,
            Some(buf.as_mut_ptr()),
            Some(&mut size),
        );
        let _ = RegCloseKey(hkey);
        if e2 != windows::Win32::Foundation::ERROR_SUCCESS {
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

/// 删一整棵注册表子树
fn reg_delete_tree(key_path: &str) -> bool {
    unsafe {
        let path = wide(key_path);
        RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(path.as_ptr()))
            == windows::Win32::Foundation::ERROR_SUCCESS
    }
}

/// 通知 Explorer 重新读取 shell 扩展注册信息
///
/// FileZilla 的 `RegisterServer` 在写完注册表后必调
/// `SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, nullptr, nullptr)`。
/// 少了这一步，HKCU 里的 Copy Hook 要等 Explorer 重启才会被加载，
/// 表现就是"拖出去只复制了一个占位目录，什么都没下载"。
fn notify_shell() {
    unsafe {
        SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
    }
}

/// 注册（或刷新）外壳扩展；返回是否就绪
///
/// 每次启动 / 每次拖拽都会校验一遍真实注册表值，而不是只看标记文件——
/// 标记文件可能被清理工具删掉，注册表也可能被安全软件回滚。
pub fn ensure_registered() -> Result<(), String> {
    let dll = dll_path();
    if !dll.is_file() {
        return Err(format!("缺少 {}，无法启用拖到资源管理器", dll.display()));
    }
    let dll = dll.display().to_string();
    // 用反斜杠形式，和 Explorer 读到的 InProcServer32 一致
    let dll = dll.replace('/', "\\");

    let hook = r"Software\Classes\directory\shellex\CopyHookHandlers\TermixDrag";
    let clsid = format!(r"Software\Classes\CLSID\{CLSID}");
    let inproc = format!(r"Software\Classes\CLSID\{CLSID}\InProcServer32");

    let wanted: [(&str, Option<&str>, &str); 4] = [
        (hook, None, CLSID),
        (&clsid, None, "Termix Drag&Drop Shell Extension"),
        (&inproc, None, &dll),
        (&inproc, Some("ThreadingModel"), "Apartment"),
    ];

    let mut changed = false;
    for (key, name, value) in wanted {
        if reg_get(key, name).as_deref() == Some(value) {
            continue;
        }
        if !reg_set(key, name, value) {
            return Err(format!("写入注册表失败：{key} / {name:?}"));
        }
        changed = true;
    }

    // Explorer 会把 COM 注册信息缓存在自己进程里。注册表项本来就正确时也不能
    // 跳过通知，否则"注册表在、扩展却没加载"的情况会一直持续到重启 Explorer。
    let first = !SHELL_NOTIFIED.swap(true, Ordering::Relaxed);
    if changed || first {
        notify_shell();
        log(&format!(
            "外壳扩展注册项：changed={changed} first={first}，已通知 Explorer 刷新"
        ));
    }
    let _ = std::fs::write(marker_path(), &dll);
    Ok(())
}

/// 只读自检：返回 (是否就绪, 逐项说明)，**不修改注册表**
pub fn check() -> (bool, String) {
    let dll = dll_path();
    if !dll.is_file() {
        return (false, format!("缺少外壳扩展 DLL：{}", dll.display()));
    }
    let dll = dll.display().to_string().replace('/', "\\");
    let hook = r"Software\Classes\directory\shellex\CopyHookHandlers\TermixDrag";
    let clsid = format!(r"Software\Classes\CLSID\{CLSID}");
    let inproc = format!(r"Software\Classes\CLSID\{CLSID}\InProcServer32");
    let wanted: [(&str, Option<&str>, &str); 4] = [
        (hook, None, CLSID),
        (&clsid, None, "Termix Drag&Drop Shell Extension"),
        (&inproc, None, &dll),
        (&inproc, Some("ThreadingModel"), "Apartment"),
    ];
    let mut lines = Vec::new();
    let mut ok = true;
    for (key, name, value) in wanted {
        let got = reg_get(key, name);
        let good = got.as_deref() == Some(value);
        ok &= good;
        lines.push(format!(
            "{} {}{} = {}",
            if good { "✓" } else { "✗" },
            key,
            name.map(|n| format!("\\{n}")).unwrap_or_default(),
            got.unwrap_or_else(|| "<未设置>".into())
        ));
    }
    (ok, lines.join("\n"))
}

/// 卸载外壳扩展（注册表项）
pub fn unregister() {
    let _ = reg_delete_tree(r"Software\Classes\directory\shellex\CopyHookHandlers\TermixDrag");
    let _ = reg_delete_tree(&format!(r"Software\Classes\CLSID\{CLSID}"));
    notify_shell();
}

// ---------------------------------------------------------------- 共享内存

struct Mapping {
    map: HANDLE,
    view: *mut u8,
}

impl Mapping {
    fn open() -> Option<Mapping> {
        unsafe {
            let name = wide(MAP_NAME);
            let map = CreateFileMappingW(
                windows::Win32::Foundation::INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                0,
                MAP_SIZE as u32,
                PCWSTR(name.as_ptr()),
            )
            .ok()?;
            let view = MapViewOfFile(map, FILE_MAP_ALL_ACCESS, 0, 0, MAP_SIZE);
            if view.Value.is_null() {
                let _ = CloseHandle(map);
                return None;
            }
            Some(Mapping {
                map,
                view: view.Value as *mut u8,
            })
        }
    }

    fn put_state(&self, state: u8) {
        unsafe { *self.view.add(OFF_STATE) = state };
    }

    fn put_version(&self, v: u8) {
        unsafe { *self.view.add(OFF_VERSION) = v };
    }

    fn put_path(&self, s: &str) {
        let w: Vec<u16> = s.encode_utf16().collect();
        let n = w.len().min(MAX_CHARS - 1);
        unsafe {
            for (i, ch) in w[..n].iter().enumerate() {
                std::ptr::write_unaligned(self.view.add(OFF_PATH + i * 2) as *mut u16, *ch);
            }
            std::ptr::write_unaligned(self.view.add(OFF_PATH + n * 2) as *mut u16, 0);
        }
    }

    fn get_state(&self) -> u8 {
        unsafe { *self.view.add(OFF_STATE) }
    }

    fn get_path(&self) -> String {
        let mut buf: Vec<u16> = Vec::with_capacity(MAX_CHARS);
        unsafe {
            for i in 0..MAX_CHARS {
                let ch = std::ptr::read_unaligned(self.view.add(OFF_PATH + i * 2) as *const u16);
                if ch == 0 {
                    break;
                }
                buf.push(ch);
            }
        }
        String::from_utf16_lossy(&buf)
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            let _ = UnmapViewOfFile(windows::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.view as *mut c_void,
            });
            let _ = CloseHandle(self.map);
        }
    }
}

/// 拖放期间一直持有互斥量句柄，避免"刚建就关"导致 shell 扩展那边打不开
struct HeldMutex(HANDLE);

impl HeldMutex {
    fn create() -> Option<HeldMutex> {
        unsafe {
            let name = wide(MUTEX_NAME);
            CreateMutexW(None, FALSE, PCWSTR(name.as_ptr()))
                .ok()
                .map(HeldMutex)
        }
    }
}

impl Drop for HeldMutex {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn with_mutex<T>(f: impl FnOnce() -> T) -> T {
    unsafe {
        let name = wide(MUTEX_NAME);
        let mtx = OpenMutexW(MUTEX_RIGHTS, FALSE, PCWSTR(name.as_ptr()))
            .or_else(|_| CreateMutexW(None, FALSE, PCWSTR(name.as_ptr())));
        let Ok(mtx) = mtx else { return f() };
        if WaitForSingleObject(mtx, 2000) == windows::Win32::Foundation::WAIT_OBJECT_0 {
            let r = f();
            let _ = ReleaseMutex(mtx);
            let _ = CloseHandle(mtx);
            r
        } else {
            let _ = CloseHandle(mtx);
            f()
        }
    }
}

// ---------------------------------------------------------------- 拖放

/// 把占位目录的绝对路径规整成 Explorer 会报上来的样子。
///
/// `std::fs::canonicalize` 在 Windows 上会给 `\\?\C:\...`，而 Copy Hook
/// 拿到的是普通长路径；两边在 DLL 侧还会再做一次宽松比较，这里先去掉前缀。
fn canonical_display(p: &Path) -> String {
    let s = std::fs::canonicalize(p)
        .map(|x| x.display().to_string())
        .unwrap_or_else(|_| p.display().to_string());
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

/// 万一扩展没生效、Explorer 真把占位目录复制过去了，尽量擦掉这个垃圾。
fn remove_leaked(dir: &str, dummy_name: &str) {
    let p = Path::new(dir).join(dummy_name);
    if p.is_dir() {
        let _ = std::fs::remove_dir_all(&p);
    } else if p.exists() {
        let _ = std::fs::remove_file(&p);
    }
}

/// 拖一个占位目录出去，等用户松手后返回目标目录
///
/// * `Ok(Some(dir))`：用户在资源管理器里放到了某个目录
/// * `Ok(None)`：没落到目录（取消、拖到别处、扩展未加载）
pub fn drag(icon_png: Vec<u8>) -> Result<Option<String>, String> {
    // 每次拖拽都确认注册项还在（幂等，值没变时不会打扰 shell）
    ensure_registered()?;

    // 1) 空的占位目录。必须是**目录**：Windows 的 Copy Hook 只对文件夹的
    //    复制/移动回调；里面放文件反而会引来额外的回调和"目标已存在"提示。
    //    FileZilla 的 CreateDragDirectory 也是纯空目录（前缀 fz3-）。
    let seq = DRAG_SEQ.fetch_add(1, Ordering::Relaxed);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let dummy_name = format!("{DUMMY_PREFIX}{}-{stamp}-{seq}", std::process::id());
    let root = std::env::temp_dir().join(format!("termix-drag-{}", std::process::id()));
    let dir = root.join(&dummy_name);
    let _ = std::fs::remove_dir_all(&root);
    if std::fs::create_dir_all(&dir).is_err() {
        return Err("无法创建拖放占位目录".into());
    }
    let dummy_str = canonical_display(&dir);
    log(&format!("起拖 seq={seq} dummy={dummy_str}"));

    // 2) 共享内存里登记"正在拖这个占位目录"
    let _held = HeldMutex::create();
    let Some(map) = Mapping::open() else {
        let _ = std::fs::remove_dir_all(&root);
        return Err("无法创建共享内存".into());
    };
    with_mutex(|| {
        map.put_version(PROTOCOL_VERSION);
        map.put_path(&dummy_str);
        map.put_state(STATE_DRAGGING);
    });

    // 3) 真拖（阻塞到松手）
    let r = crate::winshell::start_file_drag(std::slice::from_ref(&dir), icon_png);

    // 4) 等 Copy Hook 回传。DoDragDrop 返回只代表"用户松手"，Explorer 的
    //    复制（以及 Copy Hook 回调）可能在稍后才发生；以前这里立刻读一次
    //    就删占位目录，结果状态永远还是 DRAGGING，目标目录拿不到。
    let deadline = Instant::now() + Duration::from_millis(2000);
    let mut outcome: (u8, String);
    loop {
        outcome = with_mutex(|| (map.get_state(), map.get_path()));
        if outcome.0 == STATE_MATCHED || outcome.0 == STATE_MISMATCH {
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    log(&format!(
        "拖放结束 ole={} state={} path={}",
        if r.is_ok() { "ok" } else { "err" },
        outcome.0,
        outcome.1
    ));

    // 5) 复位协议状态，避免下一次拖拽读到陈旧结果
    with_mutex(|| {
        map.put_path("");
        map.put_state(STATE_IDLE);
    });
    let _ = std::fs::remove_dir_all(&root);
    r?;

    let (state, dest) = outcome;
    if state == STATE_MATCHED && !dest.is_empty() {
        // 双保险：DLL 已规范化，这里再兜一次（老版本 DLL 可能回传完整目标路径）
        let target = normalize_target(&dest, &dummy_name);
        remove_leaked(&target, &dummy_name);
        log(&format!("目标目录 = {target}"));
        return Ok(Some(target));
    }

    if state == STATE_MISMATCH && !dest.is_empty() {
        // 扩展被加载了但没配对上（多半是旧 DLL / 路径短名差异），
        // 至少把 Explorer 复制过去的占位目录擦掉。
        let target = normalize_target(&dest, &dummy_name);
        remove_leaked(&target, &dummy_name);
    }
    Ok(None)
}

/// 目标路径规范化：如果末段是本次占位目录名，就取父目录
pub fn normalize_target(dest: &str, dummy_name: &str) -> String {
    let trimmed = dest.trim_end_matches(['\\', '/']);
    let name = trimmed.rsplit(['\\', '/']).next().unwrap_or("");
    if name.eq_ignore_ascii_case(dummy_name) || name.to_lowercase().starts_with(DUMMY_PREFIX) {
        let parent = trimmed[..trimmed.len() - name.len()].trim_end_matches(['\\', '/']);
        if !parent.is_empty() {
            return if parent.len() == 2 && parent.as_bytes()[1] == b':' {
                format!("{parent}\\")
            } else {
                parent.to_string()
            };
        }
    }
    trimmed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::{GUID, Interface, PCWSTR as W};
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    };
    use windows::Win32::UI::Shell::ICopyHookW;

    const CLSID_GUID: GUID = GUID::from_u128(0x5C1B7F4E_2A9D_4C73_9E51_7D3B6A2C4F18);

    fn setup(dummy: &str) -> (Mapping, HeldMutex) {
        // 让 DLL 的 100ms 节流窗口过去，避免跨用例互相影响
        std::thread::sleep(Duration::from_millis(150));
        let held = HeldMutex::create().expect("建互斥量失败");
        let map = Mapping::open().expect("建共享内存失败");
        with_mutex(|| {
            map.put_version(PROTOCOL_VERSION);
            map.put_path(dummy);
            map.put_state(STATE_DRAGGING);
        });
        (map, held)
    }

    fn hook() -> ICopyHookW {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            CoCreateInstance(&CLSID_GUID, None, CLSCTX_INPROC_SERVER)
        }
        .expect("CoCreateInstance 失败：DLL 没注册或加载不了")
    }

    /// 加载已注册的外壳扩展并手动调一次 CopyCallback，验证"DLL 能被系统加载 +
    /// 共享内存协议能对上 + 返回 IDNO 拦下复制"。
    #[test]
    fn shell_ext_matches_dummy_and_denies_copy() {
        let dummy = r"C:\Users\zhang\AppData\Local\Temp\termix-drag-1\termix-drag-1-2-0";
        let (map, _held) = setup(dummy);
        let hook = hook();
        let src = wide(dummy);
        let dst = wide(r"C:\Users\zhang\Desktop\termix-drag-1-2-0");
        let rc = unsafe {
            hook.CopyCallback(
                windows::Win32::Foundation::HWND(std::ptr::null_mut()),
                2,
                0,
                W(src.as_ptr()),
                0,
                W(dst.as_ptr()),
                0,
            )
        };
        assert_eq!(rc, 7, "应当返回 IDNO 拦下复制，实际 {rc}");
        let (st, dest) = with_mutex(|| (map.get_state(), map.get_path()));
        assert_eq!(st, STATE_MATCHED, "状态应变成已配对");
        assert_eq!(dest, r"C:\Users\zhang\Desktop", "目标目录没回传对");
    }

    /// 回归：Explorer 对同一次目录复制可能回调多次。第二次回调绝不能把
    /// 已经写好的 MATCHED / 目标目录覆盖成 MISMATCH（旧版就是这么丢掉目标的）。
    #[test]
    fn repeated_callback_keeps_matched_state() {
        let dummy = r"C:\Temp\termix-drag-9\termix-drag-9-1-0";
        let (map, _held) = setup(dummy);
        let hook = hook();
        let src = wide(dummy);
        let dst = wide(r"D:\Out\termix-drag-9-1-0");
        let call = || unsafe {
            hook.CopyCallback(
                windows::Win32::Foundation::HWND(std::ptr::null_mut()),
                2,
                0,
                W(src.as_ptr()),
                0,
                W(dst.as_ptr()),
                0,
            )
        };
        assert_eq!(call(), 7, "首次应拦下复制");
        std::thread::sleep(Duration::from_millis(150)); // 绕过节流，真正走到状态检查
        assert_eq!(call(), 6, "重复回调应放行且不再改状态");
        let (st, dest) = with_mutex(|| (map.get_state(), map.get_path()));
        assert_eq!(st, STATE_MATCHED, "状态不能被覆盖回 MISMATCH");
        assert_eq!(dest, r"D:\Out", "目标目录不能被覆盖");
    }

    /// 普通文件复制必须放行（不能干扰用户正常操作）
    #[test]
    fn shell_ext_ignores_normal_files() {
        let hook = hook();
        let src = wide(r"C:\Users\zhang\Documents\报告.docx");
        let dst = wide(r"C:\Users\zhang\Desktop");
        let rc = unsafe {
            hook.CopyCallback(
                windows::Win32::Foundation::HWND(std::ptr::null_mut()),
                2,
                0,
                W(src.as_ptr()),
                0,
                W(dst.as_ptr()),
                0,
            )
        };
        assert_eq!(rc, 6, "普通文件应返回 IDYES，实际 {rc}");
        let _ = Interface::as_raw(&hook);
    }

    #[test]
    fn normalize_target_strips_dummy_leaf() {
        assert_eq!(
            normalize_target(r"C:\Dest\termix-drag-7-1-0", "termix-drag-7-1-0"),
            r"C:\Dest"
        );
        assert_eq!(normalize_target(r"C:\Dest", "termix-drag-7-1-0"), r"C:\Dest");
    }

    /// 自检必须只读：连续两次结果一致，不会顺手改注册表
    #[test]
    fn check_does_not_modify_registry() {
        let (a, da) = check();
        let (b, db) = check();
        assert_eq!(a, b);
        assert_eq!(da, db);
        assert!(!da.is_empty());
    }
}
