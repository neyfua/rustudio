//! Script editor tabs: Luau syntax highlighting, line numbers and a live
//! compile check that underlines the line of the first syntax error.

use std::collections::HashMap;
use std::sync::Arc;
use rustudio_core::time::{Duration, Instant};

use egui::text::{LayoutJob, TextFormat};
use egui::{Color32, FontId, RichText, Stroke};
use rbx_dom_weak::types::{Ref, Variant};

use crate::app::Editor;

pub mod analysis;
mod autocomplete;
pub mod color_swatches;
pub mod decor;
pub mod edit_ops;
mod indent;
mod pairs;
pub mod snippets;
use rustudio_engine::runtime;
use rustudio_engine::theme;

const KEYWORDS: &[&str] = &[
    "and", "break", "continue", "do", "else", "elseif", "end", "for",
    "function", "if", "in", "local", "not", "or", "repeat", "return", "then",
    "until", "while",
];

const BOOL_NIL: &[&str] = &["true", "false", "nil"];

const TYPE_KEYWORDS: &[&str] = &["type", "export"];

const GLOBALS: &[&str] = &[
    "game",
    "workspace",
    "Workspace",
    "script",
    "Instance",
    "Vector3",
    "Vector2",
    "CFrame",
    "Color3",
    "BrickColor",
    "UDim",
    "UDim2",
    "Enum",
    "task",
    "print",
    "warn",
    "error",
    "require",
    "typeof",
    "type",
    "math",
    "string",
    "table",
    "pcall",
    "xpcall",
    "pairs",
    "ipairs",
    "next",
    "select",
    "tostring",
    "tonumber",
    "setmetatable",
    "getmetatable",
    "assert",
    "wait",
    "spawn",
    "delay",
    "tick",
    "time",
    "coroutine",
    "buffer",
    "vector",
    "bit32",
    "utf8",
    "os",
    "debug",
    "self",
    "shared",
    "_G",
    "rawget",
    "rawset",
    "rawequal",
    "unpack",
];

fn prev_sig_tok<'a>(src: &'a str, out: &[(std::ops::Range<usize>, Tok)]) -> Option<(&'a str, Tok)> {
    for (r, t) in out.iter().rev() {
        if *t == Tok::Comment {
            continue;
        }
        let s = &src[r.clone()];
        if *t == Tok::Plain && s.trim().is_empty() {
            continue;
        }
        return Some((s, *t));
    }
    None
}

/// Returns `true` when `const` at `..end` is used as Luau's contextual
/// declaration keyword (`const x = ...`, `const function f()`, `export const ...`,
/// `if const x = ...`, `while const x = ...`) rather than as an identifier.
fn is_const_keyword(src: &str, out: &[(std::ops::Range<usize>, Tok)], end: usize) -> bool {
    if let Some((prev, _)) = prev_sig_tok(src, out) {
        if matches!(
            prev,
            "." | ":" | "=" | "," | "(" | "[" | "{" | "+" | "-" | "*" | "/" | "%" | "^" | "#"
                | "~" | "<" | ">" | "return" | "not" | "and" | "or" | "local" | "function"
                | "for" | "until" | "in" | "const"
        ) {
            return false;
        }
    }
    let b = src.as_bytes();
    let mut n = end;
    while n < b.len() && matches!(b[n], b' ' | b'\t') {
        n += 1;
    }
    if n >= b.len() || !(b[n].is_ascii_alphabetic() || b[n] == b'_') {
        return false;
    }
    let ns = n;
    while n < b.len() && (b[n].is_ascii_alphanumeric() || b[n] == b'_') {
        n += 1;
    }
    let next_word = &src[ns..n];
    if next_word == "function" {
        return true;
    }
    !matches!(
        next_word,
        "and" | "break" | "do" | "else" | "elseif" | "end" | "false" | "for"
            | "if" | "in" | "local" | "nil" | "not" | "or" | "repeat" | "return"
            | "then" | "true" | "until" | "while"
    )
}

fn scan_backtick_coarse(
    src: &str,
    mut i: usize,
    seg_start: usize,
    out: &mut Vec<(std::ops::Range<usize>, Tok)>,
    interp_depths: &mut Vec<usize>,
) -> usize {
    let b = src.as_bytes();
    while i < b.len() && b[i] != b'`' && b[i] != b'\n' {
        if b[i] == b'\\' && i + 1 < b.len() && b[i + 1] != b'\n' {
            let next_len = src[i + 1..].chars().next().map_or(0, char::len_utf8);
            i += 1 + next_len;
        } else if b[i] == b'{' {
            if i > seg_start {
                out.push((seg_start..i, Tok::Str));
            }
            out.push((i..i + 1, Tok::Op));
            interp_depths.push(0);
            return i + 1;
        } else {
            i += 1;
        }
    }
    if i < b.len() && b[i] == b'`' {
        i += 1;
    }
    if i > seg_start {
        out.push((seg_start..i, Tok::Str));
    }
    i
}

fn scan_backtick_highlight(
    src: &str,
    mut i: usize,
    mut seg_start: usize,
    out: &mut Vec<(std::ops::Range<usize>, Tok)>,
    interp_depths: &mut Vec<usize>,
) -> usize {
    let b = src.as_bytes();
    while i < b.len() && b[i] != b'`' && b[i] != b'\n' {
        if b[i] == b'\\' && i + 1 < b.len() && b[i + 1] != b'\n' {
            if i > seg_start {
                out.push((seg_start..i, Tok::Str));
            }
            let esc_start = i;
            let esc_end = match b[i + 1] {
                b'x' => (i + 4).min(b.len()),
                b'u' if b.get(i + 2) == Some(&b'{') => src[i + 3..]
                    .find('}')
                    .map(|p| (i + 3 + p + 1).min(b.len()))
                    .unwrap_or((i + 2).min(b.len())),
                d if d.is_ascii_digit() => {
                    let mut k = i + 2;
                    while k < b.len() && k < i + 4 && b[k].is_ascii_digit() {
                        k += 1;
                    }
                    k
                }
                _ => {
                    let next_len = src[i + 1..].chars().next().map_or(1, char::len_utf8);
                    (i + 1 + next_len).min(b.len())
                }
            };
            let esc_end = snap_char_boundary(src, esc_end);
            out.push((esc_start..esc_end, Tok::StringEscape));
            i = esc_end;
            seg_start = i;
        } else if b[i] == b'{' {
            if i > seg_start {
                out.push((seg_start..i, Tok::Str));
            }
            out.push((i..i + 1, Tok::Bracket));
            interp_depths.push(0);
            return i + 1;
        } else {
            i += 1;
        }
    }
    if i < b.len() && b[i] == b'`' {
        i += 1;
    }
    if i > seg_start {
        out.push((seg_start..i, Tok::Str));
    }
    i
}


#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tok {
    Plain,
    Keyword,
    BoolNil,
    TypeKeyword,
    Global,
    FunctionCall,
    MethodCall,
    Property,
    SelfVar,
    Str,
    StringEscape,
    Num,
    Comment,
    Op,
    Bracket,
    TypeAnnotation,
}

/// Coarse syntactic tokenizer for `indent`, `pairs`, `decor`, `autocomplete`, and `analysis`.
/// Keeps string literals intact as single `Tok::Str` spans (splitting backtick
/// interpolated strings around `{...}` expressions) and uses coarse
/// `Keyword`/`Op`/`Plain`/`Global`.
fn tokenize(src: &str) -> Vec<(std::ops::Range<usize>, Tok)> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut interp_depths: Vec<usize> = Vec::new();
    let long_bracket = |at: usize| -> Option<usize> {
        if b.get(at) != Some(&b'[') {
            return None;
        }
        let mut j = at + 1;
        let mut level = 0;
        while b.get(j) == Some(&b'=') {
            level += 1;
            j += 1;
        }
        if b.get(j) != Some(&b'[') {
            return None;
        }
        let close: String = format!("]{}]", "=".repeat(level));
        Some(
            src[j + 1..]
                .find(&close)
                .map(|p| j + 1 + p + close.len())
                .unwrap_or(src.len()),
        )
    };
    while i < b.len() {
        let c = b[i];
        let start = i;
        if c == b'-' && b.get(i + 1) == Some(&b'-') {
            i = long_bracket(i + 2)
                .unwrap_or_else(|| src[i..].find('\n').map(|p| i + p).unwrap_or(src.len()));
            out.push((start..i, Tok::Comment));
        } else if c == b'`' {
            i = scan_backtick_coarse(src, i + 1, start, &mut out, &mut interp_depths);
        } else if c == b'"' || c == b'\'' {
            i += 1;
            while i < b.len() && b[i] != c && b[i] != b'\n' {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            i = (i + 1).min(b.len());
            out.push((start..i, Tok::Str));
        } else if let Some(end) = (c == b'[').then(|| long_bracket(i)).flatten() {
            i = end;
            out.push((start..i, Tok::Str));
        } else if c.is_ascii_digit()
            || (c == b'.' && b.get(i + 1).is_some_and(|d| d.is_ascii_digit()))
        {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'.' || b[i] == b'_') {
                i += 1;
            }
            out.push((start..i, Tok::Num));
        } else if c.is_ascii_alphabetic() || c == b'_' {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            let word = &src[start..i];
            let after_dot = start > 0 && (b[start - 1] == b'.' || b[start - 1] == b':');
            let is_contextual_kw = matches!(word, "continue" | "type" | "export");
            let next_non_ws = {
                let mut k = i;
                while k < b.len() && matches!(b[k], b' ' | b'\t') {
                    k += 1;
                }
                b.get(k).copied()
            };
            let t = if word == "const" && !after_dot && is_const_keyword(src, &out, i) {
                Tok::Keyword
            } else if word == "type" && !after_dot && next_non_ws == Some(b'(') {
                Tok::Global
            } else if is_contextual_kw && after_dot {
                Tok::Plain
            } else if KEYWORDS.contains(&word) || BOOL_NIL.contains(&word) || TYPE_KEYWORDS.contains(&word) {
                Tok::Keyword
            } else if GLOBALS.contains(&word) && !after_dot {
                Tok::Global
            } else {
                Tok::Plain
            };
            out.push((start..i, t));
        } else if c == b'{' {
            if let Some(d) = interp_depths.last_mut() {
                *d += 1;
            }
            i += 1;
            out.push((start..i, Tok::Op));
        } else if c == b'}' {
            i += 1;
            out.push((start..i, Tok::Op));
            if let Some(d) = interp_depths.last_mut() {
                if *d > 0 {
                    *d -= 1;
                } else {
                    interp_depths.pop();
                    i = scan_backtick_coarse(src, i, i, &mut out, &mut interp_depths);
                }
            }
        } else if c.is_ascii_punctuation() {
            i += 1;
            out.push((start..i, Tok::Op));
        } else {
            i += 1;
            while i < b.len() && !src.is_char_boundary(i) {
                i += 1;
            }
            out.push((start..i, Tok::Plain));
        }
    }
    out
}

/// Fine-grained Luau syntax highlighting tokenizer emitting all 16 [`Tok`] kinds
/// (including `BoolNil`, `TypeKeyword`, `FunctionCall`, `MethodCall`, `Property`,
/// `SelfVar`, `StringEscape`, `Bracket`, and `TypeAnnotation`).
fn tokenize_highlight(src: &str) -> Vec<(std::ops::Range<usize>, Tok)> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut interp_depths: Vec<usize> = Vec::new();
    // `[[ ... ]]` / `[==[ ... ]==]` long brackets; returns the end index.
    let long_bracket = |at: usize| -> Option<usize> {
        if b.get(at) != Some(&b'[') {
            return None;
        }
        let mut j = at + 1;
        let mut level = 0;
        while b.get(j) == Some(&b'=') {
            level += 1;
            j += 1;
        }
        if b.get(j) != Some(&b'[') {
            return None;
        }
        let close: String = format!("]{}]", "=".repeat(level));
        Some(
            src[j + 1..]
                .find(&close)
                .map(|p| j + 1 + p + close.len())
                .unwrap_or(src.len()),
        )
    };
    let next_non_ws = |mut at: usize| -> Option<u8> {
        while at < b.len() && (b[at] == b' ' || b[at] == b'\t') {
            at += 1;
        }
        b.get(at).copied()
    };
    let prev_non_ws_pos = |mut at: usize| -> Option<usize> {
        while at > 0 && (b[at - 1] == b' ' || b[at - 1] == b'\t') {
            at -= 1;
        }
        (at > 0).then(|| at - 1)
    };

    while i < b.len() {
        let c = b[i];
        let start = i;
        if c == b'-' && b.get(i + 1) == Some(&b'-') {
            i = long_bracket(i + 2)
                .unwrap_or_else(|| src[i..].find('\n').map(|p| i + p).unwrap_or(src.len()));
            out.push((start..i, Tok::Comment));
        } else if c == b'`' {
            i = scan_backtick_highlight(src, i + 1, start, &mut out, &mut interp_depths);
        } else if c == b'"' || c == b'\'' {
            let quote = c;
            let mut seg_start = i;
            i += 1;
            while i < b.len() && b[i] != quote && b[i] != b'\n' {
                if b[i] == b'\\' && i + 1 < b.len() && b[i + 1] != b'\n' {
                    if i > seg_start {
                        out.push((seg_start..i, Tok::Str));
                    }
                    let esc_start = i;
                    let esc_end = match b[i + 1] {
                        b'x' => (i + 4).min(b.len()),
                        b'u' if b.get(i + 2) == Some(&b'{') => src[i + 3..]
                            .find('}')
                            .map(|p| (i + 3 + p + 1).min(b.len()))
                            .unwrap_or((i + 2).min(b.len())),
                        d if d.is_ascii_digit() => {
                            let mut k = i + 2;
                            while k < b.len() && k < i + 4 && b[k].is_ascii_digit() {
                                k += 1;
                            }
                            k
                        }
                        _ => (i + 2).min(b.len()),
                    };
                    let esc_end = snap_char_boundary(src, esc_end);
                    out.push((esc_start..esc_end, Tok::StringEscape));
                    i = esc_end;
                    seg_start = i;
                } else {
                    i += 1;
                }
            }
            if i < b.len() && b[i] == quote {
                i += 1;
            }
            if i > seg_start {
                out.push((seg_start..i, Tok::Str));
            }
        } else if let Some(end) = (c == b'[').then(|| long_bracket(i)).flatten() {
            i = end;
            out.push((start..i, Tok::Str));
        } else if c.is_ascii_digit()
            || (c == b'.' && b.get(i + 1).is_some_and(|d| d.is_ascii_digit()))
        {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'.' || b[i] == b'_') {
                i += 1;
            }
            out.push((start..i, Tok::Num));
        } else if c.is_ascii_alphabetic() || c == b'_' {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            let word = &src[start..i];
            let prev_byte = if start > 0 { Some(b[start - 1]) } else { None };
            let after_dot = prev_byte == Some(b'.');
            let after_colon_direct = prev_byte == Some(b':');
            let after_dot_or_colon = after_dot || after_colon_direct;
            let after_at = prev_byte == Some(b'@');
            let next_b = next_non_ws(i);
            let is_call = matches!(next_b, Some(b'('));
            let is_lua_call = matches!(next_b, Some(b'(' | b'{' | b'"' | b'\''));
            let after_type_sep = prev_non_ws_pos(start).is_some_and(|p| {
                (b[p] == b':' && !is_lua_call)
                    || (b[p] == b'>' && p > 0 && b[p - 1] == b'-')
            });

            let t = if after_at {
                Tok::TypeKeyword
            } else if word == "const" && !after_dot_or_colon && is_const_keyword(src, &out, i) {
                Tok::Keyword
            } else if KEYWORDS.contains(&word) && !(word == "continue" && after_dot_or_colon) {
                Tok::Keyword
            } else if BOOL_NIL.contains(&word) && !after_dot_or_colon {
                Tok::BoolNil
            } else if TYPE_KEYWORDS.contains(&word) && !after_dot_or_colon && !(word == "type" && is_call) {
                Tok::TypeKeyword
            } else if word == "self" && !after_dot_or_colon {
                Tok::SelfVar
            } else if after_colon_direct && is_lua_call {
                Tok::MethodCall
            } else if after_type_sep && !after_dot {
                Tok::TypeAnnotation
            } else if after_dot {
                if is_call {
                    Tok::FunctionCall
                } else {
                    Tok::Property
                }
            } else if GLOBALS.contains(&word) {
                Tok::Global
            } else if is_call {
                Tok::FunctionCall
            } else {
                Tok::Plain
            };
            out.push((start..i, t));
        } else if c == b'{' {
            if let Some(d) = interp_depths.last_mut() {
                *d += 1;
            }
            i += 1;
            out.push((start..i, Tok::Bracket));
        } else if c == b'}' {
            i += 1;
            out.push((start..i, Tok::Bracket));
            if let Some(d) = interp_depths.last_mut() {
                if *d > 0 {
                    *d -= 1;
                } else {
                    interp_depths.pop();
                    i = scan_backtick_highlight(src, i, i, &mut out, &mut interp_depths);
                }
            }
        } else if matches!(c, b'(' | b')' | b'[' | b']') {
            i += 1;
            out.push((start..i, Tok::Bracket));
        } else if c.is_ascii_punctuation() {
            i += 1;
            out.push((start..i, Tok::Op));
        } else {
            // Whitespace and anything else (including multi-byte UTF-8).
            i += 1;
            while i < b.len() && !src.is_char_boundary(i) {
                i += 1;
            }
            out.push((start..i, Tok::Plain));
        }
    }
    out
}

/// Byte start offsets of each 1-based line in `src`.
fn line_starts(src: &str) -> Vec<usize> {
    let mut starts = vec![0];
    for (i, b) in src.bytes().enumerate() {
        if b == b'\n' {
            starts.push(i + 1);
        }
    }
    starts
}

/// Byte range of a 1-based line (excluding trailing `\n` / `\r`).
fn line_range_from(src: &str, starts: &[usize], line: usize) -> Option<std::ops::Range<usize>> {
    let idx = line.checked_sub(1)?;
    let start = *starts.get(idx)?;
    let mut end = starts
        .get(idx + 1)
        .map_or(src.len(), |next| next.saturating_sub(1));
    if end > start && src.as_bytes()[end - 1] == b'\r' {
        end -= 1;
    }
    Some(start..end)
}

/// Clamp a byte index inside `src` to a valid UTF-8 char boundary.
fn snap_char_boundary(src: &str, mut pos: usize) -> usize {
    pos = pos.min(src.len());
    while pos > 0 && !src.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

/// Resolve a `ScriptDiag` to a highlighted byte span in `src`.
fn diag_span(src: &str, starts: &[usize], d: &runtime::ScriptDiag) -> Option<std::ops::Range<usize>> {
    let lr = line_range_from(src, starts, d.line)?;
    let begin = snap_char_boundary(src, (lr.start + d.col.saturating_sub(1)).min(lr.end));
    let end = if d.end_line == d.line && d.end_col > d.col {
        snap_char_boundary(src, (lr.start + d.end_col.saturating_sub(1)).min(lr.end))
    } else if d.end_line > d.line {
        line_range_from(src, starts, d.end_line)
            .map(|er| snap_char_boundary(src, (er.start + d.end_col.saturating_sub(1)).min(er.end)))
            .unwrap_or(lr.end)
    } else {
        begin
    };
    if end > begin {
        return Some(begin..end);
    }
    // Zero-width span (e.g. "expected X at end of line"): underline the line's
    // non-whitespace code range rather than leading indentation.
    let line_str = &src[lr.clone()];
    let lead = line_str.len() - line_str.trim_start_matches([' ', '\t']).len();
    let trail = line_str.len() - line_str.trim_end_matches([' ', '\t']).len();
    let a = lr.start + lead;
    let z = lr.end.saturating_sub(trail);
    if z > a {
        Some(a..z)
    } else if lr.end > lr.start {
        Some(lr)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy)]
struct ResolvedTokenStyle {
    color: Color32,
    italic: bool,
    bold: bool,
    underline: bool,
}

impl ResolvedTokenStyle {
    fn from_addon(s: rustudio_addons::TokenStyle) -> Self {
        Self {
            color: crate::addons::rgba_to_color32(s.color),
            italic: s.italic,
            bold: s.bold,
            underline: s.underline,
        }
    }

    const fn plain(color: Color32) -> Self {
        Self {
            color,
            italic: false,
            bold: false,
            underline: false,
        }
    }

    const fn italic(color: Color32) -> Self {
        Self {
            color,
            italic: true,
            bold: false,
            underline: false,
        }
    }
}

/// Active resolved Script Editor theme (either from a selected Script Theme addon
/// or falling back to Roblox Studio Settings `script_colors()` with zero regression).
#[derive(Debug, Clone, Copy)]
pub struct ResolvedScriptTheme {
    plain: ResolvedTokenStyle,
    keyword: ResolvedTokenStyle,
    bool_nil: ResolvedTokenStyle,
    type_keyword: ResolvedTokenStyle,
    global: ResolvedTokenStyle,
    function_call: ResolvedTokenStyle,
    method_call: ResolvedTokenStyle,
    property: ResolvedTokenStyle,
    self_var: ResolvedTokenStyle,
    string: ResolvedTokenStyle,
    string_escape: ResolvedTokenStyle,
    number: ResolvedTokenStyle,
    comment: ResolvedTokenStyle,
    operator: ResolvedTokenStyle,
    bracket: ResolvedTokenStyle,
    type_annotation: ResolvedTokenStyle,
    pub background: Color32,
    pub gutter_bg: Color32,
    pub gutter_fg: Color32,
    pub gutter_active_fg: Color32,
    pub bracket_match_bg: Color32,
    pub search_match_bg: Color32,
    pub search_active_bg: Color32,
    pub diag_error_bg: Color32,
    pub diag_warn_bg: Color32,
    pub decor: decor::DecorColors,
}

impl ResolvedScriptTheme {
    /// Resolves the active theme: selected addon `ScriptTheme`, else `studio_settings::script_colors()`.
    pub fn active() -> Self {
        if let Some(st) = crate::addons::active_script_theme() {
            Self::from_addon(&st)
        } else {
            Self::from_studio_settings(&crate::studio_settings::script_colors())
        }
    }

    pub fn from_addon(st: &rustudio_addons::ScriptTheme) -> Self {
        let c = crate::addons::rgba_to_color32;
        let t = &st.tokens;
        let ch = &st.chrome;
        Self {
            plain: ResolvedTokenStyle::from_addon(t.plain),
            keyword: ResolvedTokenStyle::from_addon(t.keyword),
            bool_nil: ResolvedTokenStyle::from_addon(t.bool_nil),
            type_keyword: ResolvedTokenStyle::from_addon(t.type_keyword),
            global: ResolvedTokenStyle::from_addon(t.global),
            function_call: ResolvedTokenStyle::from_addon(t.function_call),
            method_call: ResolvedTokenStyle::from_addon(t.method_call),
            property: ResolvedTokenStyle::from_addon(t.property),
            self_var: ResolvedTokenStyle::from_addon(t.self_var),
            string: ResolvedTokenStyle::from_addon(t.string),
            string_escape: ResolvedTokenStyle::from_addon(t.string_escape),
            number: ResolvedTokenStyle::from_addon(t.number),
            comment: ResolvedTokenStyle::from_addon(t.comment),
            operator: ResolvedTokenStyle::from_addon(t.operator),
            bracket: ResolvedTokenStyle::from_addon(t.bracket),
            type_annotation: ResolvedTokenStyle::from_addon(t.type_annotation),
            background: c(ch.background),
            gutter_bg: c(ch.gutter_bg),
            gutter_fg: c(ch.gutter_fg),
            gutter_active_fg: c(ch.gutter_active_fg),
            bracket_match_bg: c(ch.bracket_match_bg),
            search_match_bg: c(ch.search_match_bg),
            search_active_bg: c(ch.search_active_bg),
            diag_error_bg: c(ch.diag_error_bg),
            diag_warn_bg: c(ch.diag_warn_bg),
            decor: decor::DecorColors {
                gutter_bg: c(ch.gutter_bg),
                active_line_bg: c(ch.active_line_bg),
                indent_guide: c(ch.indent_guide),
                indent_guide_active: c(ch.indent_guide_active),
                diff_added: c(ch.diff_added),
                diff_modified: c(ch.diff_modified),
                diff_removed: c(ch.diff_removed),
                overview_thumb: c(ch.overview_thumb),
                overview_caret: c(ch.overview_caret),
            },
        }
    }

    pub fn from_studio_settings(sc: &crate::studio_settings::ScriptColors) -> Self {
        Self {
            plain: ResolvedTokenStyle::plain(sc.text),
            keyword: ResolvedTokenStyle::plain(sc.keyword),
            bool_nil: ResolvedTokenStyle::plain(sc.keyword),
            type_keyword: ResolvedTokenStyle::plain(sc.keyword),
            global: ResolvedTokenStyle::plain(sc.builtin),
            function_call: ResolvedTokenStyle::plain(sc.text),
            method_call: ResolvedTokenStyle::plain(sc.text),
            property: ResolvedTokenStyle::plain(sc.text),
            self_var: ResolvedTokenStyle::plain(sc.builtin),
            string: ResolvedTokenStyle::plain(sc.string),
            string_escape: ResolvedTokenStyle::plain(sc.string),
            number: ResolvedTokenStyle::plain(sc.number),
            comment: ResolvedTokenStyle::italic(sc.comment),
            operator: ResolvedTokenStyle::plain(sc.operator),
            bracket: ResolvedTokenStyle::plain(sc.operator),
            type_annotation: ResolvedTokenStyle::plain(sc.text),
            background: sc.background,
            gutter_bg: theme::panel_dark(),
            gutter_fg: theme::text_dim(),
            gutter_active_fg: theme::text(),
            bracket_match_bg: Color32::from_rgba_unmultiplied(110, 175, 255, 58),
            search_match_bg: Color32::from_rgba_unmultiplied(90, 165, 255, 48),
            search_active_bg: Color32::from_rgba_unmultiplied(245, 185, 65, 95),
            diag_error_bg: Color32::from_rgba_unmultiplied(240, 96, 86, 26),
            diag_warn_bg: Color32::from_rgba_unmultiplied(240, 190, 70, 20),
            decor: decor::DecorColors::default(),
        }
    }

    fn style_for(&self, tok: Tok) -> ResolvedTokenStyle {
        match tok {
            Tok::Plain => self.plain,
            Tok::Keyword => self.keyword,
            Tok::BoolNil => self.bool_nil,
            Tok::TypeKeyword => self.type_keyword,
            Tok::Global => self.global,
            Tok::FunctionCall => self.function_call,
            Tok::MethodCall => self.method_call,
            Tok::Property => self.property,
            Tok::SelfVar => self.self_var,
            Tok::Str => self.string,
            Tok::StringEscape => self.string_escape,
            Tok::Num => self.number,
            Tok::Comment => self.comment,
            Tok::Op => self.operator,
            Tok::Bracket => self.bracket,
            Tok::TypeAnnotation => self.type_annotation,
        }
    }
}

/// Highlights Luau source using an explicit [`ResolvedScriptTheme`] (used by the
/// editor and by the live syntax preview inside `Manage Addons > Appearance`).
pub fn highlight_with_theme(
    src: &str,
    diags: &[runtime::ScriptDiag],
    bracket_pair: Option<&(std::ops::Range<usize>, std::ops::Range<usize>)>,
    search_matches: &[std::ops::Range<usize>],
    active_match: Option<usize>,
    font: FontId,
    st: &ResolvedScriptTheme,
) -> LayoutJob {
    highlight_with_theme_and_swatches(
        src,
        diags,
        bracket_pair,
        search_matches,
        active_match,
        &[],
        0.0,
        font,
        st,
    )
}

/// Scripts larger than this (or with a single line longer than
/// `MAX_HIGHLIGHT_LINE_BYTES`, typical of minified/obfuscated Luau) bypass
/// per-token `LayoutSection` splitting and render as a single plain-text
/// section so opening them on mobile/WebAssembly does not blow up layout
/// memory or stall the UI thread.
const LARGE_SCRIPT_HIGHLIGHT_BYTES: usize = 64 * 1024;
const MAX_HIGHLIGHT_LINE_BYTES: usize = 4 * 1024;

fn should_plain_highlight(src: &str) -> bool {
    if src.len() > LARGE_SCRIPT_HIGHLIGHT_BYTES {
        return true;
    }
    src.as_bytes()
        .split(|&b| b == b'\n')
        .any(|line| line.len() > MAX_HIGHLIGHT_LINE_BYTES)
}

fn hash_str_u64(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

/// Builds the line-number gutter galley while coalescing consecutive lines of
/// identical color into a single `LayoutSection` instead of one section per line.
fn build_gutter_galley(
    ui: &egui::Ui,
    lines: usize,
    digits: usize,
    caret_line: Option<usize>,
    line_sev: &HashMap<usize, runtime::DiagSeverity>,
    font: &FontId,
    script_theme: &ResolvedScriptTheme,
) -> Arc<egui::Galley> {
    let mut gutter = LayoutJob::default();
    let mut run = String::new();
    let mut run_color: Option<Color32> = None;
    let err_col = theme::error();
    let warn_col = theme::warn();
    for n in 1..=lines {
        let c = match line_sev.get(&n) {
            Some(runtime::DiagSeverity::Error) => err_col,
            Some(runtime::DiagSeverity::Warning) => warn_col,
            None if caret_line == Some(n) => script_theme.gutter_active_fg,
            None => script_theme.gutter_fg,
        };
        if let Some(prev) = run_color {
            if prev != c {
                gutter.append(
                    &run,
                    0.0,
                    TextFormat {
                        font_id: font.clone(),
                        color: prev,
                        ..Default::default()
                    },
                );
                run.clear();
                run_color = Some(c);
            }
        } else {
            run_color = Some(c);
        }
        use std::fmt::Write;
        let _ = write!(run, "{n:>digits$}");
        if n != lines {
            run.push('\n');
        }
    }
    if let Some(prev) = run_color {
        if !run.is_empty() {
            gutter.append(
                &run,
                0.0,
                TextFormat {
                    font_id: font.clone(),
                    color: prev,
                    ..Default::default()
                },
            );
        }
    }
    ui.fonts_mut(|f| f.layout_job(gutter))
}

#[allow(clippy::too_many_arguments)]
fn highlight_with_theme_and_swatches(
    src: &str,
    diags: &[runtime::ScriptDiag],
    bracket_pair: Option<&(std::ops::Range<usize>, std::ops::Range<usize>)>,
    search_matches: &[std::ops::Range<usize>],
    active_match: Option<usize>,
    swatch_starts: &[usize],
    swatch_slot_w: f32,
    font: FontId,
    st: &ResolvedScriptTheme,
) -> LayoutJob {
    let mut job = LayoutJob::default();
    if should_plain_highlight(src) {
        let plain = st.style_for(Tok::Plain);
        job.append(
            src,
            0.0,
            TextFormat {
                font_id: font,
                color: plain.color,
                ..Default::default()
            },
        );
        return job;
    }
    let starts = if diags.is_empty() { Vec::new() } else { line_starts(src) };
    let spans: Vec<(std::ops::Range<usize>, runtime::DiagSeverity)> = diags
        .iter()
        .filter_map(|d| diag_span(src, &starts, d).map(|r| (r, d.severity)))
        .collect();
    let bold_font = FontId::new(font.size, egui::FontFamily::Name("mono-bold".into()));
    let has_overlays = !spans.is_empty() || bracket_pair.is_some() || !search_matches.is_empty();

    for (range, tok) in tokenize_highlight(src) {
        let style = st.style_for(tok);
        if !has_overlays {
            if range.start == range.end {
                continue;
            }
            let underline = if style.underline {
                Stroke::new(1.0, style.color)
            } else {
                Stroke::NONE
            };
            let fmt = TextFormat {
                font_id: if style.bold { bold_font.clone() } else { font.clone() },
                color: style.color,
                italics: style.italic,
                underline,
                background: Color32::TRANSPARENT,
                ..Default::default()
            };
            let leading_space = if swatch_slot_w > 0.0 && swatch_starts.binary_search(&range.start).is_ok() {
                swatch_slot_w
            } else {
                0.0
            };
            job.append(&src[range.start..range.end], leading_space, fmt);
            continue;
        }
        let mut cuts = vec![range.start, range.end];
        for (e, _) in &spans {
            if e.end <= range.start || e.start >= range.end {
                continue;
            }
            for p in [e.start, e.end] {
                if p > range.start && p < range.end {
                    cuts.push(p);
                }
            }
        }
        if let Some((b1, b2)) = bracket_pair {
            for b in [b1, b2] {
                for p in [b.start, b.end] {
                    if p > range.start && p < range.end {
                        cuts.push(p);
                    }
                }
            }
        }
        for m in search_matches {
            if m.end <= range.start || m.start >= range.end {
                continue;
            }
            for p in [m.start, m.end] {
                if p > range.start && p < range.end {
                    cuts.push(p);
                }
            }
        }
        cuts.sort_unstable();
        cuts.dedup();
        for w in cuts.windows(2) {
            let (a, z) = (w[0], w[1]);
            if a == z {
                continue;
            }
            let mut sev: Option<runtime::DiagSeverity> = None;
            for (e, s) in &spans {
                if a >= e.start && z <= e.end && e.start != e.end {
                    sev = match (sev, *s) {
                        (Some(runtime::DiagSeverity::Error), _) | (_, runtime::DiagSeverity::Error) => {
                            Some(runtime::DiagSeverity::Error)
                        }
                        _ => Some(runtime::DiagSeverity::Warning),
                    };
                }
            }
            let in_bracket = bracket_pair.is_some_and(|(b1, b2)| {
                (a >= b1.start && z <= b1.end) || (a >= b2.start && z <= b2.end)
            });
            let mut match_kind: u8 = 0; // 1 = other match, 2 = active match
            for (mi, m) in search_matches.iter().enumerate() {
                if a >= m.start && z <= m.end && m.start != m.end {
                    match_kind = if active_match == Some(mi) { 2 } else { match_kind.max(1) };
                }
            }

            let underline = match sev {
                Some(runtime::DiagSeverity::Error) => Stroke::new(1.5, theme::error()),
                Some(runtime::DiagSeverity::Warning) => Stroke::new(1.5, theme::warn()),
                None if style.underline => Stroke::new(1.0, style.color),
                None => Stroke::NONE,
            };
            let background = if match_kind == 2 {
                st.search_active_bg
            } else if match_kind == 1 {
                st.search_match_bg
            } else if in_bracket {
                st.bracket_match_bg
            } else {
                match sev {
                    Some(runtime::DiagSeverity::Error) => st.diag_error_bg,
                    Some(runtime::DiagSeverity::Warning) => st.diag_warn_bg,
                    None => Color32::TRANSPARENT,
                }
            };
            let fmt = TextFormat {
                font_id: if style.bold { bold_font.clone() } else { font.clone() },
                color: style.color,
                italics: style.italic,
                underline,
                background,
                ..Default::default()
            };
            let leading_space = if swatch_slot_w > 0.0 && swatch_starts.binary_search(&a).is_ok() {
                swatch_slot_w
            } else {
                0.0
            };
            job.append(&src[a..z], leading_space, fmt);
        }
    }
    job
}

/// A highlighted layout job with diagnostics, matching bracket/block highlights,
/// and Find match highlights.
pub fn highlight_with_overlays(
    src: &str,
    diags: &[runtime::ScriptDiag],
    bracket_pair: Option<&(std::ops::Range<usize>, std::ops::Range<usize>)>,
    search_matches: &[std::ops::Range<usize>],
    active_match: Option<usize>,
    font: FontId,
) -> LayoutJob {
    let st = ResolvedScriptTheme::active();
    highlight_with_theme(src, diags, bracket_pair, search_matches, active_match, font, &st)
}

/// A highlighted layout job; error and warning spans get underlines and tints.
pub fn highlight_with_diags(
    src: &str,
    diags: &[runtime::ScriptDiag],
    font: FontId,
) -> LayoutJob {
    highlight_with_overlays(src, diags, None, &[], None, font)
}

/// A highlighted layout job; the error line gets a red wavy-looking underline.
pub fn highlight(src: &str, error_line: Option<usize>, font: FontId) -> LayoutJob {
    let one: Vec<runtime::ScriptDiag> = error_line
        .into_iter()
        .map(|line| runtime::ScriptDiag {
            severity: runtime::DiagSeverity::Error,
            line,
            col: 1,
            end_line: line,
            end_col: 1,
            message: String::new(),
        })
        .collect();
    highlight_with_diags(src, &one, font)
}

pub struct ScriptBuf {
    pub text: String,
    pub analysis: analysis::AnalysisResult,
    pub show_diags: bool,
    checked: Option<String>,
    checked_dom_rev: u64,
    edited: Instant,
    /// Plugins' ScriptEditorService analysis results (line, message) and
    /// autocomplete items (label, text) for the text they were made for.
    plugin_diags: Vec<(i64, String)>,
    plugin_checked: Option<String>,
    /// Phase 2B programmable addon diagnostics & line decorations (`rustudio.editor.on_change`).
    addon_diags: Vec<crate::addons::host::AddonScriptDiag>,
    addon_decorations: Vec<crate::addons::host::AddonLineDecoration>,
    addon_checked: Option<(String, u64)>,
    completions: Vec<(String, String)>,
    autocomplete: autocomplete::State,
    active_snippet: Option<snippets::SnippetSession>,
    pub find: edit_ops::FindState,
    pub goto_line: edit_ops::GotoLineState,
    fn_spans: Vec<decor::FnSpan>,
    fn_spans_for: Option<String>,
    color_swatches: Vec<color_swatches::ColorSwatch>,
    color_swatches_for: Option<String>,
    color_picker: Option<color_swatches::ColorPickerPopup>,
    diff_lines: HashMap<usize, decor::LineDiff>,
    diff_sig: Option<(usize, usize)>,
    pub(crate) last_cursor: (usize, usize),
    last_scroll_y: f32,
    last_code_height: f32,
    pending_scroll_y: Option<f32>,
    cached_galley: Option<(u64, Arc<egui::Galley>)>,
    cached_gutter: Option<(u64, Arc<egui::Galley>)>,
}

#[derive(Default)]
pub struct ScriptTabs {
    pub bufs: HashMap<Ref, ScriptBuf>,
    /// Lines (1-based) to put the cursor on and scroll to once the tab
    /// draws (the profiler's "Open script at line N").
    pub goto: HashMap<Ref, usize>,
    pub global_find: edit_ops::GlobalFindState,
    pub close_requested: Option<Ref>,
    pub next_tab_requested: bool,
    pub split_requested: Option<Ref>,
}

#[derive(Clone, Copy)]
pub enum ScriptMobileAction<'a> {
    Undo,
    Redo,
    SelectAll,
    Copy,
    Cut,
    Insert(&'a str),
    /// Inserts text and moves the cursor back by `cursor_back` chars (e.g. `1`
    /// for `"()"`, `"{}"`, `"\"\""` so the caret lands inside the pair).
    InsertWithOffset(&'a str, usize),
}

impl Editor {
    /// Returns `(can_undo, can_redo)` for the given script's local text undo stack
    /// (completely isolated from the global scene/document undo stack).
    pub fn script_undo_redo_state(&self, ctx: &egui::Context, r: Ref) -> (bool, bool) {
        let Some(buf) = self.scripts.bufs.get(&r) else {
            return (false, false);
        };
        let editor_id = egui::Id::new(("script_text", r));
        let Some(st) = egui::TextEdit::load_state(ctx, editor_id) else {
            return (false, false);
        };
        let len = buf.text.chars().count();
        let cur_range = st
            .cursor
            .char_range()
            .unwrap_or_else(|| egui::text::CCursorRange::one(egui::text::CCursor::new(len)));
        let current = (cur_range, buf.text.clone());
        let undoer = st.undoer();
        (undoer.has_undo(&current), undoer.has_redo(&current))
    }

    /// Touch-friendly Undo / Redo / Select All / Copy / Cut / Paste / snippet insert
    /// that operates strictly on the active script's `TextEditState` without touching
    /// the global scene undo stack or dropping cursor focus.
    pub fn script_mobile_action(
        &mut self,
        ctx: &egui::Context,
        r: Ref,
        action: ScriptMobileAction<'_>,
    ) -> Option<String> {
        let source = match self.game.doc.prop(r, "Source") {
            Some(Variant::String(s)) => s,
            _ => String::new(),
        };
        let editor_id = egui::Id::new(("script_text", r));
        let buf = self.scripts.bufs.entry(r).or_insert_with(|| ScriptBuf {
            text: source.clone(),
            analysis: analysis::AnalysisResult::default(),
            show_diags: false,
            checked: None,
            checked_dom_rev: u64::MAX,
            edited: Instant::now(),
            plugin_diags: Vec::new(),
            plugin_checked: None,
            addon_diags: Vec::new(),
            addon_decorations: Vec::new(),
            addon_checked: None,
            completions: Vec::new(),
            autocomplete: autocomplete::State::default(),
            active_snippet: None,
            find: edit_ops::FindState::default(),
            goto_line: edit_ops::GotoLineState::default(),
            fn_spans: Vec::new(),
            fn_spans_for: None,
            color_swatches: Vec::new(),
            color_swatches_for: None,
            color_picker: None,
            diff_lines: HashMap::new(),
            diff_sig: None,
            last_cursor: (1, 1),
            last_scroll_y: 0.0,
            last_code_height: 0.0,
            pending_scroll_y: None,
            cached_galley: None,
            cached_gutter: None,
        });
        let chars: Vec<char> = buf.text.chars().collect();
        let len = chars.len();
        let mut st = egui::TextEdit::load_state(ctx, editor_id).unwrap_or_default();
        let cur_range = st
            .cursor
            .char_range()
            .unwrap_or_else(|| egui::text::CCursorRange::one(egui::text::CCursor::new(len)));
        let (lo, hi) = {
            let a = cur_range.primary.index.0.min(len);
            let b = cur_range.secondary.index.0.min(len);
            (a.min(b), a.max(b))
        };

        match action {
            ScriptMobileAction::Undo | ScriptMobileAction::Redo => {
                let before = buf.text.clone();
                let current = (cur_range, before.clone());
                let mut undoer = st.undoer();
                let next_state = if matches!(action, ScriptMobileAction::Undo) {
                    undoer.undo(&current).cloned()
                } else {
                    undoer.redo(&current).cloned()
                };
                if let Some((next_range, next_text)) = next_state {
                    buf.text = next_text.clone();
                    buf.edited = Instant::now();
                    buf.checked = None;
                    buf.autocomplete.dismiss();
                    st.cursor.set_char_range(Some(next_range));
                    st.set_undoer(undoer);
                    st.store(ctx, editor_id);
                    ctx.memory_mut(|m| m.request_focus(editor_id));
                    if let Some(c) = crate::plugin_host::script_docs::diff(&before, &next_text) {
                        crate::plugin_host::script_docs::changed(r, vec![c]);
                    }
                    self.game.doc.set_props(
                        "Edit script",
                        vec![(r, rbx_dom_weak::ustr("Source"), Variant::String(next_text))],
                        Some(format!("source:{r:?}")),
                    );
                } else {
                    ctx.memory_mut(|m| m.request_focus(editor_id));
                }
                None
            }
            ScriptMobileAction::SelectAll => {
                st.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                    egui::text::CCursor::new(0),
                    egui::text::CCursor::new(len),
                )));
                st.store(ctx, editor_id);
                ctx.memory_mut(|m| m.request_focus(editor_id));
                None
            }
            ScriptMobileAction::Copy => {
                let copied: String = if lo < hi {
                    chars[lo..hi].iter().collect()
                } else {
                    buf.text.clone()
                };
                ctx.memory_mut(|m| m.request_focus(editor_id));
                (!copied.is_empty()).then_some(copied)
            }
            ScriptMobileAction::Cut => {
                let (cut_lo, cut_hi) = if lo < hi { (lo, hi) } else { (0, len) };
                if cut_lo == cut_hi {
                    ctx.memory_mut(|m| m.request_focus(editor_id));
                    return None;
                }
                let before = buf.text.clone();
                let mut undoer = st.undoer();
                undoer.add_undo(&(cur_range, before.clone()));
                let copied: String = chars[cut_lo..cut_hi].iter().collect();
                let mut next: String = chars[..cut_lo].iter().collect();
                next.extend(&chars[cut_hi..]);
                let next_range = egui::text::CCursorRange::one(egui::text::CCursor::new(cut_lo));
                undoer.add_undo(&(next_range, next.clone()));
                buf.text = next.clone();
                buf.edited = Instant::now();
                buf.checked = None;
                st.cursor.set_char_range(Some(next_range));
                st.set_undoer(undoer);
                st.store(ctx, editor_id);
                ctx.memory_mut(|m| m.request_focus(editor_id));
                if let Some(c) = crate::plugin_host::script_docs::diff(&before, &next) {
                    crate::plugin_host::script_docs::changed(r, vec![c]);
                }
                self.game.doc.set_props(
                    "Edit script",
                    vec![(r, rbx_dom_weak::ustr("Source"), Variant::String(next))],
                    Some(format!("source:{r:?}")),
                );
                Some(copied)
            }
            ScriptMobileAction::Insert(ins) | ScriptMobileAction::InsertWithOffset(ins, _) => {
                let back = match action {
                    ScriptMobileAction::InsertWithOffset(_, n) => n,
                    _ => 0,
                };
                if ins.is_empty() {
                    ctx.memory_mut(|m| m.request_focus(editor_id));
                    return None;
                }
                let before = buf.text.clone();
                let mut undoer = st.undoer();
                undoer.add_undo(&(cur_range, before.clone()));
                let ins_len = ins.chars().count();
                let mut next: String = chars[..lo].iter().collect();
                next.push_str(ins);
                next.extend(&chars[hi..]);
                let new_pos = (lo + ins_len).saturating_sub(back.min(ins_len));
                let next_range = egui::text::CCursorRange::one(egui::text::CCursor::new(new_pos));
                undoer.add_undo(&(next_range, next.clone()));
                buf.text = next.clone();
                buf.edited = Instant::now();
                buf.checked = None;
                st.cursor.set_char_range(Some(next_range));
                st.set_undoer(undoer);
                st.store(ctx, editor_id);
                ctx.memory_mut(|m| m.request_focus(editor_id));
                if let Some(c) = crate::plugin_host::script_docs::diff(&before, &next) {
                    crate::plugin_host::script_docs::changed(r, vec![c]);
                }
                self.game.doc.set_props(
                    "Edit script",
                    vec![(r, rbx_dom_weak::ustr("Source"), Variant::String(next))],
                    Some(format!("source:{r:?}")),
                );
                None
            }
        }
    }

    pub fn script_title(&self, r: Ref) -> String {
        match self.game.doc.dom.get_by_ref(r) {
            Some(i) => i.name.clone(),
            None => "Script".to_string(),
        }
    }

    pub fn script_tab_ui(&mut self, ui: &mut egui::Ui, r: Ref) {
        self.live_script_opened(r);
        self.live_draft_toolbar(ui,r);
        let Some(_inst) = self.game.doc.dom.get_by_ref(r) else {
            ui.add_space(12.0);
            ui.label(RichText::new("This script is not in the DataModel being shown (it may belong to the edit copy while playing).").color(theme::text_dim()));
            return;
        };
        let remote_cursors = self.live_script_remote_cursors(r);
        let source = match self.game.doc.prop(r, "Source") {
            Some(Variant::String(s)) => s,
            _ => String::new(),
        };
        let full_name = self.full_name(r);
        let follow_live_source = self.live_script_has_draft(r) == Some(false);
        let base_source = self.live_script_base_source(r);
        let dom_rev = self.game.doc.journal_end() as u64;
        // A tab on screen is an open ScriptEditorService document.
        if !crate::plugin_host::script_docs::is_open(r) {
            crate::plugin_host::script_docs::open(r, None, true);
        }
        let buf = self.scripts.bufs.entry(r).or_insert_with(|| ScriptBuf {
            text: source.clone(),
            analysis: analysis::AnalysisResult::default(),
            show_diags: false,
            checked: None,
            checked_dom_rev: u64::MAX,
            edited: Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now),
            plugin_diags: Vec::new(),
            plugin_checked: None,
            addon_diags: Vec::new(),
            addon_decorations: Vec::new(),
            addon_checked: None,
            completions: Vec::new(),
            autocomplete: autocomplete::State::default(),
            active_snippet: None,
            find: edit_ops::FindState::default(),
            goto_line: edit_ops::GotoLineState::default(),
            fn_spans: Vec::new(),
            fn_spans_for: None,
            color_swatches: Vec::new(),
            color_swatches_for: None,
            color_picker: None,
            diff_lines: HashMap::new(),
            diff_sig: None,
            last_cursor: (1, 1),
            last_scroll_y: 0.0,
            last_code_height: 0.0,
            pending_scroll_y: None,
            cached_galley: None,
            cached_gutter: None,
        });
        let editor_id = egui::Id::new(("script_text", r));
        let mut goto = self.scripts.goto.get(&r).copied();
        let mut jump_range: Option<std::ops::Range<usize>> = None;
        let mut jump_target: Option<analysis::GotoTarget> = None;
        let focused = ui.ctx().memory(|m| m.has_focus(editor_id));
        // Undo/redo or a script change elsewhere: follow the document.
        if (!focused || follow_live_source) && buf.text != source {
            buf.text = source.clone();
            buf.checked = None;
            buf.autocomplete.dismiss();
            buf.active_snippet = None;
            buf.color_picker = None;
        }
        // Custom `Tab::Script` replacement editor provider (addon seam).
        if let Some((_addon_id, _provider_id, provider_title)) =
            self.ui.addon_host.active_script_provider()
        {
            let cur_text = buf.text.clone();
            let (inst_name, inst_class) = self
                .game
                .doc
                .dom
                .get_by_ref(r)
                .map(|i| (i.name.clone(), i.class.to_string()))
                .unwrap_or_else(|| ("Script".into(), "Script".into()));
            let ref_str = crate::addons::doc_bridge::ref_id(r);
            let mut switch_to_builtin = false;
            egui::Frame::new()
                .fill(theme::panel_dark())
                .inner_margin(egui::Margin::symmetric(8, 3))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("Custom Editor: {provider_title}"))
                                .small()
                                .strong()
                                .color(theme::select()),
                        );
                        ui.label(
                            RichText::new(&full_name)
                                .small()
                                .color(theme::text_dim()),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("Use Built-in Editor").clicked() {
                                switch_to_builtin = true;
                            }
                        });
                    });
                });
            ui.separator();
            if switch_to_builtin {
                self.ui.addon_host.disable_active_script_provider();
                return;
            }
            if let Some(new_src) = self.ui.addon_host.render_script_provider(
                ui,
                &ref_str,
                &inst_name,
                &inst_class,
                &full_name,
                &cur_text,
            ) {
                if new_src != cur_text {
                    if let Some(b) = self.scripts.bufs.get_mut(&r) {
                        b.text = new_src.clone();
                        b.edited = Instant::now();
                        b.checked = None;
                    }
                    self.game.doc.set_props(
                        "Edit Script",
                        vec![(r, rbx_dom_weak::ustr("Source"), Variant::String(new_src))],
                        None,
                    );
                }
            }
            self.apply_addon_doc_commands();
            return;
        }
        // Full Luau + live DataModel static analysis once typing pauses (or when DOM changes).
        let need_analyze = buf.checked.as_deref() != Some(buf.text.as_str())
            || buf.checked_dom_rev != dom_rev;
        if need_analyze && buf.edited.elapsed() > Duration::from_millis(220) {
            buf.analysis =
                analysis::analyze_script(&buf.text, &full_name, Some(&self.game.doc.dom), Some(r));
            buf.checked = Some(buf.text.clone());
            buf.checked_dom_rev = dom_rev;
        }
        if buf.fn_spans_for.as_deref() != Some(buf.text.as_str()) {
            buf.fn_spans = decor::function_spans(&buf.text);
            buf.fn_spans_for = Some(buf.text.clone());
        }
        if buf.color_swatches_for.as_deref() != Some(buf.text.as_str()) {
            buf.color_swatches = color_swatches::find_swatches(&buf.text);
            buf.color_swatches_for = Some(buf.text.clone());
        }
        if let Some(base) = &base_source {
            let sig = (base.len(), buf.text.len());
            if buf.diff_sig != Some(sig) || buf.diff_lines.is_empty() && base != &buf.text {
                buf.diff_lines = decor::compute_line_diff(base, &buf.text);
                buf.diff_sig = Some(sig);
            }
        } else if !buf.diff_lines.is_empty() {
            buf.diff_lines.clear();
            buf.diff_sig = None;
        }
        // Plugins' script analysis callbacks (ScriptEditorService), once
        // typing pauses too.
        let analyze = buf.plugin_checked.as_deref() != Some(buf.text.as_str())
            && buf.edited.elapsed() > Duration::from_millis(250);
        if analyze {
            buf.plugin_checked = Some(buf.text.clone());
            let diags = self
                .plugins
                .with_edit(&mut self.game.doc, |rt| {
                    let lua = &rt.lua;
                    if crate::plugin_host::api::script_editor::has_callbacks(lua).1 {
                        crate::plugin_host::api::script_editor::analyze(lua, r).unwrap_or_default()
                    } else {
                        Vec::new()
                    }
                })
                .unwrap_or_default();
            if let Some(b) = self.scripts.bufs.get_mut(&r) {
                b.plugin_diags = diags;
            }
        }
        // Programmable RusTudio addons' `rustudio.editor.on_change` diagnostics & decorations.
        let script_id = format!("{r:?}");
        let (script_name, script_class) = self
            .game
            .doc
            .dom
            .get_by_ref(r)
            .map(|inst| (inst.name.clone(), inst.class.to_string()))
            .unwrap_or_else(|| (String::from("Script"), String::from("Script")));
        let addon_host_rev = crate::addons::host_sync_rev();
        if self.ui.addon_host.has_script_analysis_handlers() {
            let need_addon_check = self.scripts.bufs.get(&r).is_some_and(|b| {
                let rev_changed = b
                    .addon_checked
                    .as_ref()
                    .is_none_or(|(_, rev)| *rev != addon_host_rev);
                let text_changed = b
                    .addon_checked
                    .as_ref()
                    .is_none_or(|(t, _)| t.as_str() != b.text.as_str());
                rev_changed || (text_changed && b.edited.elapsed() > Duration::from_millis(250))
            });
            if need_addon_check {
                if let Some(txt) = self.scripts.bufs.get(&r).map(|b| b.text.clone()) {
                    let (a_diags, a_decor) = self.ui.addon_host.collect_script_analysis(
                        &script_id,
                        &script_name,
                        &script_class,
                        &txt,
                    );
                    if let Some(b) = self.scripts.bufs.get_mut(&r) {
                        b.addon_diags = a_diags;
                        b.addon_decorations = a_decor;
                        b.addon_checked = Some((txt, addon_host_rev));
                    }
                }
            }
        } else if let Some(b) = self.scripts.bufs.get_mut(&r) {
            if !b.addon_diags.is_empty() || !b.addon_decorations.is_empty() {
                b.addon_diags.clear();
                b.addon_decorations.clear();
                b.addon_checked = None;
            }
        }

        let script_bindings = self.ui.shortcuts.script_editor_bindings().to_vec();
        let addon_cursor_style = self.ui.addon_host.editor_cursor_style();
        let addon_status_badge = self.ui.addon_host.editor_status_badge();
        let has_addon_key_handlers = self.ui.addon_host.has_script_key_handlers();
        let has_addon_hover_handlers = self.ui.addon_host.has_script_hover_handlers();
        let has_addon_completion_handlers = self.ui.addon_host.has_script_completion_handlers();

        // Phase 2B: `rustudio.editor.on_key` modal keymap / editing hook (runs ahead of
        // edit_ops, auto-indent, and TextEdit when the script editor has focus and
        // autocomplete is not open).
        let mut addon_key_changed = false;
        let mut addon_key_moved_cursor = false;
        let mut addon_open_find = false;
        if focused && has_addon_key_handlers {
            let ac_open = self.scripts.bufs.get(&r).is_some_and(|b| b.autocomplete.open);
            let snippet_active = self
                .scripts
                .bufs
                .get(&r)
                .is_some_and(|b| b.active_snippet.is_some());
            if !ac_open && !snippet_active {
                let raw_events: Vec<(usize, egui::Event)> = ui.ctx().input(|inp| {
                    let mods = inp.modifiers;
                    let _ = mods;
                    inp.events
                        .iter()
                        .enumerate()
                        .filter_map(|(idx, ev)| match ev {
                            egui::Event::Text(_) => Some((idx, ev.clone())),
                            egui::Event::Key { pressed: true, .. } => Some((idx, ev.clone())),
                            _ => None,
                        })
                        .collect()
                });
                let cur_mods = ui.ctx().input(|inp| inp.modifiers);
                // Detect if any Text event is present so plain printable Key events don't double-fire.
                let has_text_event = raw_events
                    .iter()
                    .any(|(_, e)| matches!(e, egui::Event::Text(s) if !s.is_empty()));
                let mut consumed_indices: Vec<usize> = Vec::new();
                let mut suppress_printable_keys = false;
                let mut suppress_text_events = false;

                for (ev_idx, ev) in &raw_events {
                    let (is_text, key_name, text_str, ctrl, shift, alt, cmd) = match ev {
                        egui::Event::Text(s) if !s.is_empty() => {
                            if suppress_text_events {
                                consumed_indices.push(*ev_idx);
                                continue;
                            }
                            (
                                true,
                                String::new(),
                                s.clone(),
                                cur_mods.ctrl,
                                cur_mods.shift,
                                cur_mods.alt,
                                cur_mods.command,
                            )
                        }
                        egui::Event::Key {
                            key,
                            pressed: true,
                            modifiers,
                            ..
                        } => {
                            let is_special = matches!(
                                key,
                                egui::Key::Escape
                                    | egui::Key::Enter
                                    | egui::Key::Tab
                                    | egui::Key::Backspace
                                    | egui::Key::Delete
                                    | egui::Key::ArrowLeft
                                    | egui::Key::ArrowRight
                                    | egui::Key::ArrowUp
                                    | egui::Key::ArrowDown
                                    | egui::Key::Home
                                    | egui::Key::End
                                    | egui::Key::PageUp
                                    | egui::Key::PageDown
                            ) || modifiers.ctrl
                                || modifiers.alt
                                || modifiers.command;
                            if !is_special && has_text_event {
                                continue;
                            }
                            (
                                false,
                                format!("{key:?}"),
                                String::new(),
                                modifiers.ctrl,
                                modifiers.shift,
                                modifiers.alt,
                                modifiers.command,
                            )
                        }
                        _ => continue,
                    };

                    let Some(cur_text) = self.scripts.bufs.get(&r).map(|b| b.text.clone()) else {
                        break;
                    };
                    let (cursor_byte, anchor_byte) =
                        load_cursor_bytes(ui.ctx(), editor_id, &cur_text);
                    let (line_i, col_i) = crate::plugin_host::script_docs::pos_of(
                        &cur_text,
                        cur_text[..cursor_byte].chars().count(),
                    );
                    let key_ev = crate::addons::host::ScriptKeyEvent {
                        script_id: &script_id,
                        is_text,
                        key: &key_name,
                        text: &text_str,
                        ctrl,
                        shift,
                        alt,
                        command: cmd,
                        source: &cur_text,
                        cursor_byte,
                        anchor_byte,
                        line: line_i.max(1) as usize,
                        col: col_i.max(1) as usize,
                    };
                    let outcome = self.ui.addon_host.dispatch_script_key(&key_ev);
                    if outcome.consumed {
                        consumed_indices.push(*ev_idx);
                        if is_text {
                            suppress_printable_keys = true;
                        } else {
                            suppress_text_events = true;
                        }
                    }
                    if outcome.open_find {
                        addon_open_find = true;
                    }
                    if !outcome.edits.is_empty() || outcome.cursor.is_some() {
                        if let Some(b) = self.scripts.bufs.get_mut(&r) {
                            let mut st =
                                egui::TextEdit::load_state(ui.ctx(), editor_id).unwrap_or_default();
                            if !outcome.edits.is_empty() {
                                let snap = b.text.clone();
                                edit_ops::push_undo(&mut st, &snap, anchor_byte, cursor_byte);
                                apply_addon_text_edits(&mut b.text, &outcome.edits);
                                addon_key_changed = true;
                                b.edited = Instant::now();
                                b.active_snippet = None;
                            }
                            if let Some((pri_b, sec_b)) = outcome.cursor {
                                let pri_c = byte_to_clamped_char(&b.text, pri_b);
                                let sec_c = byte_to_clamped_char(&b.text, sec_b);
                                let range = if pri_c == sec_c {
                                    egui::text::CCursorRange::one(egui::text::CCursor::new(pri_c))
                                } else {
                                    egui::text::CCursorRange::two(
                                        egui::text::CCursor::new(sec_c),
                                        egui::text::CCursor::new(pri_c),
                                    )
                                };
                                st.cursor.set_char_range(Some(range));
                                if outcome.scroll_to_cursor {
                                    addon_key_moved_cursor = true;
                                }
                            }
                            st.store(ui.ctx(), editor_id);
                        }
                    }
                }

                if !consumed_indices.is_empty() || suppress_printable_keys || suppress_text_events {
                    ui.ctx().input_mut(|inp| {
                        let mut idx = 0usize;
                        inp.events.retain(|ev| {
                            let cur = idx;
                            idx += 1;
                            if consumed_indices.contains(&cur) {
                                return false;
                            }
                            if suppress_printable_keys
                                && matches!(
                                    ev,
                                    egui::Event::Key {
                                        pressed: true,
                                        modifiers,
                                        ..
                                    } if !modifiers.ctrl && !modifiers.alt && !modifiers.command
                                )
                            {
                                return false;
                            }
                            if suppress_text_events && matches!(ev, egui::Event::Text(_)) {
                                return false;
                            }
                            true
                        });
                    });
                    // Refresh cursor style & badge immediately after key dispatch!
                    ui.ctx().request_repaint();
                }
            }
        }
        // Refresh cursor style & status badge after any on_key state change.
        let addon_cursor_style = if has_addon_key_handlers {
            self.ui.addon_host.editor_cursor_style()
        } else {
            addon_cursor_style
        };
        let addon_status_badge = if has_addon_key_handlers {
            self.ui.addon_host.editor_status_badge()
        } else {
            addon_status_badge
        };

        let Some(buf) = self.scripts.bufs.get_mut(&r) else { return };
        if addon_open_find {
            buf.find.open = true;
            buf.find.focus_query = true;
        }

        let mut all_diags = buf.analysis.diags.clone();
        for (line, msg) in &buf.plugin_diags {
            let ln = (*line).max(1) as usize;
            all_diags.push(runtime::ScriptDiag {
                severity: runtime::DiagSeverity::Error,
                line: ln,
                col: 1,
                end_line: ln,
                end_col: 1,
                message: msg.clone(),
            });
        }
        for ad in &buf.addon_diags {
            all_diags.push(runtime::ScriptDiag {
                severity: if ad.is_error {
                    runtime::DiagSeverity::Error
                } else {
                    runtime::DiagSeverity::Warning
                },
                line: ad.line.max(1),
                col: ad.col.max(1),
                end_line: ad.end_line.max(ad.line.max(1)),
                end_col: ad.end_col.max(1),
                message: ad.message.clone(),
            });
        }
        all_diags.sort_by_key(|d| (d.line, d.col, matches!(d.severity, runtime::DiagSeverity::Warning)));
        let error_count = all_diags
            .iter()
            .filter(|d| d.severity == runtime::DiagSeverity::Error)
            .count();
        let warning_count = all_diags
            .iter()
            .filter(|d| d.severity == runtime::DiagSeverity::Warning)
            .count();
        if all_diags.is_empty() {
            buf.show_diags = false;
        }

        // Studio Settings > Script Editor > Font, Theme, Wrap, Auto-Indent, Pairs, Autocomplete.
        let font = FontId::monospace(crate::studio_settings::font_px("Studio", "Font"));
        let row_h = ui.fonts_mut(|f| f.row_height(&font));
        let char_w = ui.fonts_mut(|f| f.glyph_width(&font, ' ')).max(6.0);
        let wrap = crate::studio_settings::flag("Studio", "Text Wrapping", false);
        let script_theme = ResolvedScriptTheme::active();
        let bg = script_theme.background;
        let mut indent_cfg = indent::Cfg::from_settings();
        let file_indent = edit_ops::detect_file_indent(&buf.text, &indent_cfg);
        indent_cfg.spaces = file_indent.spaces;
        indent_cfg.width = file_indent.width;
        let pairs_cfg = pairs::Cfg::from_settings();
        let ac_cfg = autocomplete::Cfg::from_settings();
        let ac_colors = autocomplete::ThemeColors::from_settings();
        let indent_unit = file_indent.unit();

        let total_lines = buf.text.split('\n').count().max(1);
        let mut open_global_find = false;

        let mut line_sev: HashMap<usize, runtime::DiagSeverity> = HashMap::new();
        for d in &all_diags {
            line_sev
                .entry(d.line)
                .and_modify(|s| {
                    if d.severity == runtime::DiagSeverity::Error {
                        *s = runtime::DiagSeverity::Error;
                    }
                })
                .or_insert(d.severity);
        }
        let mut changed = addon_key_changed;

        // Normalize mobile OS smart punctuation (iOS curly quotes “” / ‘’ and
        // double-hyphen em-dash —) into plain ASCII Luau punctuation before
        // auto-pairs, shortcuts, and TextEdit consume the events.
        if focused {
            let normalize = |s: &mut String| {
                if s.bytes().any(|b| b >= 0x80) {
                    *s = s
                        .replace('\u{200B}', "")
                        .replace(['\u{201C}', '\u{201D}', '\u{201E}', '\u{201F}'], "\"")
                        .replace(['\u{2018}', '\u{2019}', '\u{201A}', '\u{201B}'], "'")
                        .replace('\u{2014}', "--")
                        .replace('\u{2013}', "-");
                }
            };
            ui.ctx().input_mut(|i| {
                for ev in &mut i.events {
                    match ev {
                        egui::Event::Text(s) => normalize(s),
                        egui::Event::Ime(egui::ImeEvent::Commit(s)) => normalize(s),
                        _ => {}
                    }
                }
            });
        }

        // 1. Autocomplete shortcuts (Ctrl+Space, Up/Down, Tab/Enter accept, Esc)
        let ac_action = if focused {
            autocomplete::handle_keys(
                ui.ctx(),
                editor_id,
                &mut buf.text,
                &mut buf.autocomplete,
                &ac_cfg,
                &indent_unit,
                &mut buf.active_snippet,
            )
        } else {
            autocomplete::KeyAction::None
        };
        if ac_action == autocomplete::KeyAction::Accepted {
            changed = true;
            buf.edited = Instant::now();
            buf.completions.clear();
        }

        // 1.5 Active snippet tabstop navigation (Tab / Shift+Tab / Esc) ahead of edit_ops & indent
        let snippet_navigated = if focused {
            snippets::handle_keys(ui.ctx(), editor_id, &buf.text, &mut buf.active_snippet)
        } else {
            false
        };

        // 2. Daily editing shortcuts (matched dynamically against shortcuts.script_editor_bindings())
        let shortcut = if focused {
            edit_ops::handle_shortcuts(ui.ctx(), editor_id, &mut buf.text, file_indent, &script_bindings)
        } else {
            edit_ops::ShortcutOutcome::default()
        };
        if shortcut.text_changed {
            changed = true;
            buf.edited = Instant::now();
            buf.active_snippet = None;
        }
        if shortcut.open_find || shortcut.open_replace {
            buf.find.open = true;
            buf.find.focus_query = true;
            if shortcut.open_replace {
                buf.find.show_replace = true;
            }
            // Pre-fill Find query with current single-line selection if non-empty.
            if let Some(st) = egui::TextEdit::load_state(ui.ctx(), editor_id) {
                if let Some(cr) = st.cursor.char_range() {
                    let (a, b) = (cr.primary.index.0.min(cr.secondary.index.0), cr.primary.index.0.max(cr.secondary.index.0));
                    if b > a {
                        let sel: String = buf.text.chars().skip(a).take(b - a).collect();
                        if !sel.contains('\n') && sel.len() <= 80 {
                            buf.find.query = sel;
                        }
                    }
                }
            }
        }
        if shortcut.open_global_find {
            open_global_find = true;
        }
        if shortcut.open_goto_line {
            buf.goto_line.open = true;
            buf.goto_line.focus = true;
            buf.goto_line.input.clear();
        }
        let f12_goto = shortcut.goto_definition;
        let req_format_document = shortcut.format_document;
        let req_close_tab = shortcut.close_tab;
        let req_next_tab = shortcut.next_tab;

        // 3. Studio's auto-indent, auto-`end` & auto-closing pairs
        let indented = focused
            && !snippet_navigated
            && indent::handle_keys_with_pairs(ui.ctx(), editor_id, &mut buf.text, &indent_cfg, &pairs_cfg);
        if indented {
            changed = true;
            buf.edited = Instant::now();
            buf.active_snippet = None;
        }

        // Compute active Find matches & bracket match pair for this frame's layout.
        let search_matches = if buf.find.open && !buf.find.query.is_empty() {
            edit_ops::find_matches(&buf.text, &buf.find)
        } else {
            Vec::new()
        };
        let active_match = if search_matches.is_empty() {
            None
        } else {
            Some(buf.find.current % search_matches.len())
        };
        let pre_cursor_byte = egui::TextEdit::load_state(ui.ctx(), editor_id)
            .and_then(|st| st.cursor.char_range())
            .map(|cr| {
                buf.text
                    .char_indices()
                    .nth(cr.primary.index.0)
                    .map_or(buf.text.len(), |(idx, _)| idx)
            });
        let bracket_pair = pre_cursor_byte.and_then(|cb| decor::matching_pair(&buf.text, cb));

        // ----------------------------------------- Code Canvas + Overview Ruler + Bottom Problems Drawer + Status Footer
        let mobile = cfg!(target_os = "android") || rustudio_core::rustudio_settings::mobile_ui();
        let touch_scroll_mode = mobile && !self.mobile_ui.script_touch_select;
        let zoom = ui.ctx().zoom_factor().max(0.5);
        let ime_h_raw = crate::android_bridge::ime_height_dp(ui.ctx().pixels_per_point());
        let ime_h = ime_h_raw / zoom;
        let screen_rect = ui.ctx().content_rect();
        let ime_visible_bottom = if ime_h > 0.0 {
            (screen_rect.bottom() - ime_h - 4.0).max(screen_rect.top() + 56.0)
        } else {
            screen_rect.bottom()
        };
        let mut full_avail = ui.available_rect_before_wrap();
        if ime_h > 0.0 {
            full_avail.max.y = full_avail.max.y.min(ime_visible_bottom).max(full_avail.min.y + 40.0);
        }
        let compact_mobile = mobile && full_avail.height() < 180.0;
        let footer_h = if compact_mobile { 0.0 } else { 22.0 };
        let problems_h = if !compact_mobile && buf.show_diags && !all_diags.is_empty() {
            140.0_f32.min((full_avail.height() - footer_h - 60.0).max(0.0))
        } else {
            0.0
        };
        let canvas_bottom = (full_avail.max.y - footer_h - problems_h).max(full_avail.min.y + 40.0);
        let canvas_rect = egui::Rect::from_min_max(
            full_avail.min,
            egui::pos2(full_avail.max.x, canvas_bottom),
        );
        let problems_rect = egui::Rect::from_min_max(
            egui::pos2(full_avail.min.x, canvas_bottom),
            egui::pos2(full_avail.max.x, (full_avail.max.y - footer_h).max(canvas_bottom)),
        );
        let footer_rect = egui::Rect::from_min_max(
            egui::pos2(full_avail.min.x, problems_rect.max.y),
            full_avail.max,
        );
        ui.painter().rect_filled(canvas_rect, 0.0, bg);
        let ruler_w = if mobile { 15.0 } else { 14.0 };
        let code_rect = egui::Rect::from_min_max(
            canvas_rect.min,
            egui::pos2((canvas_rect.max.x - ruler_w).max(canvas_rect.min.x + 80.0), canvas_rect.max.y),
        );
        let ruler_rect = egui::Rect::from_min_max(
            egui::pos2(code_rect.max.x, canvas_rect.min.y),
            canvas_rect.max,
        );

        let center_y_for = |line: usize| -> f32 {
            let total_h = (total_lines as f32 * row_h).max(code_rect.height());
            let max_scroll = (total_h - code_rect.height()).max(0.0);
            (((line.saturating_sub(1) as f32) + 0.5) * row_h - code_rect.height() * 0.5)
                .clamp(0.0, max_scroll)
        };
        if let Some(line) = goto {
            buf.pending_scroll_y = Some(center_y_for(line));
        }

        let mut caret_rect: Option<egui::Rect> = None;
        let mut scroll_clip: Option<egui::Rect> = None;
        let mut hover_card_data: Option<(egui::Pos2, Option<analysis::HoverInfo>, Vec<runtime::ScriptDiag>)> = None;
        let mut addon_hover_query: Option<(egui::Pos2, usize, usize, usize, String)> = None;
        let mut clicked_color_swatch: Option<(usize, egui::Rect)> = None;
        let swatch_size = color_swatches::swatch_size_for_row(row_h);
        let swatch_slot_w = color_swatches::swatch_slot_width(swatch_size);
        let frame_nr = ui.ctx().cumulative_frame_nr();

        let mut code_ui = ui.new_child(egui::UiBuilder::new().max_rect(code_rect));
        // Hide ScrollArea's duplicate native vertical bar; the unified right-edge
        // overview scrollbar (`paint_overview_ruler`) handles thumb dragging + ticks.
        let mut scroll_area = egui::ScrollArea::both()
            .auto_shrink([false, false])
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
            .id_salt(("script_scroll", r));
        if touch_scroll_mode {
            scroll_area = scroll_area.scroll_source(egui::scroll_area::ScrollSource::ALL);
        } else if mobile {
            scroll_area = scroll_area.scroll_source(egui::scroll_area::ScrollSource::SCROLL_BAR);
        }
        if let Some(sy) = buf.pending_scroll_y.take() {
            scroll_area = scroll_area.vertical_scroll_offset(sy);
        }
        let scroll_out = scroll_area
            .show(&mut code_ui, |ui| {
                scroll_clip = Some(ui.clip_rect());
                ui.horizontal_top(|ui| {
                    // Line numbers + Team Create draft diff gutter (coalesced by color & cached across frames).
                    let lines = buf.text.split('\n').count().max(1);
                    let digits = lines.to_string().len().max(2);
                    let caret_line = Some(buf.last_cursor.0);
                    let ppp_bits = ui.ctx().pixels_per_point().to_bits();
                    let atlas_gen = ui.ctx().fonts(|f| f.font_atlas_generation());
                    let font_pack_rev = rustudio_engine::ti::font_pack_rev();
                    let gutter_key = {
                        use std::hash::{Hash, Hasher};
                        let mut h = std::collections::hash_map::DefaultHasher::new();
                        lines.hash(&mut h);
                        caret_line.hash(&mut h);
                        font.size.to_bits().hash(&mut h);
                        ppp_bits.hash(&mut h);
                        atlas_gen.hash(&mut h);
                        font_pack_rev.hash(&mut h);
                        script_theme.gutter_fg.to_array().hash(&mut h);
                        script_theme.gutter_active_fg.to_array().hash(&mut h);
                        theme::error().to_array().hash(&mut h);
                        theme::warn().to_array().hash(&mut h);
                        let mut sev_entries: Vec<(usize, u8)> = line_sev
                            .iter()
                            .map(|(&ln, s)| (ln, match s {
                                runtime::DiagSeverity::Error => 1u8,
                                runtime::DiagSeverity::Warning => 2u8,
                            }))
                            .collect();
                        sev_entries.sort_unstable();
                        sev_entries.hash(&mut h);
                        h.finish()
                    };
                    let galley = if let Some((k, ref g)) = buf.cached_gutter {
                        if k == gutter_key {
                            Arc::clone(g)
                        } else {
                            let g = build_gutter_galley(ui, lines, digits, caret_line, &line_sev, &font, &script_theme);
                            buf.cached_gutter = Some((gutter_key, Arc::clone(&g)));
                            g
                        }
                    } else {
                        let g = build_gutter_galley(ui, lines, digits, caret_line, &line_sev, &font, &script_theme);
                        buf.cached_gutter = Some((gutter_key, Arc::clone(&g)));
                        g
                    };
                    let (rect, gutter_resp) = ui.allocate_exact_size(
                        egui::vec2(galley.size().x + 14.0, galley.size().y.max(row_h)),
                        egui::Sense::hover(),
                    );
                    ui.painter().rect_filled(rect, 0.0, script_theme.gutter_bg);
                    ui.painter()
                        .galley(rect.min + egui::vec2(5.0, 2.0), galley, script_theme.gutter_fg);
                    decor::paint_diff_gutter(
                        ui.painter(),
                        rect,
                        rect.min.y + 2.0,
                        row_h,
                        &buf.diff_lines,
                        &script_theme.decor,
                    );
                    // Paint addon gutter markers (`rustudio.editor.on_change` decorations).
                    for dec in &buf.addon_decorations {
                        if let Some(col) = dec.gutter_color {
                            if dec.line >= 1 && dec.line <= lines {
                                let cy = rect.min.y + 2.0 + (dec.line - 1) as f32 * row_h + row_h * 0.5;
                                ui.painter()
                                    .circle_filled(egui::pos2(rect.min.x + 3.5, cy), 2.8, col);
                            }
                        }
                    }
                    if gutter_resp.hovered() {
                        if let Some(pos) = ui.ctx().pointer_hover_pos() {
                            let hovered_line = (((pos.y - rect.min.y - 2.0) / row_h).floor().max(0.0) as usize) + 1;
                            let line_diags: Vec<runtime::ScriptDiag> = all_diags
                                .iter()
                                .filter(|d| d.line == hovered_line)
                                .cloned()
                                .collect();
                            let dec_tip = buf
                                .addon_decorations
                                .iter()
                                .find(|d| d.line == hovered_line && d.tooltip.is_some())
                                .and_then(|d| d.tooltip.as_ref())
                                .map(|tip| analysis::HoverInfo {
                                    title: tip.clone(),
                                    detail: None,
                                    goto: None,
                                });
                            if !line_diags.is_empty() || dec_tip.is_some() {
                                hover_card_data = Some((pos, dec_tip, line_diags));
                            }
                        }
                    }

                    let plain_large = should_plain_highlight(&buf.text);
                    if plain_large {
                        buf.color_swatches.clear();
                        buf.color_swatches_for = None;
                    } else if buf.color_swatches_for.as_deref() != Some(buf.text.as_str()) {
                        buf.color_swatches = color_swatches::find_swatches(&buf.text);
                        buf.color_swatches_for = Some(buf.text.clone());
                    }
                    let pre_text_len = buf.text.len();
                    let pre_text_hash = hash_str_u64(&buf.text);
                    let pre_swatch_starts: Vec<usize> =
                        buf.color_swatches.iter().map(|s| s.range.start).collect();
                    let pre_edit_text = if buf.active_snippet.is_some() {
                        Some(buf.text.clone())
                    } else {
                        None
                    };
                    let layout_meta_hash = {
                        use std::hash::{Hash, Hasher};
                        let mut h = std::collections::hash_map::DefaultHasher::new();
                        wrap.hash(&mut h);
                        font.size.to_bits().hash(&mut h);
                        ppp_bits.hash(&mut h);
                        atlas_gen.hash(&mut h);
                        font_pack_rev.hash(&mut h);
                        swatch_slot_w.to_bits().hash(&mut h);
                        script_theme.background.to_array().hash(&mut h);
                        script_theme.style_for(Tok::Plain).color.to_array().hash(&mut h);
                        script_theme.style_for(Tok::Keyword).color.to_array().hash(&mut h);
                        script_theme.style_for(Tok::Str).color.to_array().hash(&mut h);
                        script_theme.style_for(Tok::Comment).color.to_array().hash(&mut h);
                        script_theme.search_match_bg.to_array().hash(&mut h);
                        script_theme.search_active_bg.to_array().hash(&mut h);
                        script_theme.bracket_match_bg.to_array().hash(&mut h);
                        for d in &all_diags {
                            d.line.hash(&mut h);
                            d.col.hash(&mut h);
                            d.end_col.hash(&mut h);
                            std::mem::discriminant(&d.severity).hash(&mut h);
                        }
                        if let Some((b1, b2)) = &bracket_pair {
                            (b1.start, b1.end, b2.start, b2.end).hash(&mut h);
                        }
                        for m in &search_matches {
                            (m.start, m.end).hash(&mut h);
                        }
                        active_match.hash(&mut h);
                        h.finish()
                    };
                    let mut cached_galley = buf.cached_galley.take();
                    let mut layouter = |ui: &egui::Ui,
                                        text: &dyn egui::TextBuffer,
                                        wrap_w: f32|
                     -> Arc<egui::Galley> {
                        let s = text.as_str();
                        let s_hash = hash_str_u64(s);
                        let same_as_pre = s.len() == pre_text_len && s_hash == pre_text_hash;
                        let dynamic_starts;
                        let starts: &[usize] = if same_as_pre {
                            &pre_swatch_starts
                        } else if should_plain_highlight(s) {
                            &[]
                        } else {
                            dynamic_starts = color_swatches::find_swatch_starts(s);
                            &dynamic_starts
                        };
                        let key = {
                            use std::hash::{Hash, Hasher};
                            let mut h = std::collections::hash_map::DefaultHasher::new();
                            layout_meta_hash.hash(&mut h);
                            s.len().hash(&mut h);
                            s_hash.hash(&mut h);
                            if wrap {
                                wrap_w.to_bits().hash(&mut h);
                            }
                            starts.hash(&mut h);
                            h.finish()
                        };
                        if let Some((k, ref g)) = cached_galley {
                            if k == key {
                                return Arc::clone(g);
                            }
                        }
                        let mut job = highlight_with_theme_and_swatches(
                            s,
                            &all_diags,
                            bracket_pair.as_ref(),
                            &search_matches,
                            active_match,
                            starts,
                            swatch_slot_w,
                            font.clone(),
                            &script_theme,
                        );
                        if wrap {
                            job.wrap.max_width = wrap_w;
                        }
                        let g = ui.fonts_mut(|f| f.layout_job(job));
                        cached_galley = Some((key, Arc::clone(&g)));
                        g
                    };
                    let out = egui::TextEdit::multiline(&mut buf.text)
                        .id(editor_id)
                        .code_editor()
                        .frame(egui::Frame::NONE)
                        .desired_width(f32::INFINITY)
                        .desired_rows(lines.max(24))
                        .lock_focus(true)
                        .drag_to_select(if mobile { Some(self.mobile_ui.script_touch_select) } else { None })
                        .layouter(&mut layouter)
                        .show(ui);
                    buf.cached_galley = cached_galley;
                    let resp = out.response.response;
                    // While mobile Text Select mode is active, suppress IME output so
                    // dragging to highlight code never pops up the soft keyboard mid-selection.
                    if mobile && self.mobile_ui.script_touch_select {
                        ui.ctx().output_mut(|o| o.ime = None);
                    }

                    // Paint subtle active-line tint + vertical indent guides aligned to exact galley metrics.
                    let guide_rect = egui::Rect::from_min_max(
                        out.galley_pos,
                        egui::pos2(resp.rect.max.x.max(code_rect.max.x), resp.rect.max.y),
                    );
                    let galley_row_h = out
                        .galley
                        .rows
                        .first()
                        .map(|r| r.rect().height())
                        .filter(|&h| h > 1.0)
                        .unwrap_or(row_h);
                    let (cur_caret_line, cur_caret_band_y) = if let Some(c) = out.cursor_range {
                        let at = out
                            .galley
                            .pos_from_cursor(c.primary)
                            .translate(out.galley_pos.to_vec2());
                        let line = crate::plugin_host::script_docs::pos_of(&buf.text, c.primary.index.0)
                            .0
                            .max(1) as usize;
                        (Some(line), Some((at.min.y, at.max.y)))
                    } else {
                        (Some(buf.last_cursor.0), None)
                    };
                    decor::paint_editor_guides(
                        ui.painter(),
                        out.galley_pos,
                        guide_rect,
                        &buf.text,
                        galley_row_h,
                        char_w,
                        file_indent.width,
                        cur_caret_line,
                        cur_caret_band_y,
                        &script_theme.decor,
                    );

                    // Paint Team Create remote collaborator selections, carets, and name pills.
                    if !remote_cursors.is_empty() {
                        let painter = ui.painter();
                        for (peer_name, rgb, spans) in &remote_cursors {
                            let peer_col = Color32::from_rgb(
                                (rgb[0].clamp(0.0, 1.0) * 255.0) as u8,
                                (rgb[1].clamp(0.0, 1.0) * 255.0) as u8,
                                (rgb[2].clamp(0.0, 1.0) * 255.0) as u8,
                            );
                            let sel_fill = Color32::from_rgba_unmultiplied(
                                peer_col.r(),
                                peer_col.g(),
                                peer_col.b(),
                                60,
                            );
                            for span in spans {
                                let a_idx = crate::plugin_host::script_docs::index_of(
                                    &buf.text,
                                    span.anchor_line.max(1) as i64,
                                    span.anchor_col.max(1) as i64,
                                );
                                let p_idx = crate::plugin_host::script_docs::index_of(
                                    &buf.text,
                                    span.pos_line.max(1) as i64,
                                    span.pos_col.max(1) as i64,
                                );
                                let (lo, hi) = (a_idx.min(p_idx), a_idx.max(p_idx));
                                if lo < hi {
                                    let p_lo = out
                                        .galley
                                        .pos_from_cursor(egui::text::CCursor::new(lo))
                                        .translate(out.galley_pos.to_vec2());
                                    let p_hi = out
                                        .galley
                                        .pos_from_cursor(egui::text::CCursor::new(hi))
                                        .translate(out.galley_pos.to_vec2());
                                    if (p_lo.min.y - p_hi.min.y).abs() < row_h * 0.5 {
                                        let r_sel = egui::Rect::from_min_max(
                                            egui::pos2(p_lo.min.x, p_lo.min.y),
                                            egui::pos2(p_hi.max.x.max(p_lo.min.x + 2.0), p_hi.max.y),
                                        );
                                        painter.rect_filled(r_sel, 2.0, sel_fill);
                                    } else {
                                        let r_first = egui::Rect::from_min_max(
                                            p_lo.min,
                                            egui::pos2(guide_rect.max.x, p_lo.max.y),
                                        );
                                        painter.rect_filled(r_first, 1.0, sel_fill);
                                        if p_hi.min.y > p_lo.max.y + 1.0 {
                                            let r_mid = egui::Rect::from_min_max(
                                                egui::pos2(out.galley_pos.x, p_lo.max.y),
                                                egui::pos2(guide_rect.max.x, p_hi.min.y),
                                            );
                                            painter.rect_filled(r_mid, 0.0, sel_fill);
                                        }
                                        let r_last = egui::Rect::from_min_max(
                                            egui::pos2(out.galley_pos.x, p_hi.min.y),
                                            egui::pos2(p_hi.max.x, p_hi.max.y),
                                        );
                                        painter.rect_filled(r_last, 1.0, sel_fill);
                                    }
                                }
                                let caret = out
                                    .galley
                                    .pos_from_cursor(egui::text::CCursor::new(p_idx))
                                    .translate(out.galley_pos.to_vec2());
                                let bar = egui::Rect::from_min_size(
                                    caret.min,
                                    egui::vec2(2.0, caret.height().max(row_h)),
                                );
                                painter.rect_filled(bar, 1.0, peer_col);
                                // Compact collaborator name tag above the caret
                                let tag_galley = painter.layout_no_wrap(
                                    peer_name.clone(),
                                    FontId::proportional(10.0),
                                    Color32::WHITE,
                                );
                                let tag_sz = tag_galley.size() + egui::vec2(8.0, 2.0);
                                let tag_y = (bar.min.y - tag_sz.y).max(code_rect.min.y + 2.0);
                                let tag_rect = egui::Rect::from_min_size(
                                    egui::pos2(bar.min.x, tag_y),
                                    tag_sz,
                                );
                                painter.rect_filled(tag_rect, 3.0, peer_col);
                                painter.galley(
                                    tag_rect.min + egui::vec2(4.0, 1.0),
                                    tag_galley,
                                    Color32::WHITE,
                                );
                            }
                        }
                    }

                    // Inline clickable Color3 swatches aligned directly inside each call's galley slot.
                    if buf.color_swatches_for.as_deref() != Some(buf.text.as_str()) {
                        buf.color_swatches = color_swatches::find_swatches(&buf.text);
                        buf.color_swatches_for = Some(buf.text.clone());
                    }
                    let active_swatch_range = buf.color_picker.as_ref().map(|p| &p.range);
                    let swatch_hit = color_swatches::paint_and_interact_swatches(
                        ui,
                        &out.galley,
                        out.galley_pos,
                        &buf.text,
                        &buf.color_swatches,
                        galley_row_h,
                        swatch_size,
                        bg,
                        active_swatch_range,
                        editor_id,
                    );
                    if swatch_hit.clicked.is_some() {
                        clicked_color_swatch = swatch_hit.clicked;
                    }

                    // Paint addon inline end-of-line ghost decorations (`rustudio.editor.on_change`).
                    if !buf.addon_decorations.is_empty() {
                        let painter = ui.painter();
                        let ghost_font = FontId::monospace((font.size - 1.0).max(9.5));
                        for dec in &buf.addon_decorations {
                            let Some(txt) = dec.text.as_deref() else { continue };
                            let row_idx = dec.line.saturating_sub(1);
                            if let Some(row) = out.galley.rows.get(row_idx) {
                                let r = row.rect().translate(out.galley_pos.to_vec2());
                                let col = dec
                                    .color
                                    .unwrap_or_else(|| theme::text_dim().gamma_multiply(0.75));
                                painter.text(
                                    egui::pos2(r.max.x + 14.0, r.center().y),
                                    egui::Align2::LEFT_CENTER,
                                    txt,
                                    ghost_font.clone(),
                                    col,
                                );
                            }
                        }
                    }

                    // Paint Block or Underline cursor overlay when requested by a modal addon (e.g. Vim).
                    if (focused || resp.has_focus())
                        && addon_cursor_style != crate::addons::host::EditorCursorStyle::Line
                    {
                        if let Some(c) = out.cursor_range {
                            let at = out
                                .galley
                                .pos_from_cursor(c.primary)
                                .translate(out.galley_pos.to_vec2());
                            let h = at.height().max(galley_row_h);
                            let w = char_w.max(7.0);
                            let col = theme::select();
                            match addon_cursor_style {
                                crate::addons::host::EditorCursorStyle::Block => {
                                    let block = egui::Rect::from_min_size(at.min, egui::vec2(w, h));
                                    ui.painter().rect_filled(
                                        block,
                                        1.5,
                                        col.gamma_multiply(0.38),
                                    );
                                    ui.painter().rect_stroke(
                                        block,
                                        1.5,
                                        Stroke::new(1.2, col),
                                        egui::StrokeKind::Inside,
                                    );
                                }
                                crate::addons::host::EditorCursorStyle::Underline => {
                                    let bar = egui::Rect::from_min_size(
                                        egui::pos2(at.min.x, at.min.y + h - 2.5),
                                        egui::vec2(w, 2.5),
                                    );
                                    ui.painter().rect_filled(bar, 1.0, col);
                                }
                                crate::addons::host::EditorCursorStyle::Line => {}
                            }
                        }
                    }

                    // Hover card (type + docs + diagnostics) and Ctrl+Click Go-to-Definition!
                    if resp.hovered() && !swatch_hit.hovered_any && buf.color_picker.is_none() {
                        if let Some(pos) = ui.ctx().pointer_hover_pos() {
                            let ccursor = out.galley.cursor_from_pos(pos - out.galley_pos);
                            let byte_idx = buf
                                .text
                                .char_indices()
                                .nth(ccursor.index.0)
                                .map_or(buf.text.len(), |(idx, _)| idx);
                            let hover = buf.analysis.hover_at(byte_idx).cloned();
                            let starts = line_starts(&buf.text);
                            let hit_diags: Vec<runtime::ScriptDiag> = all_diags
                                .iter()
                                .filter(|d| {
                                    diag_span(&buf.text, &starts, d)
                                        .is_some_and(|sp| byte_idx >= sp.start && byte_idx <= sp.end)
                                })
                                .cloned()
                                .collect();
                            let ctrl_held = ui.input(|i| i.modifiers.command || i.modifiers.ctrl);
                            if ctrl_held && hover.as_ref().is_some_and(|h| h.goto.is_some()) {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                if ui.input(|i| i.pointer.primary_clicked()) {
                                    jump_target = hover.as_ref().and_then(|h| h.goto.clone());
                                }
                            } else if !buf.autocomplete.open && (hover.is_some() || !hit_diags.is_empty()) {
                                hover_card_data = Some((pos, hover, hit_diags));
                            } else if !buf.autocomplete.open && has_addon_hover_handlers {
                                let (ln, col) = crate::plugin_host::script_docs::pos_of(
                                    &buf.text,
                                    ccursor.index.0,
                                );
                                let word = word_at_byte(&buf.text, byte_idx);
                                addon_hover_query = Some((
                                    pos,
                                    byte_idx,
                                    ln.max(1) as usize,
                                    col.max(1) as usize,
                                    word,
                                ));
                            }
                        }
                    }

                    let viewport_resized = (focused || resp.has_focus())
                        && buf.last_code_height > 0.0
                        && (code_rect.height() - buf.last_code_height).abs() > 20.0;
                    if let Some(c) = out.cursor_range {
                        let at = out.galley.pos_from_cursor(c.primary).translate(out.galley_pos.to_vec2());
                        caret_rect = Some(at);
                        let keep_caret_visible = resp.changed()
                            || resp.gained_focus()
                            || indented
                            || shortcut.text_changed
                            || addon_key_changed
                            || addon_key_moved_cursor
                            || ac_action == autocomplete::KeyAction::Accepted
                            || viewport_resized;
                        if keep_caret_visible {
                            let pad = egui::vec2(28.0, row_h * 0.75);
                            let align = if viewport_resized || (mobile && resp.gained_focus()) {
                                Some(egui::Align::Center)
                            } else {
                                None
                            };
                            ui.scroll_to_rect(at.expand2(pad), align);
                        }
                    }
                    buf.last_code_height = code_rect.height();
                    if resp.changed() {
                        changed = true;
                        buf.edited = Instant::now();
                        if let (Some(before), Some(sess)) =
                            (pre_edit_text.as_deref(), buf.active_snippet.as_mut())
                        {
                            if !sess.sync_with_text_edit(before, &buf.text) {
                                buf.active_snippet = None;
                            }
                        }
                    }
                });
            });
        buf.last_scroll_y = scroll_out.state.offset.y;

        // Overview minimap / diagnostic scrollbar strip on right edge
        let search_lines: Vec<usize> = if search_matches.is_empty() {
            Vec::new()
        } else {
            let starts = line_starts(&buf.text);
            search_matches
                .iter()
                .map(|m| match starts.binary_search(&m.start) {
                    Ok(i) => i + 1,
                    Err(i) => i.max(1),
                })
                .collect()
        };
        let content_h = scroll_out.content_size.y.max(total_lines as f32 * row_h);
        let viewport_h = scroll_out.inner_rect.height().max(code_rect.height()).max(1.0);
        if let Some(target_y) = decor::paint_overview_ruler(
            ui,
            ruler_rect,
            total_lines,
            &all_diags,
            &search_lines,
            &buf.diff_lines,
            Some(buf.last_cursor.0),
            buf.last_scroll_y,
            content_h,
            viewport_h,
            &script_theme.decor,
        ) {
            buf.pending_scroll_y = Some(target_y);
            buf.last_scroll_y = target_y;
            ui.ctx().request_repaint();
        }

        // Floating Sticky Scroll overlay pinned to the top edge of code_rect (ZERO layout shift!).
        // Hide on compact mobile typing viewports so it never covers the few visible code lines.
        let top_vis_line = ((buf.last_scroll_y / row_h).floor().max(0.0) as usize) + 1;
        let sticky_fn = if compact_mobile && code_rect.height() < 120.0 {
            None
        } else {
            buf.fn_spans
                .iter()
                .rev()
                .find(|f| top_vis_line > f.start_line && top_vis_line <= f.end_line)
                .cloned()
        };
        if let Some(sf) = sticky_fn {
            let sticky_w = (code_rect.width() - 180.0).clamp(120.0, (code_rect.width() - 24.0).max(120.0));
            let sticky_rect = egui::Rect::from_min_size(code_rect.min, egui::vec2(sticky_w, 22.0));
            let sticky_resp = ui.interact(
                sticky_rect,
                egui::Id::new(("script_sticky_overlay", r)),
                egui::Sense::click(),
            );
            let sticky_bg = if sticky_resp.hovered() {
                theme::hover_bg()
            } else {
                Color32::from_rgba_unmultiplied(
                    bg.r().saturating_add(10),
                    bg.g().saturating_add(10),
                    bg.b().saturating_add(14),
                    238,
                )
            };
            ui.painter().rect_filled(sticky_rect, 0.0, sticky_bg);
            ui.painter().line_segment(
                [sticky_rect.left_bottom(), sticky_rect.right_bottom()],
                Stroke::new(1.0, theme::divider()),
            );
            ui.painter().line_segment(
                [sticky_rect.right_top(), sticky_rect.right_bottom()],
                Stroke::new(1.0, theme::divider()),
            );
            ui.painter().with_clip_rect(sticky_rect.shrink2(egui::vec2(8.0, 0.0))).text(
                egui::pos2(sticky_rect.min.x + 10.0, sticky_rect.center().y),
                egui::Align2::LEFT_CENTER,
                format!("{:>4}  {}", sf.start_line, sf.header),
                FontId::monospace(11.5),
                theme::text_dim(),
            );
            if sticky_resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if sticky_resp.on_hover_text("Click to jump to function definition").clicked() {
                goto = Some(sf.start_line);
                buf.pending_scroll_y = Some(center_y_for(sf.start_line));
                ui.ctx().request_repaint();
            }
        }

        // Floating Top-Right Overlay Pill (diagnostic counts + search + global find, NO duplicate title!)
        // Hide while typing in a tiny landscape mobile viewport so code stays completely unobstructed.
        if !(compact_mobile && code_rect.height() < 120.0) {
        let overlay_anchor = egui::pos2((code_rect.max.x - 18.0).max(code_rect.min.x + 80.0), code_rect.min.y + 8.0);
        egui::Area::new(egui::Id::new(("script_top_right_overlay", r)))
            .order(egui::Order::Foreground)
            .pivot(egui::Align2::RIGHT_TOP)
            .fixed_pos(overlay_anchor)
            .show(ui.ctx(), |ui| {
                egui::Frame::NONE
                    .fill(Color32::from_rgba_unmultiplied(
                        theme::panel().r(),
                        theme::panel().g(),
                        theme::panel().b(),
                        236,
                    ))
                    .stroke(Stroke::new(1.0, theme::divider()))
                    .corner_radius(6.0)
                    .shadow(egui::epaint::Shadow {
                        offset: [0, 3],
                        blur: 10,
                        spread: 0,
                        color: Color32::from_black_alpha(95),
                    })
                    .inner_margin(egui::Margin::symmetric(6, 3))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 3.0;
                            if error_count == 0 && warning_count == 0 {
                                let ok_color = Color32::from_rgb(110, 200, 130);
                                ui.label(rustudio_engine::ti::text("check", 12.0).color(ok_color));
                                ui.label(RichText::new("0").size(11.5).color(ok_color));
                            } else {
                                if error_count > 0 {
                                    let btn = egui::Button::new(
                                        RichText::new(format!("✖ {error_count}")).size(11.5).color(theme::error()),
                                    )
                                    .fill(if buf.show_diags { theme::active_tab() } else { Color32::TRANSPARENT })
                                    .stroke(if buf.show_diags {
                                        Stroke::new(1.0, theme::divider())
                                    } else {
                                        Stroke::NONE
                                    })
                                    .corner_radius(4.0);
                                    if ui.add(btn).on_hover_text("Toggle Problems panel").clicked() {
                                        buf.show_diags = !buf.show_diags;
                                    }
                                }
                                if warning_count > 0 {
                                    let btn = egui::Button::new(
                                        RichText::new(format!("⚠ {warning_count}")).size(11.5).color(theme::warn()),
                                    )
                                    .fill(if buf.show_diags { theme::active_tab() } else { Color32::TRANSPARENT })
                                    .stroke(if buf.show_diags {
                                        Stroke::new(1.0, theme::divider())
                                    } else {
                                        Stroke::NONE
                                    })
                                    .corner_radius(4.0);
                                    if ui.add(btn).on_hover_text("Toggle Problems panel").clicked() {
                                        buf.show_diags = !buf.show_diags;
                                    }
                                }
                            }

                            // Subtle vertical hairline between diagnostics and search icons
                            let (sep_rect, _) = ui.allocate_exact_size(egui::vec2(5.0, 14.0), egui::Sense::hover());
                            ui.painter().line_segment(
                                [
                                    egui::pos2(sep_rect.center().x, sep_rect.min.y),
                                    egui::pos2(sep_rect.center().x, sep_rect.max.y),
                                ],
                                Stroke::new(1.0, theme::divider()),
                            );

                            let find_tip = if mobile { "Find & Replace" } else { "Find & Replace (Ctrl+F / Ctrl+H)" };
                            if decor::crisp_icon_btn(ui, "search", buf.find.open, find_tip) {
                                buf.find.open = !buf.find.open;
                                if buf.find.open {
                                    buf.find.focus_query = true;
                                }
                            }
                            let gfind_tip = if mobile { "Find in All Scripts" } else { "Find in All Scripts (Ctrl+Shift+F)" };
                            if decor::crisp_icon_btn(ui, "file-search", false, gfind_tip) {
                                open_global_find = true;
                            }
                        });
                    });
            });
        }

        // Collapsible Bottom Problems Drawer (above status footer — never shifts the top of code!)
        if problems_rect.height() >= 32.0 && buf.show_diags && !all_diags.is_empty() {
            ui.painter().rect_filled(problems_rect, 0.0, theme::panel());
            ui.painter().line_segment(
                [problems_rect.left_top(), problems_rect.right_top()],
                Stroke::new(1.0, theme::divider()),
            );
            let mut prob_ui = ui.new_child(
                egui::UiBuilder::new().max_rect(problems_rect.shrink2(egui::vec2(8.0, 4.0))),
            );
            prob_ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("Problems ({})", all_diags.len()))
                        .size(11.5)
                        .strong()
                        .color(theme::text_dim()),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if decor::crisp_icon_btn(ui, "x", false, "Close Problems") {
                        buf.show_diags = false;
                    }
                });
            });
            egui::ScrollArea::vertical()
                .id_salt(("script_diags", r))
                .auto_shrink([false, false])
                .show(&mut prob_ui, |ui| {
                    for d in &all_diags {
                        let (glyph, color) = match d.severity {
                            runtime::DiagSeverity::Error => ("✖", theme::error()),
                            runtime::DiagSeverity::Warning => ("⚠", theme::warn()),
                        };
                        let row_w = ui.available_width();
                        let (rr, resp) = ui.allocate_exact_size(egui::vec2(row_w, 20.0), egui::Sense::click());
                        if resp.hovered() {
                            ui.painter().rect_filled(rr, 4.0, theme::hover_bg());
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        ui.painter().text(
                            egui::pos2(rr.min.x + 6.0, rr.center().y),
                            egui::Align2::LEFT_CENTER,
                            glyph,
                            FontId::proportional(11.5),
                            color,
                        );
                        ui.painter().text(
                            egui::pos2(rr.min.x + 22.0, rr.center().y),
                            egui::Align2::LEFT_CENTER,
                            format!("Ln {:>4}", d.line),
                            FontId::monospace(11.0),
                            theme::text_dim(),
                        );
                        ui.painter().text(
                            egui::pos2(rr.min.x + 84.0, rr.center().y),
                            egui::Align2::LEFT_CENTER,
                            &d.message,
                            FontId::proportional(11.5),
                            theme::text(),
                        );
                        if resp.clicked() {
                            goto = Some(d.line);
                            buf.pending_scroll_y = Some(center_y_for(d.line));
                            ui.ctx().request_repaint();
                        }
                    }
                });
        }

        // Sleek bottom status footer (`Ln X, Col Y` · `Outline` · `Tabs: 4` · `N lines` · `Luau`)
        if footer_rect.height() >= 16.0 {
            ui.painter().rect_filled(footer_rect, 0.0, theme::panel_dark());
            ui.painter().line_segment(
                [egui::pos2(footer_rect.min.x, footer_rect.min.y), egui::pos2(footer_rect.max.x, footer_rect.min.y)],
                Stroke::new(1.0, theme::divider()),
            );
            let mut footer_ui = ui.new_child(
                egui::UiBuilder::new().max_rect(footer_rect.shrink2(egui::vec2(10.0, 0.0))),
            );
            footer_ui.horizontal_centered(|ui| {
                // Phase 2B addon mode/status badge (e.g. Vim `-- NORMAL --` / `-- INSERT --`).
                if let Some(badge) = &addon_status_badge {
                    let tint = badge.color.unwrap_or_else(theme::select);
                    let badge_font = FontId::new(10.5, egui::FontFamily::Name("bold".into()));
                    let tw = ui.fonts_mut(|f| {
                        f.layout_no_wrap(badge.text.clone(), badge_font.clone(), tint)
                            .size()
                            .x
                    });
                    let (br, _) = ui.allocate_exact_size(
                        egui::vec2(tw + 12.0, 15.0),
                        egui::Sense::hover(),
                    );
                    ui.painter().rect_filled(br, 3.0, tint.gamma_multiply(0.20));
                    ui.painter().rect_stroke(
                        br,
                        3.0,
                        Stroke::new(0.8, tint.gamma_multiply(0.55)),
                        egui::StrokeKind::Inside,
                    );
                    ui.painter()
                        .text(br.center(), egui::Align2::CENTER_CENTER, &badge.text, badge_font, tint);
                    ui.add_space(4.0);
                }
                let ln_btn = ui
                    .add(
                        egui::Button::new(
                            RichText::new(format!("Ln {}, Col {}", buf.last_cursor.0, buf.last_cursor.1))
                                .size(11.0)
                                .color(theme::text_dim()),
                        )
                        .fill(Color32::TRANSPARENT)
                        .stroke(Stroke::NONE)
                        .corner_radius(3.0),
                    )
                    .on_hover_text(if mobile { "Go to Line" } else { "Go to Line (Ctrl+G)" });
                if ln_btn.clicked() {
                    buf.goto_line.open = true;
                    buf.goto_line.focus = true;
                    buf.goto_line.input.clear();
                }
                if !buf.fn_spans.is_empty() && footer_rect.width() >= 420.0 {
                    let cur_fn = buf
                        .fn_spans
                        .iter()
                        .rev()
                        .find(|f| buf.last_cursor.0 >= f.start_line && buf.last_cursor.0 <= f.end_line)
                        .map(|f| f.name.as_str())
                        .unwrap_or("Outline");
                    ui.label(RichText::new("·").size(11.0).color(theme::text_dim()));
                    egui::ComboBox::from_id_salt(("script_outline", r))
                        .selected_text(RichText::new(cur_fn).size(11.0).color(theme::text_dim()))
                        .width(120.0)
                        .show_ui(ui, |ui| {
                            for f in &buf.fn_spans {
                                let label = format!("{}  (Ln {})", f.name, f.start_line);
                                if ui.selectable_label(false, RichText::new(label).size(11.5)).clicked() {
                                    goto = Some(f.start_line);
                                    buf.pending_scroll_y = Some(center_y_for(f.start_line));
                                    ui.ctx().request_repaint();
                                }
                            }
                        });
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!(
                            "{}  ·  {} lines  ·  Luau",
                            file_indent.status_label(),
                            total_lines
                        ))
                        .size(11.0)
                        .color(theme::text_dim()),
                    );
                });
            });
        }

        // Floating Find & Replace bar (right-aligned directly underneath the top-right overlay pill)
        if buf.find.open {
            let bar_pos = egui::pos2((code_rect.max.x - 18.0).max(code_rect.min.x + 80.0), code_rect.min.y + 42.0);
            egui::Area::new(egui::Id::new(("script_find_area", r)))
                .order(egui::Order::Foreground)
                .pivot(egui::Align2::RIGHT_TOP)
                .fixed_pos(bar_pos)
                .show(ui.ctx(), |ui| {
                    match decor::draw_find_bar(ui, &mut buf.find, &search_matches, editor_id) {
                        decor::FindAction::Jump(rng) => jump_range = Some(rng),
                        decor::FindAction::ReplaceCurrent => {
                            if let Some(mi) = active_match {
                                if let Some(rng) = search_matches.get(mi).cloned() {
                                    buf.text.replace_range(rng.clone(), &buf.find.replace_with);
                                    let end = rng.start + buf.find.replace_with.len();
                                    jump_range = Some(end..end);
                                    changed = true;
                                    buf.edited = Instant::now();
                                }
                            }
                        }
                        decor::FindAction::ReplaceAll => {
                            if !search_matches.is_empty() {
                                for rng in search_matches.iter().rev() {
                                    buf.text.replace_range(rng.clone(), &buf.find.replace_with);
                                }
                                buf.find.current = 0;
                                changed = true;
                                buf.edited = Instant::now();
                            }
                        }
                        decor::FindAction::None => {}
                    }
                });
        }

        // Floating Go-to-Line pill (`Ctrl+G`)
        if buf.goto_line.open {
            let pos = egui::pos2((code_rect.center().x - 110.0).max(code_rect.min.x + 8.0), code_rect.min.y + 8.0);
            egui::Area::new(egui::Id::new(("script_goto_area", r)))
                .order(egui::Order::Foreground)
                .fixed_pos(pos)
                .show(ui.ctx(), |ui| {
                    if let Some(ln) = decor::draw_goto_line_bar(ui, &mut buf.goto_line, total_lines, editor_id) {
                        goto = Some(ln);
                        buf.pending_scroll_y = Some(center_y_for(ln));
                        ui.ctx().request_repaint();
                    }
                });
        }

        // Open or toggle the inline Color3 picker popup when a swatch is clicked.
        if let Some((idx, anchor)) = clicked_color_swatch {
            if let Some(sw) = buf.color_swatches.get(idx).cloned() {
                let toggling_same = buf
                    .color_picker
                    .as_ref()
                    .is_some_and(|p| p.range == sw.range);
                if let Some(prev) = buf.color_picker.take() {
                    finalize_color_picker_undo(ui.ctx(), editor_id, &buf.text, &prev);
                }
                if !toggling_same {
                    buf.autocomplete.dismiss();
                    buf.color_picker = Some(color_swatches::ColorPickerPopup::open(
                        &sw,
                        &buf.text,
                        anchor,
                        frame_nr,
                    ));
                }
                ui.ctx().request_repaint();
            }
        }

        // Floating Color3 picker popup anchored to the clicked swatch.
        let mut color_picker_changed = false;
        if let Some(mut picker) = buf.color_picker.take() {
            let valid_span = buf
                .text
                .get(picker.range.clone())
                .is_some_and(|s| s == picker.last_literal);
            if valid_span {
                match color_swatches::draw_color_picker_popup(
                    ui.ctx(),
                    &mut picker,
                    editor_id,
                    frame_nr,
                ) {
                    color_swatches::PickerEvent::None => {
                        buf.color_picker = Some(picker);
                    }
                    color_swatches::PickerEvent::Changed(new_literal) => {
                        if apply_color_picker_edit(
                            ui.ctx(),
                            editor_id,
                            &mut buf.text,
                            &mut picker,
                            &new_literal,
                        ) {
                            changed = true;
                            color_picker_changed = true;
                            buf.edited = Instant::now();
                            buf.active_snippet = None;
                            buf.color_swatches = color_swatches::find_swatches(&buf.text);
                            buf.color_swatches_for = Some(buf.text.clone());
                            ui.ctx().request_repaint();
                        }
                        buf.color_picker = Some(picker);
                    }
                    color_swatches::PickerEvent::Close { restore_focus } => {
                        finalize_color_picker_undo(ui.ctx(), editor_id, &buf.text, &picker);
                        if restore_focus {
                            ui.ctx().memory_mut(|m| m.request_focus(editor_id));
                        }
                        ui.ctx().request_repaint();
                    }
                }
            } else {
                finalize_color_picker_undo(ui.ctx(), editor_id, &buf.text, &picker);
            }
        }

        // Paint unified hover card (type + docs + diagnostics)
        if let Some((pos, hover, diags)) = &hover_card_data {
            let refs: Vec<&runtime::ScriptDiag> = diags.iter().collect();
            decor::paint_hover_card(ui.ctx(), *pos, hover.as_ref(), &refs);
        }

        // Cursor / selection sync & F12 Go-to-Definition
        let mut state = egui::TextEdit::load_state(ui.ctx(), editor_id);
        let mut word_end: Option<usize> = None;
        let mut cursor_byte: Option<usize> = None;
        let mut live_cursor_span: Option<(usize, usize, usize, usize)> = None;
        if let Some(st) = state.as_mut() {
            if let Some(cr) = st.cursor.char_range() {
                let (a, b) = (cr.primary.index.0, cr.secondary.index.0);
                let pa = crate::plugin_host::script_docs::pos_of(&buf.text, a);
                let pb = crate::plugin_host::script_docs::pos_of(&buf.text, b);
                buf.last_cursor = (pa.0.max(1) as usize, pa.1.max(1) as usize);
                live_cursor_span = Some((
                    pb.0.max(1) as usize,
                    pb.1.max(1) as usize,
                    pa.0.max(1) as usize,
                    pa.1.max(1) as usize,
                ));
                crate::plugin_host::script_docs::set_selection(r, (pa.0, pa.1, pb.0, pb.1), true);
                if a == b {
                    word_end = Some(a);
                    cursor_byte = Some(buf.text.char_indices().nth(a).map_or(buf.text.len(), |(i, _)| i));
                }
            }
        }
        if f12_goto {
            if let Some(cb) = cursor_byte {
                jump_target = buf.analysis.goto_at(cb);
            }
        }

        // Paint floating Signature Help pill above caret when inside a call (and autocomplete isn't open).
        // Skip on tiny compact mobile typing viewports so it never covers the visible code lines.
        if focused && !buf.autocomplete.open && !(compact_mobile && code_rect.height() < 120.0) {
            if let (Some(cb), Some(cr)) = (cursor_byte, caret_rect) {
                if let Some(sig) = analysis::signature_help_at(&buf.text, cb, &buf.analysis) {
                    let mut sig_cr = cr;
                    if ime_h > 0.0 && sig_cr.min.y > ime_visible_bottom - 4.0 {
                        let h = sig_cr.height();
                        sig_cr.min.y = (ime_visible_bottom - 4.0).max(screen_rect.top() + 34.0);
                        sig_cr.max.y = sig_cr.min.y + h;
                    }
                    decor::paint_signature_popup(ui.ctx(), sig_cr, &sig);
                }
            }
        }

        if let Some(rng) = jump_range {
            if let Some(mut st) = state.clone() {
                let a = buf.text[..rng.start.min(buf.text.len())].chars().count();
                let b = buf.text[..rng.end.min(buf.text.len())].chars().count();
                st.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                    egui::text::CCursor::new(a),
                    egui::text::CCursor::new(b),
                )));
                st.store(ui.ctx(), editor_id);
                let ln = buf.text[..rng.start.min(buf.text.len())].bytes().filter(|&c| c == b'\n').count() + 1;
                buf.pending_scroll_y = Some(center_y_for(ln));
                ui.ctx().request_repaint();
            }
        }
        if let (Some(line), Some(mut st)) = (goto, state.clone()) {
            let at = crate::plugin_host::script_docs::index_of(&buf.text, line as i64, 1);
            st.cursor.set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(at))));
            st.store(ui.ctx(), editor_id);
            ui.ctx().memory_mut(|m| m.request_focus(editor_id));
            self.scripts.goto.remove(&r);
        }
        if let Some((sel, mut st)) = crate::plugin_host::script_docs::take_selection_request(r).zip(state) {
            let a = crate::plugin_host::script_docs::index_of(&buf.text, sel.0, sel.1);
            let b = crate::plugin_host::script_docs::index_of(&buf.text, sel.2, sel.3);
            st.cursor.set_char_range(Some(egui::text::CCursorRange::two(egui::text::CCursor::new(b), egui::text::CCursor::new(a))));
            st.store(ui.ctx(), editor_id);
        }

        let manual_trigger = ac_action == autocomplete::KeyAction::ManualTrigger;

        // Paint addon-provided hover card (`rustudio.editor.on_hover`) when no built-in hover matched.
        if hover_card_data.is_none() {
            if let Some((pos, byte_idx, ln, col, word)) = addon_hover_query {
                if let Some(txt) = self.scripts.bufs.get(&r).map(|b| b.text.clone()) {
                    if let Some(ah) = self.ui.addon_host.collect_script_hover(
                        &script_id,
                        &txt,
                        byte_idx,
                        ln,
                        col,
                        &word,
                    ) {
                        let info = analysis::HoverInfo {
                            title: ah.title,
                            detail: ah.detail,
                            goto: None,
                        };
                        decor::paint_hover_card(ui.ctx(), pos, Some(&info), &[]);
                    }
                }
            }
        }

        // Phase 2B: `Shift+Alt+F` Format Document via highest-precedence enabled formatter addon.
        if req_format_document {
            if let Some(cur_text) = self.scripts.bufs.get(&r).map(|b| b.text.clone()) {
                if let Some(formatted) = self.ui.addon_host.format_script(
                    &script_id,
                    &script_name,
                    &cur_text,
                    file_indent.spaces,
                    file_indent.width,
                ) {
                    if formatted != cur_text {
                        if let Some(b) = self.scripts.bufs.get_mut(&r) {
                            let (cb, ab) = load_cursor_bytes(ui.ctx(), editor_id, &b.text);
                            let mut st =
                                egui::TextEdit::load_state(ui.ctx(), editor_id).unwrap_or_default();
                            edit_ops::push_undo(&mut st, &cur_text, ab, cb);
                            b.text = formatted;
                            let clamped = byte_to_clamped_char(&b.text, cb);
                            st.cursor.set_char_range(Some(egui::text::CCursorRange::one(
                                egui::text::CCursor::new(clamped),
                            )));
                            st.store(ui.ctx(), editor_id);
                            b.edited = Instant::now();
                            b.active_snippet = None;
                            changed = true;
                        }
                    }
                }
            }
        }

        if changed || manual_trigger {
            let text = self
                .scripts
                .bufs
                .get(&r)
                .map(|b| b.text.clone())
                .unwrap_or_default();
            if changed {
                if let Some(c) = crate::plugin_host::script_docs::diff(&source, &text) {
                    crate::plugin_host::script_docs::changed(r, vec![c]);
                }
                self.game.doc.set_props(
                    "Edit script",
                    vec![(r, rbx_dom_weak::ustr("Source"), Variant::String(text.clone()))],
                    Some(format!("source:{r:?}")),
                );
            }
            let pos = word_end.map(|i| crate::plugin_host::script_docs::pos_of(&text, i));
            let typing_word = manual_trigger
                || word_end.is_some_and(|i| {
                    let c: Vec<char> = text.chars().collect();
                    i > 0 && (c[i - 1].is_alphanumeric() || c[i - 1] == '_' || c[i - 1] == '.' || c[i - 1] == ':')
                });
            let items = match (pos, typing_word) {
                (Some((line, ch)), true) => self
                    .plugins
                    .with_edit(&mut self.game.doc, |rt| {
                        let lua = &rt.lua;
                        if crate::plugin_host::api::script_editor::has_callbacks(lua).0 {
                            crate::plugin_host::api::script_editor::autocomplete(lua, r, line, ch).unwrap_or_default()
                        } else {
                            Vec::new()
                        }
                    })
                    .unwrap_or_default(),
                _ => Vec::new(),
            };
            if let Some(b) = self.scripts.bufs.get_mut(&r) {
                b.completions = items;
            }
        }

        // Apply deferred cross-tab / global actions safely outside `buf` borrow
        if let Some((al, ac, pl, pc)) = live_cursor_span {
            self.live_script_cursor_moved(r, al, ac, pl, pc);
        }
        if open_global_find {
            self.scripts.global_find.open = true;
            self.scripts.global_find.focus = true;
            self.scripts.global_find.last_query_key.clear();
        }
        if req_close_tab {
            self.scripts.close_requested = Some(r);
        }
        if req_next_tab {
            self.scripts.next_tab_requested = true;
        }
        if let Some(target) = jump_target {
            match target {
                analysis::GotoTarget::Local { line, .. } => {
                    self.scripts.goto.insert(r, line);
                }
                analysis::GotoTarget::Script(target_ref) => {
                    self.open_script.push(target_ref);
                }
                analysis::GotoTarget::Instance(target_ref) => {
                    self.game.doc.selection = vec![target_ref];
                }
            }
        }

        // Collect addon-contributed completions (`rustudio.editor.on_complete`) when refreshing.
        let mut addon_completions = Vec::new();
        if has_addon_completion_handlers && (manual_trigger || changed) {
            if let (Some(at), Some(txt)) =
                (cursor_byte, self.scripts.bufs.get(&r).map(|b| b.text.clone()))
            {
                let (ln, col) = crate::plugin_host::script_docs::pos_of(
                    &txt,
                    txt[..at.min(txt.len())].chars().count(),
                );
                let prefix = word_at_byte(&txt, at);
                addon_completions = self.ui.addon_host.collect_script_completions(
                    &script_id,
                    &txt,
                    at,
                    ln.max(1) as usize,
                    col.max(1) as usize,
                    &prefix,
                );
            }
        }

        // Update built-in + plugin + addon autocomplete state.
        if let Some(b) = self.scripts.bufs.get_mut(&r) {
            if manual_trigger {
                if let Some(at) = cursor_byte {
                    b.autocomplete.refresh(
                        &b.text,
                        at,
                        Some(&self.game.doc.dom),
                        Some(r),
                        &b.completions,
                        &ac_cfg,
                        true,
                    );
                    b.autocomplete.merge_addon_items(&addon_completions, &b.text, at);
                } else {
                    b.autocomplete.dismiss();
                }
            } else if changed {
                if color_picker_changed
                    || ac_action == autocomplete::KeyAction::Accepted
                    || !ac_cfg.enabled
                    || (!ac_cfg.on_type && !b.autocomplete.open)
                {
                    b.autocomplete.dismiss();
                } else if let Some(at) = cursor_byte {
                    b.autocomplete.refresh(
                        &b.text,
                        at,
                        Some(&self.game.doc.dom),
                        Some(r),
                        &b.completions,
                        &ac_cfg,
                        false,
                    );
                    b.autocomplete.merge_addon_items(&addon_completions, &b.text, at);
                } else {
                    b.autocomplete.dismiss();
                }
            } else if b.autocomplete.open && cursor_byte != b.autocomplete.last_cursor {
                b.autocomplete.dismiss();
            }

            // Paint inline ghost-text preview clipped to the editor viewport.
            if ac_cfg.enabled && b.autocomplete.open {
                if let (Some(rect), Some(clip)) = (caret_rect, scroll_clip) {
                    autocomplete::paint_inline_ghost(
                        &ui.painter().with_clip_rect(clip),
                        &b.text,
                        rect,
                        &b.autocomplete,
                        &font,
                        &ac_colors,
                    );
                }
            }

            // Render floating completion popup anchored at the caret (clamped above mobile IME).
            let popup_caret = caret_rect.map(|cr| {
                clamp_autocomplete_anchor(cr, screen_rect, ime_h_raw, zoom, b.autocomplete.items.len())
            });
            let clicked = if ac_cfg.enabled {
                autocomplete::show_popup(ui.ctx(), editor_id, popup_caret, &mut b.autocomplete, &font, &ac_colors)
            } else {
                None
            };

            if let Some(idx) = clicked {
                let before = b.text.clone();
                if autocomplete::accept_index(
                    ui.ctx(),
                    editor_id,
                    &mut b.text,
                    &mut b.autocomplete,
                    idx,
                    autocomplete::AcceptKey::Click,
                    &ac_cfg,
                    &indent_unit,
                    &mut b.active_snippet,
                ) {
                    b.completions.clear();
                    b.edited = Instant::now();
                    let after = b.text.clone();
                    let ime_r = caret_rect.unwrap_or(code_rect);
                    crate::android_bridge::keep_keyboard_alive();
                    ui.ctx().memory_mut(|m| m.request_focus(editor_id));
                    ui.ctx().output_mut(|o| {
                        match &mut o.ime {
                            Some(ime) => ime.should_interrupt_composition = true,
                            None => {
                                o.ime = Some(egui::output::IMEOutput {
                                    rect: ime_r,
                                    cursor_rect: ime_r,
                                    should_interrupt_composition: true,
                                    purpose: egui::IMEPurpose::Normal,
                                });
                            }
                        }
                    });
                    ui.ctx().request_repaint();
                    if let Some(c) = crate::plugin_host::script_docs::diff(&before, &after) {
                        crate::plugin_host::script_docs::changed(r, vec![c]);
                    }
                    self.game.doc.set_props(
                        "Edit script",
                        vec![(r, rbx_dom_weak::ustr("Source"), Variant::String(after))],
                        Some(format!("source:{r:?}")),
                    );
                }
            } else if b.autocomplete.open {
                let now_focused = ui.ctx().memory(|m| m.has_focus(editor_id));
                if !now_focused {
                    let pointer_in_popup = b.autocomplete.popup_rect.is_some_and(|pr| {
                        ui.ctx()
                            .input(|i| i.pointer.interact_pos().is_some_and(|p| pr.contains(p)))
                    });
                    if pointer_in_popup {
                        // Touching/clicking down on a completion row fires TextEdit's
                        // `clicked_elsewhere()` before pointer-up triggers `clicked`.
                        // Keep focus AND `PlatformOutput::ime` alive on this exact frame
                        // so `eframe` never blurs the hidden input and closes the OS keyboard.
                        let ime_r = caret_rect.unwrap_or(code_rect);
                        crate::android_bridge::keep_keyboard_alive();
                        ui.ctx().memory_mut(|m| m.request_focus(editor_id));
                        ui.ctx().output_mut(|o| {
                            if o.ime.is_none() {
                                o.ime = Some(egui::output::IMEOutput {
                                    rect: ime_r,
                                    cursor_rect: ime_r,
                                    should_interrupt_composition: false,
                                    purpose: egui::IMEPurpose::Normal,
                                });
                            }
                        });
                    } else {
                        b.autocomplete.dismiss();
                    }
                }
            }
        }

        if buf_needs_repaint(self.scripts.bufs.get(&r)) {
            ui.ctx().request_repaint_after(Duration::from_millis(300));
        }
    }

    /// Global Find in All Scripts (`Ctrl+Shift+F`) modal window.
    pub fn script_global_find_ui(&mut self, ctx: &egui::Context) {
        let open_shortcut = ctx.input_mut(|i| {
            i.consume_shortcut(&egui::KeyboardShortcut::new(
                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                egui::Key::F,
            ))
        });
        if open_shortcut {
            self.scripts.global_find.open = true;
            self.scripts.global_find.focus = true;
            self.scripts.global_find.last_query_key.clear();
        }
        if !self.scripts.global_find.open {
            return;
        }
        let dom = &self.game.doc.dom;
        let live_bufs: HashMap<Ref, String> = self
            .scripts
            .bufs
            .iter()
            .map(|(&r, b)| (r, b.text.clone()))
            .collect();
        if let Some((script_ref, line)) = decor::draw_global_find_window(
            ctx,
            &mut self.scripts.global_find,
            |q, mc, ww| edit_ops::search_all_scripts(dom, &live_bufs, q, mc, ww),
        ) {
            self.open_script.push(script_ref);
            self.scripts.goto.insert(script_ref, line);
            self.scripts.global_find.open = false;
        }
    }

    /// Opens the script at instance path `path` (as the profiler names it),
    /// at `line` if given. False when no script has that path.
    pub fn open_script_named(&mut self, path: &str, line: Option<u32>) -> bool {
        let found = self
            .game
            .doc
            .dom
            .descendants()
            .filter(|i| matches!(i.class.as_str(), "Script" | "LocalScript" | "ModuleScript"))
            .map(|i| i.referent())
            .find(|&r| self.full_name(r) == path);
        match found {
            Some(r) => {
                self.open_script.push(r);
                if let Some(l) = line {
                    self.scripts.goto.insert(r, l as usize);
                }
                true
            }
            None => {
                self.warn(format!("MicroProfiler: no script named {path} in the DataModel being shown"));
                false
            }
        }
    }

    pub(crate) fn full_name(&self, r: Ref) -> String {
        let root = self.game.doc.dom.root_ref();
        let mut parts = Vec::new();
        let mut cur = r;
        while let Some(i) = self.game.doc.dom.get_by_ref(cur) {
            if cur == root {
                break;
            }
            parts.push(i.name.clone());
            cur = i.parent();
        }
        parts.reverse();
        parts.join(".")
    }
}

fn finalize_color_picker_undo(
    ctx: &egui::Context,
    editor_id: egui::Id,
    text: &str,
    picker: &color_swatches::ColorPickerPopup,
) {
    if !picker.undo_pushed || text == picker.original_text {
        return;
    }
    let mut st = egui::TextEdit::load_state(ctx, editor_id).unwrap_or_default();
    let len = text.chars().count();
    let cur = st
        .cursor
        .char_range()
        .map(|cr| {
            egui::text::CCursorRange::two(
                egui::text::CCursor::new(cr.secondary.index.0.min(len)),
                egui::text::CCursor::new(cr.primary.index.0.min(len)),
            )
        })
        .unwrap_or_else(|| egui::text::CCursorRange::one(egui::text::CCursor::new(len)));
    let mut undoer = st.undoer();
    undoer.add_undo(&(cur, text.to_owned()));
    st.set_undoer(undoer);
    st.store(ctx, editor_id);
}

fn apply_color_picker_edit(
    ctx: &egui::Context,
    editor_id: egui::Id,
    text: &mut String,
    picker: &mut color_swatches::ColorPickerPopup,
    new_literal: &str,
) -> bool {
    if picker.range.end > text.len()
        || !text.is_char_boundary(picker.range.start)
        || !text.is_char_boundary(picker.range.end)
        || &text[picker.range.clone()] != picker.last_literal.as_str()
    {
        return false;
    }
    if picker.last_literal == new_literal {
        return false;
    }

    let mut st = egui::TextEdit::load_state(ctx, editor_id).unwrap_or_default();
    let old_char_len = text.chars().count();
    let cur_range = st.cursor.char_range().unwrap_or_else(|| {
        let at = text[..picker.range.start].chars().count();
        egui::text::CCursorRange::one(egui::text::CCursor::new(at))
    });

    if !picker.undo_pushed {
        let mut undoer = st.undoer();
        undoer.add_undo(&(cur_range, text.clone()));
        st.set_undoer(undoer);
        picker.undo_pushed = true;
    }

    let start_char = text[..picker.range.start].chars().count();
    let old_end_char = text[..picker.range.end].chars().count();
    text.replace_range(picker.range.clone(), new_literal);
    picker.range = picker.range.start..(picker.range.start + new_literal.len());
    picker.last_literal = new_literal.to_string();

    let new_end_char = text[..picker.range.end].chars().count();
    let new_char_len = text.chars().count();
    let delta = new_end_char as isize - old_end_char as isize;
    let adjust = |idx: usize| -> usize {
        let idx = idx.min(old_char_len);
        if idx >= old_end_char {
            ((idx as isize + delta).max(0) as usize).min(new_char_len)
        } else if idx > start_char {
            new_end_char.min(new_char_len)
        } else {
            idx.min(new_char_len)
        }
    };
    let next_cur = egui::text::CCursorRange::two(
        egui::text::CCursor::new(adjust(cur_range.secondary.index.0)),
        egui::text::CCursor::new(adjust(cur_range.primary.index.0)),
    );
    st.cursor.set_char_range(Some(next_cur));
    st.store(ctx, editor_id);
    true
}

fn buf_needs_repaint(b: Option<&ScriptBuf>) -> bool {
    b.is_some_and(|b| b.checked.as_deref() != Some(b.text.as_str()))
}

// ------------------------------------------------------------------ Phase 2B addon helpers

fn load_cursor_bytes(ctx: &egui::Context, editor_id: egui::Id, text: &str) -> (usize, usize) {
    let Some(st) = egui::TextEdit::load_state(ctx, editor_id) else {
        return (0, 0);
    };
    let Some(cr) = st.cursor.char_range() else {
        return (0, 0);
    };
    let char_to_byte = |ci: usize| {
        text.char_indices()
            .nth(ci)
            .map_or(text.len(), |(idx, _)| idx)
    };
    (char_to_byte(cr.primary.index.0), char_to_byte(cr.secondary.index.0))
}

fn clamp_char_boundary(text: &str, byte: usize) -> usize {
    let mut b = byte.min(text.len());
    while b > 0 && !text.is_char_boundary(b) {
        b -= 1;
    }
    b
}

fn byte_to_clamped_char(text: &str, byte: usize) -> usize {
    let b = clamp_char_boundary(text, byte);
    text[..b].chars().count()
}

fn apply_addon_text_edits(text: &mut String, edits: &[crate::addons::host::ScriptTextEdit]) {
    let mut sorted: Vec<&crate::addons::host::ScriptTextEdit> = edits.iter().collect();
    sorted.sort_by(|a, b| b.start.cmp(&a.start).then_with(|| b.end.cmp(&a.end)));
    for e in sorted {
        let s = clamp_char_boundary(text, e.start);
        let end = clamp_char_boundary(text, e.end.max(s));
        text.replace_range(s..end, &e.text);
    }
}

fn word_at_byte(text: &str, byte: usize) -> String {
    let bytes = text.as_bytes();
    let idx = byte.min(bytes.len());
    let is_id = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut s = idx;
    while s > 0 && is_id(bytes[s - 1]) {
        s -= 1;
    }
    let mut e = idx;
    while e < bytes.len() && is_id(bytes[e]) {
        e += 1;
    }
    text.get(s..e).unwrap_or("").to_string()
}

fn clamp_autocomplete_anchor(
    caret: egui::Rect,
    screen: egui::Rect,
    ime_h_raw: f32,
    zoom: f32,
    item_count: usize,
) -> egui::Rect {
    if ime_h_raw <= 0.0 || item_count == 0 {
        return caret;
    }
    const ROW_H: f32 = 22.0;
    const MAX_ROWS: usize = 10;
    const POPUP_W: f32 = 340.0;
    let ime_h = ime_h_raw / zoom.max(0.5);
    let visible_bottom = (screen.bottom() - ime_h - 4.0).max(screen.top() + 56.0);
    let raw_bottom = (screen.bottom() - ime_h_raw - 4.0).max(screen.top() + 56.0);
    let raw_avail_h = (raw_bottom - screen.top() - 8.0).max(ROW_H + 6.0);
    let raw_max_rows = ((raw_avail_h - 6.0) / ROW_H).floor().max(1.0) as usize;
    let visible_rows = item_count.min(MAX_ROWS).min(raw_max_rows);
    let popup_h = visible_rows as f32 * ROW_H + 6.0;
    let popup_w = POPUP_W.min((screen.width() - 16.0).max(160.0));

    if caret.bottom() + 2.0 + popup_h <= visible_bottom {
        return caret;
    }
    let desired_top = if caret.top() - popup_h - 2.0 >= screen.top() + 4.0 {
        (caret.top() - popup_h - 2.0).min((visible_bottom - popup_h).max(screen.top() + 4.0))
    } else {
        (visible_bottom - popup_h).max(screen.top() + 4.0)
    };
    let mut x = caret.left();
    if desired_top + popup_h > caret.top() && desired_top < caret.bottom() {
        if caret.right() + 12.0 + popup_w <= screen.right() - 4.0 {
            x = caret.right() + 12.0;
        }
    }
    let anchor_bottom = desired_top - 2.0;
    egui::Rect::from_min_max(
        egui::pos2(x, anchor_bottom - caret.height()),
        egui::pos2(x + caret.width(), anchor_bottom),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens() {
        let t = tokenize("local x = 5 -- hi\nprint(\"a\")");
        let kinds: Vec<Tok> = t
            .iter()
            .filter(|(_, k)| *k != Tok::Plain || false)
            .map(|(_, k)| *k)
            .collect();
        assert_eq!(kinds[0], Tok::Keyword);
        assert!(
            kinds.contains(&Tok::Num)
                && kinds.contains(&Tok::Comment)
                && kinds.contains(&Tok::Str)
                && kinds.contains(&Tok::Global)
        );
    }

    #[test]
    fn syntax_error_line() {
        let e = runtime::check_syntax("local a = 1\nlocal = 2\n", "Workspace.S").unwrap();
        assert_eq!(e.0, 2, "{e:?}");
    }

    #[test]
    fn diagnostics_report_multiple_syntax_errors_and_warnings() {
        let src = "wait(1)\nlocal a = 1\ne\npoop\nlocal x = task.wait(1)\nshared.po\n";
        let diags = runtime::check_diagnostics(src, "Workspace.S");
        let errors: Vec<_> = diags
            .iter()
            .filter(|d| d.severity == runtime::DiagSeverity::Error)
            .collect();
        let warnings: Vec<_> = diags
            .iter()
            .filter(|d| d.severity == runtime::DiagSeverity::Warning)
            .collect();
        assert!(errors.len() >= 3, "expected multiple syntax errors, got {errors:?}");
        assert_eq!(warnings.len(), 1, "expected 1 deprecation warning for bare wait(), got {warnings:?}");
        assert_eq!(warnings[0].line, 1);
    }

    #[test]
    fn shift_click_preserves_selection_across_rapid_clicks_and_focus_loss() {
        let ctx = egui::Context::default();
        let id = egui::Id::new("shift_click_test_ed");
        let mut text = "alpha beta gamma delta\nepsilon zeta eta theta".to_string();

        let mut step = |events: Vec<egui::Event>, time: f64| -> (Arc<egui::Galley>, egui::Pos2) {
            let mut raw = egui::RawInput::default();
            raw.time = Some(time);
            raw.events = events;
            raw.focused = true;
            let mut res = None;
            let mut full = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let out = egui::TextEdit::multiline(&mut text).id(id).show(ui);
                    res = Some((out.galley, out.galley_pos));
                });
            });
            full.textures_delta.clear();
            res.unwrap()
        };

        let (g, gp) = step(vec![], 0.0);
        let pos_of = |ch: usize| {
            let r = g.pos_from_cursor(egui::text::CCursor::new(ch));
            gp + r.center().to_vec2()
        };
        let p0 = pos_of(0);
        let p1 = pos_of(12);
        let p2 = pos_of(14);
        let p3 = pos_of(30);

        // 1. Click at char 0
        step(
            vec![
                egui::Event::PointerMoved(p0),
                egui::Event::PointerButton {
                    pos: p0,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            1.0,
        );
        step(
            vec![egui::Event::PointerButton {
                pos: p0,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            1.05,
        );

        // 2. Shift+Click at char 12
        step(
            vec![
                egui::Event::PointerMoved(p1),
                egui::Event::PointerButton {
                    pos: p1,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::SHIFT,
                },
            ],
            1.1,
        );
        step(
            vec![egui::Event::PointerButton {
                pos: p1,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::SHIFT,
            }],
            1.15,
        );

        // 3. Rapid second Shift+Click right next to p1 (within 0.4s & 6px) must NOT trigger double-click!
        step(
            vec![
                egui::Event::PointerMoved(p2),
                egui::Event::PointerButton {
                    pos: p2,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::SHIFT,
                },
            ],
            1.2,
        );
        let st = egui::TextEdit::load_state(&ctx, id).unwrap();
        let cr = st.cursor.char_range().unwrap();
        let (lo, hi) = (cr.primary.index.0.min(cr.secondary.index.0), cr.primary.index.0.max(cr.secondary.index.0));
        assert_eq!(lo, 0, "rapid Shift+Click must keep anchor at 0, got {cr:?}");
        assert!(hi >= 12, "rapid Shift+Click must extend selection past 12, got {cr:?}");

        // 4. Briefly surrender focus (e.g. clicking scrollbar), then Shift+Click further down -> anchor MUST survive!
        ctx.memory_mut(|m| m.surrender_focus(id));
        step(vec![], 2.0);
        step(
            vec![
                egui::Event::PointerMoved(p3),
                egui::Event::PointerButton {
                    pos: p3,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::SHIFT,
                },
            ],
            2.1,
        );
        let st2 = egui::TextEdit::load_state(&ctx, id).unwrap();
        let cr2 = st2.cursor.char_range().unwrap();
        let (lo2, hi2) = (cr2.primary.index.0.min(cr2.secondary.index.0), cr2.primary.index.0.max(cr2.secondary.index.0));
        assert_eq!(lo2, 0, "Shift+Click after focus loss must keep anchor at 0, got {cr2:?}");
        assert!(hi2 >= 25, "Shift+Click after focus loss must extend to ~30, got {cr2:?}");
    }

    #[test]
    fn expanded_tokenizer_classifies_all_luau_token_kinds() {
        let src = "export type Foo = number\nlocal x: Foo = true\nself:Run(\"hi\\n\")\nobj.Prop = foo(1)";
        let toks: Vec<(&str, Tok)> = tokenize_highlight(src)
            .into_iter()
            .filter(|(r, t)| !(*t == Tok::Plain && src[r.clone()].trim().is_empty()))
            .map(|(r, t)| (&src[r], t))
            .collect();

        assert!(toks.contains(&("export", Tok::TypeKeyword)));
        assert!(toks.contains(&("type", Tok::TypeKeyword)));
        assert!(toks.contains(&("true", Tok::BoolNil)));
        assert!(toks.contains(&("Foo", Tok::TypeAnnotation)));
        assert!(toks.contains(&("self", Tok::SelfVar)));
        assert!(toks.contains(&("Run", Tok::MethodCall)));
        assert!(toks.contains(&("\\n", Tok::StringEscape)));
        assert!(toks.contains(&("Prop", Tok::Property)));
        assert!(toks.contains(&("foo", Tok::FunctionCall)));
        assert!(toks.contains(&("(", Tok::Bracket)));
        assert!(toks.contains(&(")", Tok::Bracket)));
    }

    #[test]
    fn highlight_tokenizer_handles_const_attributes_and_interpolated_strings() {
        let src = "@native\nconst TAG = `f\\0{foo(1)}`\nlocal const = 1\nif const then print(t.const) end";
        let raw = tokenize_highlight(src);
        // Contiguous byte coverage with no gaps or overlaps.
        let mut cursor = 0usize;
        for (r, _) in &raw {
            assert_eq!(r.start, cursor, "gap or overlap in highlight tokens: {raw:?}");
            cursor = r.end;
        }
        assert_eq!(cursor, src.len());

        let toks: Vec<(&str, Tok)> = raw
            .into_iter()
            .filter(|(r, t)| !(*t == Tok::Plain && src[r.clone()].trim().is_empty()))
            .map(|(r, t)| (&src[r], t))
            .collect();
        assert!(toks.contains(&("native", Tok::TypeKeyword)), "{toks:?}");
        assert!(toks.contains(&("const", Tok::Keyword)), "{toks:?}");
        assert!(toks.contains(&("\\0", Tok::StringEscape)), "{toks:?}");
        assert!(toks.contains(&("foo", Tok::FunctionCall)), "{toks:?}");
        assert!(toks.contains(&("const", Tok::Plain)), "{toks:?}");
        assert!(toks.contains(&("const", Tok::Property)), "{toks:?}");
    }

    #[test]
    fn script_theme_applies_token_bold_italic_underline_and_colors() {
        let mut st = rustudio_addons::ScriptTheme::base_light();
        st.tokens.keyword.bold = true;
        st.tokens.comment.italic = true;
        st.tokens.comment.underline = true;
        let resolved = ResolvedScriptTheme::from_addon(&st);
        let job = highlight_with_theme(
            "local x = 1 -- note",
            &[],
            None,
            &[],
            None,
            FontId::monospace(13.0),
            &resolved,
        );
        let kw_sec = job
            .sections
            .iter()
            .find(|s| &job.text[s.byte_range.start.0..s.byte_range.end.0] == "local")
            .unwrap();
        assert_eq!(kw_sec.format.font_id.family, egui::FontFamily::Name("mono-bold".into()));
        assert_eq!(kw_sec.format.color, crate::addons::rgba_to_color32(st.tokens.keyword.color));

        let cmt_sec = job
            .sections
            .iter()
            .find(|s| &job.text[s.byte_range.start.0..s.byte_range.end.0] == "-- note")
            .unwrap();
        assert!(cmt_sec.format.italics);
        assert_ne!(cmt_sec.format.underline, Stroke::NONE);
    }

    #[test]
    fn color_swatch_leading_space_preserves_galley_caret_positions() {
        let src = "local a, b = Color3.fromRGB(255, 0, 0), Color3.fromHex(\"#00FF00\")";
        let swatches = color_swatches::find_swatches(src);
        assert_eq!(swatches.len(), 2);
        let starts: Vec<usize> = swatches.iter().map(|s| s.range.start).collect();
        let slot_w = color_swatches::swatch_slot_width(11.0);
        let resolved = ResolvedScriptTheme::from_addon(&rustudio_addons::ScriptTheme::base_dark());

        let job = highlight_with_theme_and_swatches(
            src,
            &[],
            None,
            &[],
            None,
            &starts,
            slot_w,
            FontId::monospace(14.0),
            &resolved,
        );
        // Zero bytes inserted or removed: TextEdit byte/char offsets stay 1:1.
        assert_eq!(job.text, src);

        let ctx = egui::Context::default();
        let mut galley_opt: Option<Arc<egui::Galley>> = None;
        ctx.run_ui(egui::RawInput::default(), |ui| {
            galley_opt = Some(ui.fonts_mut(|f| f.layout_job(job.clone())));
        })
        .textures_delta
        .clear();
        let galley = galley_opt.expect("galley laid out");
        let c0 = src[..swatches[0].range.start].chars().count();
        let c1 = src[..swatches[1].range.start].chars().count();
        let before_c0 = galley.pos_from_cursor(egui::text::CCursor::new(c0 - 1));
        let at_c0 = galley.pos_from_cursor(egui::text::CCursor::new(c0));
        let at_c1 = galley.pos_from_cursor(egui::text::CCursor::new(c1));
        assert!(
            at_c0.min.x - before_c0.min.x >= slot_w,
            "first Color3 must have leading_space gap before 'C'"
        );
        assert!(
            at_c1.min.x > at_c0.min.x + slot_w,
            "second Color3 on same line must sit cleanly after first call"
        );
        // Round-trip cursor_from_pos at every character index in the line.
        for ch_idx in 0..=src.chars().count() {
            let p = galley.pos_from_cursor(egui::text::CCursor::new(ch_idx));
            let back = galley.cursor_from_pos(egui::vec2(p.min.x + 0.2, p.center().y));
            assert_eq!(
                back.index.0, ch_idx,
                "cursor_from_pos drifted at char index {ch_idx}"
            );
        }
    }

    #[test]
    fn color_picker_live_edits_undo_in_single_step() {
        let ctx = egui::Context::default();
        let editor_id = egui::Id::new("test_color_picker_undo");
        let mut text = "local c = Color3.fromRGB(255, 0, 0)\nprint(c)".to_string();
        let orig = text.clone();
        let sw = color_swatches::find_swatches(&text).remove(0);

        let mut st = egui::text_edit::TextEditState::default();
        let end_char = text.chars().count();
        st.cursor
            .set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(end_char))));
        st.store(&ctx, editor_id);

        let mut picker = color_swatches::ColorPickerPopup::open(
            &sw,
            &text,
            egui::Rect::from_min_size(egui::pos2(10.0, 10.0), egui::vec2(11.0, 11.0)),
            1,
        );

        // Simulate multiple live drag frames with varying literal lengths.
        assert!(apply_color_picker_edit(&ctx, editor_id, &mut text, &mut picker, "Color3.fromRGB(1, 2, 3)"));
        assert!(apply_color_picker_edit(&ctx, editor_id, &mut text, &mut picker, "Color3.fromRGB(12, 34, 56)"));
        assert!(apply_color_picker_edit(&ctx, editor_id, &mut text, &mut picker, "Color3.fromRGB(128, 200, 255)"));
        assert_eq!(text, "local c = Color3.fromRGB(128, 200, 255)\nprint(c)");
        finalize_color_picker_undo(&ctx, editor_id, &text, &picker);

        // One Ctrl+Z must revert the entire drag session back to the original script.
        let mut st = egui::TextEdit::load_state(&ctx, editor_id).unwrap();
        let cur = st.cursor.char_range().unwrap();
        let mut undoer = st.undoer();
        let undone = undoer
            .undo(&(cur, text.clone()))
            .cloned()
            .expect("undo entry exists");
        assert_eq!(undone.1, orig);

        // One Redo must restore the final color.
        let redone = undoer
            .redo(&undone)
            .cloned()
            .expect("redo entry exists");
        assert_eq!(redone.1, "local c = Color3.fromRGB(128, 200, 255)\nprint(c)");
        st.set_undoer(undoer);
        st.store(&ctx, editor_id);
    }

    #[test]
    fn large_and_minified_scripts_collapse_to_single_plain_section() {
        let normal = "local x = 1\nprint(x)\n";
        assert!(!should_plain_highlight(normal));
        let st = ResolvedScriptTheme::active();
        let job_normal = highlight_with_theme_and_swatches(
            normal,
            &[],
            None,
            &[],
            None,
            &[],
            0.0,
            FontId::monospace(13.0),
            &st,
        );
        assert!(job_normal.sections.len() > 1);

        // Single huge line (minified/obfuscated Luau) collapses to 1 LayoutSection.
        let minified = format!("local t = {{{}}}", "1,".repeat(3000));
        assert!(should_plain_highlight(&minified));
        let job_min = highlight_with_theme_and_swatches(
            &minified,
            &[],
            None,
            &[],
            None,
            &[],
            0.0,
            FontId::monospace(13.0),
            &st,
        );
        assert_eq!(job_min.sections.len(), 1);
        assert_eq!(job_min.text, minified);

        // Total size > 64 KiB collapses to 1 LayoutSection.
        let huge = "local a = 1\n".repeat(6000);
        assert!(huge.len() > LARGE_SCRIPT_HIGHLIGHT_BYTES);
        assert!(should_plain_highlight(&huge));
        let job_huge = highlight_with_theme_and_swatches(
            &huge,
            &[],
            None,
            &[],
            None,
            &[],
            0.0,
            FontId::monospace(13.0),
            &st,
        );
        assert_eq!(job_huge.sections.len(), 1);
    }

    #[test]
    fn font_atlas_rebuild_invalidates_cached_script_galleys() {
        let ctx = egui::Context::default();
        let mut app = crate::app::RustudioApp::new_in(
            &ctx,
            None,
            None,
            None,
            crate::app::Harness::test_empty(),
            false,
        );
        let ws = app
            .ed
            .game
            .doc
            .find_child(app.ed.game.doc.dom.root_ref(), "Workspace")
            .expect("Workspace");
        let script = app.ed.game.doc.insert(
            ws,
            rbx_dom_weak::InstanceBuilder::new("Script")
                .with_name("AtlasTest")
                .with_property("Source", "local x = 1\nprint(x)\n"),
        );

        let draw_frame = |app: &mut crate::app::RustudioApp| {
            let mut full = ctx.run_ui(egui::RawInput::default(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    app.ed.script_tab_ui(ui, script);
                });
            });
            full.textures_delta.clear();
        };

        draw_frame(&mut app);
        let (galley_k1, galley_1) = app
            .ed
            .scripts
            .bufs
            .get(&script)
            .and_then(|b| b.cached_galley.as_ref())
            .map(|(k, g)| (*k, Arc::clone(g)))
            .expect("cached_galley populated");
        let (gutter_k1, gutter_1) = app
            .ed
            .scripts
            .bufs
            .get(&script)
            .and_then(|b| b.cached_gutter.as_ref())
            .map(|(k, g)| (*k, Arc::clone(g)))
            .expect("cached_gutter populated");

        // Second unchanged frame reuses both cached galleys.
        draw_frame(&mut app);
        let (galley_k2, galley_2) = app
            .ed
            .scripts
            .bufs
            .get(&script)
            .and_then(|b| b.cached_galley.as_ref())
            .map(|(k, g)| (*k, Arc::clone(g)))
            .expect("cached_galley still populated");
        let (gutter_k2, gutter_2) = app
            .ed
            .scripts
            .bufs
            .get(&script)
            .and_then(|b| b.cached_gutter.as_ref())
            .map(|(k, g)| (*k, Arc::clone(g)))
            .expect("cached_gutter still populated");
        assert_eq!(galley_k1, galley_k2);
        assert!(Arc::ptr_eq(&galley_1, &galley_2));
        assert_eq!(gutter_k1, gutter_k2);
        assert!(Arc::ptr_eq(&gutter_1, &gutter_2));

        // Adding a font rebuilds egui's font atlas (bumping font_atlas_generation);
        // both script galley caches must miss and re-layout against the new atlas.
        let base = ctx.fonts(|f| f.definitions().font_data.values().next().unwrap().clone());
        ctx.add_font(egui::epaint::text::FontInsert::new(
            "test:script_atlas_rebuild",
            (*base).clone(),
            vec![egui::epaint::text::InsertFontFamily {
                family: egui::FontFamily::Name("test:script_atlas_rebuild".into()),
                priority: egui::epaint::text::FontPriority::Highest,
            }],
        ));

        draw_frame(&mut app);
        let (galley_k3, galley_3) = app
            .ed
            .scripts
            .bufs
            .get(&script)
            .and_then(|b| b.cached_galley.as_ref())
            .map(|(k, g)| (*k, Arc::clone(g)))
            .expect("cached_galley rebuilt");
        let (gutter_k3, gutter_3) = app
            .ed
            .scripts
            .bufs
            .get(&script)
            .and_then(|b| b.cached_gutter.as_ref())
            .map(|(k, g)| (*k, Arc::clone(g)))
            .expect("cached_gutter rebuilt");
        assert_ne!(
            galley_k1, galley_k3,
            "rebuilding the font atlas must invalidate cached_galley key"
        );
        assert!(
            !Arc::ptr_eq(&galley_1, &galley_3),
            "rebuilding the font atlas must replace cached_galley with freshly laid-out UVs"
        );
        assert_ne!(
            gutter_k1, gutter_k3,
            "rebuilding the font atlas must invalidate cached_gutter key"
        );
        assert!(
            !Arc::ptr_eq(&gutter_1, &gutter_3),
            "rebuilding the font atlas must replace cached_gutter with freshly laid-out UVs"
        );
    }
}
