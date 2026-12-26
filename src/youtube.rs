use anyhow::{Context, Result, anyhow};
use gpui::RenderImage;
use reqwest::Client;
use serde_json::{Value, json};
use smallvec::smallvec;
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedSender;

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36";
const DEFAULT_CLIENT_VERSION: &str = "2.20250301.00.00";
const MAX_SEEN_IDS: usize = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorRole {
    Normal,
    Member,
    Moderator,
    Owner,
}

#[derive(Debug, Clone)]
pub struct ChatMessage {
    pub id: String,
    pub author: String,
    pub role: AuthorRole,
    pub avatar_url: Option<String>,
    pub text: String,
    pub superchat_amount: Option<String>,
}

#[derive(Debug)]
pub enum ChatEvent {
    Status(String),
    Messages(Vec<ChatMessage>),
    Deleted(String),
    Error(String),
}

pub fn build_client() -> Result<Client> {
    Client::builder()
        .user_agent(USER_AGENT)
        .timeout(Duration::from_secs(15))
        .build()
        .context("failed to build HTTP client")
}

/// Extract an 11-character YouTube video ID from common URL formats or a bare ID.
pub fn extract_video_id(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }

    if is_valid_video_id(trimmed) {
        return Some(trimmed.to_string());
    }

    // Handle ?v=... or &v=...
    if let Some(id) = find_query_param(trimmed, "v")
        && is_valid_video_id(id)
    {
        return Some(id.to_string());
    }

    // Strip query string and fragment for path-based extraction
    let without_query = trimmed.split(['?', '#']).next().unwrap_or(trimmed);

    // Handle youtu.be/<id>
    for prefix in ["https://youtu.be/", "http://youtu.be/", "youtu.be/"] {
        if let Some(rest) = without_query.strip_prefix(prefix) {
            let id = rest.split('/').next().unwrap_or("");
            if is_valid_video_id(id) {
                return Some(id.to_string());
            }
        }
    }

    // Handle /live/<id>, /embed/<id>, /shorts/<id>
    for marker in ["/live/", "/embed/", "/shorts/"] {
        if let Some(idx) = without_query.find(marker) {
            let rest = &without_query[idx + marker.len()..];
            let id = rest.split('/').next().unwrap_or("");
            if is_valid_video_id(id) {
                return Some(id.to_string());
            }
        }
    }

    None
}

fn find_query_param<'a>(url: &'a str, name: &str) -> Option<&'a str> {
    let query = url.split_once('?')?.1;
    let query = query.split('#').next().unwrap_or(query);
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == name
        {
            return Some(v);
        }
    }
    None
}

fn is_valid_video_id(s: &str) -> bool {
    s.len() == 11
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

struct SessionInfo {
    api_key: String,
    client_version: String,
    continuation: String,
    initial_messages: Vec<ChatMessage>,
}

async fn init_session(client: &Client, video_id: &str) -> Result<SessionInfo> {
    // Prefer the lightweight popout live chat page; fall back to the watch page.
    let live_chat_url = format!("https://www.youtube.com/live_chat?is_popout=1&v={video_id}");
    if let Ok(resp) = client
        .get(&live_chat_url)
        .header("Accept-Language", "en-US,en;q=0.9")
        .send()
        .await
        && resp.status().is_success()
        && let Ok(html) = resp.text().await
        && let Some(session) = parse_live_chat_page(&html)
    {
        return Ok(session);
    }

    let watch_url = format!("https://www.youtube.com/watch?v={video_id}");
    let html = client
        .get(&watch_url)
        .header("Accept-Language", "en-US,en;q=0.9")
        .send()
        .await
        .context("failed to fetch YouTube watch page")?
        .text()
        .await
        .context("failed to read watch page body")?;

    parse_watch_page(&html)
        .ok_or_else(|| anyhow!("No active live chat found for this video. Is it live?"))
}

fn parse_live_chat_page(html: &str) -> Option<SessionInfo> {
    let api_key = extract_json_string_field(html, "INNERTUBE_API_KEY")?;
    let client_version = extract_json_string_field(html, "INNERTUBE_CLIENT_VERSION")
        .unwrap_or_else(|| DEFAULT_CLIENT_VERSION.to_string());
    let data = extract_yt_initial_data(html)?;

    let live_chat = data.pointer("/continuationContents/liveChatContinuation")?;
    let continuation = extract_preferred_continuation(live_chat)
        .or_else(|| extract_next_continuation(live_chat))?;

    let initial_messages = live_chat
        .get("actions")
        .and_then(|v| v.as_array())
        .map(|actions| {
            let mut msgs = Vec::new();
            for action in actions {
                if let Some(msg) = parse_chat_action_item(action) {
                    msgs.push(msg);
                }
            }
            msgs
        })
        .unwrap_or_default();

    Some(SessionInfo {
        api_key,
        client_version,
        continuation,
        initial_messages,
    })
}

fn parse_watch_page(html: &str) -> Option<SessionInfo> {
    let api_key = extract_json_string_field(html, "INNERTUBE_API_KEY")?;
    let client_version = extract_json_string_field(html, "INNERTUBE_CLIENT_VERSION")
        .unwrap_or_else(|| DEFAULT_CLIENT_VERSION.to_string());
    let data = extract_yt_initial_data(html)?;

    let continuations = data
        .pointer(
            "/contents/twoColumnWatchNextResults/conversationBar/liveChatRenderer/continuations",
        )?
        .as_array()?;

    let continuation = find_continuation_in_array(continuations)?;
    Some(SessionInfo {
        api_key,
        client_version,
        continuation,
        initial_messages: Vec::new(),
    })
}

fn extract_json_string_field(html: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":");
    let start = html.find(&needle)? + needle.len();
    let rest = html[start..].trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn extract_yt_initial_data(html: &str) -> Option<Value> {
    for marker in [
        "window[\"ytInitialData\"] = ",
        "var ytInitialData = ",
        "ytInitialData = ",
    ] {
        if let Some(pos) = html.find(marker) {
            let slice = html[pos + marker.len()..].trim_start();
            if slice.starts_with('{')
                && let Some(json_str) = extract_balanced_json_object(slice)
                && let Ok(val) = serde_json::from_str::<Value>(json_str)
            {
                return Some(val);
            }
        }
    }
    None
}

fn extract_balanced_json_object(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    for (i, &b) in bytes.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }

        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(&s[..=i]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Prefer "Live chat" (all messages) over "Top chat" when the header switcher is present.
fn extract_preferred_continuation(live_chat: &Value) -> Option<String> {
    let items = live_chat
        .pointer(
            "/header/liveChatHeaderRenderer/viewSelector/sortFilterSubMenuRenderer/subMenuItems",
        )?
        .as_array()?;

    for item in items {
        let title = item
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        if title.eq_ignore_ascii_case("Live chat")
            && let Some(token) = item
                .pointer("/continuation/reloadContinuationData/continuation")
                .and_then(|v| v.as_str())
        {
            return Some(token.to_string());
        }
    }
    None
}

fn extract_next_continuation(live_chat: &Value) -> Option<String> {
    let continuations = live_chat.get("continuations")?.as_array()?;
    find_continuation_in_array(continuations)
}

fn find_continuation_in_array(continuations: &[Value]) -> Option<String> {
    for cont in continuations {
        for key in [
            "invalidationContinuationData",
            "timedContinuationData",
            "liveChatReplayContinuationData",
            "reloadContinuationData",
        ] {
            if let Some(token) = cont
                .get(key)
                .and_then(|d| d.get("continuation"))
                .and_then(|v| v.as_str())
            {
                return Some(token.to_string());
            }
        }
    }
    None
}

fn extract_poll_delay(live_chat: &Value) -> Duration {
    let ms = live_chat
        .get("continuations")
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            arr.iter().find_map(|cont| {
                for key in ["invalidationContinuationData", "timedContinuationData"] {
                    if let Some(timeout) = cont
                        .get(key)
                        .and_then(|d| d.get("timeoutMs"))
                        .and_then(|v| v.as_u64())
                    {
                        return Some(timeout);
                    }
                }
                None
            })
        })
        .unwrap_or(2000);

    Duration::from_millis(ms.clamp(1000, 5000))
}

fn parse_chat_action_item(action: &Value) -> Option<ChatMessage> {
    let item = action.pointer("/addChatItemAction/item")?;

    if let Some(r) = item.get("liveChatTextMessageRenderer") {
        return parse_message_renderer(r, None);
    }

    if let Some(r) = item.get("liveChatPaidMessageRenderer") {
        let amount = r
            .pointer("/purchaseAmountText/simpleText")
            .and_then(|v| v.as_str())
            .map(ToString::to_string);
        return parse_message_renderer(r, amount);
    }

    None
}

fn parse_deleted_id(action: &Value) -> Option<String> {
    action
        .pointer("/markChatItemAsDeletedAction/targetItemId")
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
}

fn parse_message_renderer(r: &Value, superchat_amount: Option<String>) -> Option<ChatMessage> {
    let id = r.get("id")?.as_str()?.to_string();
    let author = r
        .pointer("/authorName/simpleText")
        .and_then(|v| v.as_str())
        .unwrap_or("Anonymous")
        .to_string();

    let avatar_url = r
        .pointer("/authorPhoto/thumbnails")
        .and_then(|v| v.as_array())
        .and_then(|thumbs| {
            // Prefer a compact thumbnail >= 32px for crisp rendering with low bandwidth.
            thumbs
                .iter()
                .find(|t| t.get("width").and_then(|w| w.as_u64()).unwrap_or(0) >= 32)
                .or_else(|| thumbs.last())
        })
        .and_then(|t| t.get("url"))
        .and_then(|v| v.as_str())
        .map(|u| {
            if u.starts_with("//") {
                format!("https:{u}")
            } else {
                u.to_string()
            }
        });

    let text = r
        .pointer("/message/runs")
        .and_then(|v| v.as_array())
        .map(|runs| {
            let mut out = String::new();
            for run in runs {
                if let Some(t) = run.get("text").and_then(|v| v.as_str()) {
                    out.push_str(t);
                } else if let Some(emoji) = run.get("emoji") {
                    if let Some(shortcut) = emoji.pointer("/shortcuts/0").and_then(|v| v.as_str()) {
                        out.push_str(shortcut);
                    } else if let Some(emoji_id) = emoji.get("emojiId").and_then(|v| v.as_str()) {
                        out.push_str(emoji_id);
                    }
                }
            }
            out
        })
        .unwrap_or_default();

    // Super chats sometimes have no text body (just an amount).
    if text.is_empty() && superchat_amount.is_none() {
        return None;
    }

    let role = parse_author_role(r);

    Some(ChatMessage {
        id,
        author,
        role,
        avatar_url,
        text,
        superchat_amount,
    })
}

fn parse_author_role(r: &Value) -> AuthorRole {
    let Some(badges) = r.get("authorBadges").and_then(|v| v.as_array()) else {
        return AuthorRole::Normal;
    };

    let mut role = AuthorRole::Normal;
    for badge in badges {
        let icon = badge
            .pointer("/liveChatAuthorBadgeRenderer/icon/iconType")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        match icon {
            "OWNER" => return AuthorRole::Owner,
            "MODERATOR" => role = AuthorRole::Moderator,
            _ => {
                if role == AuthorRole::Normal
                    && badge
                        .pointer("/liveChatAuthorBadgeRenderer/customThumbnail")
                        .is_some()
                {
                    role = AuthorRole::Member;
                }
            }
        }
    }
    role
}

fn record_seen(seen: &mut HashSet<String>, order: &mut VecDeque<String>, id: &str) -> bool {
    if !seen.insert(id.to_string()) {
        return false;
    }
    order.push_back(id.to_string());
    if order.len() > MAX_SEEN_IDS
        && let Some(old) = order.pop_front()
    {
        seen.remove(&old);
    }
    true
}

/// Continuously polls YouTube InnerTube live chat and pushes events to `tx`.
pub async fn run_chat_loop(client: Client, video_id: String, tx: UnboundedSender<ChatEvent>) {
    let _ = tx.send(ChatEvent::Status("Connecting...".into()));

    let session = match init_session(&client, &video_id).await {
        Ok(s) => s,
        Err(err) => {
            let _ = tx.send(ChatEvent::Error(err.to_string()));
            return;
        }
    };

    let _ = tx.send(ChatEvent::Status("Live".into()));

    let mut seen = HashSet::new();
    let mut order = VecDeque::new();

    if !session.initial_messages.is_empty() {
        let fresh: Vec<ChatMessage> = session
            .initial_messages
            .into_iter()
            .filter(|m| record_seen(&mut seen, &mut order, &m.id))
            .collect();
        if !fresh.is_empty() {
            let _ = tx.send(ChatEvent::Messages(fresh));
        }
    }

    let endpoint = format!(
        "https://www.youtube.com/youtubei/v1/live_chat/get_live_chat?key={}",
        session.api_key
    );
    let mut continuation = session.continuation;
    let mut consecutive_errors = 0u32;

    loop {
        if tx.is_closed() {
            break;
        }

        let body = json!({
            "context": {
                "client": {
                    "clientName": "WEB",
                    "clientVersion": session.client_version,
                }
            },
            "continuation": continuation,
        });

        let resp = match client.post(&endpoint).json(&body).send().await {
            Ok(r) => r,
            Err(err) => {
                consecutive_errors += 1;
                if consecutive_errors >= 5 {
                    let _ = tx.send(ChatEvent::Error(format!("Connection lost: {err}")));
                    break;
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };

        if !resp.status().is_success() {
            consecutive_errors += 1;
            if consecutive_errors >= 5 {
                let _ = tx.send(ChatEvent::Error(format!(
                    "YouTube returned HTTP {}",
                    resp.status()
                )));
                break;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        }

        let json_data: Value = match resp.json().await {
            Ok(v) => v,
            Err(_) => {
                consecutive_errors += 1;
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };

        consecutive_errors = 0;

        let Some(live_chat) = json_data.pointer("/continuationContents/liveChatContinuation")
        else {
            let _ = tx.send(ChatEvent::Status("Stream ended".into()));
            break;
        };

        if let Some(actions) = live_chat.get("actions").and_then(|v| v.as_array()) {
            let mut batch = Vec::new();
            for action in actions {
                if let Some(deleted_id) = parse_deleted_id(action) {
                    let _ = tx.send(ChatEvent::Deleted(deleted_id));
                } else if let Some(msg) = parse_chat_action_item(action)
                    && record_seen(&mut seen, &mut order, &msg.id)
                {
                    batch.push(msg);
                }
            }
            if !batch.is_empty() {
                let _ = tx.send(ChatEvent::Messages(batch));
            }
        }

        let delay = extract_poll_delay(live_chat);
        if let Some(next_token) = extract_next_continuation(live_chat) {
            continuation = next_token;
        } else {
            let _ = tx.send(ChatEvent::Status("Stream ended".into()));
            break;
        }

        tokio::time::sleep(delay).await;
    }
}

/// Download and decode a profile picture into a GPUI BGRA `RenderImage`.
pub async fn fetch_avatar(client: &Client, url: &str) -> Result<Arc<RenderImage>> {
    let bytes = client
        .get(url)
        .send()
        .await
        .context("avatar request failed")?
        .error_for_status()
        .context("avatar HTTP error")?
        .bytes()
        .await
        .context("avatar body read failed")?;

    let decoded = image::load_from_memory(&bytes).context("avatar decode failed")?;
    let mut rgba = decoded.into_rgba8();

    // GPUI expects BGRA pixel order inside RenderImage.
    for px in rgba.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }

    let frame = image::Frame::new(rgba);
    Ok(Arc::new(RenderImage::new(smallvec![frame])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_video_ids_from_all_common_formats() {
        assert_eq!(
            extract_video_id("https://www.youtube.com/watch?v=jfKfPfyJRdk").as_deref(),
            Some("jfKfPfyJRdk")
        );
        assert_eq!(
            extract_video_id("https://www.youtube.com/watch?feature=share&v=jfKfPfyJRdk&t=12")
                .as_deref(),
            Some("jfKfPfyJRdk")
        );
        assert_eq!(
            extract_video_id("https://youtu.be/jfKfPfyJRdk?si=abc").as_deref(),
            Some("jfKfPfyJRdk")
        );
        assert_eq!(
            extract_video_id("https://www.youtube.com/live/jfKfPfyJRdk?feature=share").as_deref(),
            Some("jfKfPfyJRdk")
        );
        assert_eq!(
            extract_video_id("https://www.youtube.com/live_chat?v=jfKfPfyJRdk").as_deref(),
            Some("jfKfPfyJRdk")
        );
        assert_eq!(
            extract_video_id("  jfKfPfyJRdk  ").as_deref(),
            Some("jfKfPfyJRdk")
        );
        assert_eq!(extract_video_id("https://example.com/nope"), None);
        assert_eq!(extract_video_id(""), None);
    }

    #[test]
    fn parses_text_and_superchat_messages() {
        let text_action = json!({
            "addChatItemAction": {
                "item": {
                    "liveChatTextMessageRenderer": {
                        "id": "msg-1",
                        "authorName": { "simpleText": "Alice" },
                        "authorPhoto": {
                            "thumbnails": [
                                { "url": "//yt3.ggpht.com/small.jpg", "width": 32 },
                                { "url": "//yt3.ggpht.com/large.jpg", "width": 64 }
                            ]
                        },
                        "authorBadges": [
                            { "liveChatAuthorBadgeRenderer": { "icon": { "iconType": "MODERATOR" } } }
                        ],
                        "message": {
                            "runs": [
                                { "text": "hello " },
                                { "emoji": { "shortcuts": [":wave:"] } }
                            ]
                        }
                    }
                }
            }
        });

        let msg = parse_chat_action_item(&text_action).expect("should parse text message");
        assert_eq!(msg.id, "msg-1");
        assert_eq!(msg.author, "Alice");
        assert_eq!(msg.role, AuthorRole::Moderator);
        assert_eq!(
            msg.avatar_url.as_deref(),
            Some("https://yt3.ggpht.com/small.jpg")
        );
        assert_eq!(msg.text, "hello :wave:");
        assert_eq!(msg.superchat_amount, None);

        let paid_action = json!({
            "addChatItemAction": {
                "item": {
                    "liveChatPaidMessageRenderer": {
                        "id": "sc-1",
                        "authorName": { "simpleText": "Bob" },
                        "purchaseAmountText": { "simpleText": "$5.00" },
                        "message": { "runs": [{ "text": "great stream!" }] }
                    }
                }
            }
        });

        let sc = parse_chat_action_item(&paid_action).expect("should parse super chat");
        assert_eq!(sc.superchat_amount.as_deref(), Some("$5.00"));
        assert_eq!(sc.text, "great stream!");
    }

    #[test]
    fn extracts_balanced_json_ignoring_braces_in_strings() {
        let input = r#"{"a": "hello } world", "b": {"c": 1}}; trailing()"#;
        assert_eq!(
            extract_balanced_json_object(input),
            Some(r#"{"a": "hello } world", "b": {"c": 1}}"#)
        );
    }
}
