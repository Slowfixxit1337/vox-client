use gpui_kit::Window;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    cell::RefCell,
    collections::HashMap,
    sync::atomic::{AtomicU32, Ordering},
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    UI::{
        Shell::{
            DefSubclassProc, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIIF_INFO, NIIF_RESPECT_QUIET_TIME,
            NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_BALLOONUSERCLICK, NIN_SELECT,
            NOTIFYICON_VERSION_4, NOTIFYICONDATAW, RemoveWindowSubclass, SetWindowSubclass,
            Shell_NotifyIconW,
        },
        WindowsAndMessaging::{IDI_APPLICATION, LoadIconW, WM_APP, WM_LBUTTONUP, WM_NCDESTROY},
    },
};

const CALLBACK: u32 = WM_APP + 0x527;
const MAX_NOTICES: usize = 8;
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
type Clicks = async_channel::Sender<u32>;
thread_local! {
    static HANDLERS: RefCell<HashMap<usize, Clicks>> = RefCell::default();
}

pub(super) struct Notifications {
    hwnd: HWND,
    outstanding: Vec<(u32, [u8; 16])>,
}

impl Notifications {
    pub(super) fn new(window: &Window) -> Option<(Self, async_channel::Receiver<u32>)> {
        let RawWindowHandle::Win32(handle) = HasWindowHandle::window_handle(window).ok()?.as_raw()
        else {
            return None;
        };
        let hwnd = HWND(handle.hwnd.get() as _);
        let (sender, receiver) = async_channel::bounded(MAX_NOTICES);
        if !unsafe { SetWindowSubclass(hwnd, Some(callback), CALLBACK as usize, 0) }.as_bool() {
            return None;
        }
        HANDLERS.with_borrow_mut(|handlers| handlers.insert(hwnd.0 as usize, sender));
        Some((
            Self {
                hwnd,
                outstanding: Vec::new(),
            },
            receiver,
        ))
    }

    pub(super) fn show(&mut self, chat: [u8; 16]) {
        if self.outstanding.iter().any(|entry| entry.1 == chat) {
            return;
        }
        // Version 4 callbacks carry a 16-bit icon ID. Do not recycle an ID
        // while a saved shell notification could still carry it.
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        if id > u16::MAX as u32 {
            return;
        }
        let Ok(icon) = (unsafe { LoadIconW(None, IDI_APPLICATION) }) else {
            return;
        };
        let mut data = icon_data(self.hwnd, id);
        data.hIcon = icon;
        data.uFlags = NIF_ICON | NIF_MESSAGE;
        data.uCallbackMessage = CALLBACK;
        if !unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool() {
            return;
        }
        data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        if !unsafe { Shell_NotifyIconW(NIM_SETVERSION, &data) }.as_bool() {
            delete_icon(self.hwnd, id);
            return;
        }
        data.uFlags = NIF_INFO;
        data.dwInfoFlags = NIIF_INFO | NIIF_RESPECT_QUIET_TIME;
        copy_text(&mut data.szInfoTitle, "Vox");
        copy_text(&mut data.szInfo, "New private message");
        if !unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) }.as_bool() {
            delete_icon(self.hwnd, id);
            return;
        }
        if self.outstanding.len() == MAX_NOTICES {
            delete_icon(self.hwnd, self.outstanding.remove(0).0);
        }
        self.outstanding.push((id, chat));
    }

    pub(super) fn take(&mut self, id: u32) -> Option<[u8; 16]> {
        let index = self.outstanding.iter().position(|entry| entry.0 == id)?;
        let (_, chat) = self.outstanding.remove(index);
        delete_icon(self.hwnd, id);
        Some(chat)
    }
}

impl Drop for Notifications {
    fn drop(&mut self) {
        for (id, _) in &self.outstanding {
            delete_icon(self.hwnd, *id);
        }
        remove_handler(self.hwnd);
    }
}

fn icon_data(hwnd: HWND, id: u32) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: id,
        ..Default::default()
    }
}

fn delete_icon(hwnd: HWND, id: u32) {
    let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &icon_data(hwnd, id)) };
}

fn copy_text(destination: &mut [u16], text: &str) {
    for (slot, unit) in destination.iter_mut().zip(text.encode_utf16()) {
        *slot = unit;
    }
}

fn remove_handler(hwnd: HWND) {
    if HANDLERS
        .with_borrow_mut(|handlers| handlers.remove(&(hwnd.0 as usize)))
        .is_some()
    {
        let _ = unsafe { RemoveWindowSubclass(hwnd, Some(callback), CALLBACK as usize) };
    }
}

unsafe extern "system" fn callback(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    if message == CALLBACK {
        let event = lparam.0 as u32 & 0xFFFF;
        if matches!(
            event,
            NIN_BALLOONUSERCLICK | NIN_SELECT | NIN_KEYSELECT | WM_LBUTTONUP
        ) {
            let id = (lparam.0 as u32) >> 16;
            HANDLERS.with_borrow(|handlers| {
                if let Some(sender) = handlers.get(&(hwnd.0 as usize)) {
                    let _ = sender.try_send(id);
                }
            });
        }
        return LRESULT(0);
    }
    if message == WM_NCDESTROY {
        remove_handler(hwnd);
    }
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}
