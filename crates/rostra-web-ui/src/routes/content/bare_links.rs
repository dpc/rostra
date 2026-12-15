use std::collections::VecDeque;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};

use jotup::r#async::{AsyncRenderExt, AsyncRenderOutput, AsyncRenderOutputExt};
use jotup::{Attributes, Container, Event, LinkType, OffsetIter, Parser};
use url::Url;

/// Render public Djot post content with bare HTTP(S) links enabled.
#[async_trait::async_trait]
pub(super) trait PostRenderExt<'s>: AsyncRenderOutput<'s> {
    /// Render a post through the existing filters after synthesizing link
    /// events.
    async fn render_post_document(
        mut self,
        src: &'s str,
        origin: &LinkOrigin,
    ) -> Result<Self::Output, Self::Error>
    where
        Self: Sized + Send,
    {
        if src.contains("://") {
            self.render_events(BareLinks::new(src, origin)).await?;
            Ok(self.into_output())
        } else {
            self.render_into_document(src).await
        }
    }
}

impl<'s, R: AsyncRenderOutput<'s>> PostRenderExt<'s> for R {}

/// Provenance of the event currently being passed through a single renderer.
#[derive(Default)]
pub(super) struct LinkOrigin(AtomicBool);

impl LinkOrigin {
    /// Whether the current event opens a link synthesized from prose.
    pub(super) fn is_generated(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

// Bound lookahead for untrusted tokens, without producing a truncated link.
const MAX_URL_BYTES: usize = 8192;

/// Djot event stream with bare HTTP(S) prose URLs turned into link events.
struct BareLinks<'s, 'o> {
    /// Original Djot text.
    src: &'s str,
    /// Parser emitting source offsets alongside Djot events.
    parser: OffsetIter<'s>,
    /// Provenance shared with the media filter for this render.
    origin: &'o LinkOrigin,
    /// Parser events inspected while checking the current URL.
    lookahead: VecDeque<(Event<'s>, Range<usize>)>,
    /// Replacement events waiting to be emitted.
    replacement: VecDeque<Event<'s>>,
    /// Nesting depth within the current protected container, or zero.
    skipped_depth: usize,
    /// End of the most recent start marker, if immediately preceding this
    /// event.
    after_start: Option<usize>,
    /// End of the last examined URL candidate.
    searched_to: usize,
    /// Start of the last event, to detect out-of-source-order table captions.
    previous_start: usize,
}

impl<'s, 'o> BareLinks<'s, 'o> {
    fn new(src: &'s str, origin: &'o LinkOrigin) -> Self {
        Self {
            src,
            parser: Parser::new(src).into_offset_iter(),
            origin,
            lookahead: VecDeque::new(),
            replacement: VecDeque::new(),
            skipped_depth: 0,
            after_start: None,
            searched_to: 0,
            previous_start: 0,
        }
    }

    fn peek_at(&mut self, index: usize) -> Option<&(Event<'s>, Range<usize>)> {
        if index == self.lookahead.len() {
            self.lookahead.push_back(self.parser.next()?);
        }
        self.lookahead.get(index)
    }

    fn find_url(
        &mut self,
        range: Range<usize>,
        after_start: Option<usize>,
    ) -> Option<Range<usize>> {
        let start_at = range.start.max(self.searched_to);
        for (offset, _) in self.src.get(start_at..range.end)?.char_indices() {
            let start = start_at + offset;
            if start < self.searched_to || !starts_url(self.src, start, after_start == Some(start))
            {
                continue;
            }
            let mut limit = self.src.len();
            if let Some((Event::End, marker)) = self.peek_at(0)
                && marker.start == range.end
            {
                limit = range.end;
            }
            let (raw_end, complete) = url_end(self.src, start, limit);
            self.searched_to = raw_end;
            let candidate_end = if complete {
                start + trim_punctuation(&self.src[start..raw_end]).len()
            } else {
                raw_end
            };
            if let Some(end) = self.fit_events(range.end, start..candidate_end)
                && (complete || end < raw_end)
                && valid_url(&self.src[start..end])
            {
                self.searched_to = end;
                return Some(start..end);
            }
        }
        None
    }

    fn replace_text(&mut self, text: Range<usize>, url: Range<usize>) {
        let src = self.src;
        if text.start < url.start {
            self.replacement
                .push_back(Event::Str(src[text.start..url.start].into()));
        }
        let end = url.end;
        let link = &src[url];
        self.replacement.extend([
            Event::Start(
                Container::Link(link.into(), LinkType::AutoLink),
                Attributes::new(),
            ),
            Event::Str(link.into()),
            Event::End,
        ]);
        if end < text.end {
            self.lookahead
                .push_front((Event::Str(src[end..text.end].into()), end..text.end));
        } else if end > text.end {
            while self
                .lookahead
                .front()
                .is_some_and(|(_, r)| r.start < end && r.end <= end)
            {
                self.lookahead.pop_front();
            }
            if let Some((Event::Str(text), next_range)) = self.lookahead.front_mut()
                && next_range.start < end
            {
                next_range.start = end;
                *text = src[next_range.clone()].into();
            }
        }
    }

    fn pop_replacement(&mut self) -> Option<Event<'s>> {
        let event = self.replacement.pop_front()?;
        self.origin.0.store(
            matches!(event, Event::Start(Container::Link(..), _)),
            Ordering::Relaxed,
        );
        Some(event)
    }

    // Jotup may tokenize a literal URL as smart punctuation or even emphasis
    // (e.g. Wikipedia's Rust_(programming_language)). Consume such tokens
    // only when they fit entirely inside the URL.
    fn fit_events(&mut self, first_text_end: usize, candidate: Range<usize>) -> Option<usize> {
        let src = self.src;
        let end = candidate.end;
        let mut covered = first_text_end;
        let mut depth = 0;
        let mut index = 0;
        while covered < end {
            let (event, range) = self.peek_at(index)?;
            if range.start != covered || range.is_empty() {
                return None;
            }
            if matches!(event, Event::End) && depth == 0 {
                // E.g. the closing marker of *https://example.test*.
                let end = candidate.start + trim_punctuation(&src[candidate.start..covered]).len();
                // Recheck the shorter URL so it cannot split smart punctuation
                // or consume only half of a pair of inline markers.
                return self.fit_events(first_text_end, candidate.start..end);
            }
            if let Event::Str(text) = event {
                if !same_text(&src[range.clone()], text) {
                    return None;
                }
                if range.end > end {
                    return (depth == 0).then_some(end);
                }
            } else if range.end <= end {
                match event {
                    Event::Start(Container::Emphasis | Container::Strong, attrs)
                        if attrs.is_empty() =>
                    {
                        depth += 1;
                    }
                    Event::End => depth -= 1,
                    Event::Symbol(_) | Event::EnDash | Event::EmDash | Event::Ellipsis => {}
                    Event::LeftSingleQuote | Event::RightSingleQuote
                        if &src[range.clone()] == "'" => {}
                    _ => return None,
                }
            } else {
                return None;
            }
            covered = range.end;
            index += 1;
        }
        (depth == 0).then_some(end)
    }
}

impl<'s> Iterator for BareLinks<'s, '_> {
    type Item = Event<'s>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(event) = self.pop_replacement() {
            return Some(event);
        }
        self.origin.0.store(false, Ordering::Relaxed);
        let (event, range) = self.lookahead.pop_front().or_else(|| self.parser.next())?;
        // Table captions are emitted before their rows, despite following them
        // in the source.
        if range.start < self.previous_start {
            self.searched_to = 0;
        }
        self.previous_start = range.start;
        let after_start = self.after_start.take();
        match &event {
            Event::Start(container, _) => {
                if self.skipped_depth > 0 || protected(container) {
                    self.skipped_depth += 1;
                }
                self.after_start = Some(range.end);
            }
            Event::End => {
                self.skipped_depth = self.skipped_depth.saturating_sub(1);
            }
            Event::Str(text)
                if self.skipped_depth == 0 && same_text(&self.src[range.clone()], text) =>
            {
                if let Some(url) = self.find_url(range.clone(), after_start) {
                    self.replace_text(range, url);
                    return self.pop_replacement();
                }
            }
            _ => {}
        }
        Some(event)
    }
}

fn same_text(source: &str, text: &str) -> bool {
    // Split text events borrow the source directly. Comparing every remaining
    // suffix byte-for-byte would be quadratic when a paragraph has many URLs.
    std::ptr::eq(source, text) || source == text
}

fn protected(container: &Container<'_>) -> bool {
    matches!(
        container,
        Container::Verbatim
            | Container::CodeBlock { .. }
            | Container::Math { .. }
            | Container::Link(..)
            | Container::LinkDefinition { .. }
            | Container::Image(..)
            | Container::RawBlock { .. }
            | Container::RawInline { .. }
    )
}

fn starts_url(src: &str, start: usize, after_start: bool) -> bool {
    let rest = &src[start..];
    (rest
        .get(..8)
        .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
        || rest
            .get(..7)
            .is_some_and(|s| s.eq_ignore_ascii_case("http://")))
        && (after_start
            || src[..start].chars().next_back().is_none_or(|ch| {
                ch.is_whitespace() || matches!(ch, '(' | '[' | '{' | '<' | '\'' | '"' | '‘' | '“')
            }))
}

fn url_end(src: &str, start: usize, stop: usize) -> (usize, bool) {
    let mut parens = 0;
    let mut brackets = 0;
    let limit = src.floor_char_boundary(stop.min(start + MAX_URL_BYTES));
    for (offset, ch) in src[start..limit].char_indices() {
        match ch {
            '(' => parens += 1,
            ')' if parens > 0 => parens -= 1,
            '[' => brackets += 1,
            ']' if brackets > 0 => brackets -= 1,
            '\'' | '’' if closing_quote(&src[start + offset + ch.len_utf8()..stop]) => {
                return (start + offset, true);
            }
            ')' | ']' | '{' | '}' | '|' | '<' | '>' | '"' | '`' | '\\' | '‘' | '“' | '”' => {
                return (start + offset, true);
            }
            ch if ch.is_whitespace() || ch.is_control() => {
                return (start + offset, true);
            }
            _ => {}
        }
    }
    (limit, limit == stop)
}

fn closing_quote(after: &str) -> bool {
    after.chars().next().is_none_or(|ch| {
        ch.is_whitespace()
            || ch.is_control()
            || matches!(
                ch,
                ')' | ']' | '}' | '>' | '|' | '.' | ',' | '!' | '?' | ':' | ';'
            )
    })
}

fn trim_punctuation(s: &str) -> &str {
    s.trim_end_matches([
        '.', ',', '!', '?', ':', ';', '\'', '’', '…', '。', '，', '！', '？', '：', '；',
    ])
}

fn valid_url(s: &str) -> bool {
    let Some((_, authority)) = s.split_once("://") else {
        return false;
    };
    !authority.starts_with(['/', '?', '#']) && Url::parse(s).is_ok_and(|url| url.host().is_some())
}
