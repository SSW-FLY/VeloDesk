/// Maximum UTF-8 text length synced automatically across peers (1 MiB).
pub const MAX_SYNC_TEXT_BYTES: usize = 1024 * 1024;

/// Normalizes CRLF (`\r\n`) and lone CR (`\r`) to LF (`\n`) for cross-OS consistency & hashing.
pub fn normalize_line_endings(text: &str) -> String {
    if !text.contains('\r') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    out
}

/// Converts LF line endings to Windows CRLF (`\r\n`) for Win32 `CF_UNICODETEXT` compatibility.
pub fn to_windows_crlf(text: &str) -> String {
    let normalized = normalize_line_endings(text);
    let mut out = String::with_capacity(normalized.len() + 32);
    for ch in normalized.chars() {
        if ch == '\n' {
            out.push_str("\r\n");
        } else {
            out.push(ch);
        }
    }
    out
}

pub fn hash_clipboard_text(normalized: &str) -> [u8; 32] {
    *blake3::hash(normalized.as_bytes()).as_bytes()
}

pub trait ClipboardBackend: Send {
    /// Fast, lock-free change counter (macOS `changeCount`, Windows `GetClipboardSequenceNumber`).
    fn sequence_number(&self) -> u64;
    fn get_text(&self) -> Option<String>;
    fn set_text(&self, text: &str) -> bool;
}

/// Native OS clipboard backend (AppKit `NSPasteboard` on macOS, Win32 `CF_UNICODETEXT` on Windows).
pub struct NativeClipboard;

impl ClipboardBackend for NativeClipboard {
    fn sequence_number(&self) -> u64 {
        #[cfg(target_os = "macos")]
        {
            crate::macos::clipboard_sequence_number()
        }
        #[cfg(target_os = "windows")]
        {
            crate::windows::clipboard_sequence_number()
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            0
        }
    }

    fn get_text(&self) -> Option<String> {
        #[cfg(target_os = "macos")]
        {
            crate::macos::clipboard_get_text()
        }
        #[cfg(target_os = "windows")]
        {
            crate::windows::clipboard_get_text()
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            None
        }
    }

    fn set_text(&self, text: &str) -> bool {
        #[cfg(target_os = "macos")]
        {
            crate::macos::clipboard_set_text(text)
        }
        #[cfg(target_os = "windows")]
        {
            crate::windows::clipboard_set_text(text)
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = text;
            false
        }
    }
}

/// Bidirectional, loop-free clipboard synchronizer gated by OS sequence counters + BLAKE3 hashes.
pub struct ClipboardSync<B: ClipboardBackend = NativeClipboard> {
    backend: B,
    last_seq: Option<u64>,
    last_hash: Option<[u8; 32]>,
}

impl ClipboardSync<NativeClipboard> {
    pub fn native() -> Self {
        Self::new(NativeClipboard)
    }
}

impl<B: ClipboardBackend> ClipboardSync<B> {
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            last_seq: None,
            last_hash: None,
        }
    }

    /// Captures the current OS clipboard baseline without sending it (used by Host on connect).
    pub fn snapshot_current(&mut self) {
        self.last_seq = Some(self.backend.sequence_number());
        if let Some(raw) = self.backend.get_text() {
            if !raw.is_empty() && raw.len() <= MAX_SYNC_TEXT_BYTES {
                let normalized = normalize_line_endings(&raw);
                self.last_hash = Some(hash_clipboard_text(&normalized));
            }
        }
    }

    /// Reads the current local clipboard once at session start and returns it if syncable
    /// (used by Viewer on connect so text already copied locally can be pasted remotely right away).
    pub fn read_initial_for_sync(&mut self) -> Option<String> {
        self.last_seq = Some(self.backend.sequence_number());
        let raw = self.backend.get_text()?;
        if raw.is_empty() || raw.len() > MAX_SYNC_TEXT_BYTES {
            return None;
        }
        let normalized = normalize_line_endings(&raw);
        self.last_hash = Some(hash_clipboard_text(&normalized));
        Some(normalized)
    }

    /// Polls for local OS clipboard changes without locking the clipboard when nothing changed.
    /// Returns `Some(normalized_utf8)` only when a genuinely new local text copy occurred.
    pub fn poll_local_change(&mut self) -> Option<String> {
        let seq = self.backend.sequence_number();
        if self.last_seq == Some(seq) {
            return None;
        }
        self.last_seq = Some(seq);
        let raw = self.backend.get_text()?;
        if raw.is_empty() || raw.len() > MAX_SYNC_TEXT_BYTES {
            return None;
        }
        let normalized = normalize_line_endings(&raw);
        let h = hash_clipboard_text(&normalized);
        if self.last_hash == Some(h) {
            return None;
        }
        self.last_hash = Some(h);
        Some(normalized)
    }

    /// Applies remote UTF-8 text into the local OS clipboard while suppressing echo loops.
    pub fn apply_remote_text(&mut self, text: &str) -> bool {
        if text.is_empty() || text.len() > MAX_SYNC_TEXT_BYTES {
            return false;
        }
        let normalized = normalize_line_endings(text);
        let h = hash_clipboard_text(&normalized);
        let cur_seq = self.backend.sequence_number();
        if self.last_hash == Some(h) && self.last_seq == Some(cur_seq) {
            return false;
        }
        let ok = self.backend.set_text(&normalized);
        if ok {
            self.last_hash = Some(h);
            self.last_seq = Some(self.backend.sequence_number());
        }
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct MockClipboard {
        seq: Mutex<u64>,
        text: Mutex<Option<String>>,
        windows_crlf: bool,
    }

    impl MockClipboard {
        fn new(windows_crlf: bool) -> Arc<Self> {
            Arc::new(Self {
                seq: Mutex::new(1),
                text: Mutex::new(None),
                windows_crlf,
            })
        }

        fn user_copy(&self, s: &str) {
            *self.seq.lock().unwrap() += 1;
            *self.text.lock().unwrap() = Some(s.to_string());
        }

        fn current_text(&self) -> Option<String> {
            self.text.lock().unwrap().clone()
        }
    }

    impl ClipboardBackend for Arc<MockClipboard> {
        fn sequence_number(&self) -> u64 {
            *self.seq.lock().unwrap()
        }

        fn get_text(&self) -> Option<String> {
            self.text.lock().unwrap().clone()
        }

        fn set_text(&self, text: &str) -> bool {
            *self.seq.lock().unwrap() += 1;
            let stored = if self.windows_crlf {
                to_windows_crlf(text)
            } else {
                normalize_line_endings(text)
            };
            *self.text.lock().unwrap() = Some(stored);
            true
        }
    }

    #[test]
    fn mac_windows_bidirectional_sync_has_zero_echo_loop() {
        let mac_os = MockClipboard::new(false);
        let win_os = MockClipboard::new(true);

        let mut mac_sync = ClipboardSync::new(mac_os.clone());
        let mut win_sync = ClipboardSync::new(win_os.clone());
        mac_sync.snapshot_current();
        win_sync.snapshot_current();

        // 1. User copies multiline text on Mac -> arrives on Windows as CRLF -> NO echo back!
        mac_os.user_copy("第一行\n第二行");
        let sent_to_win = mac_sync.poll_local_change().expect("mac should emit");
        assert_eq!(sent_to_win, "第一行\n第二行");
        assert!(win_sync.apply_remote_text(&sent_to_win));
        assert_eq!(win_os.current_text().as_deref(), Some("第一行\r\n第二行"));
        assert_eq!(win_sync.poll_local_change(), None, "windows must not echo back");

        // 2. User copies CRLF text on Windows -> arrives on Mac as LF -> NO echo back!
        win_os.user_copy("hello\r\nworld");
        let sent_to_mac = win_sync.poll_local_change().expect("win should emit");
        assert_eq!(sent_to_mac, "hello\nworld");
        assert!(mac_sync.apply_remote_text(&sent_to_mac));
        assert_eq!(mac_os.current_text().as_deref(), Some("hello\nworld"));
        assert_eq!(mac_sync.poll_local_change(), None, "mac must not echo back");
    }
}
