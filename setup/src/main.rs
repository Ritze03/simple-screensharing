//! Simple Screensharing Setup: a small window around `win-install.ps1` (install, update, repair, uninstall, shortcuts).
//! One exe with everything built in (fonts, icon, texts, a copy of the script); it needs nothing next to it. Concept and
//! tests: `superdoc/features/windows-setup.md`.
//!
//! It does not depend on the client crate or GStreamer. The look comes from the client's own files, included by path:
//! `theme.rs` (colours, fonts, sizes) and the widget helpers `paint`, `layout`, `controls`, `containers`.
#![cfg_attr(windows, windows_subsystem = "windows")]
#![allow(dead_code)]

#[path = "../../client/src/theme.rs"]
mod theme;
mod app;
mod backend;
mod i18n;
mod ui;
mod widgets;

use std::sync::Arc;

fn main() {
    let lang = i18n::detect();
    if std::env::args().any(|a| a == "--help" || a == "-h") {
        println!("Simple Screensharing Setup: installs, updates, repairs or removes the app. No options.");
        return;
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([520.0, 576.0])
            .with_resizable(false)
            .with_maximize_button(false)
            .with_title(i18n::t(lang, "title"))
            .with_icon(Arc::new(eframe::icon_data::from_png_bytes(include_bytes!("../../client/assets/icon.png")).unwrap_or_default())),
        ..Default::default()
    };
    // A panic (the renderer failing to start, say) must not end the program without a word: there is no console.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        eframe::run_native(
            i18n::t(lang, "title"),
            options,
            Box::new(move |cc| {
                theme::apply(&cc.egui_ctx);
                let ctx = cc.egui_ctx.clone();
                Ok(Box::new(Setup { app: app::App::new(lang, Arc::new(move || ctx.request_repaint())) }))
            }),
        )
        .map_err(|e| e.to_string())
    }))
    .unwrap_or_else(|p| Err(p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_else(|| "unknown error".into())));
    backend::cleanup();
    if let Err(e) = result {
        let msg = i18n::t(lang, "err.gpu").replace("{err}", &e);
        eprintln!("{msg}");
        message_box(&msg);
        std::process::exit(1);
    }
}

struct Setup {
    app: app::App,
}

impl eframe::App for Setup {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.app.poll();
        if ctx.input(|i| i.viewport().close_requested()) && !self.app.close_requested() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        ui::draw(&mut self.app, ctx);
        if self.app.closing {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if let Some(d) = self.app.wants_repaint_soon() {
            ctx.request_repaint_after(d);
        }
    }
}

/// The window could not open (no Direct3D 12 at all, say): say so in a plain Windows message box, since there is no console.
#[cfg(windows)]
fn message_box(text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    unsafe {
        MessageBoxW(std::ptr::null_mut(), wide(text).as_ptr(), wide("Simple Screensharing Setup").as_ptr(), MB_OK | MB_ICONERROR);
    }
}
#[cfg(not(windows))]
fn message_box(_text: &str) {}
