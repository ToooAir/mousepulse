//! VAXEE mouse HID protocol (reverse-read from vcc.vaxee.co).
//!
//! Packet (feature report 0x0E): [0x0E, 0xA5, cmd, rw, len, data...]
//! Response uses the same layout, so data starts at byte 5.

mod bat_table;
pub mod i18n;
pub mod icon;
#[cfg(windows)]
pub use hid::*;

pub const VID: u16 = 0x3057;
#[cfg(windows)]
const USAGE_PAGE: u16 = 0xFF05;
#[cfg(windows)]
const USAGE: u16 = 0x01;
const REPORT_ID: u8 = 0x0E;
const HEADER: u8 = 0xA5;
pub const READ: u8 = 0x01;
pub const WRITE: u8 = 0x02;
#[cfg(windows)]
const MIN_FEATURE_LEN: u16 = 9;

pub const CMD_FIRMWARE: u8 = 0x01;
pub const CMD_REPORT_RATE: u8 = 0x07;
pub const CMD_TRACKING: u8 = 0x08;
pub const CMD_MOUSE_PID: u8 = 0x0A;
pub const CMD_BATTERY: u8 = 0x0B;
pub const CMD_WIRELESS: u8 = 0x0F;
pub const CMD_CHARGING: u8 = 0x10;

/// Report rate indexes (cmd 0x07).
pub const RATE_1000: u8 = 2;
pub const RATE_4000: u8 = 4;
pub const RATE_8000: u8 = 5;

// Receiver PIDs; anything else is a mouse plugged in by cable (paramter.js DefWireless).
#[cfg(windows)]
const WIRELESS_PIDS: [u16; 4] = [0x1001, 0x1002, 0x2001, 0x2002];

/// Protocol and device errors. `Display` is English for the CLI; the tray
/// translates them with `i18n::Strings::error`.
#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    NotFound,
    Open {
        pid: u16,
        code: u32,
    },
    BadReportLength {
        pid: u16,
        len: u16,
    },
    NoReply {
        cmd: u8,
    },
    /// The receiver answered but has no link to the mouse (off or out of range).
    LinkDown,
    DataTooLong,
    RateTooHigh {
        max: u8,
    },
    StandardNeedsReceiver,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Error::NotFound => write!(f, "no VAXEE device found (VID 0x3057, usage page 0xFF05)"),
            Error::Open { pid, code } => {
                write!(f, "PID {pid:04X}: cannot open (GetLastError={code})")
            }
            Error::BadReportLength { pid, len } => {
                write!(f, "PID {pid:04X}: unexpected feature report length {len}")
            }
            Error::NoReply { cmd } => write!(f, "cmd 0x{cmd:02X}: no valid reply after 5 tries"),
            Error::LinkDown => write!(f, "receiver has no link to the mouse (off or out of range)"),
            Error::DataTooLong => write!(f, "data too long for one report"),
            Error::RateTooHigh { max } => write!(f, "this mode supports up to {}", rate_name(*max)),
            Error::StandardNeedsReceiver => {
                write!(
                    f,
                    "standard mode is only available over the wireless receiver"
                )
            }
        }
    }
}

/// Lets the CLI keep `Result<_, String>` and use `?` on protocol calls.
impl From<Error> for String {
    fn from(e: Error) -> String {
        e.to_string()
    }
}

// Win32 HID access; the pure helpers below stay portable so tests run on any host.
#[cfg(windows)]
mod hid {
    use super::*;
    use std::{ffi::c_void, mem, ptr, thread, time::Duration};
    use windows_sys::Win32::{
        Devices::DeviceAndDriverInstallation::*, Devices::HumanInterfaceDevice::*, Foundation::*,
        Storage::FileSystem::*,
    };

    pub struct HidInfo {
        pub path: Vec<u16>, // NUL-terminated
        pub pid: u16,
        pub usage_page: u16,
        pub usage: u16,
        pub feature_len: u16,
    }

    unsafe fn open(path: &[u16], access: u32) -> Option<HANDLE> {
        let h = CreateFileW(
            path.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            0,
            mem::zeroed(),
        );
        (h != INVALID_HANDLE_VALUE).then_some(h)
    }

    /// Reads VID/PID and top-level collection caps; access 0 works even for system-owned collections.
    unsafe fn query(path: Vec<u16>) -> Option<HidInfo> {
        let h = open(&path, 0)?;
        let mut attr: HIDD_ATTRIBUTES = mem::zeroed();
        attr.Size = mem::size_of::<HIDD_ATTRIBUTES>() as u32;
        let mut info = None;
        if HidD_GetAttributes(h, &mut attr) != 0 && attr.VendorID == VID {
            let mut pp = mem::zeroed();
            if HidD_GetPreparsedData(h, &mut pp) != 0 {
                let mut caps: HIDP_CAPS = mem::zeroed();
                if HidP_GetCaps(pp, &mut caps) == HIDP_STATUS_SUCCESS {
                    info = Some(HidInfo {
                        path,
                        pid: attr.ProductID,
                        usage_page: caps.UsagePage,
                        usage: caps.Usage,
                        feature_len: caps.FeatureReportByteLength,
                    });
                }
                HidD_FreePreparsedData(pp);
            }
        }
        CloseHandle(h);
        info
    }

    pub fn enumerate() -> Vec<HidInfo> {
        let mut out = Vec::new();
        unsafe {
            let mut guid = mem::zeroed();
            HidD_GetHidGuid(&mut guid);
            let set = SetupDiGetClassDevsW(
                &guid,
                ptr::null(),
                mem::zeroed(),
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            );
            if set as isize == -1 {
                return out;
            }
            for i in 0.. {
                let mut ifd: SP_DEVICE_INTERFACE_DATA = mem::zeroed();
                ifd.cbSize = mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
                if SetupDiEnumDeviceInterfaces(set, ptr::null(), &guid, i, &mut ifd) == 0 {
                    break;
                }
                let mut need = 0u32;
                SetupDiGetDeviceInterfaceDetailW(
                    set,
                    &ifd,
                    ptr::null_mut(),
                    0,
                    &mut need,
                    ptr::null_mut(),
                );
                let header_size = mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
                if (need as usize) < header_size {
                    continue;
                }
                let mut buf = vec![0u32; (need as usize).div_ceil(4)]; // u32 for alignment
                let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
                (*detail).cbSize = header_size as u32;
                if SetupDiGetDeviceInterfaceDetailW(
                    set,
                    &ifd,
                    detail,
                    need,
                    ptr::null_mut(),
                    ptr::null_mut(),
                ) == 0
                {
                    continue;
                }
                let p = ptr::addr_of!((*detail).DevicePath) as *const u16;
                let path_offset = (p as usize) - (buf.as_ptr() as usize);
                let max_u16s = (buf.len() * 4).saturating_sub(path_offset) / 2;
                let raw = std::slice::from_raw_parts(p, max_u16s);
                if let Some(len) = raw.iter().position(|&c| c == 0) {
                    let path = &raw[..=len];
                    if path_may_be_vid(path, VID) {
                        if let Some(info) = query(path.to_vec()) {
                            out.push(info);
                        }
                    }
                }
            }
            SetupDiDestroyDeviceInfoList(set);
        }
        out
    }

    pub struct Device {
        h: HANDLE,
        pub pid: u16,
        pub feature_len: usize,
        /// Print TX/RX bytes and retries (CLI only).
        pub verbose: bool,
    }

    impl Drop for Device {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.h) };
        }
    }

    fn open_info(info: HidInfo) -> Result<Device, Error> {
        if info.feature_len < MIN_FEATURE_LEN {
            return Err(Error::BadReportLength {
                pid: info.pid,
                len: info.feature_len,
            });
        }
        let h = unsafe { open(&info.path, GENERIC_READ | GENERIC_WRITE) }.ok_or_else(|| {
            Error::Open {
                pid: info.pid,
                code: unsafe { GetLastError() },
            }
        })?;
        Ok(Device {
            h,
            pid: info.pid,
            feature_len: info.feature_len as usize,
            verbose: false,
        })
    }

    fn vendor_collections() -> Vec<HidInfo> {
        let mut list: Vec<HidInfo> = enumerate()
            .into_iter()
            .filter(|d| d.usage_page == USAGE_PAGE && d.usage == USAGE)
            .collect();
        // Prefer cabled mice: once plugged in by cable, the receiver drops its wireless link.
        list.sort_by_key(|d| u8::from(WIRELESS_PIDS.contains(&d.pid)));
        list
    }

    /// Snapshot of currently attached VAXEE vendor HID collections `(pid, path)`.
    /// Queries Windows driver metadata only and sends no USB/RF traffic to the mouse.
    pub fn device_snapshot() -> Vec<(u16, Vec<u16>)> {
        let mut snap: Vec<(u16, Vec<u16>)> = vendor_collections()
            .into_iter()
            .map(|d| (d.pid, d.path))
            .collect();
        snap.sort();
        snap
    }

    impl Device {
        /// Open every VAXEE vendor collection. With the charging cable plugged in, both the
        /// receiver and the cabled mouse show up, in no guaranteed order.
        pub fn open_all() -> Vec<Result<Device, Error>> {
            enumerate()
                .into_iter()
                .filter(|d| d.usage_page == USAGE_PAGE && d.usage == USAGE)
                .map(open_info)
                .collect()
        }

        /// Prefer the cabled mouse: once the cable is plugged in the mouse talks over USB and
        /// the receiver loses its link (reads time out), verified with NP-01S + receiver 2001.
        /// If multiple wireless receivers are plugged in, pick the first with an active link.
        pub fn open() -> Result<Device, Error> {
            let candidates = vendor_collections();
            let multi_wireless = candidates.len() > 1 && WIRELESS_PIDS.contains(&candidates[0].pid);
            let mut fallback: Option<Device> = None;
            let mut first_err = None;
            for info in candidates {
                match open_info(info) {
                    Ok(d) if !multi_wireless => return Ok(d),
                    Ok(d) => {
                        if d.read(CMD_WIRELESS, 1).is_ok_and(|r| r[5] != 0) {
                            return Ok(d);
                        }
                        if fallback.is_none() {
                            fallback = Some(d);
                        }
                    }
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                }
            }
            fallback.ok_or_else(|| first_err.unwrap_or(Error::NotFound))
        }

        pub fn is_wireless(&self) -> bool {
            WIRELESS_PIDS.contains(&self.pid)
        }

        /// 3954 generation (api.js keys this off the HID PID: mouse by cable or 8K receiver).
        pub fn is_3954(&self) -> bool {
            matches!(self.pid, 0x1014 | 0x1015 | 0x2002)
        }

        /// 3954 sends tracking with data length 2 for reads and writes.
        pub fn read_tracking(&self) -> Result<Vec<u8>, Error> {
            self.read(CMD_TRACKING, if self.is_3954() { 2 } else { 1 })
        }

        /// Send one command and read the reply, mirroring runAPI(): 5 tries.
        pub fn transact(&self, cmd: u8, rw: u8, len: u8, data: &[u8]) -> Result<Vec<u8>, Error> {
            self.transact_tries(cmd, rw, len, data, 5)
        }

        fn transact_tries(
            &self,
            cmd: u8,
            rw: u8,
            len: u8,
            data: &[u8],
            max_attempts: u8,
        ) -> Result<Vec<u8>, Error> {
            let mut tx = vec![0u8; self.feature_len];
            tx[..5].copy_from_slice(&[REPORT_ID, HEADER, cmd, rw, len]);
            tx.get_mut(5..5 + data.len())
                .ok_or(Error::DataTooLong)?
                .copy_from_slice(data);

            let mut rx = vec![0u8; self.feature_len];
            for attempt in 1..=max_attempts {
                self.log(|| format!("  TX {}", hex(&tx[..tx.len().min(12)])));
                let sent = unsafe {
                    HidD_SetFeature(self.h, tx.as_ptr() as *const c_void, tx.len() as u32)
                } != 0;
                if !sent {
                    let err = unsafe { GetLastError() };
                    self.log(|| {
                        format!(
                            "  SetFeature failed (GetLastError={err}), try {attempt}/{max_attempts}"
                        )
                    });
                } else {
                    // Writes may need >100ms before the ACK is ready; poll the reply instead of resending.
                    for _ in 0..5 {
                        thread::sleep(Duration::from_millis(100));
                        rx.fill(0);
                        rx[0] = REPORT_ID;
                        let got = unsafe {
                            HidD_GetFeature(self.h, rx.as_mut_ptr() as *mut c_void, rx.len() as u32)
                        } != 0;
                        if !got {
                            let err = unsafe { GetLastError() };
                            self.log(|| format!("  GetFeature failed (GetLastError={err})"));
                            break;
                        }
                        self.log(|| format!("  RX {}", hex(&rx[..rx.len().min(12)])));
                        if rx[1] != 0 {
                            if is_valid_reply(&rx, cmd) {
                                return Ok(rx);
                            }
                            self.log(|| {
                                format!(
                                    "  ignoring unexpected reply (hdr=0x{:02X} cmd=0x{:02X}, expected 0x{HEADER:02X}/0x{cmd:02X})",
                                    rx[1], rx[2]
                                )
                            });
                        }
                    }
                    self.log(|| format!("  no reply, resending ({attempt}/{max_attempts})"));
                }
                if attempt < max_attempts {
                    thread::sleep(Duration::from_millis(200));
                }
            }
            Err(Error::NoReply { cmd })
        }

        pub fn read(&self, cmd: u8, len: u8) -> Result<Vec<u8>, Error> {
            self.transact(cmd, READ, len, &[])
        }

        fn read_tries(&self, cmd: u8, len: u8, max_attempts: u8) -> Result<Vec<u8>, Error> {
            self.transact_tries(cmd, READ, len, &[], max_attempts)
        }

        fn log(&self, f: impl FnOnce() -> String) {
            if self.verbose {
                println!("{}", f());
            }
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Status {
        pub wireless: bool,
        pub gen3954: bool,
        pub mouse_pid: u16,
        pub battery: u8, // percent
        pub charging: bool,
        pub standard: bool,
        pub motion_sync: bool,
        pub rate: u8,
    }

    pub fn read_status(d: &Device) -> Result<Status, Error> {
        read_status_cached(d, None)
    }

    /// Read full mouse status, optionally reusing a cached wireless `mouse_pid` to skip
    /// `CMD_MOUSE_PID` during background polls.
    pub fn read_status_cached(d: &Device, cached_mouse_pid: Option<u16>) -> Result<Status, Error> {
        let wireless = d.is_wireless();
        // Mouse PID and charging status are wireless-only commands; wired PID is the HID PID itself.
        let mouse_pid = if wireless {
            // The receiver answers 0x0F itself. With the mouse off, every mouse command
            // would time out (~3.5 s per refresh, measured), so bail out early.
            if d.read(CMD_WIRELESS, 1)?[5] == 0 {
                return Err(Error::LinkDown);
            }
            match cached_mouse_pid {
                Some(pid) => pid,
                None => {
                    let r = d.read(CMD_MOUSE_PID, 2)?;
                    u16::from_le_bytes([r[5], r[6]])
                }
            }
        } else {
            d.pid
        };
        let battery = battery_percent(d.read(CMD_BATTERY, 1)?[5]);
        // vcc reads this in wired mode too (a cabled mouse is charging). Like its runAPI,
        // treat an unanswered read as "not charging" instead of failing the whole status.
        // Cap wireless retries at 1 attempt to avoid a 1.2s stall if a model does not answer 0x10.
        let charging_tries = if wireless { 1 } else { 2 };
        let charging = d
            .read_tries(CMD_CHARGING, 1, charging_tries)
            .is_ok_and(|r| r[5] != 0);
        let (standard, motion_sync) = decode_tracking(&d.read_tracking()?);
        let rate = d.read(CMD_REPORT_RATE, 1)?[5];
        Ok(Status {
            wireless,
            gen3954: d.is_3954(),
            mouse_pid,
            battery,
            charging,
            standard,
            motion_sync,
            rate,
        })
    }

    /// Every VAXEE HID collection, one per line (`mousepulse-cli list`).
    pub fn list_report() -> String {
        let all = enumerate();
        if all.is_empty() {
            return format!("no HID collections with VID 0x{VID:04X}\n");
        }
        all.iter()
            .map(|d| {
                format!(
                    "PID {:04X}  usage {:04X}:{:04X}  feature {:>3}B  {}\n",
                    d.pid,
                    d.usage_page,
                    d.usage,
                    d.feature_len,
                    String::from_utf16_lossy(&d.path[..d.path.len() - 1])
                )
            })
            .collect()
    }

    /// Status read from every VAXEE device, receiver and cable (`mousepulse-cli probe`).
    pub fn probe_report() -> String {
        let line = |d: Result<Device, Error>| {
            let d = d?;
            let s = read_status(&d).map_err(|e| format!("PID {:04X}: {e}", d.pid))?;
            Ok::<_, String>(format!(
                "PID {:04X} ({})  mouse {:04X}  battery {}%  charging {}  {} / MS {}  {}",
                d.pid,
                if s.wireless { "receiver" } else { "cable" },
                s.mouse_pid,
                s.battery,
                s.charging,
                if s.standard {
                    "standard"
                } else {
                    "competitive"
                },
                if s.motion_sync { "on" } else { "off" },
                rate_name(s.rate),
            ))
        };
        Device::open_all()
            .into_iter()
            .map(|d| line(d).unwrap_or_else(|e| e) + "\n")
            .collect()
    }

    fn write_tracking(d: &Device, standard: bool, motion_sync: bool) -> Result<(), Error> {
        if d.is_3954() {
            // cls_device_handler.js: [mode, motionSync], mode 0 = standard, 1 = competitive.
            let data = [u8::from(!standard), u8::from(motion_sync)];
            d.transact(CMD_TRACKING, WRITE, 2, &data).map(|_| ())
        } else {
            let index = 1 + u8::from(standard) + 2 * u8::from(motion_sync);
            d.transact(CMD_TRACKING, WRITE, 1, &[index]).map(|_| ())
        }
    }

    /// Updated mode fields returned by write helpers so callers can refresh cached
    /// status without running a full `read_status` round-trip.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct ModeUpdate {
        pub standard: bool,
        pub motion_sync: bool,
        pub rate: Option<u8>,
    }

    /// Set report rate index (1=500 .. 5=8000), refusing combos vcc disallows.
    pub fn set_rate(d: &Device, rate: u8) -> Result<ModeUpdate, Error> {
        let (standard, motion_sync) = decode_tracking(&d.read_tracking()?);
        let max = max_rate(d.is_3954(), d.is_wireless(), standard);
        if !(1..=max).contains(&rate) {
            return Err(Error::RateTooHigh { max });
        }
        d.transact(CMD_REPORT_RATE, WRITE, 1, &[rate])?;
        Ok(ModeUpdate {
            standard,
            motion_sync,
            rate: Some(rate),
        })
    }

    /// Switch competitive/standard and Motion Sync. When entering standard mode the report
    /// rate is lowered first, because the firmware accepts out-of-range combos without clamping.
    pub fn set_mode(d: &Device, standard: bool, motion_sync: bool) -> Result<(), Error> {
        // vcc trackingWiredEnabled = [T,F,T,F]: standard modes are wireless-only.
        if standard && !d.is_wireless() {
            return Err(Error::StandardNeedsReceiver);
        }
        if standard {
            let max = max_rate(d.is_3954(), true, true);
            if d.read(CMD_REPORT_RATE, 1)?[5] > max {
                d.transact(CMD_REPORT_RATE, WRITE, 1, &[max])?;
            }
        }
        write_tracking(d, standard, motion_sync)
    }

    /// Switch mode and target report rate in one sequence, keeping the current Motion Sync.
    pub fn switch_mode(d: &Device, standard: bool, rate: u8) -> Result<ModeUpdate, Error> {
        let wireless = d.is_wireless();
        if standard && !wireless {
            return Err(Error::StandardNeedsReceiver);
        }
        let max = max_rate(d.is_3954(), wireless, standard);
        if !(1..=max).contains(&rate) {
            return Err(Error::RateTooHigh { max });
        }
        let (cur_standard, motion_sync) = decode_tracking(&d.read_tracking()?);
        if standard {
            // Lower first: 2K/4K is out of range in standard mode on pre-3954 mice.
            d.transact(CMD_REPORT_RATE, WRITE, 1, &[rate])?;
            if !cur_standard {
                write_tracking(d, true, motion_sync)?;
            }
        } else {
            if cur_standard {
                write_tracking(d, false, motion_sync)?;
            }
            d.transact(CMD_REPORT_RATE, WRITE, 1, &[rate])?;
        }
        Ok(ModeUpdate {
            standard,
            motion_sync,
            rate: Some(rate),
        })
    }

    /// Flip Motion Sync while keeping the current mode and report rate.
    pub fn toggle_motion_sync(d: &Device) -> Result<ModeUpdate, Error> {
        let (standard, motion_sync) = decode_tracking(&d.read_tracking()?);
        if standard && !d.is_wireless() {
            return Err(Error::StandardNeedsReceiver);
        }
        let new_ms = !motion_sync;
        write_tracking(d, standard, new_ms)?;
        Ok(ModeUpdate {
            standard,
            motion_sync: new_ms,
            rate: None,
        })
    }
}

pub fn hex(b: &[u8]) -> String {
    b.iter()
        .map(|x| format!("{x:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn rate_name(i: u8) -> &'static str {
    match i {
        1 => "500Hz",
        2 => "1000Hz",
        3 => "2000Hz",
        4 => "4000Hz",
        5 => "8000Hz",
        _ => "?",
    }
}

/// Returns false only when a Windows HID device path explicitly declares a different
/// `vid_XXXX`. Paths matching `vid` or lacking a `vid_XXXX` tag still pass through to
/// `HidD_GetAttributes`, so non-standard device paths can never be missed.
pub fn path_may_be_vid(path: &[u16], vid: u16) -> bool {
    const PREFIX: [u8; 4] = *b"vid_";
    let mut i = 0;
    while i + 8 <= path.len() {
        let matches_prefix = PREFIX
            .iter()
            .enumerate()
            .all(|(j, &b)| u8::try_from(path[i + j]).is_ok_and(|c| c.to_ascii_lowercase() == b));
        if matches_prefix {
            let mut parsed = 0u16;
            let mut all_hex = true;
            for k in 0..4 {
                let Some(digit) = u8::try_from(path[i + 4 + k])
                    .ok()
                    .and_then(|c| (c as char).to_digit(16))
                else {
                    all_hex = false;
                    break;
                };
                parsed = (parsed << 4) | (digit as u16);
            }
            if all_hex {
                return parsed == vid;
            }
        }
        i += 1;
    }
    true
}

/// Reply must carry the 0xA5 protocol header and match the command we sent.
pub fn is_valid_reply(rx: &[u8], cmd: u8) -> bool {
    rx.len() >= 5 && rx[1] == HEADER && rx[2] == cmd
}

/// Tracking reply -> (standard, motion_sync).
/// 1-byte format: index 1-4 (2/4 standard, 3/4 Motion Sync on);
/// 3954 2-byte format: byte5 0 = standard / 1 = competitive, byte6 Motion Sync.
pub fn decode_tracking(r: &[u8]) -> (bool, bool) {
    if r.len() < 6 {
        return (false, false);
    }
    if r[4] == 2 {
        let ms = r.get(6).copied().unwrap_or(0) != 0;
        (r[5] == 0, ms)
    } else {
        (r[5] == 2 || r[5] == 4, r[5] >= 3)
    }
}

/// Highest report rate index allowed by vcc for this device state.
/// Wired: 1000Hz. Older mice: standard 1000Hz, competitive 4000Hz.
/// 3954: standard 4000Hz, competitive 8000Hz (cls_device_handler.js).
pub fn max_rate(gen3954: bool, wireless: bool, standard: bool) -> u8 {
    match (wireless, gen3954, standard) {
        (false, _, _) => RATE_1000,
        (true, false, true) => RATE_1000,
        (true, false, false) => RATE_4000,
        (true, true, true) => RATE_4000,
        (true, true, false) => RATE_8000,
    }
}

/// vcc shows "charge now" at or below this percent while discharging (bat.js batLowHint).
pub const LOW_BATTERY: u8 = 10;

/// Low-battery alert latch: fire once when the battery reaches LOW_BATTERY while
/// discharging; re-arm after charging or rising above it. Returns (fire, latched).
pub fn low_battery_alert(latched: bool, percent: u8, charging: bool) -> (bool, bool) {
    if charging || percent > LOW_BATTERY {
        (false, false)
    } else {
        (!latched, true)
    }
}

/// Battery cmd byte5 counts 5% steps, capped at 20 (bat.js).
pub fn battery_percent(raw: u8) -> u8 {
    raw.min(20) * 5
}

pub fn device_name(mouse_pid: u16) -> &'static str {
    match mouse_pid {
        0x1003 => "VAXEE XE Wireless",
        0x1004 => "ZYGEN NP-01S Wireless",
        0x1005 => "VAXEE AX Wireless",
        0x1006 => "ZYGEN NP-01 Wireless",
        0x1007 => "VAXEE XE-S Wireless",
        0x1008 => "VAXEE XE-S-L Wireless",
        0x1009 => "VAXEE x NINJUTSO Sora Wireless",
        0x1010 => "VAXEE E1 Wireless",
        0x1011 => "ZYGEN NP-01S V2 Wireless",
        0x1012 => "VAXEE XE V2 Wireless",
        0x1013 => "ZYGEN NP-01S Ergo Wireless",
        0x1014 => "VAXEE NP-01S V3 Wireless",
        0x1015 => "VAXEE NP-01 Ergo Wireless",
        _ => "VAXEE",
    }
}

fn sensor(mouse_pid: u16) -> Option<u16> {
    match mouse_pid {
        0x1003..=0x1006 => Some(3395),
        0x1007..=0x1013 => Some(3950),
        0x1014 | 0x1015 => Some(3954),
        _ => None,
    }
}

/// Battery label and remaining hours exactly as vcc shows them, e.g. ("20%-30%", "11-15").
/// An empty hours string means "charge now"; None for unknown sensors / modes.
pub fn battery_estimate(
    mouse_pid: u16,
    percent: u8,
    charging: bool,
    standard: bool,
    rate: u8,
) -> Option<(&'static str, &'static str)> {
    let s = sensor(mouse_pid)?;
    // 3954 has no charging table; vcc falls back to the normal one (bat.js).
    let row = bat_table::row(s, charging, standard, rate)
        .or_else(|| bat_table::row(s, false, standard, rate))?;
    Some(row[(percent.min(100) / 5) as usize])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn battery_and_eta() {
        // Matches vcc UI for NP-01S, competitive 1K, raw step 5: "20%-30%, 11-15h".
        assert_eq!(battery_percent(5), 25);
        assert_eq!(battery_percent(30), 100);
        let est = |pid, pct, chg, std, rate| battery_estimate(pid, pct, chg, std, rate);
        assert_eq!(
            est(0x1004, 25, false, false, RATE_1000),
            Some(("20%-30%", "11-15"))
        );
        assert_eq!(
            est(0x1004, 100, false, false, RATE_1000),
            Some(("100%", "55"))
        );
        assert_eq!(
            est(0x1004, 25, true, false, RATE_1000),
            Some(("25%", "13.8"))
        );
        assert_eq!(est(0x1004, 10, false, false, RATE_1000), Some(("<10%", "")));
        assert_eq!(est(0x1004, 25, false, true, RATE_4000), None);
        // 3954: own labels, 8K row, standard up to 4K, charging falls back to the normal table.
        assert_eq!(
            est(0x1015, 25, false, false, RATE_1000),
            Some(("20%-30%", "6.5-9.8"))
        );
        assert_eq!(
            est(0x1015, 25, true, false, RATE_1000),
            est(0x1015, 25, false, false, RATE_1000)
        );
        assert!(est(0x1015, 50, false, false, 5).is_some());
        assert!(est(0x1015, 50, false, true, RATE_4000).is_some());
        assert_eq!(est(0x9999, 50, false, false, RATE_1000), None);
    }

    #[test]
    fn low_battery_fires_once_per_discharge() {
        assert_eq!(low_battery_alert(false, 15, false), (false, false));
        assert_eq!(low_battery_alert(false, 10, false), (true, true)); // first time at 10%
        assert_eq!(low_battery_alert(true, 5, false), (false, true)); // already notified
        assert_eq!(low_battery_alert(true, 5, true), (false, false)); // charging re-arms
        assert_eq!(low_battery_alert(false, 5, true), (false, false)); // no alert while charging
        assert_eq!(low_battery_alert(true, 15, false), (false, false)); // recovered re-arms
    }

    #[test]
    fn tracking_and_limits() {
        let reply = |len, a, b| [0x0E, 0xA5, CMD_TRACKING, READ, len, a, b];
        assert_eq!(decode_tracking(&reply(1, 1, 0)), (false, false));
        assert_eq!(decode_tracking(&reply(1, 4, 0)), (true, true));
        assert_eq!(decode_tracking(&reply(2, 0, 1)), (true, true));
        assert_eq!(decode_tracking(&reply(2, 1, 0)), (false, false));
        // Short/truncated slices must not panic.
        assert_eq!(decode_tracking(&[]), (false, false));
        assert_eq!(
            decode_tracking(&[0x0E, 0xA5, CMD_TRACKING, READ, 2]),
            (false, false)
        );
        assert_eq!(
            decode_tracking(&[0x0E, 0xA5, CMD_TRACKING, READ, 2, 0]),
            (true, false)
        );
        assert_eq!(max_rate(false, true, true), RATE_1000);
        assert_eq!(max_rate(false, true, false), RATE_4000);
        assert_eq!(max_rate(true, true, true), RATE_4000);
        assert_eq!(max_rate(true, true, false), RATE_8000);
        assert_eq!(max_rate(true, false, false), RATE_1000);
    }

    #[test]
    fn reply_validation() {
        assert!(is_valid_reply(
            &[REPORT_ID, HEADER, CMD_BATTERY, READ, 1, 10],
            CMD_BATTERY
        ));
        assert!(is_valid_reply(
            &[REPORT_ID, HEADER, CMD_TRACKING, 0x03, 1, 0],
            CMD_TRACKING
        ));
        // Empty / not ready yet
        assert!(!is_valid_reply(&[REPORT_ID, 0, 0, 0, 0], CMD_BATTERY));
        // Wrong header byte
        assert!(!is_valid_reply(
            &[REPORT_ID, 0x5A, CMD_BATTERY, READ, 1],
            CMD_BATTERY
        ));
        // Stale reply for a different command
        assert!(!is_valid_reply(
            &[REPORT_ID, HEADER, CMD_FIRMWARE, READ, 2],
            CMD_BATTERY
        ));
        // Too short
        assert!(!is_valid_reply(
            &[REPORT_ID, HEADER, CMD_BATTERY],
            CMD_BATTERY
        ));
    }

    #[test]
    fn hid_path_vid_filter() {
        let w = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        assert!(path_may_be_vid(
            &w(r"\\?\hid#vid_3057&pid_2001&mi_02#7&1234"),
            VID
        ));
        assert!(path_may_be_vid(
            &w(r"\\?\HID#VID_3057&PID_1004#7&abcd"),
            VID
        ));
        assert!(!path_may_be_vid(
            &w(r"\\?\hid#vid_046d&pid_c547&mi_01#7&1234"),
            VID
        ));
        assert!(!path_may_be_vid(
            &w(r"\\?\HID#VID_1532&PID_0084#7&1234"),
            VID
        ));
        // Non-standard paths without `vid_XXXX` must never be filtered out.
        assert!(path_may_be_vid(
            &w(r"\\?\hid#{00001812-0000-1000-8000-00805f9b34fb}_dev_vid&023057"),
            VID
        ));
        assert!(path_may_be_vid(&w(r"\\?\hid#custom_virtual_device"), VID));
        assert!(path_may_be_vid(&w(r"\\?\hid#vid_zzzz"), VID));
        assert!(path_may_be_vid(&w(r"vid_30"), VID));
    }
}
