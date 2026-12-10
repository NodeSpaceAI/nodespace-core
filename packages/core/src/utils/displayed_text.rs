//! A node's displayed text, and where a range comment's highlight falls in it.
//!
//! The displayed text is what a reader sees of a node's content in the app's
//! inline view, and this module is its one definition: a reader that renders
//! the text itself maps these positions onto its rendering and draws no
//! highlight where the two differ. Markdown syntax is removed, a code span keeps its text, a link
//! keeps its label, and a mention (a `nodespace://` link or a `[[id]]`
//! wikilink) is the one character [`MENTION_PLACEHOLDER`], whatever the title
//! of the node it names, so renaming that node never shifts a position. Every
//! line break in the source is one line break here, including the one before
//! a line that starts a list, a heading or a fenced block; a heading or list
//! marker inside a node's text stays as text, and a fenced block, a quote and
//! a table stay as their source.
//!
//! A range comment stores `start` and `end` in UTF-16 code units of the
//! displayed text and the `quote` they covered. Its highlight is worked out
//! each time it is asked for and never written back
//! ([`resolve_highlight`]): at the range when the text there still equals the
//! quote, else at the quote's only occurrence, else it is lost.
//!
//! A range taken from a selection is widened to whole formatting units
//! ([`widen_to_units`]): one that starts or ends inside bold, italic,
//! strikethrough, a link or a code span covers all of it. A mention is one
//! character, so a range always covers it whole.

use crate::models::{CommentRange, CoreNodeType};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use regex::Regex;
use std::borrow::Cow;
use std::ops::Range;
use std::sync::LazyLock;

/// The character a mention counts as in the displayed text.
pub const MENTION_PLACEHOLDER: char = '\u{FFFC}';

/// A header node's leading `#` marks, which the app does not show.
static HEADER_MARKS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^#{1,6}\s+").unwrap());

/// A checkbox node's leading `- [ ] ` or `- [x] `, which the app shows as
/// the box instead.
static CHECKBOX_MARK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^- \[[ xX]\] ").unwrap());

/// An ordered-list line's stored number and dot (`1.`, `2.`, `10.`), which the app
/// replaces with the line's position; see `without_list_mark`.
static LIST_LINE_MARK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+\.").unwrap());

/// An ordered-list line without its stored number, dot and one following space.
/// A dot followed by a digit is a decimal in the line's text (`3.5 cups`), not a
/// mark, as the app's `ORDERED_LIST_LINE_NUMBER` reads it.
fn without_list_mark(line: &str) -> &str {
    match LIST_LINE_MARK.find(line) {
        Some(mark) if !line[mark.end()..].starts_with(|c: char| c.is_ascii_digit()) => {
            let rest = &line[mark.end()..];
            rest.strip_prefix(char::is_whitespace).unwrap_or(rest)
        }
        _ => line,
    }
}

/// A `[[id]]` or `[[node/id]]` wikilink; the app shows it as a mention when
/// the id is a UUID or a date.
static WIKILINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[\[(?:node/)?([^\]\s]+)\]\]").unwrap());

static UUID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").unwrap()
});

/// The displayed text of a node whose nearest core type is `core` (`None`
/// for a type with no core ancestor, which the app shows as text), or `None`
/// when the app does not show the type as inline markdown and so no range of
/// it can be commented on.
pub fn displayed_text(core: Option<CoreNodeType>, content: &str) -> Option<String> {
    displayed_text_with_units(core, content).map(|shown| shown.text)
}

/// A node's displayed text with the spans of its formatting units.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayedText {
    pub text: String,
    /// Where each piece of bold, italic, strikethrough, link, image and code
    /// span is, in UTF-16 code units of `text`, nested ones included.
    pub units: Vec<Range<u64>>,
}

/// [`displayed_text`] with the spans of its formatting units, which
/// [`widen_to_units`] widens a selection to.
pub fn displayed_text_with_units(
    core: Option<CoreNodeType>,
    content: &str,
) -> Option<DisplayedText> {
    if !core.is_none_or(CoreNodeType::shows_inline_markdown) {
        return None;
    }
    Some(walk_inline_markdown(&display_source(core, content)))
}

/// Widen `start..end` until no formatting unit in `units` is cut by it: a
/// unit the range overlaps but does not cover joins it, and so on until
/// none is left, since a widened range can reach into a unit next to it.
pub fn widen_to_units(start: u64, end: u64, units: &[Range<u64>]) -> (u64, u64) {
    let (mut start, mut end) = (start, end);
    loop {
        let cut = units.iter().find(|unit| {
            unit.start < end && unit.end > start && (unit.start < start || unit.end > end)
        });
        match cut {
            Some(unit) => {
                start = start.min(unit.start);
                end = end.max(unit.end);
            }
            None => return (start, end),
        }
    }
}

/// The markdown the app renders for a node: its content with the marks its
/// type's view draws in their place taken out.
fn display_source(core: Option<CoreNodeType>, content: &str) -> Cow<'_, str> {
    match core {
        Some(core) if core.is_a(CoreNodeType::Header) => HEADER_MARKS.replace(content, ""),
        Some(core) if core.is_a(CoreNodeType::Checkbox) => CHECKBOX_MARK.replace(content, ""),
        Some(core) if core.is_a(CoreNodeType::OrderedList) => Cow::Owned(
            content
                .split('\n')
                .enumerate()
                .map(|(i, line)| format!("{}. {}", i + 1, without_list_mark(line)))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        _ => Cow::Borrowed(content),
    }
}

/// The text the app's inline view shows for `source` markdown.
pub fn inline_markdown_text(source: &str) -> String {
    walk_inline_markdown(source).text
}

fn walk_inline_markdown(source: &str) -> DisplayedText {
    let options =
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS | Options::ENABLE_TABLES;
    let mut walker = Walker::new(source);
    for (event, range) in Parser::new_ext(source, options).into_offset_iter() {
        walker.event(event, range);
    }
    walker.finish()
}

/// One list the walk is inside: its first number (`None` for bullets), how
/// many items it has started, and whether the current item has a paragraph
/// yet.
struct ListLevel {
    start: Option<u64>,
    items: u64,
    item_has_paragraph: bool,
}

struct Walker<'a> {
    source: &'a str,
    out: String,
    /// Plain text not yet written, held so a wikilink split over several
    /// text events is found whole.
    pending: String,
    /// How many tags are open.
    depth: usize,
    /// The depth at which a block copied as source, or a mention, began:
    /// everything inside it is skipped.
    skip_from: Option<usize>,
    /// Where the last top-level block ended in the source, without its
    /// trailing line breaks.
    last_end: usize,
    lists: Vec<ListLevel>,
    /// The formatting units open now: the depth of each one's tag and where
    /// it starts in `out`, in UTF-16 code units.
    open_units: Vec<(usize, u64)>,
    units: Vec<Range<u64>>,
}

impl<'a> Walker<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            source,
            out: String::new(),
            pending: String::new(),
            depth: 0,
            skip_from: None,
            last_end: 0,
            lists: Vec::new(),
            open_units: Vec::new(),
            units: Vec::new(),
        }
    }

    fn event(&mut self, event: Event<'_>, range: Range<usize>) {
        if self.skip_from.is_some() {
            match event {
                Event::Start(_) => self.depth += 1,
                Event::End(_) => self.close(range),
                _ => {}
            }
            return;
        }
        match event {
            Event::Start(tag) => {
                if self.depth == 0 {
                    self.open_block(&range);
                }
                self.start(tag, &range);
                self.depth += 1;
            }
            Event::End(end) => {
                if matches!(end, TagEnd::List(_)) {
                    self.lists.pop();
                }
                self.close(range);
            }
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => {
                self.pending.push_str(&text)
            }
            Event::Code(text) => {
                self.flush();
                let start = utf16_len(&self.out);
                self.out.push_str(&text);
                self.units.push(start..utf16_len(&self.out));
            }
            Event::SoftBreak | Event::HardBreak => {
                self.flush();
                self.out.push('\n');
            }
            Event::TaskListMarker(checked) => {
                self.flush();
                self.out.push_str(if checked { "[x] " } else { "[ ] " });
            }
            Event::Rule => {
                if self.depth == 0 {
                    self.open_block(&range);
                }
                self.flush();
                self.out.push_str(trim_breaks(&self.source[range.clone()]));
                if self.depth == 0 {
                    self.end_block(&range);
                }
            }
            // Not produced with the options above; kept as their source should
            // those options change.
            Event::InlineMath(_) | Event::DisplayMath(_) | Event::FootnoteReference(_) => {
                self.pending.push_str(&self.source[range]);
            }
        }
    }

    fn start(&mut self, tag: Tag<'_>, range: &Range<usize>) {
        match tag {
            // Shown as written: a fenced or indented block literally, and a
            // quote, a table or an HTML block with its mentions.
            Tag::CodeBlock(kind) => {
                self.flush();
                // An indented block's range starts after its first line's indent,
                // which is written too when only blanks come before it on the line.
                let line_start = self.source[..range.start]
                    .rfind('\n')
                    .map_or(0, |at| at + 1);
                let start = match kind {
                    CodeBlockKind::Indented
                        if self.source[line_start..range.start].trim().is_empty() =>
                    {
                        line_start
                    }
                    _ => range.start,
                };
                self.out
                    .push_str(trim_breaks(&self.source[start..range.end]));
                self.skip_from = Some(self.depth);
            }
            Tag::BlockQuote(_)
            | Tag::Table(_)
            | Tag::HtmlBlock
            | Tag::FootnoteDefinition(_)
            | Tag::MetadataBlock(_) => {
                self.flush();
                self.pending
                    .push_str(trim_breaks(&self.source[range.clone()]));
                self.flush();
                self.skip_from = Some(self.depth);
            }
            Tag::Heading { level, .. } => {
                self.flush();
                self.out.push_str(&"#".repeat(level as usize));
                self.out.push(' ');
            }
            Tag::List(start) => {
                self.flush();
                if !self.lists.is_empty() && !self.out.is_empty() && !self.out.ends_with('\n') {
                    self.out.push('\n');
                }
                self.lists.push(ListLevel {
                    start,
                    items: 0,
                    item_has_paragraph: false,
                });
            }
            Tag::Item => {
                self.flush();
                if let Some(list) = self.lists.last_mut() {
                    if list.items > 0 && !self.out.ends_with('\n') {
                        self.out.push('\n');
                    }
                    let marker = match list.start {
                        Some(first) => format!("{}. ", first + list.items),
                        None => "- ".to_string(),
                    };
                    list.items += 1;
                    list.item_has_paragraph = false;
                    self.out.push_str(&marker);
                }
            }
            // A second paragraph in one list item starts on its own line.
            Tag::Paragraph => {
                self.flush();
                let follows = self
                    .lists
                    .last_mut()
                    .is_some_and(|list| std::mem::replace(&mut list.item_has_paragraph, true));
                if follows {
                    self.out.push('\n');
                }
            }
            Tag::Link { dest_url, .. } if dest_url.starts_with("nodespace://") => {
                self.flush();
                self.out.push(MENTION_PLACEHOLDER);
                self.skip_from = Some(self.depth);
            }
            // Emphasis, strong, strikethrough, links and images show their
            // text only, and are each one unit a selection widens to.
            Tag::Emphasis
            | Tag::Strong
            | Tag::Strikethrough
            | Tag::Link { .. }
            | Tag::Image { .. } => {
                self.flush();
                self.open_units.push((self.depth, utf16_len(&self.out)));
            }
            // Table parts show their text only.
            _ => self.flush(),
        }
    }

    /// Close the tag that ends at `range`.
    fn close(&mut self, range: Range<usize>) {
        self.depth -= 1;
        if self.skip_from == Some(self.depth) {
            self.skip_from = None;
        }
        if self.skip_from.is_none() {
            self.flush();
            if let Some(&(depth, start)) = self.open_units.last() {
                if depth == self.depth {
                    self.open_units.pop();
                    let end = utf16_len(&self.out);
                    if end > start {
                        self.units.push(start..end);
                    }
                }
            }
            if self.depth == 0 {
                self.end_block(&range);
            }
        }
    }

    /// Write the line breaks between the previous top-level block and the
    /// one starting at `range`, one for each in the source.
    fn open_block(&mut self, range: &Range<usize>) {
        self.flush();
        let gap = &self.source[self.last_end.min(range.start)..range.start];
        let breaks = gap.matches('\n').count();
        self.out.extend(std::iter::repeat_n('\n', breaks));
    }

    fn end_block(&mut self, range: &Range<usize>) {
        self.last_end = range.start + trim_breaks(&self.source[range.clone()]).len();
    }

    /// Write the pending text, each wikilink to a node or a date as one
    /// mention.
    fn flush(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.pending);
        let mut last = 0;
        for found in WIKILINK.captures_iter(&text) {
            let (Some(whole), Some(id)) = (found.get(0), found.get(1)) else {
                continue;
            };
            if !is_node_ref_id(id.as_str()) {
                continue;
            }
            self.out.push_str(&text[last..whole.start()]);
            self.out.push(MENTION_PLACEHOLDER);
            last = whole.end();
        }
        self.out.push_str(&text[last..]);
    }

    fn finish(mut self) -> DisplayedText {
        self.flush();
        let breaks = self.source[self.last_end.min(self.source.len())..]
            .matches('\n')
            .count();
        self.out.extend(std::iter::repeat_n('\n', breaks));
        DisplayedText {
            text: self.out,
            units: self.units,
        }
    }
}

/// `text` without its trailing line breaks.
fn trim_breaks(text: &str) -> &str {
    text.trim_end_matches(['\n', '\r'])
}

/// Whether a wikilink's id names a node the app shows as a mention: a UUID
/// or a calendar date.
fn is_node_ref_id(id: &str) -> bool {
    UUID.is_match(id)
        || (id.len() == 10 && chrono::NaiveDate::parse_from_str(id, "%Y-%m-%d").is_ok())
}

/// The part of `text` from `start` to `end`, counted in UTF-16 code units:
/// `None` when the range is empty, reversed, past the end, or splits a
/// character.
pub fn text_between(text: &str, start: u64, end: u64) -> Option<&str> {
    if start >= end {
        return None;
    }
    let from = byte_index(text, start)?;
    let to = byte_index(text, end)?;
    Some(&text[from..to])
}

/// The byte index of the UTF-16 position `position` in `text`, or `None`
/// when it is past the end or inside a character.
fn byte_index(text: &str, position: u64) -> Option<usize> {
    let mut units = 0u64;
    for (index, c) in text.char_indices() {
        if units == position {
            return Some(index);
        }
        if units > position {
            return None;
        }
        units += c.len_utf16() as u64;
    }
    (units == position).then_some(text.len())
}

/// The UTF-16 length of `text`.
fn utf16_len(text: &str) -> u64 {
    text.chars().map(|c| c.len_utf16() as u64).sum()
}

/// Where a quote is in a node's displayed text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuoteSearch {
    /// It occurs exactly once: the range that covers it.
    Once(CommentRange),
    /// It does not occur.
    Absent,
    /// It occurs this many times, counting occurrences that overlap.
    Repeated(usize),
}

/// Find `quote` in `text`, the displayed text of a node.
pub fn find_quote(text: &str, quote: &str) -> QuoteSearch {
    if quote.is_empty() {
        return QuoteSearch::Absent;
    }
    let mut first = None;
    let mut count = 0;
    let mut from = 0;
    while let Some(offset) = text[from..].find(quote) {
        let at = from + offset;
        count += 1;
        first.get_or_insert(at);
        // The next search starts one character on, so overlapping
        // occurrences count: "aa" occurs twice in "aaa".
        from = at + text[at..].chars().next().map_or(1, char::len_utf8);
    }
    match (count, first) {
        (1, Some(at)) => {
            let start = utf16_len(&text[..at]);
            QuoteSearch::Once(CommentRange {
                start,
                end: start + utf16_len(quote),
                quote: quote.to_string(),
            })
        }
        (0, _) | (_, None) => QuoteSearch::Absent,
        (n, _) => QuoteSearch::Repeated(n),
    }
}

/// Where a range comment's highlight is drawn in `text`, the displayed text
/// of its node: at its range when the text there equals its quote, else at
/// the quote's only occurrence; `None` when the highlight is lost.
pub fn resolve_highlight(text: &str, range: &CommentRange) -> Option<CommentRange> {
    if text_between(text, range.start, range.end) == Some(range.quote.as_str()) {
        return Some(range.clone());
    }
    match find_quote(text, &range.quote) {
        QuoteSearch::Once(found) => Some(found),
        QuoteSearch::Absent | QuoteSearch::Repeated(_) => None,
    }
}

#[cfg(test)]
#[path = "displayed_text_test.rs"]
mod tests;
