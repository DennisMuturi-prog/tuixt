//! Built-in lightweight, zero-dependency `.env` syntax highlighter.
//!
//! Uses a windowed line scanner with a bounded lookback so multiline quoted
//! values starting slightly above the viewport highlight accurately without
//! scanning entire large files.

use std::{ops::Range, rc::Rc};

use ratatui::style::Style;

use crate::{
    render::IndexedStyleLayer,
    text::{TextSource, TextStyleSpan},
    theme::style_for_capture,
};

/// Maximum number of lines scanned before the requested range so multiline
/// quoted values starting above the viewport retain state without scanning
/// whole large files.
const LOOKBACK_LINES: usize = 64;

/// Caps nested `${VAR:-${OTHER}}` recursion on adversarial input.
const MAX_INTERPOLATION_DEPTH: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenKind {
    Comment,
    Keyword,
    Key,
    Operator,
    String,
    Escape,
    InterpolationPunct,
    InterpolationVar,
    Number,
    Boolean,
}

impl TokenKind {
    fn style(self) -> Style {
        match self {
            Self::Comment => style_for_capture("comment"),
            Self::Keyword => style_for_capture("keyword"),
            Self::Key => style_for_capture("property"),
            Self::Operator => style_for_capture("operator"),
            Self::String => style_for_capture("string"),
            Self::Escape => style_for_capture("escape"),
            Self::InterpolationPunct => style_for_capture("punctuation.special"),
            Self::InterpolationVar => style_for_capture("variable.builtin"),
            Self::Number => style_for_capture("number"),
            Self::Boolean => style_for_capture("constant.builtin"),
        }
    }
}

/// Computes syntax highlight spans for a `.env` document over `query_range`.
#[must_use]
pub(super) fn highlight_range(
    text: &dyn TextSource,
    query_range: Range<usize>,
) -> Rc<IndexedStyleLayer> {
    let total_len = text.len();
    let query_start = query_range.start.min(total_len);
    let query_end = query_range.end.min(total_len);
    if query_start >= query_end {
        return Rc::new(IndexedStyleLayer::default());
    }

    let (first_line, _) = text.line_and_offset_at(query_start);
    let (last_line, _) = text.line_and_offset_at(query_end.saturating_sub(1));
    let scan_start_line = first_line.saturating_sub(LOOKBACK_LINES);
    let scan_start_byte = text.line_start(scan_start_line);
    let scan_end_byte = text.line_end(last_line);

    let mut buf = String::with_capacity(scan_end_byte.saturating_sub(scan_start_byte));
    text.copy_range(scan_start_byte, scan_end_byte, &mut buf);

    let mut spans = Vec::with_capacity(query_end.saturating_sub(query_start) / 6);
    scan_dotenv(&buf, scan_start_byte, |range, kind| {
        if range.start < range.end && range.end > query_start && range.start < query_end {
            spans.push(TextStyleSpan::new(range, kind.style()));
        }
    });

    spans.sort_by(|a, b| {
        a.range
            .start
            .cmp(&b.range.start)
            .then_with(|| b.range.end.cmp(&a.range.end))
    });
    Rc::new(IndexedStyleLayer::from_spans(spans))
}

/// Returns `true` if the byte immediately before `byte_offset` lies in a `.env`
/// comment or quoted string literal.
#[must_use]
pub(super) fn is_in_comment_or_string(text: &dyn TextSource, byte_offset: usize) -> bool {
    if text.is_empty() || byte_offset == 0 {
        return false;
    }
    let probe = byte_offset - 1;
    if probe >= text.len() {
        return false;
    }

    let (probe_line, _) = text.line_and_offset_at(probe);
    let scan_start_line = probe_line.saturating_sub(LOOKBACK_LINES);
    let scan_start_byte = text.line_start(scan_start_line);
    let scan_end_byte = text.line_end(probe_line);

    let mut buf = String::with_capacity(scan_end_byte.saturating_sub(scan_start_byte));
    text.copy_range(scan_start_byte, scan_end_byte, &mut buf);

    let mut in_comment_or_string = false;
    scan_dotenv(&buf, scan_start_byte, |range, kind| {
        if matches!(kind, TokenKind::Comment | TokenKind::String)
            && range.start <= probe
            && probe < range.end
        {
            in_comment_or_string = true;
        }
    });
    in_comment_or_string
}

#[inline]
const fn is_hspace(b: u8) -> bool {
    matches!(b, b' ' | b'\t')
}

#[inline]
const fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

#[inline]
const fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[inline]
const fn is_key_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')
}

fn skip_hspace(bytes: &[u8], mut i: usize) -> usize {
    while bytes.get(i).is_some_and(|&b| is_hspace(b)) {
        i += 1;
    }
    i
}

fn find_line_content_end(bytes: &[u8], mut i: usize) -> usize {
    while bytes.get(i).is_some_and(|&b| b != b'\n' && b != b'\r') {
        i += 1;
    }
    i
}

fn advance_past_newline(bytes: &[u8], line_end: usize) -> usize {
    match bytes.get(line_end) {
        Some(&b'\r') if bytes.get(line_end + 1) == Some(&b'\n') => line_end + 2,
        Some(&b'\r' | &b'\n') => line_end + 1,
        _ => line_end,
    }
}

fn is_dotenv_boolean(s: &str) -> bool {
    s.eq_ignore_ascii_case("true") || s.eq_ignore_ascii_case("false")
}

fn is_dotenv_number(s: &str) -> bool {
    let s = s.strip_prefix(['+', '-']).unwrap_or(s);
    if s.is_empty() {
        return false;
    }
    match s.split_once('.') {
        Some((int_part, frac_part)) => {
            !int_part.is_empty()
                && !frac_part.is_empty()
                && int_part.bytes().all(|b| b.is_ascii_digit())
                && frac_part.bytes().all(|b| b.is_ascii_digit())
        }
        None => s.bytes().all(|b| b.is_ascii_digit()),
    }
}

/// Inspects a backslash escape starting at `backslash_idx` within `slice`.
///
/// Returns `Some((byte_len, should_highlight))` on valid UTF-8 boundaries,
/// or `None` when the backslash is at EOF or precedes a line break.
fn escape_len_at(slice: &str, backslash_idx: usize) -> Option<(usize, bool)> {
    let bytes = slice.as_bytes();
    if bytes.get(backslash_idx) != Some(&b'\\') {
        return None;
    }
    let next_idx = backslash_idx + 1;
    let next_ch = slice.get(next_idx..)?.chars().next()?;
    if matches!(next_ch, '\n' | '\r') {
        return None;
    }
    if next_ch == 'x'
        && bytes
            .get(next_idx + 1..next_idx + 3)
            .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
    {
        return Some((4, true));
    }
    if next_ch == 'u'
        && bytes
            .get(next_idx + 1..next_idx + 5)
            .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
    {
        return Some((6, true));
    }
    let known = matches!(
        next_ch,
        'n' | 'r' | 't' | '"' | '\\' | '$' | '\'' | '`' | '0' | 'b' | 'f' | 'v' | 'a' | 'e'
    );
    Some((1 + next_ch.len_utf8(), known))
}

fn find_matching_close_brace(
    slice: &str,
    start: usize,
    limit: usize,
    stop_quote: Option<u8>,
    allow_escapes: bool,
) -> Option<usize> {
    let bytes = slice.as_bytes();
    let mut i = start;
    let mut depth = 1usize;
    while i < limit {
        let Some(&b) = bytes.get(i) else {
            break;
        };
        if matches!(b, b'\n' | b'\r') {
            return None;
        }
        if allow_escapes && b == b'\\' {
            if let Some((len, _)) = escape_len_at(slice, i)
                && i + len <= limit
            {
                i += len;
                continue;
            }
            i += 1;
            continue;
        }
        if stop_quote == Some(b) {
            return None;
        }
        if b == b'{' {
            depth += 1;
        } else if b == b'}' {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

#[derive(Clone, Copy)]
struct InlineScanConfig {
    limit: usize,
    stop_quote: Option<u8>,
    allow_escapes: bool,
    base: usize,
}

fn scan_interpolation<F>(
    slice: &str,
    dollar_idx: usize,
    cfg: InlineScanConfig,
    depth: usize,
    emit: &mut F,
) -> Option<usize>
where
    F: FnMut(Range<usize>, TokenKind),
{
    if depth >= MAX_INTERPOLATION_DEPTH {
        return None;
    }
    let bytes = slice.as_bytes();
    if bytes.get(dollar_idx) != Some(&b'$') {
        return None;
    }
    let next_idx = dollar_idx + 1;
    if next_idx >= cfg.limit {
        return None;
    }

    if bytes.get(next_idx) == Some(&b'{') {
        let var_start = dollar_idx + 2;
        if var_start >= cfg.limit || !bytes.get(var_start).is_some_and(|&b| is_ident_start(b)) {
            return None;
        }
        let mut var_end = var_start + 1;
        while var_end < cfg.limit && bytes.get(var_end).is_some_and(|&b| is_ident_continue(b)) {
            var_end += 1;
        }
        if var_end >= cfg.limit {
            return None;
        }
        let &after_var = bytes.get(var_end)?;
        if after_var == b'}' {
            emit(
                cfg.base + dollar_idx..cfg.base + var_start,
                TokenKind::InterpolationPunct,
            );
            emit(
                cfg.base + var_start..cfg.base + var_end,
                TokenKind::InterpolationVar,
            );
            emit(
                cfg.base + var_end..cfg.base + var_end + 1,
                TokenKind::InterpolationPunct,
            );
            return Some(var_end + 1);
        }
        let op_len = if after_var == b':'
            && var_end + 1 < cfg.limit
            && bytes
                .get(var_end + 1)
                .is_some_and(|&n| matches!(n, b'-' | b'=' | b'+' | b'?'))
        {
            2
        } else if matches!(after_var, b'-' | b'=' | b'+' | b'?') {
            1
        } else {
            return None;
        };
        let fallback_start = var_end + op_len;
        let close_brace = find_matching_close_brace(
            slice,
            fallback_start,
            cfg.limit,
            cfg.stop_quote,
            cfg.allow_escapes,
        )?;
        emit(
            cfg.base + dollar_idx..cfg.base + var_start,
            TokenKind::InterpolationPunct,
        );
        emit(
            cfg.base + var_start..cfg.base + var_end,
            TokenKind::InterpolationVar,
        );
        emit(
            cfg.base + var_end..cfg.base + fallback_start,
            TokenKind::Operator,
        );
        scan_inline_segment(
            slice,
            fallback_start,
            InlineScanConfig {
                limit: close_brace,
                ..cfg
            },
            depth + 1,
            emit,
        );
        emit(
            cfg.base + close_brace..cfg.base + close_brace + 1,
            TokenKind::InterpolationPunct,
        );
        return Some(close_brace + 1);
    }

    if bytes.get(next_idx).is_some_and(|&b| is_ident_start(b)) {
        let var_start = next_idx;
        let mut var_end = var_start + 1;
        while var_end < cfg.limit && bytes.get(var_end).is_some_and(|&b| is_ident_continue(b)) {
            var_end += 1;
        }
        emit(
            cfg.base + dollar_idx..cfg.base + var_start,
            TokenKind::InterpolationPunct,
        );
        emit(
            cfg.base + var_start..cfg.base + var_end,
            TokenKind::InterpolationVar,
        );
        return Some(var_end);
    }

    None
}

fn scan_inline_segment<F>(
    slice: &str,
    start: usize,
    cfg: InlineScanConfig,
    depth: usize,
    emit: &mut F,
) where
    F: FnMut(Range<usize>, TokenKind),
{
    let bytes = slice.as_bytes();
    let mut i = start;
    while i < cfg.limit {
        let Some(&b) = bytes.get(i) else {
            break;
        };
        if cfg.allow_escapes && b == b'\\' {
            if let Some((len, highlight)) = escape_len_at(slice, i)
                && i + len <= cfg.limit
            {
                if highlight {
                    emit(cfg.base + i..cfg.base + i + len, TokenKind::Escape);
                }
                i += len;
                continue;
            }
            i += 1;
            continue;
        }
        if b == b'$'
            && let Some(next) = scan_interpolation(slice, i, cfg, depth, emit)
        {
            i = next;
            continue;
        }
        i += 1;
    }
}

fn scan_quoted_value<F>(
    slice: &str,
    quote_start: usize,
    quote_byte: u8,
    base: usize,
    emit: &mut F,
) -> usize
where
    F: FnMut(Range<usize>, TokenKind),
{
    let bytes = slice.as_bytes();
    let mut i = quote_start + 1;
    let mut str_end = bytes.len();

    match quote_byte {
        b'\'' => {
            while let Some(&b) = bytes.get(i) {
                if b == b'\'' {
                    str_end = i + 1;
                    break;
                }
                i += 1;
            }
        }
        b'"' => {
            let cfg = InlineScanConfig {
                limit: bytes.len(),
                stop_quote: Some(b'"'),
                allow_escapes: true,
                base,
            };
            while let Some(&b) = bytes.get(i) {
                if b == b'"' {
                    str_end = i + 1;
                    break;
                }
                if b == b'\\' {
                    if let Some((len, highlight)) = escape_len_at(slice, i) {
                        if highlight {
                            emit(base + i..base + i + len, TokenKind::Escape);
                        }
                        i += len;
                        continue;
                    }
                    i += 1;
                    continue;
                }
                if b == b'$'
                    && let Some(next) = scan_interpolation(slice, i, cfg, 0, emit)
                {
                    i = next;
                    continue;
                }
                i += 1;
            }
        }
        b'`' => {
            let cfg = InlineScanConfig {
                limit: bytes.len(),
                stop_quote: Some(b'`'),
                allow_escapes: false,
                base,
            };
            while let Some(&b) = bytes.get(i) {
                if b == b'`' {
                    str_end = i + 1;
                    break;
                }
                if b == b'$'
                    && let Some(next) = scan_interpolation(slice, i, cfg, 0, emit)
                {
                    i = next;
                    continue;
                }
                i += 1;
            }
        }
        _ => return quote_start,
    }

    emit(base + quote_start..base + str_end, TokenKind::String);
    str_end
}

fn find_inline_comment(bytes: &[u8], start: usize, end: usize) -> Option<usize> {
    let mut i = start;
    let mut brace_depth = 0usize;
    while i < end {
        let Some(&b) = bytes.get(i) else {
            break;
        };
        if b == b'$'
            && bytes.get(i + 1) == Some(&b'{')
            && bytes
                .get(i + 2..end)
                .is_some_and(|rest| rest.contains(&b'}'))
        {
            brace_depth += 1;
            i += 2;
            continue;
        }
        if b == b'}' && brace_depth > 0 {
            brace_depth -= 1;
        } else if b == b'#'
            && brace_depth == 0
            && i > start
            && bytes.get(i - 1).is_some_and(|&prev| is_hspace(prev))
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn scan_dotenv<F>(slice: &str, base: usize, mut emit: F)
where
    F: FnMut(Range<usize>, TokenKind),
{
    let bytes = slice.as_bytes();
    let mut pos = 0usize;

    while pos < bytes.len() {
        let trimmed_start = skip_hspace(bytes, pos);
        let Some(&first) = bytes.get(trimmed_start) else {
            break;
        };
        if matches!(first, b'\n' | b'\r') {
            pos = advance_past_newline(bytes, trimmed_start);
            continue;
        }
        if first == b'#' {
            let line_end = find_line_content_end(bytes, trimmed_start);
            emit(base + trimmed_start..base + line_end, TokenKind::Comment);
            pos = advance_past_newline(bytes, line_end);
            continue;
        }

        // Optional leading `export` keyword followed by horizontal whitespace.
        let (export_range, key_start) = if slice
            .get(trimmed_start..)
            .is_some_and(|rest| rest.starts_with("export"))
            && bytes
                .get(trimmed_start + "export".len())
                .is_some_and(|&b| is_hspace(b))
        {
            let kw_end = trimmed_start + "export".len();
            let after_kw = skip_hspace(bytes, kw_end);
            (Some(trimmed_start..kw_end), after_kw)
        } else {
            (None, trimmed_start)
        };

        // Parse variable key followed by optional horizontal whitespace and `=`.
        let key_end = if bytes.get(key_start).is_some_and(|&b| is_ident_start(b)) {
            let mut end = key_start + 1;
            while bytes.get(end).is_some_and(|&b| is_key_continue(b)) {
                end += 1;
            }
            end
        } else {
            let line_end = find_line_content_end(bytes, trimmed_start);
            pos = advance_past_newline(bytes, line_end);
            continue;
        };

        let eq_pos = skip_hspace(bytes, key_end);
        if bytes.get(eq_pos) != Some(&b'=') {
            let line_end = find_line_content_end(bytes, trimmed_start);
            pos = advance_past_newline(bytes, line_end);
            continue;
        }

        if let Some(kw) = export_range {
            emit(base + kw.start..base + kw.end, TokenKind::Keyword);
        }
        emit(base + key_start..base + key_end, TokenKind::Key);
        emit(base + eq_pos..base + eq_pos + 1, TokenKind::Operator);

        let after_eq = eq_pos + 1;
        let val_start = skip_hspace(bytes, after_eq);
        let had_hspace_before_val = val_start > after_eq;

        let Some(&val_first) = bytes.get(val_start) else {
            break;
        };
        if matches!(val_first, b'\n' | b'\r') {
            pos = advance_past_newline(bytes, val_start);
            continue;
        }
        if val_first == b'#' && had_hspace_before_val {
            let line_end = find_line_content_end(bytes, val_start);
            emit(base + val_start..base + line_end, TokenKind::Comment);
            pos = advance_past_newline(bytes, line_end);
            continue;
        }

        if matches!(val_first, b'"' | b'\'' | b'`') {
            let after_quote = scan_quoted_value(slice, val_start, val_first, base, &mut emit);
            if after_quote >= bytes.len() {
                break;
            }
            let line_end = find_line_content_end(bytes, after_quote);
            let after_ws = skip_hspace(bytes, after_quote);
            if bytes.get(after_ws) == Some(&b'#') {
                emit(base + after_ws..base + line_end, TokenKind::Comment);
            } else if let Some(comment_start) = find_inline_comment(bytes, after_ws, line_end) {
                emit(base + comment_start..base + line_end, TokenKind::Comment);
            }
            pos = advance_past_newline(bytes, line_end);
            continue;
        }

        // Unquoted value on a single line.
        let line_end = find_line_content_end(bytes, val_start);
        let comment_start = find_inline_comment(bytes, val_start, line_end);
        let raw_val_end = comment_start.unwrap_or(line_end);
        let mut val_end = raw_val_end;
        while val_end > val_start && bytes.get(val_end - 1).is_some_and(|&b| is_hspace(b)) {
            val_end -= 1;
        }

        if let Some(val_str) = slice.get(val_start..val_end) {
            if is_dotenv_boolean(val_str) {
                emit(base + val_start..base + val_end, TokenKind::Boolean);
            } else if is_dotenv_number(val_str) {
                emit(base + val_start..base + val_end, TokenKind::Number);
            } else {
                scan_inline_segment(
                    slice,
                    val_start,
                    InlineScanConfig {
                        limit: val_end,
                        stop_quote: None,
                        allow_escapes: false,
                        base,
                    },
                    0,
                    &mut emit,
                );
            }
        }

        if let Some(c_start) = comment_start {
            emit(base + c_start..base + line_end, TokenKind::Comment);
        }
        pos = advance_past_newline(bytes, line_end);
    }
}
