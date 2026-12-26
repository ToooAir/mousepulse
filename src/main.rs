//! Tray app: battery % as the icon, ETA + mode in the tooltip, mode / report rate in the menu.

#![windows_subsystem = "windows"]

use mousepulse::{i18n::Strings, *};
use std::{
    cell::RefCell,
    mem, ptr,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc, Arc, OnceLock,
    },
    thread,
};
use windows_sys::Win32::{
    Foundation::*,
    Globalization::GetUserDefaultUILanguage,
    Graphics::Gdi::*,
    System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData},
    System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW},
    System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE},
    System::Registry::*,
    System::SystemInformation::GetTickCount,
    System::Threading::CreateMutexW,
    UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO},
    UI::Shell::*,
    UI::WindowsAndMessaging::*,
};

const WM_TRAY: u32 = WM_APP + 1;
const WM_WORKER: u32 = WM_APP + 2;
/// Normal background poll interval (3 min; battery only steps in 5% increments).
const POLL_MS: u32 = 180_000;
/// Defer background polling while the user is actively moving the mouse or typing.
const IDLE_MIN_MS: u32 = 3_000;
const IDLE_RETRY_MS: u32 = 5_000;
/// Hard cap on consecutive idle defers (60 * 5s = 5 min) so battery still updates eventually.
const MAX_POLL_DEFERS: u32 = 60;
const TIMER_POLL: usize = 1;
/// One-shot refresh after USB devices settle (cable/receiver plug or system wake).
const TIMER_DEVICE: usize = 2;
const DEVICE_SETTLE_MS: u32 = 1_000;
const DBT_DEVNODES_CHANGED: usize = 0x0007;
const PBT_APMRESUMEAUTOMATIC: usize = 0x0012;
const ID_COMPETITIVE: usize = 1;
const ID_STANDARD: usize = 2;
const ID_REFRESH: usize = 3;
const ID_EXIT: usize = 4;
const ID_AUTOSTART: usize = 5;
const ID_MOTION_SYNC: usize = 6;
const ID_COPY_INFO: usize = 7;
const ID_RATE_BASE: usize = 10; // + rate index 1-5
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "MousePulse";
const APP_NAME: &str = "MousePulse";

enum Job {
    /// Full refresh (startup, manual click, system wake): clears cached mouse PID.
    Refresh,
    /// Periodic background poll: reuses cached wireless mouse PID to save one HID read.
    Poll,
    /// Triggered by WM_DEVICECHANGE: skips HID I/O if VAXEE devices did not change.
    DeviceChanged,
    SwitchMode(bool),
    ToggleMotionSync,
    SetRate(u8),
    CopyDeviceInfo,
}

enum ActionUpdate {
    /// Write succeeded: patch cached status without re-reading battery/PID/etc.
    Patch(ModeUpdate),
    /// Write failed: replace status with a fresh read (or the open error).
    Full(Result<Status, Error>),
}

enum Reply {
    Status(Result<Status, Error>),
    ActionDone {
        error: Option<Error>,
        update: ActionUpdate,
    },
    DeviceInfo(String),
}

/// Wrapper for posting messages back to the UI window from the background worker.
#[derive(Clone, Copy)]
struct SendHwnd(isize);

impl SendHwnd {
    fn post_worker(self) {
        unsafe {
            PostMessageW(self.0 as HWND, WM_WORKER, 0, 0);
        }
    }
}

struct Worker {
    tx: mpsc::Sender<Job>,
    rx: mpsc::Receiver<Reply>,
    poll_pending: Arc<AtomicBool>,
    device_pending: Arc<AtomicBool>,
}

impl Worker {
    fn spawn(hwnd: HWND) -> Self {
        let (job_tx, job_rx) = mpsc::channel::<Job>();
        let (reply_tx, reply_rx) = mpsc::channel::<Reply>();
        let poll_pending = Arc::new(AtomicBool::new(false));
        let device_pending = Arc::new(AtomicBool::new(false));
        let poll_worker = Arc::clone(&poll_pending);
        let device_worker = Arc::clone(&device_pending);
        let target = SendHwnd(hwnd as isize);

        thread::spawn(move || {
            let mut last_devices: Option<Vec<(u16, Vec<u16>)>> = None;
            let mut cached_pid: Option<(u16, u16)> = None;

            for job in job_rx {
                let reply = match job {
                    Job::Refresh => {
                        last_devices = Some(device_snapshot());
                        Reply::Status(read_with_cache(&mut cached_pid, false))
                    }
                    Job::Poll => {
                        poll_worker.store(false, Ordering::Release);
                        if last_devices.is_none() {
                            last_devices = Some(device_snapshot());
                        }
                        Reply::Status(read_with_cache(&mut cached_pid, true))
                    }
                    Job::DeviceChanged => {
                        device_worker.store(false, Ordering::Release);
                        let snap = device_snapshot();
                        if last_devices.as_ref() == Some(&snap) {
                            continue;
                        }
                        last_devices = Some(snap);
                        Reply::Status(read_with_cache(&mut cached_pid, false))
                    }
                    Job::SwitchMode(standard) => run_action(&mut cached_pid, |d| {
                        let rate = if standard {
                            RATE_1000
                        } else {
                            competitive_rate(d.is_wireless())
                        };
                        switch_mode(d, standard, rate)
                    }),
                    Job::ToggleMotionSync => run_action(&mut cached_pid, toggle_motion_sync),
                    Job::SetRate(rate) => run_action(&mut cached_pid, |d| set_rate(d, rate)),
                    Job::CopyDeviceInfo => Reply::DeviceInfo(format!(
                        "MousePulse {}\n\n{}\n{}",
                        env!("CARGO_PKG_VERSION"),
                        list_report(),
                        probe_report()
                    )),
                };
                if reply_tx.send(reply).is_err() {
                    break;
                }
                target.post_worker();
            }
        });

        Self {
            tx: job_tx,
            rx: reply_rx,
            poll_pending,
            device_pending,
        }
    }

    fn send(&self, job: Job) {
        match job {
            Job::Poll if self.poll_pending.swap(true, Ordering::AcqRel) => return,
            Job::DeviceChanged if self.device_pending.swap(true, Ordering::AcqRel) => return,
            _ => {}
        }
        let _ = self.tx.send(job);
    }
}

fn read_with_cache(cached_pid: &mut Option<(u16, u16)>, use_cache: bool) -> Result<Status, Error> {
    let res = Device::open().and_then(|d| {
        let hint = if use_cache {
            cached_pid.and_then(|(rx, mouse)| (rx == d.pid).then_some(mouse))
        } else {
            None
        };
        let status = read_status_cached(&d, hint)?;
        if status.wireless {
            *cached_pid = Some((d.pid, status.mouse_pid));
        } else {
            *cached_pid = None;
        }
        Ok(status)
    });
    if res.is_err() {
        *cached_pid = None;
    }
    res
}

/// Run a write command. On success, patch the cached status directly to avoid
/// extra HID reads that can stutter wireless mouse movement; on error, read back
/// full status to resync.
fn run_action(
    cached_pid: &mut Option<(u16, u16)>,
    f: impl FnOnce(&Device) -> Result<ModeUpdate, Error>,
) -> Reply {
    match Device::open() {
        Ok(d) => match f(&d) {
            Ok(patch) => Reply::ActionDone {
                error: None,
                update: ActionUpdate::Patch(patch),
            },
            Err(e) => {
                let status = read_status(&d);
                *cached_pid = status
                    .as_ref()
                    .ok()
                    .filter(|s| s.wireless)
                    .map(|s| (d.pid, s.mouse_pid));
                Reply::ActionDone {
                    error: Some(e),
                    update: ActionUpdate::Full(status),
                }
            }
        },
        Err(e) => {
            *cached_pid = None;
            Reply::ActionDone {
                error: Some(e.clone()),
                update: ActionUpdate::Full(Err(e)),
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct IconKey {
    size: i32,
    light_theme: bool,
    battery: Option<(u8, bool)>,
}

struct App {
    status: Result<Status, Error>,
    icon: HICON,
    icon_key: Option<IconKey>,
    light_theme: bool,
    low_alerted: bool,
    poll_defers: u32,
    force_device_refresh: bool,
    worker: Option<Worker>,
}

thread_local! {
    static APP: RefCell<App> = const {
        RefCell::new(App {
            status: Err(Error::NotFound),
            icon: ptr::null_mut(),
            icon_key: None,
            light_theme: false,
            low_alerted: false,
            poll_defers: 0,
            force_device_refresh: false,
            worker: None,
        })
    };
}

/// UI strings for the Windows display language, chosen once at startup.
fn t() -> &'static Strings {
    static STRINGS: OnceLock<&'static Strings> = OnceLock::new();
    STRINGS.get_or_init(|| {
        std::env::args()
            .find_map(|a| a.strip_prefix("--lang=").and_then(i18n::lang_from_arg))
            .unwrap_or_else(|| i18n::lang_from_langid(unsafe { GetUserDefaultUILanguage() }))
            .strings()
    })
}

static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Copy into a fixed NUL-terminated WCHAR field, truncating to fit.
fn copy_wide(dst: &mut [u16], s: &str) {
    let max = dst.len() - 1;
    for (d, c) in dst.iter_mut().zip(s.encode_utf16().take(max)) {
        *d = c;
    }
}

/// "Battery 20%-30%  ~11-15 h left", mirroring vcc's battery panel.
fn battery_line(s: &Status) -> String {
    let t = t();
    let (label, eta) =
        match battery_estimate(s.mouse_pid, s.battery, s.charging, s.standard, s.rate) {
            Some((label, "")) => (label.to_string(), t.charge_now.to_string()),
            Some((label, h)) => (label.to_string(), t.eta_hours.replace("{h}", h)),
            None => (format!("{}%", s.battery), String::new()),
        };
    let charging = if s.charging { t.charging_suffix } else { "" };
    t.battery_line
        .replace("{label}", &label)
        .replace("{charging}", charging)
        .replace("{eta}", &eta)
}

fn mode_label(s: &Status) -> String {
    let t = t();
    t.mode_line
        .replace(
            "{mode}",
            if s.standard {
                t.standard
            } else {
                t.competitive
            },
        )
        .replace("{ms}", if s.motion_sync { t.on } else { t.off })
}

fn tooltip(status: &Result<Status, Error>) -> String {
    match status {
        Ok(s) => format!(
            "{}\n{}\n{}  {}",
            device_name(s.mouse_pid),
            battery_line(s),
            mode_label(s),
            rate_name(s.rate)
        ),
        Err(e) => format!("{}\n{}", t().disconnected, t().error(e)),
    }
}

fn notify_data(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = unsafe { mem::zeroed() };
    nid.cbSize = mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid
}

unsafe fn msgbox(hwnd: HWND, text: &str, flags: u32) {
    MessageBoxW(hwnd, wide(text).as_ptr(), wide(APP_NAME).as_ptr(), flags);
}

/// True for `WM_SETTINGCHANGE` broadcasts that may affect taskbar theme color.
unsafe fn is_theme_change(lp: LPARAM) -> bool {
    if lp == 0 {
        return true;
    }
    const TARGET: &[u8] = b"ImmersiveColorSet";
    let p = lp as *const u16;
    for (i, &b) in TARGET.iter().enumerate() {
        if *p.add(i) != u16::from(b) {
            return false;
        }
    }
    *p.add(TARGET.len()) == 0
}

/// Taskbar theme, so the battery outline stays visible on light and dark taskbars.
fn taskbar_is_light() -> bool {
    let mut value = 0u32;
    let mut size = mem::size_of::<u32>() as u32;
    let err = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize").as_ptr(),
            wide("SystemUsesLightTheme").as_ptr(),
            RRF_RT_REG_DWORD,
            ptr::null_mut(),
            (&mut value as *mut u32).cast(),
            &mut size,
        )
    };
    err == ERROR_SUCCESS && value == 1
}

/// Wrap straight-alpha ARGB pixels from `icon::battery` in an HICON.
unsafe fn make_icon(size: i32, pixels: &[u32]) -> HICON {
    let expected = usize::try_from(size).ok().and_then(|s| s.checked_mul(s));
    if size <= 0 || expected != Some(pixels.len()) {
        return ptr::null_mut();
    }
    let mut bmi: BITMAPINFO = mem::zeroed();
    bmi.bmiHeader.biSize = mem::size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = size;
    bmi.bmiHeader.biHeight = -size; // top-down, matching the pixel order
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    let mut bits: *mut core::ffi::c_void = ptr::null_mut();
    let color = CreateDIBSection(
        ptr::null_mut(),
        &bmi,
        DIB_RGB_COLORS,
        &mut bits,
        ptr::null_mut(),
        0,
    );
    if color.is_null() || bits.is_null() {
        if !color.is_null() {
            DeleteObject(color);
        }
        return ptr::null_mut();
    }
    ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u32, pixels.len());

    let mask = CreateBitmap(size, size, 1, 1, ptr::null()); // unused with 32bpp alpha
    if mask.is_null() {
        DeleteObject(color);
        return ptr::null_mut();
    }
    let ii = ICONINFO {
        fIcon: 1,
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask,
        hbmColor: color,
    };
    let icon = CreateIconIndirect(&ii);
    DeleteObject(mask);
    DeleteObject(color);
    icon
}

unsafe fn notify(hwnd: HWND, action: u32) {
    let size = GetSystemMetrics(SM_CXSMICON);
    let light = taskbar_is_light();
    let outline = if light { 0x202020 } else { 0xFFFFFF };
    let (tip, key, pixels) = APP.with_borrow_mut(|app| {
        app.light_theme = light;
        let battery = app.status.as_ref().ok().map(|s| (s.battery, s.charging));
        let key = IconKey {
            size,
            light_theme: light,
            battery,
        };
        let need_icon = action == NIM_ADD || app.icon.is_null() || app.icon_key != Some(key);
        let pixels = if need_icon && size > 0 {
            Some(match battery {
                // Same thresholds/colors as vcc: <20 red, 20-49 orange, else green.
                Some((pct, charging)) => {
                    let fill = match pct {
                        0..=19 => 0xFF3B30,
                        20..=49 => 0xFFA500,
                        _ => 0x09BB3B,
                    };
                    icon::battery(size as usize, Some(pct), charging, outline, fill)
                }
                None => icon::battery(size as usize, None, false, 0x888888, 0),
            })
        } else {
            None
        };
        (tooltip(&app.status), key, pixels)
    });

    let icon = pixels
        .as_deref()
        .map_or(ptr::null_mut(), |p| make_icon(size, p));
    let mut nid = notify_data(hwnd);
    nid.uFlags = NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    if !icon.is_null() {
        nid.uFlags |= NIF_ICON;
        nid.hIcon = icon;
    }
    copy_wide(&mut nid.szTip, &tip);
    Shell_NotifyIconW(action, &nid);

    if !icon.is_null() {
        let old = APP.with_borrow_mut(|app| {
            app.icon_key = Some(key);
            mem::replace(&mut app.icon, icon)
        });
        if !old.is_null() {
            DestroyIcon(old);
        }
    }
}

fn submit_job(job: Job) {
    APP.with_borrow(|app| {
        if let Some(worker) = &app.worker {
            worker.send(job);
        }
    });
}

fn pop_reply() -> Option<Reply> {
    APP.with_borrow(|app| app.worker.as_ref().and_then(|w| w.rx.try_recv().ok()))
}

unsafe fn apply_status(hwnd: HWND, status: Result<Status, Error>) {
    let (changed, fire) = APP.with_borrow_mut(|app| {
        if app.status == status {
            return (false, false);
        }
        app.status = status;
        let Ok(s) = &app.status else {
            return (true, false); // keep the latch while disconnected
        };
        let (fire, latched) = low_battery_alert(app.low_alerted, s.battery, s.charging);
        app.low_alerted = latched;
        (true, fire)
    });
    if changed {
        notify(hwnd, NIM_MODIFY);
    }
    if fire {
        show_low_battery(hwnd);
    }
}

unsafe fn apply_patch(hwnd: HWND, patch: ModeUpdate) {
    let (changed, needs_refresh) = APP.with_borrow_mut(|app| match &mut app.status {
        Ok(s) => {
            let prev = s.clone();
            s.standard = patch.standard;
            s.motion_sync = patch.motion_sync;
            if let Some(rate) = patch.rate {
                s.rate = rate;
            }
            (*s != prev, false)
        }
        Err(_) => (false, true),
    });
    if changed {
        notify(hwnd, NIM_MODIFY);
    } else if needs_refresh {
        submit_job(Job::Refresh);
    }
}

unsafe fn drain_worker(hwnd: HWND) {
    while let Some(reply) = pop_reply() {
        match reply {
            Reply::Status(status) => apply_status(hwnd, status),
            Reply::ActionDone { error, update } => {
                match update {
                    ActionUpdate::Patch(patch) => apply_patch(hwnd, patch),
                    ActionUpdate::Full(status) => apply_status(hwnd, status),
                }
                if let Some(e) = error {
                    msgbox(hwnd, &t().error(&e), MB_ICONWARNING);
                }
            }
            Reply::DeviceInfo(text) => match write_clipboard(hwnd, &text) {
                Ok(()) => msgbox(hwnd, t().copy_info_done, MB_ICONINFORMATION),
                Err(e) => msgbox(hwnd, &e, MB_ICONWARNING),
            },
        }
    }
}

/// Tray balloon; Windows 10/11 shows it as a toast notification.
unsafe fn show_low_battery(hwnd: HWND) {
    let name = APP.with_borrow(|app| {
        app.status
            .as_ref()
            .map_or("VAXEE", |s| device_name(s.mouse_pid))
    });
    let mut nid = notify_data(hwnd);
    nid.uFlags = NIF_INFO;
    nid.dwInfoFlags = NIIF_WARNING;
    copy_wide(&mut nid.szInfoTitle, t().low_battery_title);
    copy_wide(
        &mut nid.szInfo,
        &t().low_battery_body.replace("{name}", name),
    );
    Shell_NotifyIconW(NIM_MODIFY, &nid);
}

/// Quoted path of this exe, as stored in the Run key.
fn run_command() -> Option<String> {
    let mut buf = [0u16; 1024];
    let n = unsafe { GetModuleFileNameW(ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32) };
    if n == 0 || n as usize >= buf.len() {
        return None;
    }
    Some(format!(
        "\"{}\"",
        String::from_utf16_lossy(&buf[..n as usize])
    ))
}

/// On only if the Run entry points at this exe, so a moved exe shows unchecked
/// and re-enabling repairs the path.
fn autostart_enabled() -> bool {
    let Some(expected) = run_command() else {
        return false;
    };
    let mut buf = [0u16; 1024];
    let mut size = mem::size_of_val(&buf) as u32;
    let err = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            wide(RUN_KEY).as_ptr(),
            wide(RUN_VALUE).as_ptr(),
            RRF_RT_REG_SZ,
            ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if err != ERROR_SUCCESS {
        return false;
    }
    let len = (size as usize / 2).saturating_sub(1); // bytes incl. NUL -> chars
    String::from_utf16_lossy(&buf[..len]) == expected
}

/// HKCU Run entry: per-user, no admin rights needed.
fn set_autostart(on: bool) -> Result<(), String> {
    let (key, name) = (wide(RUN_KEY), wide(RUN_VALUE));
    let err = unsafe {
        if on {
            let Some(cmd) = run_command() else {
                return Err(t().err_internal.replace("{detail}", "GetModuleFileNameW"));
            };
            let data = wide(&cmd);
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                REG_SZ,
                data.as_ptr().cast(),
                (data.len() * 2) as u32,
            )
        } else {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr())
        }
    };
    if err == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(t().autostart_failed.replace("{code}", &err.to_string()))
    }
}

/// Rate set by the Competitive item: 4000Hz over the receiver (8000Hz on 3954 stays a
/// manual choice), 1000Hz by cable, which is the wired maximum.
fn competitive_rate(wireless: bool) -> u8 {
    if wireless {
        RATE_4000
    } else {
        RATE_1000
    }
}

/// Copy UTF-16 text to the Windows clipboard (must run on the UI thread).
fn write_clipboard(hwnd: HWND, text: &str) -> Result<(), String> {
    const CF_UNICODETEXT: u32 = 13;
    let text = wide(&text.replace('\n', "\r\n"));
    unsafe {
        if OpenClipboard(hwnd) == 0 {
            return Err(t().err_internal.replace("{detail}", "OpenClipboard"));
        }
        EmptyClipboard();
        // On success the clipboard owns the memory; free it only if handing it over failed.
        let mem = GlobalAlloc(GMEM_MOVEABLE, text.len() * 2);
        let p = GlobalLock(mem) as *mut u16;
        let ok = !p.is_null() && {
            ptr::copy_nonoverlapping(text.as_ptr(), p, text.len());
            GlobalUnlock(mem);
            !SetClipboardData(CF_UNICODETEXT, mem).is_null()
        };
        if !ok && !mem.is_null() {
            GlobalFree(mem);
        }
        CloseClipboard();
        if ok {
            Ok(())
        } else {
            Err(t().err_internal.replace("{detail}", "SetClipboardData"))
        }
    }
}

unsafe fn add_item(menu: HMENU, id: usize, text: &str, checked: bool, enabled: bool) {
    let flags =
        MF_STRING | if checked { MF_CHECKED } else { 0 } | if enabled { 0 } else { MF_GRAYED };
    AppendMenuW(menu, flags, id, wide(text).as_ptr());
}

unsafe fn show_menu(hwnd: HWND) {
    let t = t();
    let menu = CreatePopupMenu();
    APP.with_borrow(|app| {
        if let Ok(s) = &app.status {
            let label = |item, rate| format!("{item} ({})", rate_name(rate));
            add_item(
                menu,
                ID_COMPETITIVE,
                &label(t.competitive_item, competitive_rate(s.wireless)),
                !s.standard,
                true,
            );
            add_item(
                menu,
                ID_STANDARD,
                &label(t.standard_item, RATE_1000),
                s.standard,
                s.wireless,
            );
            add_item(
                menu,
                ID_MOTION_SYNC,
                t.motion_sync_item,
                s.motion_sync,
                true,
            );

            let rates = CreatePopupMenu();
            let max = max_rate(s.gen3954, s.wireless, s.standard);
            let listed = if s.gen3954 { RATE_8000 } else { RATE_4000 };
            for r in 1..=listed {
                let allowed = r <= max;
                add_item(
                    rates,
                    ID_RATE_BASE + r as usize,
                    rate_name(r),
                    s.rate == r,
                    allowed,
                );
            }
            AppendMenuW(
                menu,
                MF_POPUP,
                rates as usize,
                wide(t.report_rate_item).as_ptr(),
            );
            AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
        }
    });
    add_item(
        menu,
        ID_AUTOSTART,
        t.autostart_item,
        autostart_enabled(),
        true,
    );
    add_item(menu, ID_REFRESH, t.refresh_item, false, true);
    add_item(menu, ID_COPY_INFO, t.copy_info_item, false, true);
    add_item(menu, ID_EXIT, t.exit_item, false, true);

    let mut pt = POINT { x: 0, y: 0 };
    GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd); // required so the menu closes when clicking elsewhere
    let cmd = TrackPopupMenu(
        menu,
        TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
        pt.x,
        pt.y,
        0,
        hwnd,
        ptr::null(),
    );
    DestroyMenu(menu); // also destroys the submenu
    PostMessageW(hwnd, WM_NULL, 0, 0);

    match cmd as usize {
        0 => {}
        ID_EXIT => {
            DestroyWindow(hwnd);
        }
        ID_REFRESH => {
            reset_poll_timer(hwnd);
            submit_job(Job::Refresh);
        }
        ID_COPY_INFO => submit_job(Job::CopyDeviceInfo),
        ID_AUTOSTART => {
            if let Err(e) = set_autostart(!autostart_enabled()) {
                msgbox(hwnd, &e, MB_ICONWARNING);
            }
        }
        ID_COMPETITIVE => submit_job(Job::SwitchMode(false)),
        ID_STANDARD => submit_job(Job::SwitchMode(true)),
        ID_MOTION_SYNC => submit_job(Job::ToggleMotionSync),
        id if (ID_RATE_BASE + 1..=ID_RATE_BASE + RATE_8000 as usize).contains(&id) => {
            submit_job(Job::SetRate((id - ID_RATE_BASE) as u8));
        }
        _ => {}
    }
}

/// Milliseconds since the last keyboard or mouse input (includes raw input in FPS games).
unsafe fn idle_ms() -> u32 {
    let mut lii = LASTINPUTINFO {
        cbSize: mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    if GetLastInputInfo(&mut lii) == 0 {
        return IDLE_MIN_MS;
    }
    GetTickCount().wrapping_sub(lii.dwTime)
}

unsafe fn reset_poll_timer(hwnd: HWND) {
    APP.with_borrow_mut(|app| app.poll_defers = 0);
    SetTimer(hwnd, TIMER_POLL, POLL_MS, None);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => match lp as u32 {
            WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
            WM_LBUTTONUP => {
                reset_poll_timer(hwnd);
                submit_job(Job::Refresh);
            }
            _ => {}
        },
        WM_WORKER => drain_worker(hwnd),
        WM_TIMER => match wp {
            TIMER_POLL => {
                let should_poll = APP.with_borrow_mut(|app| {
                    if idle_ms() >= IDLE_MIN_MS || app.poll_defers >= MAX_POLL_DEFERS {
                        app.poll_defers = 0;
                        true
                    } else {
                        app.poll_defers += 1;
                        false
                    }
                });
                if should_poll {
                    SetTimer(hwnd, TIMER_POLL, POLL_MS, None);
                    submit_job(Job::Poll);
                } else {
                    SetTimer(hwnd, TIMER_POLL, IDLE_RETRY_MS, None);
                }
            }
            TIMER_DEVICE => {
                KillTimer(hwnd, TIMER_DEVICE);
                let forced =
                    APP.with_borrow_mut(|app| mem::replace(&mut app.force_device_refresh, false));
                if forced {
                    reset_poll_timer(hwnd);
                    submit_job(Job::Refresh);
                } else {
                    submit_job(Job::DeviceChanged);
                }
            }
            _ => {}
        },
        // Broadcast to top-level windows on any device change or system resume. Re-arming
        // the timer debounces the burst of events a single plug or wake produces.
        WM_DEVICECHANGE if wp == DBT_DEVNODES_CHANGED => {
            SetTimer(hwnd, TIMER_DEVICE, DEVICE_SETTLE_MS, None);
        }
        WM_POWERBROADCAST if wp == PBT_APMRESUMEAUTOMATIC => {
            APP.with_borrow_mut(|app| app.force_device_refresh = true);
            SetTimer(hwnd, TIMER_DEVICE, DEVICE_SETTLE_MS, None);
        }
        // Light/dark theme switch: redraw the outline color only if the theme actually changed.
        WM_SETTINGCHANGE if is_theme_change(lp) => {
            let light = taskbar_is_light();
            let changed = APP.with_borrow(|app| app.light_theme != light);
            if changed {
                notify(hwnd, NIM_MODIFY);
            }
        }
        WM_DESTROY => {
            let old = APP.with_borrow_mut(|app| {
                app.worker = None;
                app.icon_key = None;
                mem::replace(&mut app.icon, ptr::null_mut())
            });
            if !old.is_null() {
                DestroyIcon(old);
            }
            let nid = notify_data(hwnd);
            Shell_NotifyIconW(NIM_DELETE, &nid);
            PostQuitMessage(0);
        }
        // Explorer restarted: the tray icon is gone, add it again.
        m if m != 0 && m == TASKBAR_CREATED.load(Ordering::Relaxed) => notify(hwnd, NIM_ADD),
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    0
}

fn main() {
    unsafe {
        // One instance per user session; the mutex lives until the process exits.
        CreateMutexW(ptr::null(), 0, wide("Local\\MousePulse").as_ptr());
        if GetLastError() == ERROR_ALREADY_EXISTS {
            msgbox(ptr::null_mut(), t().already_running, MB_ICONINFORMATION);
            return;
        }
        SetProcessDPIAware(); // crisp icon at the real small-icon size
        TASKBAR_CREATED.store(
            RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
            Ordering::Relaxed,
        );

        let class = wide(APP_NAME);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: GetModuleHandleW(ptr::null()),
            lpszClassName: class.as_ptr(),
            ..mem::zeroed()
        };
        RegisterClassW(&wc);
        // Hidden top-level window (not HWND_MESSAGE, which misses the TaskbarCreated broadcast).
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            class.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            wc.hInstance,
            ptr::null(),
        );
        if hwnd.is_null() {
            return;
        }

        APP.with_borrow_mut(|app| app.worker = Some(Worker::spawn(hwnd)));
        notify(hwnd, NIM_ADD);
        submit_job(Job::Refresh);
        SetTimer(hwnd, TIMER_POLL, POLL_MS, None);
        // Lets you check the notification without draining the battery to 10%.
        if std::env::args().any(|a| a == "--test-low-battery") {
            show_low_battery(hwnd);
        }

        let mut msg: MSG = mem::zeroed();
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
