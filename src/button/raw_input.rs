//! Wheel, button box and pedal buttons on Windows, read through Raw Input.
//!
//! SDL reads these devices with DirectInput, which opens a force-feedback wheel exclusively and
//! resets its effects: a game that set up its force feedback before Bono opened the wheel loses it
//! for the rest of the session. Raw Input only listens to the device's reports, so the game keeps
//! the wheel. `main` turns SDL's DirectInput off, and each device read here becomes an SDL virtual
//! joystick, so its presses reach Bono as the same joystick button events as any other's.

use sdl3::sys::{
    joystick::{
        SDL_AttachVirtualJoystick, SDL_CloseJoystick, SDL_DetachVirtualJoystick,
        SDL_GetJoystickProductForID, SDL_GetJoystickVendorForID, SDL_GetJoysticks,
        SDL_IsJoystickVirtual, SDL_Joystick, SDL_JoystickID, SDL_OpenJoystick,
        SDL_SetJoystickVirtualButton, SDL_UpdateJoysticks, SDL_VirtualJoystickDesc,
    },
    stdinc::SDL_free,
};
use std::{
    cell::RefCell,
    collections::{HashMap, hash_map::Entry},
    ffi::CString,
    mem::{size_of, zeroed},
    ptr::{addr_of_mut, null, null_mut},
    sync::{Mutex, Once},
};
use windows_sys::Win32::{
    Devices::HumanInterfaceDevice::{
        HIDP_BUTTON_CAPS, HIDP_CAPS, HIDP_STATUS_SUCCESS, HidP_GetButtonCaps, HidP_GetCaps,
        HidP_GetUsages, HidP_Input, HidP_MaxUsageListLength,
    },
    Foundation::{HANDLE, HWND, LPARAM, LRESULT, WPARAM},
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        Input::{
            GetRawInputData, GetRawInputDeviceInfoW, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE,
            RAWINPUTHEADER, RID_DEVICE_INFO, RID_INPUT, RIDEV_DEVNOTIFY, RIDEV_INPUTSINK,
            RIDI_DEVICEINFO, RIDI_DEVICENAME, RIDI_PREPARSEDDATA, RIM_TYPEHID,
            RegisterRawInputDevices,
        },
        WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, HWND_MESSAGE, MSG,
            RegisterClassW, WM_INPUT, WM_INPUT_DEVICE_CHANGE, WNDCLASSW,
        },
    },
};

/// The HID usage page of joysticks, gamepads and multi-axis controllers.
const GENERIC_DESKTOP: u16 = 0x01;
/// Joystick, gamepad and multi-axis controller: the game controllers DirectInput reads. Raw Input
/// registrations are per process, so SDL mustn't register these (its Raw Input joystick backend,
/// off by default, would take gamepads).
const CONTROLLERS: [u16; 3] = [0x04, 0x05, 0x08];
/// The HID usage page of buttons.
const BUTTONS: u16 = 0x09;
/// The most buttons DirectInput reads (`DIJOYSTATE2`), so they're numbered as before. SDL's virtual
/// joysticks also count their buttons in a `Uint8`, so they can't have 256.
const MAX_BUTTONS: usize = 128;

/// Whether the devices are still read: SDL can't be called once its joysticks have quit.
static READING: Mutex<bool> = Mutex::new(true);

/// Stops passing on the devices' buttons, before SDL's joysticks quit. Waits for the buttons being
/// passed on, if any.
pub fn stop() {
    *READING.lock().unwrap_or_else(|e| e.into_inner()) = false;
}

/// Starts reading the devices, once per process: a second registration would take the devices'
/// input from the first.
pub fn start() {
    static START: Once = Once::new();
    START.call_once(|| {
        if let Err(e) = std::thread::Builder::new()
            .name("raw-input".into())
            .spawn(run)
        {
            log::error!("Couldn't start reading wheel buttons: {e}");
        }
    });
}

thread_local! {
    /// Every device a report came from, or `None` for the ones without buttons. Only the thread
    /// reading the devices uses it.
    static DEVICES: RefCell<HashMap<HANDLE, Option<Device>>> = RefCell::new(HashMap::new());
}

/// Listens to the devices' reports in the background until the process exits.
fn run() {
    unsafe {
        let class_name = wide("BonoRawInput");
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: GetModuleHandleW(null()),
            lpszClassName: class_name.as_ptr(),
            ..zeroed()
        };
        if RegisterClassW(&class) == 0 {
            log::error!(
                "Couldn't read wheel buttons: {}",
                std::io::Error::last_os_error()
            );
            return;
        }
        let window = CreateWindowExW(
            0,
            class_name.as_ptr(),
            null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            class.hInstance,
            null(),
        );
        if window.is_null() {
            log::error!(
                "Couldn't read wheel buttons: {}",
                std::io::Error::last_os_error()
            );
            return;
        }
        // Input sink: the reports keep coming while the game has focus
        let devices = CONTROLLERS.map(|usage| RAWINPUTDEVICE {
            usUsagePage: GENERIC_DESKTOP,
            usUsage: usage,
            dwFlags: RIDEV_INPUTSINK | RIDEV_DEVNOTIFY,
            hwndTarget: window,
        });
        if RegisterRawInputDevices(
            devices.as_ptr(),
            devices.len() as u32,
            size_of::<RAWINPUTDEVICE>() as u32,
        ) == 0
        {
            log::error!(
                "Couldn't read wheel buttons: {}",
                std::io::Error::last_os_error()
            );
            return;
        }
        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            DispatchMessageW(&msg);
        }
    }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // `READING` is held while SDL is called, so `stop` waits for it
    match msg {
        WM_INPUT => {
            let reading = READING.lock().unwrap_or_else(|e| e.into_inner());
            if *reading {
                unsafe { input(lparam as HRAWINPUT) };
            }
            drop(reading);
            // Lets the system clean up the input
            unsafe { DefWindowProcW(window, msg, wparam, lparam) }
        }
        // Unplugged, or plugged in with a handle an unplugged device had: either way the handle's
        // device, if any, is gone
        WM_INPUT_DEVICE_CHANGE => {
            let reading = READING.lock().unwrap_or_else(|e| e.into_inner());
            if *reading {
                let removed =
                    DEVICES.with_borrow_mut(|devices| devices.remove(&(lparam as HANDLE)));
                drop(removed);
            }
            0
        }
        _ => unsafe { DefWindowProcW(window, msg, wparam, lparam) },
    }
}

/// Reads the reports in `input`, and passes on the buttons they change.
unsafe fn input(input: HRAWINPUT) {
    let header_size = size_of::<RAWINPUTHEADER>() as u32;
    let mut size = 0;
    if unsafe { GetRawInputData(input, RID_INPUT, null_mut(), &mut size, header_size) } != 0 {
        return;
    }
    // `RAWINPUT` is 8-byte aligned
    let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
    let read = unsafe {
        GetRawInputData(
            input,
            RID_INPUT,
            buffer.as_mut_ptr().cast(),
            &mut size,
            header_size,
        )
    };
    let raw = buffer.as_mut_ptr().cast::<RAWINPUT>();
    let hid = unsafe { addr_of_mut!((*raw).data.hid) };
    let data = unsafe { addr_of_mut!((*hid).bRawData) }.cast::<u8>();
    let offset = data as usize - raw as usize;
    if read == u32::MAX || (read as usize) < offset {
        return;
    }
    let header = unsafe { (*raw).header };
    if header.dwType != RIM_TYPEHID {
        return;
    }
    let (report_size, count) = unsafe { ((*hid).dwSizeHid as usize, (*hid).dwCount as usize) };
    let Some(len) = report_size.checked_mul(count) else {
        return;
    };
    if report_size == 0 || offset.saturating_add(len) > read as usize {
        return;
    }
    let reports = unsafe { std::slice::from_raw_parts_mut(data, len) };

    DEVICES.with_borrow_mut(|devices| {
        let device = match devices.entry(header.hDevice) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => match unsafe { Device::new(header.hDevice) } {
                Ok(device) => entry.insert(device),
                // Tried again on its next report
                Err(()) => return,
            },
        };
        if let Some(device) = device {
            for report in reports.chunks_exact_mut(report_size) {
                device.read(report);
            }
        }
    });
}

/// A device with buttons, and the virtual joystick its presses go to.
struct Device {
    vendor: u16,
    product: u16,
    name: CString,
    /// `HIDP_PREPARSED_DATA`, 8-byte aligned.
    preparsed: Vec<u64>,
    /// The usage and report ID of each button, by its number: by usage, as DirectInput numbers
    /// them.
    buttons: Vec<(u16, u8)>,
    pressed: Vec<bool>,
    /// Room for every button a report can press.
    usages: Vec<u16>,
    /// The virtual joystick, once a button changed.
    joystick: Option<(SDL_JoystickID, *mut SDL_Joystick)>,
}

impl Device {
    /// The device, `None` if it has no buttons to read, or `Err` if Windows couldn't describe it.
    unsafe fn new(handle: HANDLE) -> Result<Option<Self>, ()> {
        let mut info = RID_DEVICE_INFO {
            cbSize: size_of::<RID_DEVICE_INFO>() as u32,
            ..unsafe { zeroed() }
        };
        let mut size = info.cbSize;
        let read = unsafe {
            GetRawInputDeviceInfoW(handle, RIDI_DEVICEINFO, (&raw mut info).cast(), &mut size)
        };
        if read == u32::MAX {
            return Err(());
        }
        if info.dwType != RIM_TYPEHID {
            return Ok(None);
        }
        let hid = unsafe { info.Anonymous.hid };
        let (vendor, product) = (hid.dwVendorId as u16, hid.dwProductId as u16);

        // An Xbox controller (its name has "IG_") is SDL's, through XInput, which may not know its
        // vendor and product to tell it's the same controller
        let mut len = 0;
        unsafe { GetRawInputDeviceInfoW(handle, RIDI_DEVICENAME, null_mut(), &mut len) };
        let mut name = vec![0u16; len as usize];
        let read = unsafe {
            GetRawInputDeviceInfoW(handle, RIDI_DEVICENAME, name.as_mut_ptr().cast(), &mut len)
        };
        if read == u32::MAX {
            return Err(());
        }
        if String::from_utf16_lossy(&name).contains("IG_") {
            return Ok(None);
        }

        let mut size = 0;
        unsafe { GetRawInputDeviceInfoW(handle, RIDI_PREPARSEDDATA, null_mut(), &mut size) };
        if size == 0 {
            return Err(());
        }
        let mut preparsed = vec![0u64; (size as usize).div_ceil(8)];
        let read = unsafe {
            GetRawInputDeviceInfoW(
                handle,
                RIDI_PREPARSEDDATA,
                preparsed.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if read == u32::MAX {
            return Err(());
        }
        let data = preparsed.as_ptr() as isize;

        let mut caps: HIDP_CAPS = unsafe { zeroed() };
        if unsafe { HidP_GetCaps(data, &mut caps) } != HIDP_STATUS_SUCCESS {
            return Ok(None);
        }
        let mut count = caps.NumberInputButtonCaps;
        let mut button_caps = vec![HIDP_BUTTON_CAPS::default(); count as usize];
        if count > 0
            && unsafe { HidP_GetButtonCaps(HidP_Input, button_caps.as_mut_ptr(), &mut count, data) }
                != HIDP_STATUS_SUCCESS
        {
            return Ok(None);
        }
        let mut buttons = Vec::new();
        for cap in button_caps.iter().take(count as usize) {
            // An alias is another usage of the button its last one describes
            if cap.UsagePage != BUTTONS || cap.IsAlias {
                continue;
            }
            let usages = match cap.IsRange {
                true => unsafe { cap.Anonymous.Range.UsageMin..=cap.Anonymous.Range.UsageMax },
                false => unsafe { cap.Anonymous.NotRange.Usage..=cap.Anonymous.NotRange.Usage },
            };
            buttons.extend(usages.map(|usage| (usage, cap.ReportID)));
        }
        buttons.sort_unstable();
        buttons.dedup();
        buttons.truncate(MAX_BUTTONS);
        let max_usages = unsafe { HidP_MaxUsageListLength(HidP_Input, BUTTONS, data) };
        if buttons.is_empty() || max_usages == 0 {
            return Ok(None);
        }
        log::info!(
            "Reading {} buttons of {vendor:04x}:{product:04x} (usage {:#04x}) through Raw Input",
            buttons.len(),
            hid.usUsage
        );
        Ok(Some(Self {
            vendor,
            product,
            name: CString::new(format!("HID {vendor:04x}:{product:04x}")).unwrap(),
            preparsed,
            pressed: vec![false; buttons.len()],
            buttons,
            usages: vec![0; max_usages as usize],
            joystick: None,
        }))
    }

    /// Passes on the buttons `report` presses and lets go of.
    fn read(&mut self, report: &mut [u8]) {
        let mut len = self.usages.len() as u32;
        let status = unsafe {
            HidP_GetUsages(
                HidP_Input,
                BUTTONS,
                0,
                self.usages.as_mut_ptr(),
                &mut len,
                self.preparsed.as_ptr() as isize,
                report.as_mut_ptr(),
                report.len() as u32,
            )
        };
        // Also when the report holds none of the buttons (another report ID)
        if status != HIDP_STATUS_SUCCESS {
            return;
        }
        let down = &self.usages[..len as usize];
        // Every report starts with its ID, 0 if the device doesn't number them
        let changes = changes(&self.buttons, &mut self.pressed, report[0], down);
        if changes.is_empty() {
            return;
        }
        // SDL found the device after its first presses came through here: those buttons let go now
        if sdl_reads(self.vendor, self.product) {
            self.detach();
            return;
        }
        let Some(joystick) = self.joystick() else {
            return;
        };
        for (button, down) in changes {
            if !unsafe { SDL_SetJoystickVirtualButton(joystick, button as i32, down) } {
                log::error!("Couldn't pass on a wheel button: {}", sdl3::get_error());
            }
        }
        // Sends the button events now, rather than when the main thread next takes its events: a
        // press let go before then would be lost
        unsafe { SDL_UpdateJoysticks() };
    }

    /// The virtual joystick, attached the first time it's needed.
    fn joystick(&mut self) -> Option<*mut SDL_Joystick> {
        if let Some((_, joystick)) = self.joystick {
            return Some(joystick);
        }
        let desc = SDL_VirtualJoystickDesc {
            vendor_id: self.vendor,
            product_id: self.product,
            nbuttons: self.buttons.len() as u16,
            name: self.name.as_ptr(),
            ..Default::default()
        };
        let id = unsafe { SDL_AttachVirtualJoystick(&desc) };
        if id.0 == 0 {
            log::error!("Couldn't pass on wheel buttons: {}", sdl3::get_error());
            return None;
        }
        let joystick = unsafe { SDL_OpenJoystick(id) };
        if joystick.is_null() {
            log::error!("Couldn't pass on wheel buttons: {}", sdl3::get_error());
            unsafe { SDL_DetachVirtualJoystick(id) };
            return None;
        }
        self.joystick = Some((id, joystick));
        Some(joystick)
    }
}

impl Device {
    /// Unplugs the virtual joystick, if attached.
    fn detach(&mut self) {
        if let Some((id, joystick)) = self.joystick.take() {
            unsafe {
                SDL_CloseJoystick(joystick);
                SDL_DetachVirtualJoystick(id);
            }
        }
    }
}

impl Drop for Device {
    /// The device was unplugged: so is its virtual joystick.
    fn drop(&mut self) {
        self.detach();
    }
}

/// Records which of `buttons` (usage and report ID) report `id` presses, given the usages it has
/// `down`, and returns the ones that changed with their new state. Buttons in other reports keep
/// theirs.
fn changes(
    buttons: &[(u16, u8)],
    pressed: &mut [bool],
    id: u8,
    down: &[u16],
) -> Vec<(usize, bool)> {
    let mut changes = Vec::new();
    for (button, (&(usage, report), pressed)) in buttons.iter().zip(pressed).enumerate() {
        let now = report == id && down.contains(&usage) || report != id && *pressed;
        if now != *pressed {
            *pressed = now;
            changes.push((button, now));
        }
    }
    changes
}

/// Whether SDL reads a device with this vendor and product itself (an Xbox or PlayStation
/// controller, say): passing its buttons on too would press them twice.
fn sdl_reads(vendor: u16, product: u16) -> bool {
    let mut count = 0;
    let ids = unsafe { SDL_GetJoysticks(&mut count) };
    if ids.is_null() {
        return false;
    }
    let ids_slice = unsafe { std::slice::from_raw_parts(ids, count.max(0) as usize) };
    let reads = ids_slice.iter().any(|&id| unsafe {
        !SDL_IsJoystickVirtual(id)
            && SDL_GetJoystickVendorForID(id) == vendor
            && SDL_GetJoystickProductForID(id) == product
    });
    unsafe { SDL_free(ids.cast()) };
    reads
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_change_only_their_own_buttons() {
        // Buttons 1 and 2 in report 1, button 3 in report 2
        let buttons = [(1, 1), (2, 1), (3, 2)];
        let mut pressed = [false; 3];
        assert_eq!(changes(&buttons, &mut pressed, 1, &[2]), [(1, true)]);
        assert_eq!(changes(&buttons, &mut pressed, 2, &[3]), [(2, true)]);
        // Report 1 again: button 3 stays down
        assert_eq!(
            changes(&buttons, &mut pressed, 1, &[1]),
            [(0, true), (1, false)]
        );
        assert_eq!(pressed, [true, false, true]);
        assert_eq!(changes(&buttons, &mut pressed, 2, &[]), [(2, false)]);
        assert!(changes(&buttons, &mut pressed, 2, &[]).is_empty());
    }
}
