//! Notification area icon made with the Windows API.
//!
//! wxWidgets' `wxTaskBarIcon` keeps the shell's legacy behaviour: it never
//! learns that the icon was activated or its menu requested from the keyboard,
//! and it opens the menu at the mouse pointer. With `NOTIFYICON_VERSION_4` the
//! shell reports both and says where the icon is, so Enter, Space and the
//! context menu key work.

use std::cell::Cell;
use std::io;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETFOCUS, NIM_SETVERSION,
    NIN_SELECT, NINF_KEY, NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    DestroyWindow, EndMenu, GWLP_USERDATA, GetSystemMetrics, GetWindowLongPtrW, HICON, ICONINFO, MF_SEPARATOR,
    MF_STRING, PostMessageW, RegisterClassW, RegisterWindowMessageW, SM_MENUDROPALIGNMENT, SetForegroundWindow,
    SetMenuDefaultItem, SetWindowLongPtrW, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTALIGN,
    TPM_RIGHTBUTTON, TrackPopupMenu, WM_APP, WM_CONTEXTMENU, WM_NULL, WNDCLASSW,
};

/// The message the shell reports the icon's events with.
const WM_TRAY: u32 = WM_APP + 1;
/// The icon was activated from the keyboard (Enter or Space).
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;
const ICON_ID: u32 = 1;

/// What the user asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    OpenSettings,
    CheckUpdates,
    Exit,
}

/// The menu entries; `None` is a separator. The first entry is the default one.
const MENU: [Option<(Action, &str)>; 4] = [
    Some((Action::OpenSettings, "&Settings...")),
    Some((Action::CheckUpdates, "Check for &updates now")),
    None,
    Some((Action::Exit, "E&xit")),
];

struct State {
    icon: HICON,
    tooltip: Cell<[u16; 128]>,
    /// Sent by the shell when the taskbar was recreated and lost all icons.
    taskbar_created: u32,
    menu_open: Cell<bool>,
    on_action: Box<dyn Fn(Action)>,
}

/// The icon in the notification area, removed again on drop. Belongs to the
/// thread that created it, which has to run a message loop.
pub struct TrayIcon {
    window: HWND,
    state: *mut State,
}

impl TrayIcon {
    /// Adds the icon, drawn from `size` x `size` RGBA pixels. `on_action` runs
    /// inside the window procedure, so it should only queue the action.
    pub fn new(rgba: &[u8], size: u32, tooltip: &str, on_action: impl Fn(Action) + 'static) -> io::Result<Self> {
        let class = wide("PhonaRelayTray");
        // SAFETY: the strings are NUL terminated and outlive the calls. The
        // state outlives the window: `drop` destroys the window first.
        unsafe {
            let instance = GetModuleHandleW(null());
            let definition = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                lpszClassName: class.as_ptr(),
                ..std::mem::zeroed()
            };
            // Fails harmlessly if the class is registered already.
            RegisterClassW(&definition);
            // Never shown. A top-level window, unlike a message-only one,
            // receives the broadcast about a recreated taskbar.
            let window = CreateWindowExW(
                0,
                class.as_ptr(),
                class.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                instance,
                null(),
            );
            if window.is_null() {
                return Err(io::Error::last_os_error());
            }
            let icon = create_icon(rgba, size);
            if icon.is_null() {
                let error = io::Error::last_os_error();
                DestroyWindow(window);
                return Err(error);
            }
            let state = Box::into_raw(Box::new(State {
                icon,
                tooltip: Cell::new(tip(tooltip)),
                taskbar_created: RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
                menu_open: Cell::new(false),
                on_action: Box::new(on_action),
            }));
            SetWindowLongPtrW(window, GWLP_USERDATA, state as isize);
            // Adding can fail while the taskbar is not there yet, e.g. right
            // after logon; `TaskbarCreated` then adds the icon.
            add(window, &*state);
            Ok(Self { window, state })
        }
    }

    pub fn set_tooltip(&self, text: &str) {
        // SAFETY: the state lives as long as `self`.
        unsafe {
            (*self.state).tooltip.set(tip(text));
            let mut data = notify_data(self.window);
            data.uFlags = NIF_TIP | NIF_SHOWTIP;
            data.szTip = (*self.state).tooltip.get();
            Shell_NotifyIconW(NIM_MODIFY, &data);
        }
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        // SAFETY: the window and the state were created in `new` and are
        // released only here. An open menu is closed first.
        unsafe {
            if (*self.state).menu_open.get() {
                EndMenu();
            }
            Shell_NotifyIconW(NIM_DELETE, &notify_data(self.window));
            SetWindowLongPtrW(self.window, GWLP_USERDATA, 0);
            DestroyWindow(self.window);
            let state = Box::from_raw(self.state);
            DestroyIcon(state.icon);
        }
    }
}

unsafe extern "system" fn window_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: Windows calls this on the thread of a live window, whose user data is null or the state.
    unsafe {
        let state = GetWindowLongPtrW(window, GWLP_USERDATA) as *const State;
        let Some(state) = state.as_ref() else {
            return DefWindowProcW(window, message, wparam, lparam);
        };
        if message == state.taskbar_created {
            add(window, state);
            return 0;
        }
        if message != WM_TRAY {
            return DefWindowProcW(window, message, wparam, lparam);
        }
        match (lparam as u32) & 0xFFFF {
            // A click, Enter or Space. Enter may be reported twice, which the
            // settings window does not mind.
            NIN_SELECT | NIN_KEYSELECT => {
                // Allows the window that opens to take the keyboard focus.
                SetForegroundWindow(window);
                (state.on_action)(Action::OpenSettings);
            }
            // A right click, the context menu key or Shift+F10.
            WM_CONTEXTMENU => {
                // With version 4, `wparam` holds the screen position to open at.
                let x = i32::from(wparam as u16 as i16);
                let y = i32::from((wparam >> 16) as u16 as i16);
                show_menu(window, x, y);
            }
            _ => {}
        }
        0
    }
}

/// Shows the menu at the given screen position and reports the choice.
///
/// # Safety
/// `window` must be the window of a live [`TrayIcon`] of this thread.
unsafe fn show_menu(window: HWND, x: i32, y: i32) {
    // SAFETY: the caller upholds what the function requires.
    unsafe {
        let state = GetWindowLongPtrW(window, GWLP_USERDATA) as *const State;
        if state.is_null() || (*state).menu_open.get() {
            return;
        }
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        for (index, entry) in MENU.iter().enumerate() {
            match entry {
                // Ids start at 1: 0 means that nothing was chosen.
                Some((_, label)) => AppendMenuW(menu, MF_STRING, index + 1, wide(label).as_ptr()),
                None => AppendMenuW(menu, MF_SEPARATOR, 0, null()),
            };
        }
        SetMenuDefaultItem(menu, 1, 0);

        let align = if GetSystemMetrics(SM_MENUDROPALIGNMENT) != 0 {
            TPM_RIGHTALIGN
        } else {
            TPM_LEFTALIGN
        };
        // Without the foreground the menu gets no keys and does not close when the
        // user clicks elsewhere.
        SetForegroundWindow(window);
        (*state).menu_open.set(true);
        let chosen = TrackPopupMenu(
            menu,
            align | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
            x,
            y,
            0,
            window,
            null(),
        );
        DestroyMenu(menu);

        // The menu runs its own message loop, so the icon may be gone by now.
        let state = GetWindowLongPtrW(window, GWLP_USERDATA) as *const State;
        let Some(state) = state.as_ref() else {
            return;
        };
        state.menu_open.set(false);
        PostMessageW(window, WM_NULL, 0, 0);
        let entry = usize::try_from(chosen)
            .ok()
            .and_then(|id| id.checked_sub(1))
            .and_then(|index| MENU.get(index).copied().flatten());
        match entry {
            Some((action, _)) => (state.on_action)(action),
            // Closed with Escape: give the focus back to the notification area.
            None => {
                Shell_NotifyIconW(NIM_SETFOCUS, &notify_data(window));
            }
        }
    }
}

/// Adds the icon and asks for the version 4 behaviour.
///
/// # Safety
/// `window` must be a live window.
unsafe fn add(window: HWND, state: &State) {
    // SAFETY: the caller upholds what the function requires.
    unsafe {
        let mut data = notify_data(window);
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        data.uCallbackMessage = WM_TRAY;
        data.hIcon = state.icon;
        data.szTip = state.tooltip.get();
        if Shell_NotifyIconW(NIM_ADD, &data) != 0 {
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            Shell_NotifyIconW(NIM_SETVERSION, &data);
        }
    }
}

fn notify_data(window: HWND) -> NOTIFYICONDATAW {
    // SAFETY: all zeroes is a valid value of this plain C structure.
    let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = window;
    data.uID = ICON_ID;
    data
}

/// # Safety
/// `rgba` is checked to hold `size` x `size` pixels; the result must be
/// released with `DestroyIcon`.
unsafe fn create_icon(rgba: &[u8], size: u32) -> HICON {
    // SAFETY: the caller upholds what the function requires.
    unsafe {
        assert_eq!(rgba.len(), (size * size * 4) as usize);
        // Windows wants the pixels as BGRA.
        let bgra: Vec<u8> = rgba.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0], p[3]]).collect();
        // All zero: the alpha channel alone decides what is transparent. Rows of a
        // one bit bitmap are padded to 16 bits.
        let mask = vec![0u8; (size.div_ceil(16) * 2 * size) as usize];
        let size = size as i32;
        let info = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: CreateBitmap(size, size, 1, 1, mask.as_ptr().cast()),
            hbmColor: CreateBitmap(size, size, 1, 32, bgra.as_ptr().cast()),
        };
        // Copies both bitmaps.
        let icon = CreateIconIndirect(&info);
        DeleteObject(info.hbmMask);
        DeleteObject(info.hbmColor);
        icon
    }
}

/// The tooltip as the shell takes it: at most 127 UTF-16 units and a NUL.
fn tip(text: &str) -> [u16; 128] {
    let mut buffer = [0; 128];
    for (slot, unit) in buffer[..127].iter_mut().zip(text.encode_utf16()) {
        *slot = unit;
    }
    buffer
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}
