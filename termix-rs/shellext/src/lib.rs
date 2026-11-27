//! Termix 拖放外壳扩展（Copy Hook）
//!
//! 和 FileZilla 的 `fzshellext` 同一套路（参考
//! <https://svn.filezilla-project.org/svn/FileZilla3/trunk/src/fzshellext/shellext.cpp>）：
//!
//! 1. Termix 拖出去的不是真文件，而是一个**空的占位目录**（名字带 `termix-drag-` 前缀），
//!    同时在命名共享内存里写下"正在拖这个占位目录"；
//! 2. 用户在资源管理器松手 → 系统执行复制 → 回调注册在
//!    `directory\shellex\CopyHookHandlers` 下的本扩展；
//! 3. 本扩展核对源路径是否就是共享内存里登记的那个占位目录，若是：
//!    * 把**目标目录**写回共享内存，状态置为"已配对"；
//!    * 返回 `IDNO`，让资源管理器放弃这次复制（所以目标目录里不会留垃圾）；
//! 4. Termix 读到目标目录，自己把真正的文件下载到那里（进度显示在 Termix 里）。
//!
//! 与 FileZilla 的 `CopyCallback` 保持一致的两个关键防护：
//! * **只在 `state == DRAGGING` 时处理**。Explorer 对同一次目录复制可能回调多次
//!   （顶层目录、子项、重试），若不做状态检查，第二次回调会拿"已经写回的目标路径"
//!   去和源路径比较而判定不匹配，把 `MATCHED` 覆盖成 `MISMATCH`，主程序就永远
//!   拿不到目标目录 —— 这是之前拖出总报"没拿到目标目录"的主因之一。
//! * **校验协议版本**并做 100ms 节流，避免无关回调干扰。
//!
//! 本 DLL 只负责"拦下这次复制 + 回传目标路径"，不做任何传输。

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::core::{implement, Interface, GUID, HRESULT, PCWSTR};
use windows::Win32::Foundation::{
    BOOL, CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, CloseHandle, E_FAIL, E_POINTER, FALSE,
    HMODULE, S_FALSE, S_OK, WAIT_OBJECT_0,
};
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl, IDataObject};
use windows::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GetModuleFileNameW, GetModuleHandleExW,
};
use windows::Win32::System::Memory::{
    FILE_MAP_ALL_ACCESS, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegDeleteTreeW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    ICopyHookW, ICopyHookW_Impl, IShellExtInit, IShellExtInit_Impl, SHCNE_ASSOCCHANGED,
    SHCNF_IDLIST, SHChangeNotify,
};

/// 本扩展的 CLSID（Termix 注册表项里用同一个值）
const CLSID_STR: &str = "{5C1B7F4E-2A9D-4C73-9E51-7D3B6A2C4F18}";
const CLSID_BYTES: GUID = GUID::from_u128(0x5C1B7F4E_2A9D_4C73_9E51_7D3B6A2C4F18);

/// 与 Termix 主程序约定的共享内存 / 互斥量名字（要和 termix 侧逐字一致）
const MAP_NAME: &str = "Local\\TermixDragMap";
const MUTEX_NAME: &str = "Local\\TermixDragMutex";

const MAP_SIZE: usize = 4096;
const MAX_CHARS: usize = 512;
const OFF_VERSION: usize = 0;
const OFF_STATE: usize = 1;
const OFF_PATH: usize = 2;

const STATE_DRAGGING: u8 = 1;
const STATE_MATCHED: u8 = 2;
const STATE_MISMATCH: u8 = 3;
const PROTOCOL_VERSION: u8 = 1;

const FO_COPY: u32 = 2;
const FO_MOVE: u32 = 3;
const IDYES: u32 = 6;
const IDNO: u32 = 7;

/// 占位目录名前缀（Termix 生成，用于快速筛掉无关的复制操作）
const DUMMY_PREFIX: &str = "termix-drag-";

/// 全局节流：Explorer 可能在极短时间内对同一操作回调多次（参考 FileZilla 的 FLastTicks）
static LAST_TICKS: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------- 工厂

#[implement(IClassFactory)]
struct Factory;

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Option<&windows::core::IUnknown>,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> windows::core::Result<()> {
        if outer.is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        if riid.is_null() || ppv.is_null() {
            return Err(E_POINTER.into());
        }
        let obj: windows::core::IUnknown = ShellExt.into();
        let hr = unsafe { obj.query(riid, ppv) };
        if hr.is_ok() { Ok(()) } else { Err(hr.into()) }
    }

    fn LockServer(&self, _lock: BOOL) -> windows::core::Result<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------- 扩展本体

#[implement(IShellExtInit, ICopyHookW)]
struct ShellExt;

impl IShellExtInit_Impl for ShellExt_Impl {
    fn Initialize(
        &self,
        _folder: *const ITEMIDLIST,
        _data: Option<&IDataObject>,
        _key: HKEY,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

impl ICopyHookW_Impl for ShellExt_Impl {
    fn CopyCallback(
        &self,
        _hwnd: windows::Win32::Foundation::HWND,
        wfunc: u32,
        _wflags: u32,
        pszsrcfile: &PCWSTR,
        _srcattrs: u32,
        pszdestfile: &PCWSTR,
        _destattrs: u32,
    ) -> u32 {
        if wfunc != FO_COPY && wfunc != FO_MOVE {
            return IDYES;
        }
        let src = unsafe { pszsrcfile.to_string() }.unwrap_or_default();
        let dest = unsafe { pszdestfile.to_string() }.unwrap_or_default();
        if src.is_empty() || dest.is_empty() {
            return IDYES;
        }
        // 只有自己拖出去的占位目录才处理，别干扰用户正常的复制
        let name = src.rsplit(['\\', '/']).next().unwrap_or("");
        if !name.to_lowercase().starts_with(DUMMY_PREFIX) {
            return IDYES;
        }

        // 同一次复制的重复回调：直接放行，绝不覆盖共享内存里已经写好的结果
        let ticks = now_ms();
        let last = LAST_TICKS.load(Ordering::Relaxed);
        if last != 0 && ticks.wrapping_sub(last) < 100 {
            log(&format!("throttle src={src} dst={dest}"));
            return IDYES;
        }
        LAST_TICKS.store(ticks, Ordering::Relaxed);

        log(&format!("callback wfunc={wfunc} src={src} dst={dest}"));
        if try_match(&src, &dest) {
            // 拦下这次复制：目标目录里不会出现占位目录
            IDNO
        } else {
            IDYES
        }
    }
}

/// 诊断日志（%TEMP%\termix-shellext.log）：回调有没有被调、参数是什么、匹配结果
fn log(msg: &str) {
    use std::io::Write;
    let path = std::env::temp_dir().join("termix-shellext.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{} {}", now_ms(), msg);
    }
}

/// 核对源路径与共享内存里登记的是否一致；一致就把目标目录写回去
fn try_match(src: &str, dest: &str) -> bool {
    unsafe {
        let Ok(map) = OpenFileMappingW(FILE_MAP_ALL_ACCESS.0, FALSE, wstr(MAP_NAME)) else {
            log("打不开共享内存：可能是扩展未注册，或主程序与本 DLL 版本不一致");
            return false;
        };
        let view = MapViewOfFile(map, FILE_MAP_ALL_ACCESS, 0, 0, MAP_SIZE);
        if view.Value.is_null() {
            let _ = CloseHandle(map);
            log("MapViewOfFile 失败");
            return false;
        }
        let base = view.Value as *mut u8;

        // 用 CreateMutexW 而不是 OpenMutexW：即便主程序那侧还没建（或刚关掉），
        // 这里也能拿到同名对象，不会因为句柄短暂消失而直接放行复制。
        let name = wstr(MUTEX_NAME);
        let mtx = match CreateMutexW(None, FALSE, name) {
            Ok(h) => Some(h),
            Err(_) => None,
        };

        let mut matched = false;
        match mtx {
            Some(h) => {
                if WaitForSingleObject(h, 2000) == WAIT_OBJECT_0 {
                    matched = do_match(base, src, dest);
                    let _ = ReleaseMutex(h);
                } else {
                    log("等待互斥量超时");
                }
                let _ = CloseHandle(h);
            }
            None => matched = do_match(base, src, dest),
        }

        let _ = UnmapViewOfFile(view);
        let _ = CloseHandle(map);
        log(&format!("matched={matched}"));
        matched
    }
}

unsafe fn do_match(base: *mut u8, src: &str, dest: &str) -> bool {
    let ver = *base.add(OFF_VERSION);
    let st = *base.add(OFF_STATE);
    let stored = read_path(base);
    log(&format!("do_match ver={ver} state={st} stored={stored}"));

    // 和 FileZilla 一样：版本够新 + 正处于拖拽中，才认这次回调。
    // 一旦已经 MATCHED，后续重复回调直接放行，不能把结果改回 MISMATCH。
    if ver < PROTOCOL_VERSION || st != STATE_DRAGGING {
        log("跳过：版本不符或当前不在拖拽状态");
        return false;
    }
    if !path_eq(&stored, src) {
        log("跳过：源路径不是本次登记的占位目录");
        // 即便没配对上，也把目标位置记下来，主程序至少能擦掉 Explorer
        // 复制过去的占位目录，并据此给出更准确的诊断。
        let target = normalize_dest(dest);
        write_path(base, &target);
        *base.add(OFF_STATE) = STATE_MISMATCH;
        return false;
    }

    let target = normalize_dest(dest);
    log(&format!("回传目标目录 {target}"));
    write_path(base, &target);
    *base.add(OFF_STATE) = STATE_MATCHED;
    true
}

/// 路径比较：忽略大小写、统一斜杠、去掉 `\\?\` 前缀、允许结尾多一个分隔符
fn path_eq(a: &str, b: &str) -> bool {
    let norm = |s: &str| {
        s.strip_prefix(r"\\?\")
            .unwrap_or(s)
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase()
    };
    norm(a) == norm(b)
}

/// `DestFile` 在不同 Windows / 不同拖放目标下有两种形态：
///   * `C:\dest\termix-drag-123-4`（完整目标路径，FileZilla 的 GetTarget 会砍掉最后一段）
///   * `C:\dest`（目标目录本身）
/// 只在末段确实是本次占位目录（或它的 " (2)" 副本）时才砍掉，其余原样保留。
fn normalize_dest(dest: &str) -> String {
    let trimmed = dest.trim_end_matches(['\\', '/']);
    let name = trimmed.rsplit(['\\', '/']).next().unwrap_or("");
    if name.to_lowercase().starts_with(DUMMY_PREFIX) {
        let cut = trimmed.len() - name.len();
        let parent = &trimmed[..cut];
        let p = parent.trim_end_matches(['\\', '/']);
        if !p.is_empty() {
            // 盘符根：C:\ 不能变成 C:
            return if p.len() == 2 && p.as_bytes()[1] == b':' {
                format!("{p}\\")
            } else {
                p.to_string()
            };
        }
    }
    trimmed.to_string()
}

unsafe fn read_path(base: *mut u8) -> String {
    let mut buf: Vec<u16> = Vec::with_capacity(MAX_CHARS);
    for i in 0..MAX_CHARS {
        let ch = std::ptr::read_unaligned(base.add(OFF_PATH + i * 2) as *const u16);
        if ch == 0 {
            break;
        }
        buf.push(ch);
    }
    String::from_utf16_lossy(&buf)
}

unsafe fn write_path(base: *mut u8, s: &str) {
    let wide: Vec<u16> = s.encode_utf16().collect();
    let n = wide.len().min(MAX_CHARS - 1);
    for (i, ch) in wide[..n].iter().enumerate() {
        std::ptr::write_unaligned(base.add(OFF_PATH + i * 2) as *mut u16, *ch);
    }
    // 永远留一个结尾 0，主程序不会读到越界
    std::ptr::write_unaligned(base.add(OFF_PATH + n * 2) as *mut u16, 0);
}

fn wstr(s: &str) -> PCWSTR {
    // 常量名，泄漏几段宽字符无所谓
    let mut buf: Vec<u16> = s.encode_utf16().collect();
    buf.push(0);
    let leaked = Box::leak(buf.into_boxed_slice());
    PCWSTR(leaked.as_ptr())
}

// ---------------------------------------------------------------- 自注册
//
// FileZilla 用 regsvr32 注册 fzshellext.dll；本 DLL 同样实现标准的
// DllRegisterServer / DllUnregisterServer，让新电脑上不启动 Termix 也能注册。
// 写在 HKCU\Software\Classes（HKCU 版 HKCR），**不需要管理员权限**。
// 注册表键名与 CLSID 只在这里定义一份，TermixSetup.exe 通过 TermixRegCheck
// 读取结果，避免两处常量漂移。

fn hook_key() -> String {
    r"Software\Classes\directory\shellex\CopyHookHandlers\TermixDrag".to_string()
}

fn clsid_key() -> String {
    format!(r"Software\Classes\CLSID\{CLSID_STR}")
}

fn inproc_key() -> String {
    format!(r"Software\Classes\CLSID\{CLSID_STR}\InProcServer32")
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 取本 DLL 自身的绝对路径（不管是谁加载的：Explorer / regsvr32 / TermixSetup）
fn self_path() -> Option<String> {
    unsafe {
        let mut hmod = HMODULE::default();
        let anchor = PCWSTR(self_path as *const () as *const u16);
        GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, anchor, &mut hmod).ok()?;
        let mut buf = [0u16; 32768];
        let n = GetModuleFileNameW(hmod, &mut buf);
        if n == 0 || n as usize >= buf.len() {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..n as usize]).replace('/', "\\"))
    }
}

fn reg_set(key: &str, name: Option<&str>, value: &str) -> bool {
    unsafe {
        let k = wide(key);
        let mut hkey = HKEY::default();
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(k.as_ptr()),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        ) != windows::Win32::Foundation::ERROR_SUCCESS
        {
            return false;
        }
        let v = wide(value);
        let n = name.map(wide);
        let p = match &n {
            Some(x) => PCWSTR(x.as_ptr()),
            None => PCWSTR::null(),
        };
        let bytes = std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 2);
        let e = RegSetValueExW(hkey, p, 0, REG_SZ, Some(bytes));
        let _ = RegCloseKey(hkey);
        e == windows::Win32::Foundation::ERROR_SUCCESS
    }
}

fn reg_get(key: &str, name: Option<&str>) -> Option<String> {
    unsafe {
        let k = wide(key);
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(k.as_ptr()), 0, KEY_READ, &mut hkey)
            != windows::Win32::Foundation::ERROR_SUCCESS
        {
            return None;
        }
        let n = name.map(wide);
        let p = match &n {
            Some(x) => PCWSTR(x.as_ptr()),
            None => PCWSTR::null(),
        };
        let mut size: u32 = 0;
        if RegQueryValueExW(hkey, p, None, None, None, Some(&mut size))
            != windows::Win32::Foundation::ERROR_SUCCESS
            || size == 0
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
        if e != windows::Win32::Foundation::ERROR_SUCCESS {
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

fn reg_del(key: &str) {
    unsafe {
        let k = wide(key);
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(k.as_ptr()));
    }
}

/// 写完注册项必须通知 Explorer，否则 HKCU 里的 Copy Hook 要等重启 Explorer
/// 才会被加载（FileZilla 的 RegisterServer 也是这么做的）。
fn notify_shell() {
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) }
}

/// 返回 0 = 四项注册值全部正确；非 0 为位掩码：
/// bit0 CopyHookHandlers 默认值 / bit1 CLSID 描述 / bit2 InProcServer32 路径 /
/// bit3 ThreadingModel / bit4 取不到 DLL 自身路径
fn reg_check() -> u32 {
    let Some(path) = self_path() else { return 1 << 4 };
    let mut bad = 0u32;
    if reg_get(&hook_key(), None).as_deref() != Some(CLSID_STR) {
        bad |= 1;
    }
    if reg_get(&clsid_key(), None).is_none() {
        bad |= 1 << 1;
    }
    if reg_get(&inproc_key(), None).as_deref() != Some(path.as_str()) {
        bad |= 1 << 2;
    }
    if reg_get(&inproc_key(), Some("ThreadingModel")).as_deref() != Some("Apartment") {
        bad |= 1 << 3;
    }
    bad
}

fn register() -> bool {
    let Some(path) = self_path() else { return false };
    // 用 & 而不是 &&：四项都要执行，不能因前一项成功就跳过后面的
    let ok = reg_set(&hook_key(), None, CLSID_STR)
        & reg_set(&clsid_key(), None, "Termix Drag&Drop Shell Extension")
        & reg_set(&inproc_key(), None, &path)
        & reg_set(&inproc_key(), Some("ThreadingModel"), "Apartment");
    if ok {
        notify_shell();
    }
    ok
}

// ---------------------------------------------------------------- DLL 导出

#[no_mangle]
#[allow(non_snake_case)]
pub extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if rclsid.is_null() || riid.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    unsafe {
        if *rclsid != CLSID_BYTES {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        let factory: IClassFactory = Factory.into();
        factory.query(riid, ppv)
    }
}

#[no_mangle]
#[allow(non_snake_case)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    // 常驻不卸载，省得反复加载
    S_FALSE
}

/// 标准 COM 自注册入口：`regsvr32 termix_shellext.dll` 即可。
/// 注意 regsvr32 常以管理员身份运行，HKCU 会落到那个管理员账户上；
/// 普通使用推荐不提权的 TermixSetup.exe 或直接启动 Termix.exe。
#[no_mangle]
#[allow(non_snake_case)]
pub extern "system" fn DllRegisterServer() -> HRESULT {
    if register() { S_OK } else { E_FAIL }
}

#[no_mangle]
#[allow(non_snake_case)]
pub extern "system" fn DllUnregisterServer() -> HRESULT {
    reg_del(&hook_key());
    reg_del(&clsid_key());
    notify_shell();
    S_OK
}

/// 给 TermixSetup.exe / Termix.exe 做注册状态自检，0 表示全部就绪
#[no_mangle]
pub extern "system" fn TermixRegCheck() -> u32 {
    reg_check()
}

/// 给 Termix 端核对用（避免两边写错 CLSID 字符串）
#[no_mangle]
pub extern "system" fn TermixClsid() -> *const u8 {
    CLSID_STR.as_ptr()
}

#[no_mangle]
pub extern "system" fn TermixClsidLen() -> usize {
    CLSID_STR.len()
}

// ---------------------------------------------------------------- 纯逻辑单测

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_key_names_match_clsid() {
        assert!(hook_key().ends_with(r"CopyHookHandlers\TermixDrag"));
        assert_eq!(
            clsid_key(),
            format!(r"Software\Classes\CLSID\{CLSID_STR}")
        );
        assert!(inproc_key().starts_with(&clsid_key()));
        assert!(inproc_key().ends_with("InProcServer32"));
        assert_eq!(wide("ab").last(), Some(&0));
    }

    #[test]
    fn dest_full_path_is_trimmed_to_parent() {
        assert_eq!(
            normalize_dest(r"C:\Users\zhang\Desktop\termix-drag-1234-1"),
            r"C:\Users\zhang\Desktop"
        );
        assert_eq!(
            normalize_dest(r"C:\Users\zhang\Desktop\termix-drag-1234-1 (2)"),
            r"C:\Users\zhang\Desktop"
        );
    }

    #[test]
    fn dest_that_is_already_a_folder_is_kept() {
        assert_eq!(normalize_dest(r"C:\Users\zhang\Desktop\"), r"C:\Users\zhang\Desktop");
        assert_eq!(normalize_dest(r"D:\work"), r"D:\work");
    }

    #[test]
    fn drive_root_keeps_its_backslash() {
        assert_eq!(normalize_dest(r"C:\termix-drag-9"), "C:\\");
    }

    #[test]
    fn path_comparison_tolerates_case_and_separators() {
        assert!(path_eq(r"C:\Temp\termix-drag-1", "c:/temp/TERMIX-DRAG-1\\"));
        assert!(!path_eq(r"C:\Temp\a", r"C:\Temp\b"));
    }
}
