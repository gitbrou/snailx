use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use slint::{CloseRequestResponse, ComponentHandle};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::UI::Shell::{
    DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass, Shell_NotifyIconW, NIF_ICON,
    NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETFOCUS,
    NIM_SETVERSION, NINF_KEY, NIN_SELECT, NOTIFYICONDATAW, NOTIFYICON_VERSION_4,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, IsIconic, LoadIconW, PostMessageW,
    RegisterWindowMessageW, SendMessageW, SetForegroundWindow, ShowWindow, TrackPopupMenu, HICON,
    ICON_SMALL, IDI_APPLICATION, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING, SW_RESTORE,
    TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_CONTEXTMENU, WM_GETICON, WM_LBUTTONUP,
    WM_NCDESTROY, WM_NULL, WM_RBUTTONUP,
};

use crate::{session, AppWindow};

const TRAY_MESSAGE: u32 = WM_APP + 0x42;
const ICON_ID: u32 = 1;
const SUBCLASS_ID: usize = 1;
const KEY_SELECT: u32 = NIN_SELECT | NINF_KEY;

thread_local! {
    static CURRENT_TRAY: RefCell<Weak<Tray>> = const { RefCell::new(Weak::new()) };
}

pub struct Tray {
    hwnd: HWND,
    ui: slint::Weak<AppWindow>,
    preference: Cell<Option<bool>>,
    installed: Cell<bool>,
    added: Cell<bool>,
    taskbar_created: u32,
}

impl Tray {
    pub fn install(ui: &AppWindow, hwnd: HWND) -> Option<Rc<Self>> {
        let tray = Rc::new(Self {
            hwnd,
            ui: ui.as_weak(),
            preference: Cell::new(session::restore_close_to_tray()),
            installed: Cell::new(false),
            added: Cell::new(false),
            taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
        });
        if !unsafe { SetWindowSubclass(hwnd, Some(window_proc), SUBCLASS_ID, 0) }.as_bool() {
            return None;
        }
        tray.installed.set(true);
        CURRENT_TRAY.with(|current| current.replace(Rc::downgrade(&tray)));
        tray.add_icon();

        let weak = Rc::downgrade(&tray);
        ui.window().on_close_requested(move || {
            let Some(tray) = weak.upgrade() else {
                let _ = slint::quit_event_loop();
                return CloseRequestResponse::HideWindow;
            };
            if tray.preference.get().is_none() {
                if let Some(ui) = tray.ui.upgrade() {
                    ui.set_tray_prompt(true);
                    return CloseRequestResponse::KeepWindowShown;
                }
            }
            if tray.preference.get() == Some(true) && tray.hide_window() {
                return CloseRequestResponse::KeepWindowShown;
            }
            let _ = slint::quit_event_loop();
            CloseRequestResponse::HideWindow
        });
        let weak = Rc::downgrade(&tray);
        ui.on_tray_close_choice(move |hide| {
            if let Some(tray) = weak.upgrade() {
                tray.set_preference(hide);
                if !hide || !tray.hide_window() {
                    let _ = slint::quit_event_loop();
                }
            }
        });
        Some(tray)
    }

    fn icon_data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: ICON_ID,
            ..Default::default()
        }
    }

    fn add_icon(&self) -> bool {
        let mut data = self.icon_data();
        data.uFlags = NIF_ICON | NIF_TIP | NIF_MESSAGE | NIF_SHOWTIP;
        data.uCallbackMessage = TRAY_MESSAGE;
        data.hIcon = HICON(
            unsafe {
                SendMessageW(
                    self.hwnd,
                    WM_GETICON,
                    Some(WPARAM(ICON_SMALL as usize)),
                    None,
                )
            }
            .0 as *mut _,
        );
        if data.hIcon.0.is_null() {
            data.hIcon = unsafe { LoadIconW(None, IDI_APPLICATION) }.unwrap_or_default();
        }
        for (dest, src) in data.szTip.iter_mut().zip("Snail X".encode_utf16()) {
            *dest = src;
        }
        if self.added.get() && unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) }.as_bool() {
            return true;
        }
        let added = unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool();
        self.added.set(added);
        if added {
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            let _ = unsafe { Shell_NotifyIconW(NIM_SETVERSION, &data) };
        }
        added
    }

    fn remove_icon(&self) {
        if self.added.replace(false) {
            let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &self.icon_data()) };
        }
    }

    fn detach(&self) {
        self.remove_icon();
        if self.installed.replace(false) {
            let _ = unsafe { RemoveWindowSubclass(self.hwnd, Some(window_proc), SUBCLASS_ID) };
        }
    }

    fn set_preference(&self, hide: bool) {
        self.preference.set(Some(hide));
        if session::save_close_to_tray(hide).is_err() {
            if let Some(ui) = self.ui.upgrade() {
                ui.set_message("Не удалось сохранить настройку трея".into());
            }
        }
    }

    fn hide_window(&self) -> bool {
        if !self.add_icon() {
            return false;
        }
        self.ui.upgrade().is_some_and(|ui| ui.hide().is_ok())
    }

    fn perform(&self, command: i32) {
        let _ = self.ui.upgrade_in_event_loop(move |ui| match command {
            1 => {
                if ui.show().is_ok() {
                    if let Some(hwnd) = crate::window_hwnd(&ui) {
                        unsafe {
                            if IsIconic(hwnd).as_bool() {
                                let _ = ShowWindow(hwnd, SW_RESTORE);
                            }
                            let _ = SetForegroundWindow(hwnd);
                        }
                    }
                }
            }
            2 => ui.invoke_previous(),
            3 => ui.invoke_pause(),
            4 => ui.invoke_next(),
            5 => CURRENT_TRAY.with(|current| {
                if let Some(tray) = current.borrow().upgrade() {
                    tray.set_preference(tray.preference.get() != Some(true));
                }
            }),
            6 => ui.invoke_exit(),
            _ => {}
        });
    }

    fn context_menu(&self, mut position: POINT) {
        let Some(ui) = self.ui.upgrade() else { return };
        let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
            return;
        };
        let player_flags = if ui.get_signed_in() {
            MF_STRING
        } else {
            MF_STRING | MF_GRAYED
        };
        let pause = if ui.get_playing() {
            w!("Пауза")
        } else {
            w!("Воспроизвести")
        };
        let checked = if self.preference.get() == Some(true) {
            MF_STRING | MF_CHECKED
        } else {
            MF_STRING
        };
        let command = unsafe {
            let _ = AppendMenuW(menu, MF_STRING, 1, w!("Открыть Snail X"));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            let _ = AppendMenuW(menu, player_flags, 2, w!("Предыдущий трек"));
            let _ = AppendMenuW(menu, player_flags, 3, pause);
            let _ = AppendMenuW(menu, player_flags, 4, w!("Следующий трек"));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            let _ = AppendMenuW(menu, checked, 5, w!("Скрывать в трей при закрытии"));
            let _ = AppendMenuW(menu, MF_STRING, 6, w!("Закрыть Snail X"));
            if position.x == -1 && position.y == -1 && GetCursorPos(&mut position).is_err() {
                let _ = DestroyMenu(menu);
                return;
            }
            let _ = SetForegroundWindow(self.hwnd);
            let selected = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                position.x,
                position.y,
                None,
                self.hwnd,
                None,
            );
            let _ = DestroyMenu(menu);
            let _ = PostMessageW(Some(self.hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = Shell_NotifyIconW(NIM_SETFOCUS, &self.icon_data());
            selected.0
        };
        self.perform(command);
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.detach();
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    let tray = CURRENT_TRAY.with(|current| current.borrow().upgrade());
    if let Some(tray) = tray.filter(|tray| tray.hwnd == hwnd) {
        if message == TRAY_MESSAGE {
            match lparam.0 as u32 & 0xffff {
                NIN_SELECT | KEY_SELECT | WM_LBUTTONUP => tray.perform(1),
                WM_CONTEXTMENU => tray.context_menu(POINT {
                    x: wparam.0 as i16 as i32,
                    y: (wparam.0 >> 16) as i16 as i32,
                }),
                WM_RBUTTONUP if lparam.0 as u32 == WM_RBUTTONUP => {
                    tray.context_menu(POINT { x: -1, y: -1 });
                }
                _ => {}
            }
            return LRESULT(0);
        }
        if message == WM_NCDESTROY {
            tray.detach();
        } else if message != 0 && message == tray.taskbar_created {
            tray.added.set(false);
            tray.add_icon();
        }
    }
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;
    use std::time::Duration;

    use slint::platform::WindowEvent;
    use slint::winit_030::{
        winit::{event_loop::EventLoop, platform::windows::EventLoopBuilderExtWindows},
        WinitWindowAccessor,
    };
    use slint::{ComponentHandle, Timer};
    use windows::Win32::UI::WindowsAndMessaging::IsWindowVisible;

    use super::{AppWindow, SendMessageW, Tray, ICON_ID, LPARAM, NIN_SELECT, TRAY_MESSAGE, WPARAM};

    #[test]
    #[ignore = "requires an interactive Windows taskbar"]
    fn windows_tray_hides_and_restores_its_window() {
        let mut builder = EventLoop::with_user_event();
        builder.with_any_thread(true);
        slint::BackendSelector::new()
            .backend_name("winit".into())
            .with_winit_event_loop_builder(builder)
            .select()
            .unwrap();
        let ui = AppWindow::new().unwrap();
        ui.show().unwrap();
        let window = ui.clone_strong();
        let result = Rc::new(Cell::new("окно не было восстановлено"));
        let outcome = result.clone();
        Timer::single_shot(Duration::from_secs(4), || {
            let _ = slint::quit_event_loop();
        });
        slint::spawn_local(async move {
            let setup = async {
                window.window().winit_window().await.ok()?;
                let hwnd = crate::window_hwnd(&window)?;
                let tray = Tray::install(&window, hwnd)?;
                tray.added.get().then_some((hwnd, tray))
            }
            .await;
            let Some((hwnd, tray)) = setup else {
                outcome.set("Windows не зарегистрировала иконку трея");
                let _ = slint::quit_event_loop();
                return;
            };
            tray.preference.set(Some(true));
            window.window().dispatch_event(WindowEvent::CloseRequested);
            if unsafe { IsWindowVisible(hwnd) }.as_bool() {
                outcome.set("окно не скрылось после закрытия");
                let _ = slint::quit_event_loop();
                return;
            }
            unsafe {
                SendMessageW(
                    hwnd,
                    TRAY_MESSAGE,
                    Some(WPARAM(0)),
                    Some(LPARAM(((ICON_ID << 16) | NIN_SELECT) as isize)),
                )
            };
            Timer::single_shot(Duration::from_millis(250), move || {
                if unsafe { IsWindowVisible(hwnd) }.as_bool() {
                    outcome.set("");
                }
                drop(tray);
                let _ = slint::quit_event_loop();
            });
        })
        .unwrap();
        slint::run_event_loop_until_quit().unwrap();
        assert_eq!(result.get(), "");
    }
}
