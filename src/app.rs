use crate::config::Settings;
use crate::win_menu::{self, MenuAction};
use crate::youtube::{self, AuthorRole, ChatEvent, ChatMessage};
use gpui::{
    App, Context, FocusHandle, Focusable, Hsla, KeyDownEvent, Render, RenderImage, ScrollHandle,
    Window, div, img, prelude::*, px, rgb, rgba,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use reqwest::Client;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

const MAX_MESSAGES: usize = 250;
const MAX_CACHED_AVATARS: usize = 250;
const SCROLL_BOTTOM_THRESHOLD: f32 = 24.0;

const AUTHOR_PALETTE: &[u32] = &[
    0x7aa2f7, // soft blue
    0x9ece6a, // soft green
    0xbb9af7, // soft lavender
    0x7dcfff, // cyan
    0xf7768e, // coral
    0xff9e64, // peach
    0x73daca, // teal
    0xe0af68, // gold
];

enum AvatarState {
    Loading,
    Ready(Arc<RenderImage>),
    Failed,
}

pub struct ChatApp {
    settings: Settings,
    hwnd: Option<isize>,
    tokio: TokioHandle,
    http: Client,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    follow_bottom: bool,

    // URL input state
    show_url_input: bool,
    url_input: String,
    active_video_id: Option<String>,
    status: String,
    error: Option<String>,

    // Chat data
    messages: VecDeque<ChatMessage>,
    avatars: HashMap<String, AvatarState>,
    avatar_order: VecDeque<String>,
    in_flight_avatars: HashSet<String>,

    // Background worker handles
    chat_task: Option<JoinHandle<()>>,
}

impl Focusable for ChatApp {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ChatApp {
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        tokio: TokioHandle,
        http: Client,
        initial_url: Option<String>,
    ) -> Self {
        let settings = Settings::load();
        let focus_handle = cx.focus_handle();
        let scroll_handle = ScrollHandle::new();

        let hwnd = extract_hwnd(window);
        let (menu_tx, mut menu_rx) = mpsc::unbounded_channel::<MenuAction>();

        if let Some(raw_hwnd) = hwnd {
            win_menu::install(
                raw_hwnd,
                settings.always_on_top,
                settings.show_avatars,
                menu_tx,
            );
        }

        // Listen for native window-frame menu actions without polling.
        cx.spawn_in(window, async move |this, cx| {
            while let Some(action) = menu_rx.recv().await {
                let alive = this.update_in(cx, |app, window, cx| {
                    app.handle_menu_action(action, window, cx);
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();

        let mut app = Self {
            settings,
            hwnd,
            tokio,
            http,
            focus_handle: focus_handle.clone(),
            scroll_handle,
            follow_bottom: true,
            show_url_input: true,
            url_input: String::new(),
            active_video_id: None,
            status: "Idle".into(),
            error: None,
            messages: VecDeque::new(),
            avatars: HashMap::new(),
            avatar_order: VecDeque::new(),
            in_flight_avatars: HashSet::new(),
            chat_task: None,
        };

        if let Some(url) = initial_url {
            app.url_input = url.clone();
            app.connect_url(&url, window, cx);
        } else {
            focus_handle.focus(window, cx);
            update_window_title(window, "Idle");
        }

        app
    }

    fn handle_menu_action(
        &mut self,
        action: MenuAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            MenuAction::ToggleAlwaysOnTop => {
                self.settings.always_on_top = !self.settings.always_on_top;
                if let Some(hwnd) = self.hwnd {
                    win_menu::set_always_on_top(hwnd, self.settings.always_on_top);
                }
                self.settings.save();
                cx.notify();
            }
            MenuAction::ToggleShowAvatars => {
                self.settings.show_avatars = !self.settings.show_avatars;
                win_menu::set_show_avatars(self.settings.show_avatars);
                self.settings.save();
                if self.settings.show_avatars {
                    self.fetch_missing_avatars(window, cx);
                }
                cx.notify();
            }
            MenuAction::PasteUrl => {
                if let Some(item) = cx.read_from_clipboard()
                    && let Some(text) = item.text()
                {
                    let trimmed = text.trim().to_string();
                    self.url_input = trimmed.clone();
                    self.connect_url(&trimmed, window, cx);
                }
            }
            MenuAction::ChangeUrl => {
                self.show_url_input = true;
                self.error = None;
                self.focus_handle.focus(window, cx);
                cx.notify();
            }
            MenuAction::ClearChat => {
                self.messages.clear();
                self.follow_bottom = true;
                cx.notify();
            }
        }
    }

    fn connect_url(&mut self, input: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(video_id) = youtube::extract_video_id(input) else {
            self.error = Some("Invalid YouTube URL or video ID".into());
            self.show_url_input = true;
            update_window_title(window, "Invalid URL");
            cx.notify();
            return;
        };

        // Cancel any previous polling loop.
        if let Some(task) = self.chat_task.take() {
            task.abort();
        }

        self.active_video_id = Some(video_id.clone());
        self.show_url_input = false;
        self.error = None;
        self.status = "Connecting...".into();
        self.messages.clear();
        self.follow_bottom = true;
        update_window_title(window, "Connecting...");

        let (tx, mut rx) = mpsc::unbounded_channel::<ChatEvent>();
        let client = self.http.clone();
        self.chat_task = Some(
            self.tokio
                .spawn(youtube::run_chat_loop(client, video_id, tx)),
        );

        cx.spawn_in(window, async move |this, cx| {
            while let Some(event) = rx.recv().await {
                let alive = this.update_in(cx, |app, window, cx| {
                    app.handle_chat_event(event, window, cx);
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();

        cx.notify();
    }

    fn handle_chat_event(&mut self, event: ChatEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            ChatEvent::Status(s) => {
                update_window_title(window, &s);
                self.status = s;
                self.error = None;
            }
            ChatEvent::Messages(batch) => {
                for msg in batch {
                    if self.settings.show_avatars
                        && let Some(url) = msg.avatar_url.clone()
                    {
                        self.ensure_avatar(url, window, cx);
                    }
                    self.messages.push_back(msg);
                    if self.messages.len() > MAX_MESSAGES {
                        self.messages.pop_front();
                    }
                }
                if self.follow_bottom {
                    self.scroll_handle.scroll_to_bottom();
                }
            }
            ChatEvent::Deleted(id) => {
                self.messages.retain(|m| m.id != id);
            }
            ChatEvent::Error(err) => {
                self.status = "Error".into();
                self.error = Some(err);
                self.show_url_input = true;
                update_window_title(window, "Error");
                self.focus_handle.focus(window, cx);
            }
        }
        cx.notify();
    }

    fn fetch_missing_avatars(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let urls: Vec<String> = self
            .messages
            .iter()
            .filter_map(|m| m.avatar_url.clone())
            .collect();
        for url in urls {
            self.ensure_avatar(url, window, cx);
        }
    }

    fn ensure_avatar(&mut self, url: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.avatars.contains_key(&url) || self.in_flight_avatars.contains(&url) {
            return;
        }

        // Bound cache memory for long-running streams.
        if self.avatar_order.len() >= MAX_CACHED_AVATARS
            && let Some(oldest) = self.avatar_order.pop_front()
        {
            self.avatars.remove(&oldest);
        }

        self.in_flight_avatars.insert(url.clone());
        self.avatars.insert(url.clone(), AvatarState::Loading);
        self.avatar_order.push_back(url.clone());

        let client = self.http.clone();
        let url_for_task = url.clone();
        let join = self
            .tokio
            .spawn(async move { youtube::fetch_avatar(&client, &url_for_task).await });

        cx.spawn_in(window, async move |this, cx| {
            let result = join.await.ok().and_then(|r| r.ok());
            let _ = this.update_in(cx, |app, _window, cx| {
                app.in_flight_avatars.remove(&url);
                match result {
                    Some(image) => {
                        app.avatars.insert(url, AvatarState::Ready(image));
                    }
                    None => {
                        app.avatars.insert(url, AvatarState::Failed);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &event.keystroke;
        let ctrl = ks.modifiers.control;
        let key = ks.key.as_str();

        // Ctrl+L: switch stream URL from anywhere.
        if ctrl && key.eq_ignore_ascii_case("l") {
            self.show_url_input = true;
            self.error = None;
            cx.notify();
            return;
        }

        // Ctrl+V: paste URL into input bar.
        if ctrl && key.eq_ignore_ascii_case("v") {
            if let Some(item) = cx.read_from_clipboard()
                && let Some(text) = item.text()
            {
                let cleaned = text.replace(['\r', '\n'], "");
                if self.show_url_input {
                    self.url_input.push_str(&cleaned);
                    self.error = None;
                    cx.notify();
                } else if youtube::extract_video_id(&cleaned).is_some() {
                    self.url_input = cleaned.clone();
                    self.connect_url(&cleaned, window, cx);
                }
            }
            return;
        }

        if !self.show_url_input {
            return;
        }

        match key {
            "enter" => {
                let url = self.url_input.trim().to_string();
                if !url.is_empty() {
                    self.connect_url(&url, window, cx);
                }
            }
            "escape" => {
                if self.active_video_id.is_some() {
                    self.show_url_input = false;
                    self.error = None;
                    cx.notify();
                }
            }
            "backspace" => {
                if ctrl {
                    self.url_input.clear();
                } else {
                    self.url_input.pop();
                }
                self.error = None;
                cx.notify();
            }
            _ => {
                if !ctrl && !ks.modifiers.alt {
                    if let Some(ch) = &ks.key_char {
                        if !ch.chars().any(char::is_control) {
                            self.url_input.push_str(ch);
                            self.error = None;
                            cx.notify();
                        }
                    } else if key.len() == 1 {
                        self.url_input.push_str(key);
                        self.error = None;
                        cx.notify();
                    }
                }
            }
        }
    }

    fn render_url_prompt(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_empty = self.url_input.is_empty();
        let display_text = if is_empty {
            "Paste YouTube live URL and press Enter".to_string()
        } else {
            format!("{}|", self.url_input)
        };

        let border_color = if self.error.is_some() {
            rgb(0xe06c75)
        } else {
            rgb(0x2c2c36)
        };

        let mut input_row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .w_full()
            .max_w(px(460.0))
            .px_3()
            .py_2()
            .rounded_md()
            .bg(rgb(0x18181e))
            .border_1()
            .border_color(border_color)
            .text_sm()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_color(if is_empty {
                        rgb(0x6c6c7a)
                    } else {
                        rgb(0xededf2)
                    })
                    .child(display_text),
            );

        if !is_empty {
            input_row = input_row.child(
                div()
                    .id("clear-url")
                    .flex_none()
                    .px(px(4.0))
                    .rounded_sm()
                    .cursor_pointer()
                    .text_xs()
                    .text_color(rgb(0x7c7c8a))
                    .hover(|s| s.text_color(rgb(0xededf2)).bg(rgb(0x2a2a36)))
                    .on_click(cx.listener(|this, _event, window, cx| {
                        this.url_input.clear();
                        this.error = None;
                        this.focus_handle.focus(window, cx);
                        cx.notify();
                    }))
                    .child("×"),
            );
        }

        div()
            .flex()
            .flex_col()
            .size_full()
            .items_center()
            .justify_center()
            .px_5()
            .gap_3()
            .child(input_row)
            .when_some(self.error.clone(), |this, err| {
                this.child(div().text_xs().text_color(rgb(0xe06c75)).child(err))
            })
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(0x52525e))
                    .child("Right-click the window title bar for settings"),
            )
    }

    fn render_avatar(&self, msg: &ChatMessage) -> impl IntoElement {
        let size = px(24.0);
        let ready = msg.avatar_url.as_ref().and_then(|url| {
            if let Some(AvatarState::Ready(image)) = self.avatars.get(url) {
                Some(image.clone())
            } else {
                None
            }
        });

        if let Some(image) = ready {
            div()
                .flex_none()
                .size(size)
                .mt(px(1.0))
                .rounded_full()
                .overflow_hidden()
                .child(img(image).size(size).rounded_full())
        } else {
            let initial = msg
                .author
                .chars()
                .next()
                .map(|c| c.to_uppercase().to_string())
                .unwrap_or_else(|| "?".into());
            let tint = author_color(&msg.author, msg.role);

            div()
                .flex_none()
                .size(size)
                .mt(px(1.0))
                .rounded_full()
                .bg(tint.opacity(0.22))
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(tint)
                .child(initial)
        }
    }

    fn render_message(&self, msg: &ChatMessage) -> impl IntoElement {
        let name_color = author_color(&msg.author, msg.role);
        let is_superchat = msg.superchat_amount.is_some();

        let mut row = div()
            .flex()
            .flex_row()
            .items_start()
            .w_full()
            .px_3()
            .py(px(5.0))
            .gap_2p5();

        if is_superchat {
            row = row
                .bg(rgba(0xf5b0411a))
                .border_l_2()
                .border_color(rgb(0xf5b041));
        }

        if self.settings.show_avatars {
            row = row.child(self.render_avatar(msg));
        }

        let mut header = div().flex().flex_row().items_center().gap_1p5().child(
            div()
                .text_xs()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(name_color)
                .child(msg.author.clone()),
        );

        if let Some(tag) = role_tag(msg.role) {
            header = header.child(
                div()
                    .text_xs()
                    .text_color(name_color.opacity(0.75))
                    .child(tag),
            );
        }

        if let Some(amount) = &msg.superchat_amount {
            header = header.child(
                div()
                    .text_xs()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(rgb(0xf5b041))
                    .child(amount.clone()),
            );
        }

        let mut body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .gap(px(1.0))
            .child(header);

        if !msg.text.is_empty() {
            body = body.child(
                div()
                    .text_sm()
                    .text_color(rgb(0xe8e8ee))
                    .line_height(px(19.0))
                    .child(msg.text.clone()),
            );
        }

        row.child(body)
    }

    fn is_scrolled_up(&self) -> bool {
        let max_y = f32::from(self.scroll_handle.max_offset().y);
        let off_y = f32::from(self.scroll_handle.offset().y);
        max_y > 0.0 && (max_y + off_y) > SCROLL_BOTTOM_THRESHOLD
    }

    fn sync_scroll_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        window.on_next_frame(move |_window, cx| {
            let _ = weak.update(cx, |this, cx| {
                let now_following = !this.is_scrolled_up();
                if this.follow_bottom != now_following {
                    this.follow_bottom = now_following;
                    cx.notify();
                }
            });
        });
    }

    fn render_chat(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        if self.messages.is_empty() {
            return div()
                .flex()
                .flex_col()
                .size_full()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(rgb(0x6c6c7a))
                .child(if self.status == "Live" {
                    "Waiting for messages...".to_string()
                } else {
                    self.status.clone()
                })
                .into_any_element();
        }

        let scroll_view = div()
            .id("chat-scroll")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll_handle)
            .py_2()
            .flex()
            .flex_col()
            .children(self.messages.iter().map(|m| self.render_message(m)));

        div()
            .relative()
            .size_full()
            .on_scroll(cx.listener(|this, _event, window, cx| {
                this.sync_scroll_state(window, cx);
            }))
            .child(scroll_view)
            .when(!self.follow_bottom, |this| {
                this.child(
                    div()
                        .id("scroll-bottom")
                        .absolute()
                        .bottom_3()
                        .right_3()
                        .px_3()
                        .py(px(5.0))
                        .rounded_full()
                        .bg(rgba(0x1e1e28eb))
                        .border_1()
                        .border_color(rgb(0x343444))
                        .shadow_md()
                        .cursor_pointer()
                        .text_xs()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(rgb(0xe8e8ee))
                        .hover(|s| {
                            s.bg(rgb(0x2a2a38))
                                .border_color(rgb(0x4a4a60))
                                .text_color(rgb(0xffffff))
                        })
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.follow_bottom = true;
                            this.scroll_handle.scroll_to_bottom();
                            cx.notify();
                        }))
                        .child("↓ Bottom"),
                )
            })
            .into_any_element()
    }
}

impl Render for ChatApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(0x0f0f13))
            .text_color(rgb(0xe8e8ee))
            .child(if self.show_url_input {
                self.render_url_prompt(cx).into_any_element()
            } else {
                self.render_chat(cx)
            })
    }
}

fn author_color(name: &str, role: AuthorRole) -> Hsla {
    match role {
        AuthorRole::Owner => rgb(0xf5b041).into(),
        AuthorRole::Moderator => rgb(0x5e9bff).into(),
        AuthorRole::Member => rgb(0x4cc38a).into(),
        AuthorRole::Normal => {
            let hash = name
                .bytes()
                .fold(0u32, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u32));
            rgb(AUTHOR_PALETTE[(hash as usize) % AUTHOR_PALETTE.len()]).into()
        }
    }
}

fn role_tag(role: AuthorRole) -> Option<&'static str> {
    match role {
        AuthorRole::Owner => Some("OWNER"),
        AuthorRole::Moderator => Some("MOD"),
        AuthorRole::Member => Some("MEMBER"),
        AuthorRole::Normal => None,
    }
}

fn update_window_title(window: &mut Window, status: &str) {
    window.set_window_title(&format!("YouTube Live Chat - {status}"));
}

fn extract_hwnd(window: &Window) -> Option<isize> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
        _ => None,
    }
}
