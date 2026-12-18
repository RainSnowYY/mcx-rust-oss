//! Zero-dependency Win32 / GDI / GDI+ Computer Use runtime (P0 + P1 + P2).
//!
//! Lives exclusively inside `mcx-win` (`#[cfg(windows)]`) to preserve Hard Constraint C4.
//! Dynamically loads `gdiplus.dll` and `SetProcessDpiAwarenessContext` at runtime so we add
//! zero external crates and zero static DLL import failures across MinGW / Windows versions.

use mcx_core::tools::{CaptureMeta, MouseButton, MouseOp, WindowInfo};
use std::ffi::c_void;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

static GLOBAL_TOOL_CANCEL_GEN: AtomicU64 = AtomicU64::new(0);
static HOTKEY_STARTED: OnceLock<()> = OnceLock::new();
static SELF_GUARD: OnceLock<SelfGuard> = OnceLock::new();
static GDIPLUS: OnceLock<Result<GdiPlusApi, String>> = OnceLock::new();

#[derive(Debug, Clone, Copy)]
struct SelfGuard {
    self_pid: u32,
    console_hwnd: usize,
    startup_fg_hwnd: usize,
    startup_root_hwnd: usize,
}

impl SelfGuard {
    fn capture() -> Self {
        // SAFETY: `GetConsoleWindow`/`GetForegroundWindow` return nullable window handles; `fg` is
        // null-checked before `GetAncestor`.
        unsafe {
            let console_hwnd = GetConsoleWindow() as usize;
            let fg = GetForegroundWindow();
            let startup_fg_hwnd = fg as usize;
            let startup_root_hwnd = if !fg.is_null() {
                GetAncestor(fg, GA_ROOTOWNER) as usize
            } else {
                0
            };
            Self {
                self_pid: std::process::id(),
                console_hwnd,
                startup_fg_hwnd,
                startup_root_hwnd,
            }
        }
    }

    fn matches(&self, hwnd: *mut c_void, pid: u32) -> bool {
        if pid == self.self_pid {
            return true;
        }
        let h = hwnd as usize;
        if h == 0 {
            return false;
        }
        if (self.console_hwnd != 0 && h == self.console_hwnd)
            || (self.startup_fg_hwnd != 0 && h == self.startup_fg_hwnd)
            || (self.startup_root_hwnd != 0 && h == self.startup_root_hwnd)
        {
            return true;
        }
        if self.startup_root_hwnd != 0 {
            // SAFETY: `hwnd` is non-null (checked above); `GetAncestor` tolerates stale HWNDs.
            let root = unsafe { GetAncestor(hwnd, GA_ROOTOWNER) as usize };
            if root != 0 && root == self.startup_root_hwnd {
                return true;
            }
        }
        false
    }
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct Msg {
    hwnd: *mut c_void,
    message: u32,
    w_param: usize,
    l_param: isize,
    time: u32,
    pt: Point,
    l_private: u32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct MouseInput {
    dx: i32,
    dy: i32,
    mouse_data: u32,
    dw_flags: u32,
    time: u32,
    dw_extra_info: usize,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KeybdInput {
    w_vk: u16,
    w_scan: u16,
    dw_flags: u32,
    time: u32,
    dw_extra_info: usize,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct HardwareInput {
    u_msg: u32,
    w_param_l: u16,
    w_param_h: u16,
}

#[repr(C)]
#[derive(Copy, Clone)]
union InputUnion {
    mi: MouseInput,
    ki: KeybdInput,
    hi: HardwareInput,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct Input {
    type_: u32,
    u: InputUnion,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

#[repr(C)]
struct GdiplusStartupInput {
    gdiplus_version: u32,
    debug_event_callback: *const c_void,
    suppress_background_thread: i32,
    suppress_external_codecs: i32,
}

#[repr(C)]
struct EncoderParameter {
    guid: Guid,
    number_of_values: u32,
    type_: u32,
    value: *const c_void,
}

#[repr(C)]
struct EncoderParameters {
    count: u32,
    parameter: [EncoderParameter; 1],
}

const INPUT_MOUSE: u32 = 0;
const INPUT_KEYBOARD: u32 = 1;
const MOUSEEVENTF_MOVE: u32 = 0x0001;
const MOUSEEVENTF_LEFTDOWN: u32 = 0x0002;
const MOUSEEVENTF_LEFTUP: u32 = 0x0004;
const MOUSEEVENTF_RIGHTDOWN: u32 = 0x0008;
const MOUSEEVENTF_RIGHTUP: u32 = 0x0010;
const MOUSEEVENTF_MIDDLEDOWN: u32 = 0x0020;
const MOUSEEVENTF_MIDDLEUP: u32 = 0x0040;
const MOUSEEVENTF_WHEEL: u32 = 0x0800;
const MOUSEEVENTF_VIRTUALDESK: u32 = 0x4000;
const MOUSEEVENTF_ABSOLUTE: u32 = 0x8000;
const WHEEL_DELTA: i32 = 120;

const KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
const KEYEVENTF_KEYUP: u32 = 0x0002;
const KEYEVENTF_UNICODE: u32 = 0x0004;

const SM_XVIRTUALSCREEN: i32 = 76;
const SM_YVIRTUALSCREEN: i32 = 77;
const SM_CXVIRTUALSCREEN: i32 = 78;
const SM_CYVIRTUALSCREEN: i32 = 79;

const SRCCOPY: u32 = 0x00CC_0020;
const CAPTUREBLT: u32 = 0x4000_0000;

const GA_ROOTOWNER: u32 = 3;
const GWL_EXSTYLE: i32 = -20;
const WS_EX_TOOLWINDOW: isize = 0x0000_0080;
const SW_RESTORE: i32 = 9;
const PROCESS_TERMINATE: u32 = 0x0001;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
const INVALID_HANDLE_VALUE: isize = -1;
const CF_BITMAP: u32 = 2;
const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_DIBV5: u32 = 17;

#[repr(C)]
struct ProcessEntry32W {
    dw_size: u32,
    cnt_usage: u32,
    th32_process_id: u32,
    th32_default_heap_id: usize,
    th32_module_id: u32,
    cnt_threads: u32,
    th32_parent_process_id: u32,
    pc_pri_class_base: i32,
    dw_flags: u32,
    sz_exe_file: [u16; 260],
}

const MOD_CONTROL: u32 = 0x0002;
const MOD_SHIFT: u32 = 0x0004;
const MOD_NOREPEAT: u32 = 0x4000;
const WM_HOTKEY: u32 = 0x0312;
const HOTKEY_ID: i32 = 0x4D43;
const VK_X: u32 = 0x58;
const VK_MENU: u16 = 0x12;

const PIXEL_FORMAT_32BPP_ARGB: i32 = 0x0026_200A;
const INTERPOLATION_HIGH_QUALITY_BICUBIC: i32 = 7;
const ENCODER_PARAM_TYPE_LONG: u32 = 4;

const CLSID_JPEG: Guid = Guid {
    data1: 0x557C_F401,
    data2: 0x1A04,
    data3: 0x11D3,
    data4: [0x9A, 0x73, 0x00, 0x00, 0xF8, 0x1E, 0xF3, 0x2E],
};

const CLSID_PNG: Guid = Guid {
    data1: 0x557C_F406,
    data2: 0x1A04,
    data3: 0x11D3,
    data4: [0x9A, 0x73, 0x00, 0x00, 0xF8, 0x1E, 0xF3, 0x2E],
};

const ENCODER_QUALITY: Guid = Guid {
    data1: 0x1D5B_E4B5,
    data2: 0xFA4A,
    data3: 0x452D,
    data4: [0x9C, 0xDD, 0x5D, 0xB3, 0x51, 0x05, 0xE7, 0xEB],
};

#[link(name = "kernel32")]
extern "system" {
    fn GetConsoleWindow() -> *mut c_void;
    fn GetCurrentThreadId() -> u32;
    fn GetModuleHandleW(lp_module_name: *const u16) -> *mut c_void;
    fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *const c_void;
    fn OpenProcess(
        dw_desired_access: u32,
        b_inherit_handle: i32,
        dw_process_id: u32,
    ) -> *mut c_void;
    fn QueryFullProcessImageNameW(
        h_process: *mut c_void,
        dw_flags: u32,
        lp_exe_name: *mut u16,
        lpdw_size: *mut u32,
    ) -> i32;
    fn CloseHandle(h_object: *mut c_void) -> i32;
    fn TerminateProcess(h_process: *mut c_void, u_exit_code: u32) -> i32;
    fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> *mut c_void;
    fn Process32FirstW(h_snapshot: *mut c_void, lppe: *mut ProcessEntry32W) -> i32;
    fn Process32NextW(h_snapshot: *mut c_void, lppe: *mut ProcessEntry32W) -> i32;
    fn GlobalLock(h_mem: *mut c_void) -> *mut c_void;
    fn GlobalUnlock(h_mem: *mut c_void) -> i32;
    fn GlobalSize(h_mem: *mut c_void) -> usize;
}

#[link(name = "user32")]
extern "system" {
    fn SetProcessDPIAware() -> i32;
    fn GetSystemMetrics(n_index: i32) -> i32;
    fn GetDC(hwnd: *mut c_void) -> *mut c_void;
    fn ReleaseDC(hwnd: *mut c_void, hdc: *mut c_void) -> i32;
    fn EnumWindows(
        lp_enum_func: extern "system" fn(*mut c_void, isize) -> i32,
        l_param: isize,
    ) -> i32;
    fn IsWindowVisible(hwnd: *mut c_void) -> i32;
    fn IsIconic(hwnd: *mut c_void) -> i32;
    fn GetWindowTextLengthW(hwnd: *mut c_void) -> i32;
    fn GetWindowTextW(hwnd: *mut c_void, lp_string: *mut u16, n_max_count: i32) -> i32;
    fn GetWindowRect(hwnd: *mut c_void, lp_rect: *mut Rect) -> i32;
    fn GetWindowLongPtrW(hwnd: *mut c_void, n_index: i32) -> isize;
    fn GetWindowThreadProcessId(hwnd: *mut c_void, lpdw_process_id: *mut u32) -> u32;
    fn GetForegroundWindow() -> *mut c_void;
    fn GetAncestor(hwnd: *mut c_void, ga_flags: u32) -> *mut c_void;
    fn ShowWindow(hwnd: *mut c_void, n_cmd_show: i32) -> i32;
    fn SetForegroundWindow(hwnd: *mut c_void) -> i32;
    fn BringWindowToTop(hwnd: *mut c_void) -> i32;
    fn AttachThreadInput(id_attach: u32, id_attach_to: u32, f_attach: i32) -> i32;
    fn SendInput(c_inputs: u32, p_inputs: *const Input, cb_size: i32) -> u32;
    fn OpenClipboard(hwnd: *mut c_void) -> i32;
    fn GetClipboardData(u_format: u32) -> *mut c_void;
    fn CloseClipboard() -> i32;
    fn IsClipboardFormatAvailable(format: u32) -> i32;
    fn RegisterClipboardFormatW(lpsz_format: *const u16) -> u32;
    fn GetAsyncKeyState(v_key: i32) -> i16;
    fn RegisterHotKey(hwnd: *mut c_void, id: i32, fs_modifiers: u32, vk: u32) -> i32;
    fn GetMessageW(
        lp_msg: *mut Msg,
        hwnd: *mut c_void,
        w_msg_filter_min: u32,
        w_msg_filter_max: u32,
    ) -> i32;
}

#[link(name = "gdi32")]
extern "system" {
    fn CreateCompatibleDC(hdc: *mut c_void) -> *mut c_void;
    fn DeleteDC(hdc: *mut c_void) -> i32;
    fn CreateCompatibleBitmap(hdc: *mut c_void, cx: i32, cy: i32) -> *mut c_void;
    fn SelectObject(hdc: *mut c_void, h: *mut c_void) -> *mut c_void;
    fn DeleteObject(ho: *mut c_void) -> i32;
    fn BitBlt(
        hdc: *mut c_void,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        hdc_src: *mut c_void,
        x1: i32,
        y1: i32,
        rop: u32,
    ) -> i32;
}

fn to_wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Synchronously terminate `root_pid` AND all of its descendant processes (leaves first, root last)
/// via Win32 `CreateToolhelp32Snapshot` + `TerminateProcess`.
///
/// Why native instead of spawning `taskkill.exe`:
/// Spawning `taskkill` asynchronously races with `child.kill()`: if the parent `powershell.exe`
/// exits before `taskkill` initializes (~20ms), `taskkill` reports "PID not found" and child
/// processes (e.g. `python.exe`) escape as orphans holding stdout/stderr pipe handles open forever!
pub fn kill_process_tree_native(root_pid: u32) {
    let self_pid = std::process::id();
    if root_pid == 0 || root_pid == self_pid {
        return;
    }

    for pass in 0..2 {
        let mut pairs: Vec<(u32, u32)> = Vec::new();
        // SAFETY: `CreateToolhelp32Snapshot` returns a snapshot handle or `INVALID_HANDLE_VALUE`;
        // `pe.dw_size` is set to `size_of::<ProcessEntry32W>()` before `Process32FirstW`/`NextW`,
        // and valid handles are closed before leaving the block.
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if !snap.is_null() && (snap as isize) != INVALID_HANDLE_VALUE {
                let mut pe: ProcessEntry32W = std::mem::zeroed();
                pe.dw_size = std::mem::size_of::<ProcessEntry32W>() as u32;
                if Process32FirstW(snap, &mut pe) != 0 {
                    loop {
                        pairs.push((pe.th32_process_id, pe.th32_parent_process_id));
                        if Process32NextW(snap, &mut pe) == 0 {
                            break;
                        }
                    }
                }
                let _ = CloseHandle(snap);
            }
        }

        // BFS from root_pid to collect all descendants in depth order
        let mut tree: Vec<u32> = vec![root_pid];
        let mut idx = 0usize;
        while idx < tree.len() {
            let cur = tree[idx];
            idx += 1;
            for &(pid, ppid) in &pairs {
                if ppid == cur && pid != 0 && pid != self_pid && !tree.contains(&pid) {
                    tree.push(pid);
                }
            }
        }

        // Terminate deepest children FIRST, then parent/root last (no orphan race)
        let had_children = tree.len() > 1;
        for &pid in tree.iter().rev() {
            if pid == 0 || pid == self_pid {
                continue;
            }
            // SAFETY: `OpenProcess` returns null on failure; valid handles are closed immediately
            // after `TerminateProcess`.
            unsafe {
                let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
                if !h.is_null() {
                    let _ = TerminateProcess(h, 1);
                    let _ = CloseHandle(h);
                }
            }
        }

        if !had_children || pass == 1 {
            break;
        }
        // Brief second sweep in case a descendant spawned a grandchild mid-pass
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Initialize Per-Monitor V2 DPI awareness and capture host/console self-guard handles once at startup.
pub fn init_computer_runtime() {
    // SAFETY: `user32.dll` is loaded in every Win32 process; `to_wide_nul` and `c"..."` are
    // NUL-terminated; `SetProcessDpiAwarenessContext` matches `extern "system" fn(isize) -> i32`.
    unsafe {
        let user32_name = to_wide_nul("user32.dll");
        let h_user32 = GetModuleHandleW(user32_name.as_ptr());
        let mut dpi_ok = false;
        if !h_user32.is_null() {
            let sym = GetProcAddress(h_user32, c"SetProcessDpiAwarenessContext".as_ptr().cast());
            if !sym.is_null() {
                let func: extern "system" fn(isize) -> i32 = std::mem::transmute(sym);
                // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 = -4
                dpi_ok = func(-4) != 0;
            }
        }
        if !dpi_ok {
            let _ = SetProcessDPIAware();
        }
    }
    let _ = SELF_GUARD.get_or_init(SelfGuard::capture);
}

fn self_guard() -> SelfGuard {
    *SELF_GUARD.get_or_init(SelfGuard::capture)
}

pub fn global_tool_cancel_gen() -> u64 {
    GLOBAL_TOOL_CANCEL_GEN.load(Ordering::Acquire)
}

/// Lazily spawn the lightweight `Ctrl+Shift+X` global emergency-stop hotkey thread (only when enabled).
pub fn ensure_global_cancel_hotkey() {
    HOTKEY_STARTED.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("mcx-global-cancel-hotkey".into())
            .spawn(|| {
                // SAFETY: registers a thread-local hotkey and pumps this thread's own message queue.
                unsafe {
                    if RegisterHotKey(
                        null_mut(),
                        HOTKEY_ID,
                        MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT,
                        VK_X,
                    ) == 0
                    {
                        // Hotkey already taken by another app — degrade gracefully without blocking startup
                        return;
                    }
                    let mut msg = Msg::default();
                    while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                        if msg.message == WM_HOTKEY && msg.w_param == HOTKEY_ID as usize {
                            GLOBAL_TOOL_CANCEL_GEN.fetch_add(1, Ordering::Release);
                        }
                    }
                }
            });
    });
}

// ── Dynamic GDI+ loader (zero static libgdiplus dependency, loaded lazily on first screenshot) ──

#[derive(Clone, Copy)]
struct GdiPlusApi {
    create_bitmap_from_hbitmap:
        unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> i32,
    create_bitmap_from_gdi_dib:
        unsafe extern "system" fn(*const c_void, *const c_void, *mut *mut c_void) -> i32,
    get_image_width: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32,
    get_image_height: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32,
    create_bitmap_from_scan0:
        unsafe extern "system" fn(i32, i32, i32, i32, *mut u8, *mut *mut c_void) -> i32,
    get_image_graphics_context: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32,
    set_interpolation_mode: unsafe extern "system" fn(*mut c_void, i32) -> i32,
    draw_image_rect_i:
        unsafe extern "system" fn(*mut c_void, *mut c_void, i32, i32, i32, i32) -> i32,
    delete_graphics: unsafe extern "system" fn(*mut c_void) -> i32,
    save_image_to_file: unsafe extern "system" fn(
        *mut c_void,
        *const u16,
        *const Guid,
        *const EncoderParameters,
    ) -> i32,
    dispose_image: unsafe extern "system" fn(*mut c_void) -> i32,
}

unsafe fn load_sym<T>(module: *mut c_void, name: &'static [u8]) -> Result<T, String> {
    let ptr = GetProcAddress(module, name.as_ptr());
    if ptr.is_null() {
        return Err(format!(
            "gdiplus.dll 缺少符号 {}",
            String::from_utf8_lossy(name).trim_end_matches('\0')
        ));
    }
    Ok(std::mem::transmute_copy(&ptr))
}

fn gdiplus() -> Result<&'static GdiPlusApi, String> {
    GDIPLUS
        .get_or_init(|| {
            // SAFETY: dynamically loads `gdiplus.dll` once for process lifetime, calls
            // `GdiplusStartup` with a valid v1 input struct, and resolves documented flat-API
            // entry points with matching `extern "system"` signatures.
            unsafe {
                let dll = to_wide_nul("gdiplus.dll");
                let h = LoadLibraryW(dll.as_ptr());
                if h.is_null() {
                    return Err("无法加载系统 gdiplus.dll".to_string());
                }
                let startup: unsafe extern "system" fn(
                    *mut usize,
                    *const GdiplusStartupInput,
                    *mut c_void,
                ) -> i32 = load_sym(h, b"GdiplusStartup\0")?;
                let mut token: usize = 0;
                let input = GdiplusStartupInput {
                    gdiplus_version: 1,
                    debug_event_callback: null(),
                    suppress_background_thread: 0,
                    suppress_external_codecs: 0,
                };
                let st = startup(&mut token, &input, null_mut());
                if st != 0 {
                    return Err(format!("GdiplusStartup 失败（status={}）", st));
                }
                Ok(GdiPlusApi {
                    create_bitmap_from_hbitmap: load_sym(h, b"GdipCreateBitmapFromHBITMAP\0")?,
                    create_bitmap_from_gdi_dib: load_sym(h, b"GdipCreateBitmapFromGdiDib\0")?,
                    get_image_width: load_sym(h, b"GdipGetImageWidth\0")?,
                    get_image_height: load_sym(h, b"GdipGetImageHeight\0")?,
                    create_bitmap_from_scan0: load_sym(h, b"GdipCreateBitmapFromScan0\0")?,
                    get_image_graphics_context: load_sym(h, b"GdipGetImageGraphicsContext\0")?,
                    set_interpolation_mode: load_sym(h, b"GdipSetInterpolationMode\0")?,
                    draw_image_rect_i: load_sym(h, b"GdipDrawImageRectI\0")?,
                    delete_graphics: load_sym(h, b"GdipDeleteGraphics\0")?,
                    save_image_to_file: load_sym(h, b"GdipSaveImageToFile\0")?,
                    dispose_image: load_sym(h, b"GdipDisposeImage\0")?,
                })
            }
        })
        .as_ref()
        .map_err(|e| e.clone())
}

// ── RAII Guards (zero GDI/GDI+ handle leaks) ──

struct ScreenDcGuard(*mut c_void);
impl Drop for ScreenDcGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an owned desktop DC returned by `GetDC(null_mut())`.
            unsafe {
                let _ = ReleaseDC(null_mut(), self.0);
            }
        }
    }
}

struct MemDcGuard(*mut c_void);
impl Drop for MemDcGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an owned memory DC returned by `CreateCompatibleDC`.
            unsafe {
                let _ = DeleteDC(self.0);
            }
        }
    }
}

struct BitmapGuard(*mut c_void);
impl Drop for BitmapGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an owned GDI bitmap handle unselected from any DC.
            unsafe {
                let _ = DeleteObject(self.0);
            }
        }
    }
}

struct GdipImageGuard {
    ptr: *mut c_void,
    api: &'static GdiPlusApi,
}
impl Drop for GdipImageGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: `self.ptr` is an owned GDI+ image handle created by `self.api`.
            unsafe {
                let _ = (self.api.dispose_image)(self.ptr);
            }
        }
    }
}

struct GdipGraphicsGuard {
    ptr: *mut c_void,
    api: &'static GdiPlusApi,
}
impl Drop for GdipGraphicsGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: `self.ptr` is an owned GDI+ graphics context created by `self.api`.
            unsafe {
                let _ = (self.api.delete_graphics)(self.ptr);
            }
        }
    }
}

fn virtual_screen_rect() -> (i32, i32, i32, i32) {
    // SAFETY: `GetSystemMetrics` is a pure read-only Win32 query taking integer metric IDs.
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
        (vx, vy, vw, vh)
    }
}

/// Capture full virtual screen or a physical rect using pure Win32 GDI `BitBlt` + GDI+ Bicubic
/// scaling and JPEG(q=80)/PNG encoding.
pub fn capture_region(
    rect: Option<(i32, i32, i32, i32)>,
    out_path: &Path,
    max_width: u32,
) -> Result<CaptureMeta, String> {
    let api = gdiplus()?;
    let (vx, vy, vw, vh) = virtual_screen_rect();
    let (phys_x, phys_y, phys_w, phys_h) = match rect {
        Some((x, y, w, h)) if w > 0 && h > 0 => (x, y, w, h),
        Some(_) => return Err("截屏区域宽高必须大于 0".to_string()),
        None => (vx, vy, vw, vh),
    };

    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }

    // SAFETY: all GDI and GDI+ handles are null-checked immediately and wrapped in RAII guards;
    // `hbmp` is unselected before `GdipCreateBitmapFromHBITMAP`; all output pointers are valid stack locals.
    unsafe {
        let screen_dc = ScreenDcGuard(GetDC(null_mut()));
        if screen_dc.0.is_null() {
            return Err("GetDC(0) 失败".to_string());
        }
        let mem_dc = MemDcGuard(CreateCompatibleDC(screen_dc.0));
        if mem_dc.0.is_null() {
            return Err("CreateCompatibleDC 失败".to_string());
        }
        let hbmp = BitmapGuard(CreateCompatibleBitmap(screen_dc.0, phys_w, phys_h));
        if hbmp.0.is_null() {
            return Err("CreateCompatibleBitmap 失败".to_string());
        }
        let old_obj = SelectObject(mem_dc.0, hbmp.0);
        let blt_ok = BitBlt(
            mem_dc.0,
            0,
            0,
            phys_w,
            phys_h,
            screen_dc.0,
            phys_x,
            phys_y,
            SRCCOPY | CAPTUREBLT,
        );
        SelectObject(mem_dc.0, old_obj);
        if blt_ok == 0 {
            return Err("BitBlt 截屏失败".to_string());
        }

        let mut src_img_ptr: *mut c_void = null_mut();
        let st = (api.create_bitmap_from_hbitmap)(hbmp.0, null_mut(), &mut src_img_ptr);
        if st != 0 || src_img_ptr.is_null() {
            return Err(format!("GdipCreateBitmapFromHBITMAP 失败（status={}）", st));
        }
        let src_img = GdipImageGuard {
            ptr: src_img_ptr,
            api,
        };

        let mut src_w: u32 = phys_w as u32;
        let mut src_h: u32 = phys_h as u32;
        let _ = (api.get_image_width)(src_img.ptr, &mut src_w);
        let _ = (api.get_image_height)(src_img.ptr, &mut src_h);

        let long_edge = src_w.max(src_h);
        let (dst_w, dst_h) = if max_width > 0 && long_edge > max_width {
            let ratio = max_width as f64 / long_edge as f64;
            (
                ((src_w as f64 * ratio).round() as u32).max(1),
                ((src_h as f64 * ratio).round() as u32).max(1),
            )
        } else {
            (src_w, src_h)
        };

        let scaled_guard: Option<GdipImageGuard> = if dst_w != src_w || dst_h != src_h {
            let mut dst_ptr: *mut c_void = null_mut();
            let st2 = (api.create_bitmap_from_scan0)(
                dst_w as i32,
                dst_h as i32,
                0,
                PIXEL_FORMAT_32BPP_ARGB,
                null_mut(),
                &mut dst_ptr,
            );
            if st2 != 0 || dst_ptr.is_null() {
                return Err(format!("GdipCreateBitmapFromScan0 失败（status={}）", st2));
            }
            let dst_img = GdipImageGuard { ptr: dst_ptr, api };
            let mut gfx_ptr: *mut c_void = null_mut();
            let st3 = (api.get_image_graphics_context)(dst_img.ptr, &mut gfx_ptr);
            if st3 != 0 || gfx_ptr.is_null() {
                return Err(format!(
                    "GdipGetImageGraphicsContext 失败（status={}）",
                    st3
                ));
            }
            let gfx = GdipGraphicsGuard { ptr: gfx_ptr, api };
            let _ = (api.set_interpolation_mode)(gfx.ptr, INTERPOLATION_HIGH_QUALITY_BICUBIC);
            let st4 =
                (api.draw_image_rect_i)(gfx.ptr, src_img.ptr, 0, 0, dst_w as i32, dst_h as i32);
            if st4 != 0 {
                return Err(format!("GdipDrawImageRectI 缩放失败（status={}）", st4));
            }
            Some(dst_img)
        } else {
            None
        };

        let save_target = scaled_guard.as_ref().map(|g| g.ptr).unwrap_or(src_img.ptr);
        let wide_path = to_wide_nul(&out_path.to_string_lossy());
        let is_jpeg = out_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg"));

        let save_status = if is_jpeg {
            let quality: u32 = 80;
            let params = EncoderParameters {
                count: 1,
                parameter: [EncoderParameter {
                    guid: ENCODER_QUALITY,
                    number_of_values: 1,
                    type_: ENCODER_PARAM_TYPE_LONG,
                    value: &quality as *const u32 as *const c_void,
                }],
            };
            (api.save_image_to_file)(save_target, wide_path.as_ptr(), &CLSID_JPEG, &params)
        } else {
            (api.save_image_to_file)(save_target, wide_path.as_ptr(), &CLSID_PNG, null())
        };

        if save_status != 0 {
            return Err(format!(
                "GdipSaveImageToFile 失败（status={}）",
                save_status
            ));
        }

        Ok(CaptureMeta {
            phys_x,
            phys_y,
            phys_w,
            phys_h,
            img_w: dst_w,
            img_h: dst_h,
        })
    }
}

// ── Window inspection & focus ──

fn query_process_exe_lower(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    // SAFETY: `OpenProcess` is null-checked; `buf` holds `len` UTF-16 code units; handle closed immediately.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return String::new();
        }
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len);
        let _ = CloseHandle(h);
        if ok == 0 || len == 0 {
            return String::new();
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        Path::new(&full)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
    }
}

fn read_window_info(hwnd: *mut c_void, guard: SelfGuard) -> Option<WindowInfo> {
    if hwnd.is_null() {
        return None;
    }
    // SAFETY: `hwnd` is non-null; `buf` is sized to `title_len + 1`; all output structs are valid stack locals.
    unsafe {
        let title_len = GetWindowTextLengthW(hwnd);
        if title_len <= 0 {
            return None;
        }
        let mut buf = vec![0u16; (title_len as usize) + 1];
        let copied = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if copied <= 0 {
            return None;
        }
        let title = String::from_utf16_lossy(&buf[..copied as usize]);
        if title.trim().is_empty() {
            return None;
        }
        let mut rc = Rect::default();
        if GetWindowRect(hwnd, &mut rc) == 0 {
            return None;
        }
        let w = rc.right - rc.left;
        let h = rc.bottom - rc.top;
        let minimized = IsIconic(hwnd) != 0;
        if !minimized && (w <= 0 || h <= 0) {
            return None;
        }
        let mut pid: u32 = 0;
        let _ = GetWindowThreadProcessId(hwnd, &mut pid);
        let process = query_process_exe_lower(pid);
        let is_self = guard.matches(hwnd, pid);
        Some(WindowInfo {
            hwnd: hwnd as usize as u64,
            pid,
            process,
            title,
            x: rc.left,
            y: rc.top,
            w: w.max(0),
            h: h.max(0),
            minimized,
            is_self,
        })
    }
}

struct EnumCtx {
    guard: SelfGuard,
    out: Vec<WindowInfo>,
}

extern "system" fn enum_windows_cb(hwnd: *mut c_void, l_param: isize) -> i32 {
    // SAFETY: `l_param` is `&mut EnumCtx` from `list_windows` on the same thread for the duration
    // of the synchronous `EnumWindows` call.
    unsafe {
        if IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        if (ex_style & WS_EX_TOOLWINDOW) != 0 {
            return 1;
        }
        let ctx = &mut *(l_param as *mut EnumCtx);
        if let Some(info) = read_window_info(hwnd, ctx.guard) {
            ctx.out.push(info);
        }
        1
    }
}

pub fn list_windows() -> Result<Vec<WindowInfo>, String> {
    let mut ctx = EnumCtx {
        guard: self_guard(),
        out: Vec::new(),
    };
    // SAFETY: `ctx` outlives the synchronous `EnumWindows` call and is only accessed by `enum_windows_cb`.
    unsafe {
        let ok = EnumWindows(enum_windows_cb, &mut ctx as *mut EnumCtx as isize);
        if ok == 0 && ctx.out.is_empty() {
            return Err("EnumWindows 失败".to_string());
        }
    }
    Ok(ctx.out)
}

pub fn foreground_window() -> Result<Option<WindowInfo>, String> {
    let guard = self_guard();
    // SAFETY: `GetForegroundWindow` returns a nullable HWND checked immediately before use.
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() {
            return Ok(None);
        }
        Ok(read_window_info(fg, guard))
    }
}

fn foreground_matches(target: *mut c_void) -> bool {
    // SAFETY: `GetForegroundWindow` is null-checked; `GetAncestor` tolerates stale HWNDs.
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() {
            return false;
        }
        if fg == target {
            return true;
        }
        let fg_root = GetAncestor(fg, GA_ROOTOWNER);
        let target_root = GetAncestor(target, GA_ROOTOWNER);
        !fg_root.is_null() && fg_root == target_root
    }
}

pub fn focus_window(hwnd_u64: u64) -> Result<WindowInfo, String> {
    let guard = self_guard();
    let hwnd = hwnd_u64 as usize as *mut c_void;
    if hwnd.is_null() {
        return Err("无效窗口句柄（0）".to_string());
    }
    // SAFETY: `hwnd` is non-null; `AttachThreadInput` attach/detach are paired; Win32 focus calls
    // gracefully return failure for invalid/protected HWNDs.
    unsafe {
        let mut pid: u32 = 0;
        let _ = GetWindowThreadProcessId(hwnd, &mut pid);
        if guard.matches(hwnd, pid) {
            return Err("自保护硬拦截：禁止聚焦当前 MCX 所在窗口".to_string());
        }
        if IsIconic(hwnd) != 0 {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let cur_tid = GetCurrentThreadId();
        let fg_before = GetForegroundWindow();
        let fg_tid = if !fg_before.is_null() {
            GetWindowThreadProcessId(fg_before, null_mut())
        } else {
            0
        };
        let attached =
            fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(cur_tid, fg_tid, 1) != 0;
        let _ = SetForegroundWindow(hwnd);
        let _ = BringWindowToTop(hwnd);
        if attached {
            let _ = AttachThreadInput(cur_tid, fg_tid, 0);
        }

        // If Windows foreground lock blocked the first attempt, gently tap Alt to unlock and retry once
        if !foreground_matches(hwnd) {
            let alt_tap = [key_input(VK_MENU, 0), key_input(VK_MENU, KEYEVENTF_KEYUP)];
            let _ = SendInput(
                alt_tap.len() as u32,
                alt_tap.as_ptr(),
                std::mem::size_of::<Input>() as i32,
            );
            let _ = SetForegroundWindow(hwnd);
            let _ = BringWindowToTop(hwnd);
        }

        std::thread::sleep(Duration::from_millis(60));
        if !foreground_matches(hwnd) {
            return Err(format!(
                "聚焦窗口 hwnd:{} 失败（可能被管理员权限/UAC 窗口隔离或已关闭）",
                hwnd_u64
            ));
        }
        read_window_info(hwnd, guard)
            .ok_or_else(|| format!("聚焦成功但无法读取窗口 hwnd:{} 信息", hwnd_u64))
    }
}

// ── Clipboard read (for stealth paste backup/restore & Win+Shift+S screenshots) ──

struct ClipboardOpenGuard;

impl ClipboardOpenGuard {
    fn open_with_retry() -> Option<Self> {
        for attempt in 0..8 {
            // SAFETY: null HWND associates clipboard with current task; balanced by Drop.
            if unsafe { OpenClipboard(null_mut()) } != 0 {
                return Some(Self);
            }
            if attempt < 7 {
                std::thread::sleep(Duration::from_millis(15));
            }
        }
        None
    }
}

impl Drop for ClipboardOpenGuard {
    fn drop(&mut self) {
        // SAFETY: only constructed after `OpenClipboard` returned non-zero.
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

fn png_clipboard_format() -> u32 {
    static FMT: OnceLock<u32> = OnceLock::new();
    *FMT.get_or_init(|| {
        let name = to_wide_nul("PNG");
        // SAFETY: `name` is a valid NUL-terminated UTF-16 string.
        unsafe { RegisterClipboardFormatW(name.as_ptr()) }
    })
}

/// Lock-free check whether the Windows clipboard currently holds text.
pub fn clipboard_has_text() -> bool {
    // SAFETY: `IsClipboardFormatAvailable` is read-only and needs no OpenClipboard.
    unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) != 0 }
}

/// Lock-free check whether the Windows clipboard currently holds an image (PNG / BITMAP / DIB).
pub fn clipboard_has_image() -> bool {
    let png_fmt = png_clipboard_format();
    // SAFETY: `IsClipboardFormatAvailable` is read-only and needs no OpenClipboard.
    unsafe {
        (png_fmt != 0 && IsClipboardFormatAvailable(png_fmt) != 0)
            || IsClipboardFormatAvailable(CF_BITMAP) != 0
            || IsClipboardFormatAvailable(CF_DIBV5) != 0
            || IsClipboardFormatAvailable(CF_DIB) != 0
    }
}

/// Check whether the current foreground window belongs to the host terminal (Windows Terminal,
/// conhost, OpenConsole, or our own console window).
pub fn is_terminal_foreground_window() -> bool {
    // SAFETY: read-only Win32 window queries.
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() {
            return false;
        }
        let console = GetConsoleWindow();
        if !console.is_null() {
            if fg == console {
                return true;
            }
            let root = GetAncestor(console, GA_ROOTOWNER);
            if !root.is_null() && fg == root {
                return true;
            }
        }
        let mut pid: u32 = 0;
        let _ = GetWindowThreadProcessId(fg, &mut pid);
        if pid == 0 {
            return false;
        }
        let lo = query_process_exe_lower(pid);
        matches!(
            lo.as_str(),
            "windowsterminal.exe"
                | "conhost.exe"
                | "openconsole.exe"
                | "wezterm-gui.exe"
                | "alacritty.exe"
                | "mintty.exe"
        )
    }
}

/// Check physical Ctrl+V (without Alt) state for recovering image pastes swallowed by WT.
pub fn is_ctrl_v_pressed() -> bool {
    const VK_CONTROL: i32 = 0x11;
    const VK_ALT: i32 = 0x12;
    const VK_V: i32 = 0x56;
    // SAFETY: `GetAsyncKeyState` is a stateless Win32 query.
    unsafe {
        ((GetAsyncKeyState(VK_CONTROL) as u16) & 0x8000) != 0
            && ((GetAsyncKeyState(VK_V) as u16) & 0x8000) != 0
            && ((GetAsyncKeyState(VK_ALT) as u16) & 0x8000) == 0
    }
}

/// Native zero-subprocess clipboard image export to PNG (< 5ms).
/// Handles Windows 11 Snipping Tool (`Win+Shift+S`) across `"PNG"`, `CF_BITMAP`, `CF_DIBV5`, `CF_DIB`.
pub fn save_clipboard_image_native(out_path: &Path) -> bool {
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let Some(_clip) = ClipboardOpenGuard::open_with_retry() else {
        return false;
    };

    // 1. Registered "PNG" format (zero re-encoding, preserves alpha, ~0.2ms)
    let png_fmt = png_clipboard_format();
    if png_fmt != 0 {
        // SAFETY: clipboard is locked by `_clip`; GlobalLock/GlobalUnlock paired before return.
        unsafe {
            let h = GetClipboardData(png_fmt);
            if !h.is_null() {
                let sz = GlobalSize(h);
                if (16..=40_000_000).contains(&sz) {
                    let ptr = GlobalLock(h) as *const u8;
                    if !ptr.is_null() {
                        let slice = std::slice::from_raw_parts(ptr, sz);
                        let is_png = slice.starts_with(b"\x89PNG\r\n\x1a\n");
                        let wrote = is_png && std::fs::write(out_path, slice).is_ok();
                        let _ = GlobalUnlock(h);
                        if wrote && out_path.is_file() {
                            return true;
                        }
                    }
                }
            }
        }
    }

    let Ok(api) = gdiplus() else {
        return false;
    };
    let wide_out = to_wide_nul(&out_path.to_string_lossy());

    // 2. CF_BITMAP (standard DDB, auto-synthesized by Windows from DIB/DIBV5 too)
    // SAFETY: clipboard is locked by `_clip`; `hbmp` is owned by clipboard (never deleted by us).
    unsafe {
        let hbmp = GetClipboardData(CF_BITMAP);
        if !hbmp.is_null() {
            let mut gdip_bmp: *mut c_void = null_mut();
            if (api.create_bitmap_from_hbitmap)(hbmp, null_mut(), &mut gdip_bmp) == 0
                && !gdip_bmp.is_null()
            {
                let _guard = GdipImageGuard { ptr: gdip_bmp, api };
                if (api.save_image_to_file)(gdip_bmp, wide_out.as_ptr(), &CLSID_PNG, null()) == 0
                    && out_path.is_file()
                {
                    return true;
                }
            }
        }
    }

    // 3. CF_DIBV5 / CF_DIB fallback via GdipCreateBitmapFromGdiDib
    for fmt in [CF_DIBV5, CF_DIB] {
        // SAFETY: clipboard is locked by `_clip`; header bounds validated against `GlobalSize`.
        unsafe {
            let hdib = GetClipboardData(fmt);
            if hdib.is_null() {
                continue;
            }
            let sz = GlobalSize(hdib);
            if !(40..=80_000_000).contains(&sz) {
                continue;
            }
            let ptr = GlobalLock(hdib) as *const u8;
            if ptr.is_null() {
                continue;
            }
            let saved = (|| -> bool {
                let bytes = std::slice::from_raw_parts(ptr, sz);
                let bi_size = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
                if bi_size < 40 || bi_size >= sz {
                    return false;
                }
                let bi_bit_count = u16::from_le_bytes([bytes[14], bytes[15]]);
                let bi_compression = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
                let bi_clr_used = u32::from_le_bytes([bytes[32], bytes[33], bytes[34], bytes[35]]) as usize;
                let mask_bytes = if bi_size == 40 && bi_compression == 3 {
                    12
                } else {
                    0
                };
                let palette_bytes = if bi_bit_count <= 8 {
                    let entries = if bi_clr_used > 0 {
                        bi_clr_used
                    } else {
                        1usize << bi_bit_count
                    };
                    entries.saturating_mul(4)
                } else {
                    bi_clr_used.saturating_mul(4)
                };
                let bits_offset = bi_size.saturating_add(mask_bytes).saturating_add(palette_bytes);
                if bits_offset >= sz {
                    return false;
                }
                let mut gdip_bmp: *mut c_void = null_mut();
                if (api.create_bitmap_from_gdi_dib)(
                    ptr as *const c_void,
                    ptr.add(bits_offset) as *const c_void,
                    &mut gdip_bmp,
                ) != 0
                    || gdip_bmp.is_null()
                {
                    return false;
                }
                let _guard = GdipImageGuard { ptr: gdip_bmp, api };
                (api.save_image_to_file)(gdip_bmp, wide_out.as_ptr(), &CLSID_PNG, null()) == 0
                    && out_path.is_file()
            })();
            let _ = GlobalUnlock(hdib);
            if saved {
                return true;
            }
        }
    }

    false
}

pub fn get_clipboard_text() -> Option<String> {
    let _clip = ClipboardOpenGuard::open_with_retry()?;
    // SAFETY: clipboard is held by `_clip`; GlobalLock/GlobalUnlock paired before drop.
    unsafe {
        let handle = GetClipboardData(CF_UNICODETEXT);
        if handle.is_null() {
            return None;
        }
        let ptr = GlobalLock(handle) as *const u16;
        if ptr.is_null() {
            return None;
        }
        let mut len = 0usize;
        // Cap read at 4M UTF-16 code units (~8 MB) for safety
        while len < 4_000_000 && *ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(ptr, len);
        let s = String::from_utf16_lossy(slice);
        let _ = GlobalUnlock(handle);
        Some(s)
    }
}

// ── Mouse & keyboard injection via SendInput ──

fn phys_to_virtual_abs(phys_x: i32, phys_y: i32) -> (i32, i32) {
    let (vx, vy, vw, vh) = virtual_screen_rect();
    let nx = (((phys_x - vx) as i64 * 65535 + (vw as i64) / 2) / (vw.max(1) as i64)).clamp(0, 65535)
        as i32;
    let ny = (((phys_y - vy) as i64 * 65535 + (vh as i64) / 2) / (vh.max(1) as i64)).clamp(0, 65535)
        as i32;
    (nx, ny)
}

fn mouse_input(dx: i32, dy: i32, data: u32, flags: u32) -> Input {
    Input {
        type_: INPUT_MOUSE,
        u: InputUnion {
            mi: MouseInput {
                dx,
                dy,
                mouse_data: data,
                dw_flags: flags,
                time: 0,
                dw_extra_info: 0,
            },
        },
    }
}

fn key_input(vk: u16, flags: u32) -> Input {
    Input {
        type_: INPUT_KEYBOARD,
        u: InputUnion {
            ki: KeybdInput {
                w_vk: vk,
                w_scan: 0,
                dw_flags: flags,
                time: 0,
                dw_extra_info: 0,
            },
        },
    }
}

fn unicode_input(code_unit: u16, key_up: bool) -> Input {
    Input {
        type_: INPUT_KEYBOARD,
        u: InputUnion {
            ki: KeybdInput {
                w_vk: 0,
                w_scan: code_unit,
                dw_flags: if key_up {
                    KEYEVENTF_UNICODE | KEYEVENTF_KEYUP
                } else {
                    KEYEVENTF_UNICODE
                },
                time: 0,
                dw_extra_info: 0,
            },
        },
    }
}

fn send_inputs(inputs: &[Input]) -> Result<(), String> {
    if inputs.is_empty() {
        return Ok(());
    }
    // SAFETY: `inputs` is a non-empty contiguous slice of `#[repr(C)] Input` with matching element size.
    let sent = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<Input>() as i32,
        )
    };
    if sent == 0 {
        Err("SendInput 被系统拒绝（目标可能是管理员权限/UIPI 保护窗口）".to_string())
    } else {
        Ok(())
    }
}

fn button_flags(btn: MouseButton) -> (u32, u32) {
    match btn {
        MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
    }
}

pub fn send_mouse(op: MouseOp) -> Result<(), String> {
    match op {
        MouseOp::Click {
            phys_x,
            phys_y,
            button,
            count,
        } => {
            let (nx, ny) = phys_to_virtual_abs(phys_x, phys_y);
            let (down, up) = button_flags(button);
            let move_flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
            let mut batch = Vec::with_capacity(1 + (count as usize) * 2);
            batch.push(mouse_input(nx, ny, 0, move_flags));
            for _ in 0..count.clamp(1, 2) {
                batch.push(mouse_input(nx, ny, 0, move_flags | down));
                batch.push(mouse_input(nx, ny, 0, move_flags | up));
            }
            send_inputs(&batch)
        }
        MouseOp::Scroll {
            phys_x,
            phys_y,
            delta_y,
        } => {
            let (nx, ny) = phys_to_virtual_abs(phys_x, phys_y);
            let move_flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
            let wheel_data = (delta_y.saturating_mul(WHEEL_DELTA)) as u32;
            let batch = [
                mouse_input(nx, ny, 0, move_flags),
                mouse_input(0, 0, wheel_data, MOUSEEVENTF_WHEEL),
            ];
            send_inputs(&batch)
        }
        MouseOp::Drag {
            x1,
            y1,
            x2,
            y2,
            button,
        } => {
            let (nx1, ny1) = phys_to_virtual_abs(x1, y1);
            let (down, up) = button_flags(button);
            let move_flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
            send_inputs(&[
                mouse_input(nx1, ny1, 0, move_flags),
                mouse_input(nx1, ny1, 0, move_flags | down),
            ])?;
            const STEPS: i32 = 8;
            for step in 1..=STEPS {
                let ix = x1 + ((x2 - x1) * step) / STEPS;
                let iy = y1 + ((y2 - y1) * step) / STEPS;
                let (nx, ny) = phys_to_virtual_abs(ix, iy);
                send_inputs(&[mouse_input(nx, ny, 0, move_flags)])?;
                std::thread::sleep(Duration::from_millis(8));
            }
            let (nx2, ny2) = phys_to_virtual_abs(x2, y2);
            send_inputs(&[mouse_input(nx2, ny2, 0, move_flags | up)])
        }
    }
}

fn parse_vk(name: &str) -> Result<(u16, bool), String> {
    let k = name.trim().to_ascii_lowercase();
    let (vk, ext) = match k.as_str() {
        "ctrl" | "control" | "lctrl" => (0xA2, false),
        "rctrl" => (0xA3, true),
        "shift" | "lshift" => (0xA0, false),
        "rshift" => (0xA1, true),
        "alt" | "menu" | "lalt" => (0xA4, false),
        "ralt" => (0xA5, true),
        "win" | "lwin" | "meta" | "super" => (0x5B, true),
        "rwin" => (0x5C, true),
        "enter" | "return" => (0x0D, false),
        "tab" => (0x09, false),
        "esc" | "escape" => (0x1B, false),
        "space" | " " => (0x20, false),
        "backspace" | "bs" => (0x08, false),
        "delete" | "del" => (0x2E, true),
        "insert" | "ins" => (0x2D, true),
        "up" => (0x26, true),
        "down" => (0x28, true),
        "left" => (0x25, true),
        "right" => (0x27, true),
        "home" => (0x24, true),
        "end" => (0x23, true),
        "pageup" | "pgup" => (0x21, true),
        "pagedown" | "pgdn" => (0x22, true),
        "f1" => (0x70, false),
        "f2" => (0x71, false),
        "f3" => (0x72, false),
        "f4" => (0x73, false),
        "f5" => (0x74, false),
        "f6" => (0x75, false),
        "f7" => (0x76, false),
        "f8" => (0x77, false),
        "f9" => (0x78, false),
        "f10" => (0x79, false),
        "f11" => (0x7A, false),
        "f12" => (0x7B, false),
        "-" | "minus" => (0xBD, false),
        "=" | "equal" | "plus" => (0xBB, false),
        "[" => (0xDB, false),
        "]" => (0xDD, false),
        "\\" => (0xDC, false),
        ";" => (0xBA, false),
        "'" => (0xDE, false),
        "," => (0xBC, false),
        "." => (0xBE, false),
        "/" => (0xBF, false),
        "`" => (0xC0, false),
        s if s.len() == 1 => {
            let b = s.as_bytes()[0];
            if b.is_ascii_lowercase() {
                ((b - b'a' + 0x41) as u16, false)
            } else if b.is_ascii_digit() {
                (b as u16, false)
            } else {
                return Err(format!("不支持的按键名：`{}`", name));
            }
        }
        _ => return Err(format!("不支持的按键名：`{}`", name)),
    };
    Ok((vk, ext))
}

pub fn send_keys(keys: &[String]) -> Result<(), String> {
    let mut parsed = Vec::with_capacity(keys.len());
    for k in keys {
        parsed.push(parse_vk(k)?);
    }
    let mut batch = Vec::with_capacity(parsed.len() * 2);
    for &(vk, ext) in &parsed {
        let flags = if ext { KEYEVENTF_EXTENDEDKEY } else { 0 };
        batch.push(key_input(vk, flags));
    }
    for &(vk, ext) in parsed.iter().rev() {
        let flags = KEYEVENTF_KEYUP | if ext { KEYEVENTF_EXTENDEDKEY } else { 0 };
        batch.push(key_input(vk, flags));
    }
    send_inputs(&batch)
}

pub fn send_unicode_text(text: &str) -> Result<(), String> {
    let mut batch = Vec::new();
    for ch in text.chars() {
        if ch == '\n' {
            batch.push(key_input(0x0D, 0));
            batch.push(key_input(0x0D, KEYEVENTF_KEYUP));
            continue;
        }
        if ch == '\r' {
            continue;
        }
        let mut buf = [0u16; 2];
        for &mut unit in ch.encode_utf16(&mut buf) {
            batch.push(unicode_input(unit, false));
            batch.push(unicode_input(unit, true));
        }
    }
    // Chunk large strings so SendInput stays smooth
    for chunk in batch.chunks(128) {
        send_inputs(chunk)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mcx_core::tools::PlatformHooks;

    #[test]
    fn win32_input_struct_matches_64bit_abi_size() {
        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::size_of::<Input>(), 40);
    }

    #[test]
    fn gdiplus_capture_region_saves_valid_jpeg_and_png_fast() {
        init_computer_runtime();
        let dir = std::env::temp_dir();
        let jpg = dir.join(format!("mcx-cu-test-{}.jpg", std::process::id()));
        let png = dir.join(format!("mcx-cu-test-{}.png", std::process::id()));
        let _ = std::fs::remove_file(&jpg);
        let _ = std::fs::remove_file(&png);

        let t0 = std::time::Instant::now();
        let meta = capture_region(None, &jpg, 1280).expect("jpeg capture failed");
        let elapsed_ms = t0.elapsed().as_millis();
        assert!(meta.phys_w > 0 && meta.phys_h > 0);
        assert!(meta.img_w > 0 && meta.img_w <= 1280);
        let jpg_bytes = std::fs::read(&jpg).expect("read jpg");
        assert!(jpg_bytes.len() > 100 && jpg_bytes[0] == 0xFF && jpg_bytes[1] == 0xD8);

        let meta_png = capture_region(Some((0, 0, 200, 150)), &png, 0).expect("png capture failed");
        assert_eq!((meta_png.img_w, meta_png.img_h), (200, 150));
        let png_bytes = std::fs::read(&png).expect("read png");
        assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

        let _ = std::fs::remove_file(&jpg);
        let _ = std::fs::remove_file(&png);
        assert!(
            elapsed_ms < 2000,
            "unexpectedly slow GDI+ capture: {}ms",
            elapsed_ms
        );
    }

    #[test]
    fn list_windows_and_clipboard_get_work_natively() {
        let _guard = crate::CLIPBOARD_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        init_computer_runtime();
        let wins = list_windows().expect("list_windows failed");
        assert!(!wins.is_empty(), "expected at least one visible window");
        let prior = get_clipboard_text();
        assert!(crate::HostPlatform.copy_to_clipboard("mcx-cu-clip-测试"));
        assert_eq!(get_clipboard_text().as_deref(), Some("mcx-cu-clip-测试"));
        if let Some(old) = prior {
            let _ = crate::HostPlatform.copy_to_clipboard(&old);
        }
    }
}
