//! Streaming-safe splitter for inline `<think>...</think>` blocks.
//!
//! Some OpenAI-compatible providers (MiniMax, certain Ollama models, etc.)
//! emit chain-of-thought inside the regular `content` stream wrapped in
//! `<think>` tags rather than in a dedicated `reasoning_content` field.
//! This splitter consumes streamed text chunks and yields the portions
//! that belong on the text channel vs. the reasoning channel, correctly
//! handling tags that straddle chunk boundaries.

const OPEN_TAG: &str = "<think>";
const CLOSE_TAG: &str = "</think>";

/// Length of the longest trailing suffix of `buf` that is a prefix of any
/// candidate tag. That suffix must be held back in case the rest of the tag
/// arrives in the next chunk.
fn partial_tag_suffix_len(buf: &str, candidates: &[&str]) -> usize {
    let max_tag_len = candidates.iter().map(|t| t.len()).max().unwrap_or(0);
    let max_keep = max_tag_len.saturating_sub(1).min(buf.len());
    for k in (1..=max_keep).rev() {
        let start = buf.len() - k;
        if !buf.is_char_boundary(start) {
            continue;
        }
        if candidates.iter().any(|tag| tag.starts_with(&buf[start..])) {
            return k;
        }
    }
    0
}

/// Strips `<think>` / `</think>` tags out of a text stream, emitting everything
/// else unchanged.
///
/// Used once a provider has proven it separates reasoning into a dedicated
/// field: any think tag still appearing in the content channel is a server-side
/// artifact (a reasoning parser that consumed the closing tag but leaked the
/// opening one), so it should be dropped rather than rendered into the message
/// body — and must not be treated as a mode switch.
pub struct TagScrubber {
    buf: String,
}

impl TagScrubber {
    pub fn new() -> Self {
        Self { buf: String::new() }
    }

    /// Feed a chunk; returns the text to emit, with any complete tag removed.
    pub fn push(&mut self, chunk: &str) -> String {
        self.buf.push_str(chunk);
        let mut out = String::new();
        const TAGS: [&str; 2] = [OPEN_TAG, CLOSE_TAG];

        loop {
            let hit = TAGS
                .iter()
                .filter_map(|tag| self.buf.find(tag).map(|pos| (pos, *tag)))
                .min_by_key(|(pos, _)| *pos);

            if let Some((pos, tag)) = hit {
                let before: String = self.buf.drain(..pos).collect();
                out.push_str(&before);
                self.buf.drain(..tag.len());
                continue;
            }

            let keep = partial_tag_suffix_len(&self.buf, &TAGS);
            let emit_len = self.buf.len() - keep;
            let to_emit: String = self.buf.drain(..emit_len).collect();
            out.push_str(&to_emit);
            break;
        }

        out
    }

    /// Flush any partial tag held back at end of stream.
    pub fn flush(&mut self) -> String {
        std::mem::take(&mut self.buf)
    }
}

impl Default for TagScrubber {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Text,
    Reasoning,
}

pub struct ThinkTagSplitter {
    mode: Mode,
    buf: String,
    /// Whether an opening `<think>` has been consumed yet. Until one has, a
    /// bare `</think>` is treated as the end of a reasoning block that the
    /// prompt template opened for us (see `push`). After one has, stray closing
    /// tags are just text.
    seen_open: bool,
}

impl ThinkTagSplitter {
    pub fn new() -> Self {
        Self {
            mode: Mode::Text,
            buf: String::new(),
            seen_open: false,
        }
    }

    /// Tags that can change the mode from here. In `Text` mode we watch for a
    /// closing tag too, because some chat templates (Qwen3-style) prefill
    /// `<think>\n` into the *prompt*, so the model's output contains only the
    /// closing half of the pair.
    fn candidates(&self) -> &'static [&'static str] {
        match self.mode {
            Mode::Text if !self.seen_open => &[OPEN_TAG, CLOSE_TAG],
            Mode::Text => &[OPEN_TAG],
            Mode::Reasoning => &[CLOSE_TAG],
        }
    }

    /// Feed a new chunk of streamed content. Returns `(text, reasoning)` —
    /// the substrings to route to each channel. Either may be empty.
    pub fn push(&mut self, chunk: &str) -> (String, String) {
        self.buf.push_str(chunk);
        let mut text_out = String::new();
        let mut reasoning_out = String::new();

        loop {
            let candidates = self.candidates();
            let hit = candidates
                .iter()
                .filter_map(|tag| self.buf.find(tag).map(|pos| (pos, *tag)))
                .min_by_key(|(pos, _)| *pos);

            if let Some((pos, tag)) = hit {
                let before: String = self.buf.drain(..pos).collect();
                self.buf.drain(..tag.len());

                if self.mode == Mode::Reasoning {
                    // Closing tag: reasoning block ends here.
                    reasoning_out.push_str(&before);
                    self.mode = Mode::Text;
                } else if tag == OPEN_TAG {
                    text_out.push_str(&before);
                    self.seen_open = true;
                    self.mode = Mode::Reasoning;
                } else {
                    // Orphan `</think>` with no opener: the template supplied the
                    // opening tag, so everything up to here was reasoning, and we
                    // are already back in text mode. Latch `seen_open` so a later
                    // stray closer is treated as plain text instead of eating the
                    // response.
                    reasoning_out.push_str(&before);
                    self.seen_open = true;
                }
                continue;
            }

            // No complete tag — hold back any trailing partial tag in case the
            // rest of it arrives in the next chunk.
            let keep = partial_tag_suffix_len(&self.buf, candidates);
            let emit_len = self.buf.len() - keep;
            let to_emit: String = self.buf.drain(..emit_len).collect();
            match self.mode {
                Mode::Text => text_out.push_str(&to_emit),
                Mode::Reasoning => reasoning_out.push_str(&to_emit),
            }
            break;
        }

        (text_out, reasoning_out)
    }

    /// Flush any buffered content. Call once at end of stream.
    pub fn flush(&mut self) -> (String, String) {
        let remaining = std::mem::take(&mut self.buf);
        match self.mode {
            Mode::Text => (remaining, String::new()),
            Mode::Reasoning => (String::new(), remaining),
        }
    }
}

impl Default for ThinkTagSplitter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(chunks: &[&str]) -> (String, String) {
        let mut splitter = ThinkTagSplitter::new();
        let mut text = String::new();
        let mut reasoning = String::new();
        for c in chunks {
            let (t, r) = splitter.push(c);
            text.push_str(&t);
            reasoning.push_str(&r);
        }
        let (t, r) = splitter.flush();
        text.push_str(&t);
        reasoning.push_str(&r);
        (text, reasoning)
    }

    #[test]
    fn no_tags_passes_through_as_text() {
        let (t, r) = run(&["Hello, world!"]);
        assert_eq!(t, "Hello, world!");
        assert_eq!(r, "");
    }

    #[test]
    fn single_complete_block() {
        let (t, r) = run(&["<think>reasoning here</think>answer"]);
        assert_eq!(t, "answer");
        assert_eq!(r, "reasoning here");
    }

    #[test]
    fn open_tag_split_across_chunks() {
        let (t, r) = run(&["<thi", "nk>hidden</think>visible"]);
        assert_eq!(t, "visible");
        assert_eq!(r, "hidden");
    }

    #[test]
    fn close_tag_split_across_chunks() {
        let (t, r) = run(&["<think>hidden</thi", "nk>visible"]);
        assert_eq!(t, "visible");
        assert_eq!(r, "hidden");
    }

    #[test]
    fn tag_in_middle_of_chunks() {
        let (t, r) = run(&["prefix <think>secret", " stuff</think>", " suffix"]);
        assert_eq!(t, "prefix  suffix");
        assert_eq!(r, "secret stuff");
    }

    #[test]
    fn multiple_blocks() {
        let (t, r) = run(&["a<think>x</think>b<think>y</think>c"]);
        assert_eq!(t, "abc");
        assert_eq!(r, "xy");
    }

    #[test]
    fn unterminated_think_flushes_to_reasoning() {
        let (t, r) = run(&["<think>never closed"]);
        assert_eq!(t, "");
        assert_eq!(r, "never closed");
    }

    #[test]
    fn partial_open_tag_at_end_flushes_as_text() {
        let (t, r) = run(&["hello <thi"]);
        assert_eq!(t, "hello <thi");
        assert_eq!(r, "");
    }

    #[test]
    fn bare_lt_is_text() {
        let (t, r) = run(&["a < b"]);
        assert_eq!(t, "a < b");
        assert_eq!(r, "");
    }

    #[test]
    fn lt_inside_reasoning_is_kept() {
        let (t, r) = run(&["<think>cost < 5</think>done"]);
        assert_eq!(t, "done");
        assert_eq!(r, "cost < 5");
    }

    #[test]
    fn unicode_content() {
        let (t, r) = run(&["héllo <think>résumé</think>世界"]);
        assert_eq!(t, "héllo 世界");
        assert_eq!(r, "résumé");
    }

    #[test]
    fn streaming_char_by_char() {
        let input = "abc<think>xyz</think>def";
        let mut splitter = ThinkTagSplitter::new();
        let mut text = String::new();
        let mut reasoning = String::new();
        for ch in input.chars() {
            let mut buf = [0u8; 4];
            let chunk = ch.encode_utf8(&mut buf);
            let (t, r) = splitter.push(chunk);
            text.push_str(&t);
            reasoning.push_str(&r);
        }
        let (t, r) = splitter.flush();
        text.push_str(&t);
        reasoning.push_str(&r);
        assert_eq!(text, "abcdef");
        assert_eq!(reasoning, "xyz");
    }

    #[test]
    fn no_tag_in_stream_emits_text_immediately() {
        // A long run with no `<` should not get buffered.
        let mut splitter = ThinkTagSplitter::new();
        let (t, r) = splitter.push("plain text with no tags at all");
        assert_eq!(t, "plain text with no tags at all");
        assert_eq!(r, "");
    }

    // Qwen3-style templates prefill `<think>\n` into the *prompt*, so the model
    // emits only the closing half. Everything before it is reasoning, and the
    // answer after it must still reach the text channel.
    #[test]
    fn orphan_close_tag_treats_preceding_text_as_reasoning() {
        let (t, r) = run(&["thinking stuff</think>the answer"]);
        assert_eq!(t, "the answer");
        assert_eq!(r, "thinking stuff");
    }

    // Streaming limitation: content already handed to the text channel cannot be
    // reclassified once a late orphan `</think>` reveals it was reasoning. Only
    // what is still buffered gets rerouted. The property that matters is upheld
    // either way — the answer after the tag still reaches the text channel, and
    // the tag itself is consumed rather than rendered into the message body.
    #[test]
    fn orphan_close_tag_across_chunks_cannot_reclassify_already_emitted_text() {
        let (t, r) = run(&["thinking</thi", "nk>answer"]);
        assert_eq!(t, "thinkinganswer");
        assert_eq!(r, "");
    }

    // Once a real pair has been seen, a later stray closer is just text — it
    // must not re-route the rest of the response into the reasoning channel.
    #[test]
    fn stray_close_after_complete_pair_is_literal_text() {
        let (t, r) = run(&["<think>x</think>a</think>b"]);
        assert_eq!(t, "a</think>b");
        assert_eq!(r, "x");
    }

    // A `<` that starts neither tag still streams promptly rather than being
    // held back waiting for a longer candidate.
    #[test]
    fn partial_close_tag_at_end_flushes_as_text() {
        let (t, r) = run(&["hello </thin"]);
        assert_eq!(t, "hello </thin");
        assert_eq!(r, "");
    }

    // --- TagScrubber ---------------------------------------------------------

    fn scrub(chunks: &[&str]) -> String {
        let mut s = TagScrubber::new();
        let mut out = String::new();
        for c in chunks {
            out.push_str(&s.push(c));
        }
        out.push_str(&s.flush());
        out
    }

    #[test]
    fn scrubber_removes_orphan_open_tag() {
        assert_eq!(scrub(&["<think>the answer"]), "the answer");
    }

    #[test]
    fn scrubber_removes_both_tags_anywhere() {
        assert_eq!(scrub(&["a<think>b</think>c"]), "abc");
    }

    #[test]
    fn scrubber_handles_tag_split_across_chunks() {
        assert_eq!(scrub(&["answer <thi", "nk>more"]), "answer more");
    }

    #[test]
    fn scrubber_leaves_plain_text_untouched() {
        assert_eq!(scrub(&["nothing to strip"]), "nothing to strip");
    }

    #[test]
    fn scrubber_flushes_trailing_partial_tag_verbatim() {
        assert_eq!(scrub(&["cut off <thi"]), "cut off <thi");
    }

    #[test]
    fn scrubber_keeps_bare_angle_brackets() {
        assert_eq!(scrub(&["if a < b and c > d"]), "if a < b and c > d");
    }
}
