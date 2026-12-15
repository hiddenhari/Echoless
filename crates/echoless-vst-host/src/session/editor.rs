//! ControlLink can attach an editor without taking the DSP mutex. The generic
//! PluginWindow opens under that mutex on Windows (a vendor view can take 100ms).
use anyhow::{ensure, Result};
use std::{mem::zeroed, ptr::null_mut};
use vst3_host::plugin::{ControlLink, WindowHandle};
use winapi::{
    shared::{
        minwindef::{LPARAM, LRESULT, UINT, WPARAM},
        windef::HWND,
    },
    um::{libloaderapi::GetModuleHandleW, winuser::*},
};

pub(super) struct Editor {
    hwnd: HWND,
    link: ControlLink,
    attached: bool,
    dpi: u32,
}
const STYLE: u32 = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;

// Never detach vendor code reentrantly from a window procedure. Hide now;
// the controller detaches the view before destroying the parent on its next tick.
unsafe extern "system" fn proc(hwnd: HWND, msg: UINT, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_CLOSE {
        ShowWindow(hwnd, SW_HIDE);
        return 0;
    }
    DefWindowProcW(hwnd, msg, w, l)
}
impl Editor {
    pub fn open(link: ControlLink, title: &str) -> Result<Self> {
        ensure!(link.has_editor(), "no native editor");
        let class: Vec<_> = "EcholessVstEditor\0".encode_utf16().collect();
        let name: Vec<_> = format!("{title} - Echoless\0").encode_utf16().collect();
        // SAFETY: both UTF16 buffers remain valid for the Win32 calls. All operations
        // and destruction happen on the same controller thread as VST initialization.
        unsafe {
            let mut wc: WNDCLASSW = zeroed();
            wc.lpfnWndProc = Some(proc);
            wc.hInstance = GetModuleHandleW(null_mut());
            wc.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
            wc.lpszClassName = class.as_ptr();
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                name.as_ptr(),
                STYLE,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                640,
                480,
                null_mut(),
                null_mut(),
                wc.hInstance,
                null_mut(),
            );
            ensure!(
                !hwnd.is_null(),
                "create editor: {}",
                std::io::Error::last_os_error()
            );
            let mut view = Self {
                hwnd,
                link,
                attached: false,
                dpi: 0,
            };
            view.scale()?;
            view.link
                .open_editor(WindowHandle::from_hwnd(hwnd.cast()))?;
            view.attached = true;
            let size = view
                .link
                .editor_size()
                .ok_or_else(|| anyhow::anyhow!("no attached view"))??;
            view.resize(size);
            ShowWindow(hwnd, SW_SHOW);
            ensure!(view.is_open(), "window closed during initialization");
            Ok(view)
        }
    }
    fn scale(&mut self) -> Result<()> {
        let dpi = unsafe { GetDpiForWindow(self.hwnd) };
        if dpi != 0 && self.dpi != dpi {
            self.link.set_editor_scale_factor(dpi as f32 / 96.)?;
            self.dpi = dpi;
        }
        Ok(())
    }
    fn resize(&self, (width, height): (i32, i32)) {
        if !(1..=16384).contains(&width) || !(1..=16384).contains(&height) {
            return;
        }
        unsafe {
            let mut r = winapi::shared::windef::RECT {
                left: 0,
                top: 0,
                right: width,
                bottom: height,
            };
            AdjustWindowRectEx(&mut r, STYLE, 0, 0);
            SetWindowPos(
                self.hwnd,
                null_mut(),
                0,
                0,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
    pub fn is_open(&self) -> bool {
        unsafe { IsWindowVisible(self.hwnd) != 0 }
    }
    pub fn service_platform_events(&mut self) -> Result<()> {
        // Bound the pump so busy animation cannot starve the command queue.
        unsafe {
            let mut msg = zeroed();
            for _ in 0..128 {
                if PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) == 0 {
                    break;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        self.scale()?;
        if let Some(size) = self.link.take_editor_resize_request() {
            self.resize(size);
        }
        Ok(())
    }
}
impl Drop for Editor {
    fn drop(&mut self) {
        if self.attached {
            let _ = self.link.close_editor();
        }
        unsafe {
            DestroyWindow(self.hwnd);
        }
    }
}
