use super::*;

const ID: &str = "3f2b6c1e-8a4d-4e2f-9b7a-1c5d8e9f0a2b";

fn text(content: &str) -> String {
    displayed_text(Some(CoreNodeType::Text), content).expect("text is shown inline")
}

fn range(start: u64, end: u64, quote: &str) -> CommentRange {
    CommentRange {
        start,
        end,
        quote: quote.to_string(),
    }
}

#[test]
fn bold_italic_and_strikethrough_show_their_text_only() {
    assert_eq!(
        text("a **bold** and *italic* and _also_ and ~~gone~~ word"),
        "a bold and italic and also and gone word"
    );
    assert_eq!(text("***both*** __strong__"), "both strong");
}

#[test]
fn a_link_shows_its_label_and_an_image_its_alt_text() {
    assert_eq!(
        text("see [the docs](https://example.com/a) and ![a cat](cat.png)"),
        "see the docs and a cat"
    );
    assert_eq!(text("<https://example.com>"), "https://example.com");
}

#[test]
fn a_mention_is_one_placeholder_whatever_its_title() {
    let short = text(&format!("ask [Al](nodespace://{ID}) today"));
    let long = text(&format!("ask [Alexandra Smith](nodespace://{ID}) today"));
    assert_eq!(short, "ask \u{FFFC} today");
    assert_eq!(short, long);
    assert_eq!(
        text(&format!("ask [[{ID}]] and [[node/{ID}]] on [[2026-12-06]]")),
        "ask \u{FFFC} and \u{FFFC} on \u{FFFC}"
    );
    // Not a node or a date: shown as written.
    assert_eq!(
        text("[[not an id]] [[2026-13-40]]"),
        "[[not an id]] [[2026-13-40]]"
    );
}

#[test]
fn code_keeps_its_text_and_shows_no_mention_inside_it() {
    assert_eq!(text("run `bun **x**` now"), "run bun **x** now");
    assert_eq!(text(&format!("`[[{ID}]]`")), format!("[[{ID}]]"));
    assert_eq!(
        text("before\n```\nlet *a* = 1;\n```\nafter"),
        "before\n```\nlet *a* = 1;\n```\nafter"
    );
}

#[test]
fn line_breaks_and_blank_lines_stay_as_written() {
    assert_eq!(text("one\ntwo"), "one\ntwo");
    assert_eq!(text("one\n\ntwo"), "one\n\ntwo");
    assert_eq!(text("one\n\n\ntwo **b**"), "one\n\n\ntwo b");
    assert_eq!(text("\nlead"), "\nlead");
}

#[test]
fn heading_and_list_marks_inside_a_text_node_stay_as_text() {
    assert_eq!(text("# Title **x**"), "# Title x");
    assert_eq!(text("- a\n- *b*"), "- a\n- b");
    assert_eq!(text("- [ ] open\n- [x] done"), "- [ ] open\n- [x] done");
    assert_eq!(text("3. c\n4. d"), "3. c\n4. d");
    assert_eq!(text("> quoted *as is*"), "> quoted *as is*");
}

#[test]
fn escaped_syntax_shows_the_character() {
    assert_eq!(text(r"not \*bold\*"), "not *bold*");
}

#[test]
fn a_type_shows_the_text_its_view_shows() {
    assert_eq!(
        displayed_text(Some(CoreNodeType::Header), "## The **plan**").as_deref(),
        Some("The plan")
    );
    assert_eq!(
        displayed_text(Some(CoreNodeType::Checkbox), "- [x] buy *milk*").as_deref(),
        Some("buy milk")
    );
    assert_eq!(
        displayed_text(Some(CoreNodeType::OrderedList), "1. first\n1. **second**").as_deref(),
        Some("1. first\n2. second")
    );
    // A list stored as written, `1. 2. 3.` or from 10 on, shows numbered by position
    assert_eq!(
        displayed_text(Some(CoreNodeType::OrderedList), "1. a\n2. b\n10. c").as_deref(),
        Some("1. a\n2. b\n3. c")
    );
    // A decimal at the start of a line's text is text, not the line's number
    assert_eq!(
        displayed_text(Some(CoreNodeType::OrderedList), "1. flour\n2. 3.5 cups").as_deref(),
        Some("1. flour\n2. 3.5 cups")
    );
    assert_eq!(
        displayed_text(Some(CoreNodeType::OrderedList), "3.5 cups").as_deref(),
        Some("1. 3.5 cups")
    );
    assert_eq!(
        displayed_text(Some(CoreNodeType::Issue), "Fix **it**").as_deref(),
        Some("Fix it")
    );
    // A type with no core ancestor is shown as text.
    assert_eq!(displayed_text(None, "a *b*").as_deref(), Some("a b"));
}

#[test]
fn a_type_not_shown_inline_has_no_displayed_text() {
    for core in [
        CoreNodeType::CodeBlock,
        CoreNodeType::QuoteBlock,
        CoreNodeType::Table,
        CoreNodeType::HorizontalLine,
        CoreNodeType::Date,
        CoreNodeType::Person,
    ] {
        assert_eq!(displayed_text(Some(core), "some text"), None, "{core}");
    }
}

#[test]
fn a_selection_over_formatted_text_stores_the_plain_text_and_its_positions() {
    let shown = text(&format!(
        "Ship the **new [importer](https://x.io)** with [Al](nodespace://{ID}) by `friday`"
    ));
    assert_eq!(shown, "Ship the new importer with \u{FFFC} by friday");
    assert_eq!(
        find_quote(&shown, "new importer"),
        QuoteSearch::Once(range(9, 21, "new importer"))
    );
    assert_eq!(
        find_quote(&shown, "\u{FFFC} by friday"),
        QuoteSearch::Once(range(27, 38, "\u{FFFC} by friday"))
    );
}

#[test]
fn positions_count_utf16_code_units() {
    let shown = text("🎉 **party** time");
    assert_eq!(shown, "🎉 party time");
    // The emoji is two UTF-16 units.
    assert_eq!(
        find_quote(&shown, "party"),
        QuoteSearch::Once(range(3, 8, "party"))
    );
    assert_eq!(text_between(&shown, 3, 8), Some("party"));
    // Position 1 is inside the emoji.
    assert_eq!(text_between(&shown, 1, 3), None);
    assert_eq!(text_between(&shown, 3, 99), None);
    assert_eq!(text_between(&shown, 5, 5), None);
}

#[test]
fn a_quote_is_found_once_absent_or_repeated() {
    assert_eq!(find_quote("one two three", "four"), QuoteSearch::Absent);
    assert_eq!(find_quote("one two three", ""), QuoteSearch::Absent);
    assert_eq!(
        find_quote("the cat and the dog", "the"),
        QuoteSearch::Repeated(2)
    );
    // Occurrences that overlap count.
    assert_eq!(find_quote("aaa", "aa"), QuoteSearch::Repeated(2));
}

#[test]
fn a_highlight_is_drawn_at_its_range_when_the_text_there_is_its_quote() {
    let shown = "the cat and the cat";
    // The quote occurs twice, but the range still covers it.
    assert_eq!(
        resolve_highlight(shown, &range(16, 19, "cat")),
        Some(range(16, 19, "cat"))
    );
}

#[test]
fn a_highlight_moves_to_the_quote_s_only_occurrence() {
    let before = text("the quick fox");
    let stored = match find_quote(&before, "quick") {
        QuoteSearch::Once(found) => found,
        other => panic!("{other:?}"),
    };
    let after = text("so, the **very** quick fox");
    assert_eq!(after, "so, the very quick fox");
    assert_eq!(
        resolve_highlight(&after, &stored),
        Some(range(13, 18, "quick"))
    );
}

#[test]
fn a_highlight_is_lost_when_its_quote_is_gone_or_repeated() {
    let stored = range(4, 9, "quick");
    assert_eq!(resolve_highlight("the slow fox", &stored), None);
    assert_eq!(resolve_highlight("a quick, quick fox", &stored), None);
}

#[test]
fn renaming_a_mentioned_node_does_not_move_a_highlight() {
    let before = text(&format!("ask [Al](nodespace://{ID}) about the plan"));
    let stored = match find_quote(&before, "the plan") {
        QuoteSearch::Once(found) => found,
        other => panic!("{other:?}"),
    };
    let after = text(&format!(
        "ask [Alexandra Smith](nodespace://{ID}) about the plan"
    ));
    assert_eq!(resolve_highlight(&after, &stored), Some(stored));
}

/// One corpus of contents and their displayed text, read by these tests and
/// by the app's vitest of its view parser, so the app's rendering and the
/// daemon's displayed text are checked against the same cases.
#[test]
fn the_shared_corpus_is_the_displayed_text_of_each_content() {
    #[derive(serde::Deserialize)]
    struct Case {
        name: String,
        content: String,
        displayed: String,
    }
    let corpus: Vec<Case> = serde_json::from_str(include_str!(
        "../../tests/fixtures/displayed_text_corpus.json"
    ))
    .expect("the corpus is a list of name, content and displayed");
    assert!(!corpus.is_empty());
    for case in corpus {
        assert_eq!(text(&case.content), case.displayed, "{}", case.name);
    }
}

fn units(content: &str) -> (String, Vec<std::ops::Range<u64>>) {
    let shown = displayed_text_with_units(Some(CoreNodeType::Text), content).unwrap();
    (shown.text, shown.units)
}

#[test]
fn each_formatting_unit_is_where_its_text_is() {
    let (shown, found) =
        units("a **bold** *it **both*** `code` [link](https://x.dev) [[2026-12-08]]");
    assert_eq!(shown, "a bold it both code link \u{FFFC}");
    let spans: Vec<&str> = found
        .iter()
        .map(|unit| text_between(&shown, unit.start, unit.end).unwrap())
        .collect();
    // Nested ones close first; a mention is one character and needs none.
    assert_eq!(spans, vec!["bold", "both", "it both", "code", "link"]);
}

#[test]
fn a_selection_cut_by_a_unit_widens_to_cover_it() {
    let (shown, found) = units("plan **laptop on day one** and [the desk](https://x.dev) now");
    assert_eq!(shown, "plan laptop on day one and the desk now");
    let widen = |quote: &str| {
        let QuoteSearch::Once(at) = find_quote(&shown, quote) else {
            panic!("{quote} occurs once");
        };
        let (start, end) = widen_to_units(at.start, at.end, &found);
        text_between(&shown, start, end).unwrap().to_string()
    };
    // Inside one unit, or starting or ending inside it: the whole unit.
    assert_eq!(widen("on day"), "laptop on day one");
    assert_eq!(widen("an laptop"), "an laptop on day one");
    assert_eq!(widen("one and the"), "laptop on day one and the desk");
    // Outside every unit, or covering them whole: unchanged.
    assert_eq!(widen("lan"), "lan");
    assert_eq!(
        widen("laptop on day one and the desk"),
        "laptop on day one and the desk"
    );
}

#[test]
fn a_widened_selection_reaches_through_nested_units() {
    let (shown, found) = units("*an **inner** word* end");
    let QuoteSearch::Once(at) = find_quote(&shown, "nne") else {
        panic!("once");
    };
    let (start, end) = widen_to_units(at.start, at.end, &found);
    assert_eq!(text_between(&shown, start, end), Some("an inner word"));
}
