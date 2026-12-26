#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod config;
mod win_menu;
mod youtube;

use app::ChatApp;
use gpui::{App, Bounds, TitlebarOptions, WindowBounds, WindowOptions, prelude::*, px, size};
use gpui_platform::application;

fn main() {
    let initial_url = std::env::args().nth(1);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("failed to start async runtime");
    let tokio_handle = rt.handle().clone();

    let http = youtube::build_client().expect("failed to initialize HTTP client");

    application().run(move |cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(380.0), px(580.0)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some("YouTube Live Chat".into()),
                appears_transparent: false,
                ..Default::default()
            }),
            ..Default::default()
        };

        let tokio_handle = tokio_handle.clone();
        let http = http.clone();
        let initial_url = initial_url.clone();

        cx.open_window(options, move |window, cx| {
            cx.new(|cx| ChatApp::new(window, cx, tokio_handle, http, initial_url))
        })
        .detach_and_log_err(cx);

        cx.activate(true);
    });
}
