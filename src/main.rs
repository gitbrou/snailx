#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod align;
mod audio;
mod controller;
mod download;
mod generate;
mod qr;
mod queue;
mod session;
mod tray;
mod vk;
mod wave;
mod web;

use std::cell::RefCell;
use std::rc::Rc;

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::winit_030::WinitWindowAccessor;
use slint::{CloseRequestResponse, ComponentHandle};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE,
};

slint::include_modules!();

fn main() -> Result<(), slint::PlatformError> {
    let ui = AppWindow::new()?;
    ui.on_exit(|| {
        let _ = slint::quit_event_loop();
    });
    controller::connect(&ui);
    ui.window().on_close_requested(|| {
        let _ = slint::quit_event_loop();
        CloseRequestResponse::HideWindow
    });
    ui.show()?;
    let tray = Rc::new(RefCell::new(None));
    let tray_slot = tray.clone();
    let window = ui.as_weak();
    let _initialization = slint::spawn_local(async move {
        let Some(ui) = window.upgrade() else { return };
        if ui.window().winit_window().await.is_ok() {
            if let Some(hwnd) = window_hwnd(&ui) {
                enable_window_effects(hwnd);
                tray_slot.replace(tray::Tray::install(&ui, hwnd));
            }
        }
    });
    slint::run_event_loop_until_quit()
}

fn window_hwnd(ui: &AppWindow) -> Option<HWND> {
    let window = ui.window().window_handle();
    let handle = window.window_handle().ok()?;
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return None;
    };
    Some(HWND(handle.hwnd.get() as *mut _))
}

fn enable_window_effects(hwnd: HWND) {
    let dark = 1_i32;
    let acrylic = 3_i32;
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark as *const i32).cast(),
            size_of::<i32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            (&acrylic as *const i32).cast(),
            size_of::<i32>() as u32,
        );
    }
}
