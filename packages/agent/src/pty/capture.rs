//! Opt-in output capture for PTY agent sessions.
//!
//! [`SessionCapture`] maintains a circular byte buffer of PTY output chunks.
//! On session end, [`SessionCapture::transcript`] assembles the raw scrollback
//! for the ai-chat node, and [`SessionCapture::title`] is the title the
//! session's agent last gave the terminal.

use std::collections::VecDeque;

use crate::pty::session::OutputChunk;

/// Maximum total bytes kept in the ring buffer (1 MiB). Older chunks are
/// evicted when the buffer is full.
pub const MAX_BUFFER_BYTES: usize = 1024 * 1024;

/// Accumulates PTY output chunks in a bounded circular buffer.
///
/// The buffer evicts the *oldest* chunks when `max_bytes` is exceeded, so
/// the most recent output is always retained.
#[derive(Clone)]
pub struct SessionCapture {
    buffer: VecDeque<OutputChunk>,
    max_bytes: usize,
    current_bytes: usize,
    /// Reads the terminal title out of every chunk, including those the
    /// buffer has since dropped.
    title: TitleReader,
}

impl SessionCapture {
    pub fn new() -> Self {
        Self::with_max_bytes(MAX_BUFFER_BYTES)
    }

    pub fn with_max_bytes(max_bytes: usize) -> Self {
        Self {
            buffer: VecDeque::new(),
            max_bytes,
            current_bytes: 0,
            title: TitleReader::default(),
        }
    }

    /// Append a chunk, evicting the oldest chunks if the buffer would exceed
    /// `max_bytes`.
    pub fn push(&mut self, chunk: OutputChunk) {
        self.title.read(&chunk.data);
        let chunk_len = chunk.data.len();

        // If a single chunk is larger than the entire buffer, just store it
        // alone (truncated to max_bytes).
        if chunk_len >= self.max_bytes {
            self.buffer.clear();
            self.current_bytes = 0;
            let truncated = OutputChunk {
                data: chunk.data[..self.max_bytes].to_vec(),
                timestamp: chunk.timestamp,
            };
            self.current_bytes = truncated.data.len();
            self.buffer.push_back(truncated);
            return;
        }

        // Evict oldest chunks until there is room.
        while self.current_bytes + chunk_len > self.max_bytes {
            if let Some(oldest) = self.buffer.pop_front() {
                self.current_bytes -= oldest.data.len();
            } else {
                break;
            }
        }

        self.current_bytes += chunk_len;
        self.buffer.push_back(chunk);
    }

    /// Concatenate all buffered chunks into a single UTF-8 string.
    /// Non-UTF-8 bytes are replaced with the Unicode replacement character.
    pub fn transcript(&self) -> String {
        let mut bytes = Vec::with_capacity(self.current_bytes);
        for chunk in &self.buffer {
            bytes.extend_from_slice(&chunk.data);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// The title the session's agent last gave the terminal, with OSC 0 or
    /// OSC 2, as it sent it. `None` when it gave none.
    pub fn title(&self) -> Option<&str> {
        self.title.latest.as_deref()
    }

    /// Total bytes currently in the buffer.
    pub fn current_bytes(&self) -> usize {
        self.current_bytes
    }

    /// Number of chunks currently buffered.
    pub fn len(&self) -> usize {
        self.buffer.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }
}

impl Default for SessionCapture {
    fn default() -> Self {
        Self::new()
    }
}

/// The longest title kept. A longer one is a malformed sequence, not a name.
const MAX_TITLE_BYTES: usize = 1024;

/// Where the reader is in the output stream.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum TitleState {
    #[default]
    Ground,
    /// After `ESC`.
    Escape,
    /// After `ESC ]`, reading the sequence's number.
    OscNumber,
    /// Inside the text of OSC 0 or OSC 2, which runs to `BEL` or `ESC \`.
    Title,
    /// After `ESC` inside the text: `\` completes the terminator.
    TitleEscape,
    /// Inside any other string sequence, skipped to its end.
    Other,
    /// After `ESC` inside another string sequence.
    OtherEscape,
}

/// Reads the window title a program sets with OSC 0 or OSC 2
/// (`ESC ] 0 ; text BEL`, ended by `BEL` or `ESC \`). The state carries over
/// from one chunk to the next, so a sequence split across two reads of the PTY
/// is read whole.
#[derive(Clone, Default)]
struct TitleReader {
    state: TitleState,
    number: Vec<u8>,
    text: Vec<u8>,
    /// Whether the text outgrew [`MAX_TITLE_BYTES`] and is dropped.
    too_long: bool,
    latest: Option<String>,
}

impl TitleReader {
    fn read(&mut self, data: &[u8]) {
        for &byte in data {
            self.state = match self.state {
                TitleState::Ground => match byte {
                    0x1b => TitleState::Escape,
                    _ => TitleState::Ground,
                },
                TitleState::Escape => match byte {
                    b']' => {
                        self.number.clear();
                        TitleState::OscNumber
                    }
                    0x1b => TitleState::Escape,
                    _ => TitleState::Ground,
                },
                TitleState::OscNumber => match byte {
                    b'0'..=b'9' if self.number.len() < 4 => {
                        self.number.push(byte);
                        TitleState::OscNumber
                    }
                    b';' if self.number == b"0" || self.number == b"2" => {
                        self.text.clear();
                        self.too_long = false;
                        TitleState::Title
                    }
                    0x07 => TitleState::Ground,
                    0x1b => TitleState::OtherEscape,
                    // CAN and SUB abort a string sequence.
                    0x18 | 0x1a => TitleState::Ground,
                    _ => TitleState::Other,
                },
                TitleState::Title => match byte {
                    0x07 => self.finish(),
                    0x1b => TitleState::TitleEscape,
                    0x18 | 0x1a => TitleState::Ground,
                    _ => {
                        if self.text.len() < MAX_TITLE_BYTES {
                            self.text.push(byte);
                        } else {
                            self.too_long = true;
                        }
                        TitleState::Title
                    }
                },
                TitleState::TitleEscape => match byte {
                    b'\\' => self.finish(),
                    b']' => {
                        self.number.clear();
                        TitleState::OscNumber
                    }
                    0x1b => TitleState::Escape,
                    _ => TitleState::Ground,
                },
                TitleState::Other => match byte {
                    0x07 | 0x18 | 0x1a => TitleState::Ground,
                    0x1b => TitleState::OtherEscape,
                    _ => TitleState::Other,
                },
                TitleState::OtherEscape => match byte {
                    b'\\' => TitleState::Ground,
                    b']' => {
                        self.number.clear();
                        TitleState::OscNumber
                    }
                    0x1b => TitleState::Escape,
                    _ => TitleState::Ground,
                },
            };
        }
    }

    /// The sequence ended: its text is the latest title.
    fn finish(&mut self) -> TitleState {
        if !self.too_long {
            self.latest = Some(String::from_utf8_lossy(&self.text).into_owned());
        }
        self.text.clear();
        TitleState::Ground
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn chunk(data: &[u8]) -> OutputChunk {
        OutputChunk {
            data: data.to_vec(),
            timestamp: Utc::now(),
        }
    }

    #[test]
    fn push_and_transcript_basic() {
        let mut cap = SessionCapture::new();
        cap.push(chunk(b"hello "));
        cap.push(chunk(b"world"));
        assert_eq!(cap.transcript(), "hello world");
        assert_eq!(cap.current_bytes(), 11);
        assert_eq!(cap.len(), 2);
    }

    #[test]
    fn evicts_oldest_on_overflow() {
        let mut cap = SessionCapture::with_max_bytes(10);
        cap.push(chunk(b"aaaaa")); // 5 bytes
        cap.push(chunk(b"bbbbb")); // 5 bytes — total 10, exactly full
        assert_eq!(cap.current_bytes(), 10);

        cap.push(chunk(b"ccccc")); // 5 bytes — should evict "aaaaa"
        assert_eq!(cap.current_bytes(), 10);
        assert_eq!(cap.transcript(), "bbbbbccccc");
    }

    #[test]
    fn oversized_chunk_replaces_entire_buffer() {
        let mut cap = SessionCapture::with_max_bytes(5);
        cap.push(chunk(b"xx"));
        cap.push(chunk(b"yyyyyy")); // 6 bytes > max_bytes=5, truncated to 5
        assert_eq!(cap.current_bytes(), 5);
        assert_eq!(cap.transcript(), "yyyyy");
    }

    #[test]
    fn empty_capture_returns_empty_strings() {
        let cap = SessionCapture::new();
        assert_eq!(cap.transcript(), "");
        assert_eq!(cap.title(), None);
        assert!(cap.is_empty());
    }

    #[test]
    fn the_latest_osc_0_or_osc_2_title_is_kept_as_sent() {
        let mut cap = SessionCapture::new();
        cap.push(chunk(b"\x1b]0;Claude Code\x07text"));
        assert_eq!(cap.title(), Some("Claude Code"));

        cap.push(chunk("\x1b]2;\u{2733} Fix the parser\x1b\\".as_bytes()));
        assert_eq!(cap.title(), Some("\u{2733} Fix the parser"));

        cap.push(chunk(b"\x1b]0;\x07"));
        assert_eq!(cap.title(), Some(""), "an empty title is the latest too");
    }

    #[test]
    fn a_title_split_across_reads_is_read_whole() {
        for split in 1.."\x1b]0;Fix the parser\x07".len() {
            let sequence = b"\x1b]0;Fix the parser\x07";
            let mut cap = SessionCapture::new();
            cap.push(chunk(&sequence[..split]));
            cap.push(chunk(&sequence[split..]));
            assert_eq!(cap.title(), Some("Fix the parser"), "split at {split}");
        }

        // The terminator `ESC \\` split between its two bytes.
        let mut cap = SessionCapture::new();
        cap.push(chunk(b"\x1b]2;Tests\x1b"));
        assert_eq!(cap.title(), None, "not ended yet");
        cap.push(chunk(b"\\"));
        assert_eq!(cap.title(), Some("Tests"));
    }

    #[test]
    fn other_sequences_and_unfinished_titles_set_no_title() {
        let mut cap = SessionCapture::new();
        // A hyperlink (OSC 8), a colour query (OSC 4), plain colour codes.
        cap.push(chunk(
            b"\x1b]8;;http://x\x07link\x1b]8;;\x07\x1b[1;32mgreen\x1b[0m",
        ));
        cap.push(chunk(b"\x1b]4;1;?\x1b\\"));
        assert_eq!(cap.title(), None);

        // A title never ended is not one.
        cap.push(chunk(b"\x1b]0;half a ti"));
        assert_eq!(cap.title(), None);

        // An earlier title stands when a later sequence is not a title.
        cap.push(chunk(b"\x07\x1b]0;First\x07\x1b]8;;\x07"));
        assert_eq!(cap.title(), Some("First"));
    }

    #[test]
    fn a_title_sent_before_the_buffer_overflowed_is_still_the_latest() {
        let mut cap = SessionCapture::with_max_bytes(10);
        cap.push(chunk(b"\x1b]0;Named\x07"));
        cap.push(chunk(&[b'x'; 64]));
        assert!(!cap.transcript().contains("Named"));
        assert_eq!(cap.title(), Some("Named"));
    }

    #[test]
    fn a_title_longer_than_any_name_is_ignored() {
        let mut cap = SessionCapture::new();
        cap.push(chunk(b"\x1b]0;Short\x07"));
        let mut long = b"\x1b]0;".to_vec();
        long.extend(std::iter::repeat_n(b'a', MAX_TITLE_BYTES + 1));
        long.push(0x07);
        cap.push(chunk(&long));
        assert_eq!(cap.title(), Some("Short"));
    }

    #[test]
    fn multiple_evictions_maintain_correct_byte_count() {
        let mut cap = SessionCapture::with_max_bytes(15);
        for i in 0..10 {
            cap.push(chunk(format!("{:05}", i).as_bytes())); // 5 bytes each
        }
        // Buffer should hold exactly the last 3 chunks (15 bytes).
        assert_eq!(cap.current_bytes(), 15);
        assert_eq!(cap.len(), 3);
    }
}
