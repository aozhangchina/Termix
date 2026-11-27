//! Windows 系统拖放：把本机路径交给资源管理器 / 桌面
//!
//! 远程文件不可能直接交给系统拖放（CF_HDROP 只认本机路径），所以现在拖出去的是
//! 「空占位目录」，真正的下载由 `shelldrag` 在拿到目标目录后发起。
//! `DoDragDrop` 会阻塞到用户松开鼠标，期间由 drag crate 跑嵌套消息循环。

use std::num::NonZeroIsize;
use std::path::PathBuf;

use raw_window_handle::{HasWindowHandle, RawWindowHandle, Win32WindowHandle, WindowHandle};

/// drag crate 只要一个能报出 Win32 句柄的对象
struct HwndShim(isize);

impl HasWindowHandle for HwndShim {
    fn window_handle(&self) -> Result<WindowHandle<'_>, raw_window_handle::HandleError> {
        let hwnd = NonZeroIsize::new(self.0)
            .or_else(|| NonZeroIsize::new(1))
            .expect("非零句柄");
        Ok(unsafe {
            WindowHandle::borrow_raw(RawWindowHandle::Win32(Win32WindowHandle::new(hwnd)))
        })
    }
}

/// 阻塞直到用户松开鼠标（拖放结束）
///
/// `paths` 可以一次给多个文件/文件夹，资源管理器会当成一次多选拖放。
pub fn start_file_drag(paths: &[PathBuf], icon_png: Vec<u8>) -> Result<(), String> {
    let hwnd = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
    let shim = HwndShim(hwnd as isize);
    drag::start_drag(
        &shim,
        drag::DragItem::Files(paths.to_vec()),
        drag::Image::Raw(icon_png),
        |_res, _pos| {},
        drag::Options {
            mode: drag::DragMode::Copy,
            skip_animatation_on_cancel_or_failure: true,
        },
    )
    .map_err(|e| format!("启动拖放失败：{e}"))
}
