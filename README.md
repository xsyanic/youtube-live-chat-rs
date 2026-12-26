# youtube-live-chat-rs

A minimal, lightweight YouTube Live Chat preview built in Rust with **GPUI** I built for myself using [lumi](https://github.com/lumi-harness).

![Preview](assets/preview-chat.png)

No buttons or clutter, right-click the Windows window title bar (or press `Alt+Space`) to change settings.

## Features

- Paste any YouTube live URL (`watch?v=`, `youtu.be/`, `/live/`, `/live_chat?v=`, or bare 11-char video ID) and press `Enter`
- Displays author name (color-coded for Owner / Moderator / Member), profile picture, message text, and Super Chats
- Automatically removes deleted messages
- Right-click the Windows window frame (system menu) to toggle:
  - **Always on Top**
  - **Show Profile Pictures**
  - **Paste Stream URL** (connect directly from clipboard)
  - **Change Stream URL**
  - **Clear Chat**
- Settings persist in `%APPDATA%\youtube-live-chat-rs\config.json`

## Keyboard Shortcuts

- `Enter` - connect to the entered URL
- `Ctrl+V` - paste URL into the input (or connect immediately when viewing chat)
- `Ctrl+L` - open the URL input bar to switch streams
- `Esc` - close the URL input bar when a stream is already loaded

## Run

Run the executable or pass a live URL directly:

```cmd
./youtube-live-chat-rs "https://www.youtube.com/watch?v=VIDEO_ID"
```
