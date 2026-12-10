//! Markdown for the Orca Agent chat transcript: parsed once into blocks, drawn as styled GPUI elements.
//!
//! Headings, paragraphs (line breaks kept), bullet / numbered / task lists, block quotes, tables, rules, inline
//! `code`, **bold**, *italic*, ~~strike~~ and links, and fenced code blocks with a language label, a Copy button
//! and light syntax colors. `parse` is pure, so it is unit-tested; a finished message keeps its blocks (see
//! `ChatLine::blocks`), only the streaming message is parsed while it grows.

use std::borrow::Cow;
use std::ops::Range;

use gpui::{
    AnyElement, ClickEvent, Context, FontStyle, FontWeight, HighlightStyle, InteractiveElement, IntoElement, ParentElement, Rgba, SharedString, StatefulInteractiveElement,
    StrikethroughStyle, Styled, StyledText, UnderlineStyle, div, prelude::FluentBuilder, px,
};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

use super::Workbench;

// ---- model ----

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Flags {
    bold: bool,
    italic: bool,
    strike: bool,
    code: bool,
    link: bool,
}

impl Flags {
    fn any(self) -> bool {
        self.bold || self.italic || self.strike || self.code || self.link
    }
}

/// A run of text with the styles of its parts. Spans never overlap.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Inline {
    pub text: String,
    spans: Vec<(Range<usize>, Flags)>,
}

impl Inline {
    fn push(&mut self, piece: &str, flags: Flags) {
        if piece.is_empty() {
            return;
        }
        let start = self.text.len();
        self.text.push_str(piece);
        if flags.any() {
            self.spans.push((start..self.text.len(), flags));
        }
    }

    fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tok {
    Keyword,
    String,
    Number,
    Comment,
    Type,
    Function,
    Added,
    Removed,
    Meta,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Block {
    /// A paragraph, heading or list item. `marker` is the bullet / number of a list item (empty for a continuation).
    Text { inline: Inline, marker: Option<String>, heading: Option<u8>, indent: usize, quote: bool },
    Code { lang: String, code: String, tokens: Vec<(Range<usize>, Tok)>, indent: usize },
    Table { header: Vec<Inline>, rows: Vec<Vec<Inline>> },
    Rule,
}

// ---- parsing ----

struct TableState {
    header: Vec<Inline>,
    rows: Vec<Vec<Inline>>,
    row: Vec<Inline>,
}

struct Builder {
    blocks: Vec<Block>,
    inline: Inline,
    flags: Flags,
    /// One entry per open list: the number of the next item of an ordered list.
    lists: Vec<Option<u64>>,
    quote: usize,
    marker: Option<String>,
    heading: Option<u8>,
    code: Option<(String, String)>,
    table: Option<TableState>,
}

impl Builder {
    fn indent(&self) -> usize {
        self.lists.len().saturating_sub(1)
    }

    /// Ends the text being collected as one block (nothing if it is empty and no list marker waits).
    fn flush(&mut self) {
        if self.table.is_some() {
            return;
        }
        if self.inline.is_empty() && self.marker.is_none() {
            return;
        }
        let inline = std::mem::take(&mut self.inline);
        // A second paragraph inside a list item lines up under the first.
        let marker = self.marker.take().or_else(|| (!self.lists.is_empty()).then(String::new));
        self.blocks.push(Block::Text { inline, marker, heading: self.heading, indent: self.indent(), quote: self.quote > 0 });
    }
}

/// Close an odd number of fences so streaming markdown does not flicker mid-block.
pub(crate) fn close_incomplete_fences(text: &str) -> Cow<'_, str> {
    let mut fences = 0usize;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            fences += 1;
        }
    }
    if fences % 2 == 1 {
        let mut owned = text.to_owned();
        if !owned.ends_with('\n') {
            owned.push('\n');
        }
        owned.push_str("```");
        Cow::Owned(owned)
    } else {
        Cow::Borrowed(text)
    }
}

/// Parse while a reply is still streaming (stable incomplete fences).
pub(crate) fn parse_streaming(text: &str) -> Vec<Block> {
    parse(close_incomplete_fences(text).as_ref())
}

pub(crate) fn parse(text: &str) -> Vec<Block> {
    let options = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS | Options::ENABLE_TABLES | Options::ENABLE_GFM;
    let mut b = Builder { blocks: Vec::new(), inline: Inline::default(), flags: Flags::default(), lists: Vec::new(), quote: 0, marker: None, heading: None, code: None, table: None };

    for event in Parser::new_ext(text, options) {
        match event {
            Event::Start(Tag::Paragraph) => {}
            Event::End(TagEnd::Paragraph) => b.flush(),
            Event::Start(Tag::Heading { level, .. }) => {
                b.flush();
                b.heading = Some(level as u8);
            }
            Event::End(TagEnd::Heading(_)) => {
                b.flush();
                b.heading = None;
            }
            Event::Start(Tag::BlockQuote(_)) => {
                b.flush();
                b.quote += 1;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                b.flush();
                b.quote = b.quote.saturating_sub(1);
            }
            Event::Start(Tag::List(start)) => {
                b.flush();
                b.lists.push(start);
            }
            Event::End(TagEnd::List(_)) => {
                b.flush();
                b.lists.pop();
            }
            Event::Start(Tag::Item) => {
                b.flush();
                let marker = match b.lists.last_mut() {
                    Some(Some(next)) => {
                        let marker = format!("{next}.");
                        *next += 1;
                        marker
                    }
                    _ => "•".to_owned(),
                };
                b.marker = Some(marker);
            }
            Event::End(TagEnd::Item) => b.flush(),
            Event::TaskListMarker(checked) => b.marker = Some(if checked { "☑" } else { "☐" }.to_owned()),
            Event::Start(Tag::CodeBlock(kind)) => {
                b.flush();
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => info.split_whitespace().next().unwrap_or("").to_owned(),
                    CodeBlockKind::Indented => String::new(),
                };
                b.code = Some((lang, String::new()));
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some((lang, code)) = b.code.take() {
                    let code = code.trim_end_matches('\n').to_owned();
                    let tokens = highlight(&lang, &code);
                    let indent = b.lists.len();
                    b.blocks.push(Block::Code { lang, code, tokens, indent });
                }
            }
            Event::Start(Tag::Table(_)) => {
                b.flush();
                b.table = Some(TableState { header: Vec::new(), rows: Vec::new(), row: Vec::new() });
            }
            Event::End(TagEnd::TableHead) => {
                if let Some(table) = b.table.as_mut() {
                    table.header = std::mem::take(&mut table.row);
                }
            }
            Event::End(TagEnd::TableRow) => {
                if let Some(table) = b.table.as_mut() {
                    let row = std::mem::take(&mut table.row);
                    table.rows.push(row);
                }
            }
            Event::End(TagEnd::TableCell) => {
                let cell = std::mem::take(&mut b.inline);
                if let Some(table) = b.table.as_mut() {
                    table.row.push(cell);
                }
            }
            Event::End(TagEnd::Table) => {
                if let Some(table) = b.table.take() {
                    b.blocks.push(Block::Table { header: table.header, rows: table.rows });
                }
            }
            Event::Rule => {
                b.flush();
                b.blocks.push(Block::Rule);
            }
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => match b.code.as_mut() {
                Some((_, code)) => code.push_str(&text),
                None => {
                    let flags = b.flags;
                    b.inline.push(&text, flags);
                }
            },
            Event::Code(text) => {
                let flags = Flags { code: true, ..b.flags };
                b.inline.push(&text, flags);
            }
            Event::SoftBreak | Event::HardBreak => match b.code.as_mut() {
                Some((_, code)) => code.push('\n'),
                None => {
                    let flags = b.flags;
                    b.inline.push("\n", flags);
                }
            },
            Event::Start(Tag::Strong) => b.flags.bold = true,
            Event::End(TagEnd::Strong) => b.flags.bold = false,
            Event::Start(Tag::Emphasis) => b.flags.italic = true,
            Event::End(TagEnd::Emphasis) => b.flags.italic = false,
            Event::Start(Tag::Strikethrough) => b.flags.strike = true,
            Event::End(TagEnd::Strikethrough) => b.flags.strike = false,
            Event::Start(Tag::Link { .. }) => b.flags.link = true,
            Event::End(TagEnd::Link) => b.flags.link = false,
            _ => {}
        }
    }
    b.flush();
    b.blocks
}

// ---- syntax colors ----

#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    Plain,
    Diff,
    Json,
    CLike(&'static [&'static str]),
    Hash(&'static [&'static str]),
    Sql,
}

const RUST: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref",
    "return", "self", "Self", "static", "struct", "super", "trait", "true", "type", "unsafe", "use", "where", "while",
];
const JS: &[&str] = &[
    "async", "await", "break", "case", "catch", "class", "const", "continue", "default", "delete", "do", "else", "enum", "export", "extends", "false", "finally", "for", "from", "function", "if",
    "implements", "import", "in", "instanceof", "interface", "let", "new", "null", "of", "private", "protected", "public", "readonly", "return", "static", "super", "switch", "this", "throw", "true", "try",
    "type", "typeof", "undefined", "var", "void", "while", "yield",
];
const GO: &[&str] = &[
    "break", "case", "chan", "const", "continue", "default", "defer", "else", "fallthrough", "for", "func", "go", "goto", "if", "import", "interface", "map", "package", "range", "return", "select",
    "struct", "switch", "type", "var", "true", "false", "nil",
];
const C: &[&str] = &[
    "abstract", "auto", "bool", "break", "case", "catch", "char", "class", "const", "continue", "default", "do", "double", "else", "enum", "extern", "false", "final", "float", "for", "goto", "if",
    "import", "include", "int", "interface", "long", "namespace", "new", "null", "nullptr", "package", "private", "protected", "public", "return", "short", "signed", "sizeof", "static", "struct",
    "switch", "template", "this", "throw", "true", "try", "typedef", "union", "unsigned", "using", "virtual", "void", "volatile", "while",
];
const PY: &[&str] = &[
    "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del", "elif", "else", "except", "False", "finally", "for", "from", "global", "if", "import", "in", "is", "lambda",
    "None", "nonlocal", "not", "or", "pass", "raise", "return", "self", "True", "try", "while", "with", "yield",
];
const SH: &[&str] = &[
    "if", "then", "else", "elif", "fi", "for", "while", "do", "done", "case", "esac", "function", "in", "return", "export", "local", "echo", "cd", "exit", "set", "unset", "source", "true", "false",
];
const DATA: &[&str] = &["true", "false", "null", "yes", "no"];
const SQL: &[&str] = &[
    "select", "from", "where", "insert", "into", "values", "update", "set", "delete", "create", "table", "alter", "drop", "join", "left", "right", "inner", "outer", "on", "group", "by", "order",
    "having", "limit", "and", "or", "not", "null", "as", "distinct", "union", "primary", "key", "index",
];

fn family(lang: &str) -> Family {
    match lang.to_ascii_lowercase().as_str() {
        "rust" | "rs" => Family::CLike(RUST),
        "js" | "javascript" | "jsx" | "ts" | "typescript" | "tsx" | "mjs" | "cjs" => Family::CLike(JS),
        "go" | "golang" => Family::CLike(GO),
        "c" | "h" | "cpp" | "c++" | "cc" | "hpp" | "java" | "cs" | "csharp" | "kotlin" | "swift" | "dart" | "scala" | "php" => Family::CLike(C),
        "py" | "python" => Family::Hash(PY),
        "sh" | "bash" | "shell" | "zsh" | "console" | "powershell" | "ps1" => Family::Hash(SH),
        "yaml" | "yml" | "toml" | "ini" | "ruby" | "rb" | "dockerfile" | "makefile" => Family::Hash(DATA),
        "json" | "jsonc" | "json5" => Family::Json,
        "sql" => Family::Sql,
        "diff" | "patch" => Family::Diff,
        _ => Family::Plain,
    }
}

/// Token ranges of `code` (sorted, non-overlapping, on char boundaries). Plain text has none.
pub(crate) fn highlight(lang: &str, code: &str) -> Vec<(Range<usize>, Tok)> {
    match family(lang) {
        Family::Plain => Vec::new(),
        Family::Diff => diff_tokens(code),
        fam => scan(fam, code),
    }
}

fn diff_tokens(code: &str) -> Vec<(Range<usize>, Tok)> {
    let mut tokens = Vec::new();
    let mut start = 0;
    for line in code.split_inclusive('\n') {
        let body = line.trim_end_matches(['\n', '\r']);
        let tok = if body.starts_with("+++") || body.starts_with("---") || body.starts_with("@@") || body.starts_with("diff ") {
            Some(Tok::Meta)
        } else if body.starts_with('+') {
            Some(Tok::Added)
        } else if body.starts_with('-') {
            Some(Tok::Removed)
        } else {
            None
        };
        if let Some(tok) = tok {
            tokens.push((start..start + body.len(), tok));
        }
        start += line.len();
    }
    tokens
}

fn is_ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte == b'$'
}

fn is_ident(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$'
}

fn scan(fam: Family, code: &str) -> Vec<(Range<usize>, Tok)> {
    let (keywords, line_comment, block_comment, json, sql): (&[&str], Option<&str>, bool, bool, bool) = match fam {
        Family::CLike(words) => (words, Some("//"), true, false, false),
        Family::Hash(words) => (words, Some("#"), false, false, false),
        Family::Json => (DATA, None, false, true, false),
        Family::Sql => (SQL, Some("--"), true, false, true),
        _ => (&[], None, false, false, false),
    };
    let rust = matches!(fam, Family::CLike(words) if std::ptr::eq(words, RUST));
    let bytes = code.as_bytes();
    let n = bytes.len();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < n {
        let b = bytes[i];
        if let Some(marker) = line_comment
            && code[i..].starts_with(marker)
            && (marker != "#" || i == 0 || !is_ident(bytes[i - 1]))
        {
            let end = code[i..].find('\n').map_or(n, |at| i + at);
            tokens.push((i..end, Tok::Comment));
            i = end;
            continue;
        }
        if block_comment && code[i..].starts_with("/*") {
            let end = code[i + 2..].find("*/").map_or(n, |at| i + 2 + at + 2);
            tokens.push((i..end, Tok::Comment));
            i = end;
            continue;
        }
        if b == b'"' || b == b'\'' || (b == b'`' && !rust) {
            // A Rust lifetime (`'a`) is not a string.
            if rust && b == b'\'' {
                let next = code[i + 1..].chars().next();
                let literal = next.is_some_and(|c| c == '\\' || code[i + 1 + c.len_utf8()..].starts_with('\''));
                if !literal {
                    i += 1;
                    continue;
                }
            }
            let mut end = i + 1;
            while end < n && bytes[end] != b {
                if bytes[end] == b'\\' {
                    end += 1;
                }
                if end < n && bytes[end] == b'\n' && b != b'`' {
                    break;
                }
                end += 1;
            }
            let end = if end < n && bytes[end] == b { end + 1 } else { end.min(n) };
            let mut tok = Tok::String;
            if json && code[end..].trim_start().starts_with(':') {
                tok = Tok::Type;
            }
            tokens.push((i..end, tok));
            i = end;
            continue;
        }
        if b.is_ascii_digit() && (i == 0 || !is_ident(bytes[i - 1])) {
            let mut end = i + 1;
            while end < n && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || (bytes[end] == b'.' && bytes.get(end + 1).is_some_and(u8::is_ascii_digit))) {
                end += 1;
            }
            tokens.push((i..end, Tok::Number));
            i = end;
            continue;
        }
        if is_ident_start(b) {
            let mut end = i + 1;
            while end < n && is_ident(bytes[end]) {
                end += 1;
            }
            let word = &code[i..end];
            let keyword = if sql { keywords.iter().any(|candidate| candidate.eq_ignore_ascii_case(word)) } else { keywords.contains(&word) };
            let call = code[end..].trim_start_matches([' ', '\t']).starts_with('(');
            if keyword {
                tokens.push((i..end, Tok::Keyword));
            } else if call {
                tokens.push((i..end, Tok::Function));
            } else if word.len() > 1 && b.is_ascii_uppercase() && !json {
                tokens.push((i..end, Tok::Type));
            }
            i = end;
            continue;
        }
        i += code[i..].chars().next().map_or(1, char::len_utf8);
    }
    tokens
}

// ---- drawing ----

/// Colors for one render, taken from the theme.
///
/// Prefer theme keys (`orcaAgent.*` / standard VS Code tokens) so future themes and user
/// customizations restyle chat without code changes. Fallbacks keep dark/light readable.
#[derive(Clone, Copy)]
pub(crate) struct MdPalette {
    pub fg: Rgba,
    pub muted: Rgba,
    pub link: Rgba,
    pub code_bg: Rgba,
    pub inline_bg: Rgba,
    pub border: Rgba,
    pub keyword: Rgba,
    pub string: Rgba,
    pub number: Rgba,
    pub comment: Rgba,
    pub type_color: Rgba,
    pub function: Rgba,
    pub added: Rgba,
    pub removed: Rgba,
    /// User message bubble fill (theme: `orcaAgent.userBubbleBackground`).
    pub user_bubble: Rgba,
    /// Agent message surface (theme: `orcaAgent.agentBubbleBackground`).
    pub agent_bubble: Rgba,
    /// Accent stripe / labels for agent (theme: `orcaAgent.agentAccent`).
    pub agent_accent: Rgba,
    /// Accent for user labels (theme: `orcaAgent.userAccent`).
    pub user_accent: Rgba,
    /// Live activity / streaming indicator (theme: `orcaAgent.statusAccent`).
    pub status_accent: Rgba,
}

fn with_alpha(color: Rgba, a: f32) -> Rgba {
    Rgba { a, ..color }
}

impl MdPalette {
    fn tok(&self, tok: Tok) -> Rgba {
        match tok {
            Tok::Keyword => self.keyword,
            Tok::String => self.string,
            Tok::Number => self.number,
            Tok::Comment => self.comment,
            Tok::Type => self.type_color,
            Tok::Function => self.function,
            Tok::Added => self.added,
            Tok::Removed => self.removed,
            Tok::Meta => self.muted,
        }
    }
}

fn styled(inline: &Inline, pal: &MdPalette) -> StyledText {
    let spans = inline.spans.iter().map(|(range, flags)| {
        let mut style = HighlightStyle::default();
        if flags.bold {
            style.font_weight = Some(FontWeight::BOLD);
        }
        if flags.italic {
            style.font_style = Some(FontStyle::Italic);
        }
        if flags.strike {
            style.strikethrough = Some(StrikethroughStyle { thickness: px(1.), color: None });
        }
        if flags.link {
            style.color = Some(pal.link.into());
            style.underline = Some(UnderlineStyle { thickness: px(1.), color: Some(pal.link.into()), wavy: false });
        }
        if flags.code {
            style.background_color = Some(pal.inline_bg.into());
            style.color = Some(pal.string.into());
        }
        (range.clone(), style)
    });
    StyledText::new(SharedString::from(inline.text.clone())).with_highlights(spans.collect::<Vec<_>>())
}

fn heading_size(level: u8) -> f32 {
    match level {
        1 => 17.,
        2 => 15.5,
        3 => 14.5,
        _ => 13.5,
    }
}

const BODY: f32 = 13.;
const MONO: &str = if cfg!(target_os = "macos") {
    "Menlo"
} else if cfg!(target_os = "windows") {
    "Consolas"
} else {
    "monospace"
};

impl Workbench {
    /// Puts `text` on the clipboard and shows "Copied" on the button `id` for a moment.
    pub(super) fn agent_copy_text(&mut self, id: SharedString, text: String, window: &mut gpui::Window, cx: &mut Context<Self>) {
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
        self.agent_chat.copied = Some(id.clone());
        cx.spawn_in(window, async move |workbench, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(1500)).await;
            let _ = workbench.update(cx, |workbench, cx| {
                if workbench.agent_chat.copied.as_ref() == Some(&id) {
                    workbench.agent_chat.copied = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn md_palette(&self) -> MdPalette {
        let fg = self.color("foreground");
        let muted = self.color("descriptionForeground");
        let code_bg = self.theme.color("textCodeBlock.background").map(Into::into).unwrap_or_else(|| self.color("input.background"));
        let dark = {
            let lum = 0.299 * code_bg.r + 0.587 * code_bg.g + 0.114 * code_bg.b;
            lum < 0.5
        };
        let pick = |key: &str, dark_fallback: u32, light_fallback: u32| -> Rgba {
            self.theme.color(key).map(Into::into).unwrap_or_else(|| gpui::rgb(if dark { dark_fallback } else { light_fallback }))
        };
        let button = self.color("button.background");
        let focus = self.color("focusBorder");
        MdPalette {
            fg,
            muted,
            link: self.theme.color("textLink.foreground").map(Into::into).unwrap_or(fg),
            code_bg,
            inline_bg: with_alpha(fg, 0.12),
            border: self.theme.color("panel.border").map(Into::into).unwrap_or_else(|| self.color("input.border")),
            keyword: pick("symbolIcon.keywordForeground", 0x569cd6, 0x0000ff),
            string: pick("symbolIcon.stringForeground", 0xce9178, 0xa31515),
            number: pick("symbolIcon.numberForeground", 0xb5cea8, 0x098658),
            comment: with_alpha(muted, 1.0),
            type_color: pick("symbolIcon.classForeground", 0x4ec9b0, 0x267f99),
            function: pick("symbolIcon.functionForeground", 0xdcdcaa, 0x795e26),
            added: self.theme.color("gitDecoration.addedResourceForeground").map(Into::into).unwrap_or(gpui::rgb(0x3fb950)),
            removed: self.theme.color("gitDecoration.deletedResourceForeground").map(Into::into).unwrap_or(gpui::rgb(0xf85149)),
            user_bubble: self
                .theme
                .color("orcaAgent.userBubbleBackground")
                .map(Into::into)
                .unwrap_or_else(|| with_alpha(button, if dark { 0.35 } else { 0.18 })),
            agent_bubble: self
                .theme
                .color("orcaAgent.agentBubbleBackground")
                .map(Into::into)
                .unwrap_or_else(|| with_alpha(fg, if dark { 0.06 } else { 0.04 })),
            agent_accent: self
                .theme
                .color("orcaAgent.agentAccent")
                .map(Into::into)
                .unwrap_or_else(|| pick("textLink.foreground", 0x4fc1ff, 0x0066bf)),
            user_accent: self
                .theme
                .color("orcaAgent.userAccent")
                .map(Into::into)
                .unwrap_or(button),
            status_accent: self
                .theme
                .color("orcaAgent.statusAccent")
                .map(Into::into)
                .unwrap_or(focus),
        }
    }

    /// `blocks` of one message as a column. `scope` makes the element ids of its code blocks unique.
    pub(super) fn render_markdown(&self, blocks: &[Block], pal: &MdPalette, scope: &str, cx: &mut Context<Self>) -> AnyElement {
        let mut children: Vec<AnyElement> = Vec::with_capacity(blocks.len());
        for (index, block) in blocks.iter().enumerate() {
            children.push(match block {
                Block::Text { inline, marker, heading, indent, quote } => self.render_md_text(inline, marker.as_deref(), *heading, *indent, *quote, pal),
                Block::Code { lang, code, tokens, indent } => self.render_md_code(lang, code, tokens, *indent, pal, format!("{scope}-code-{index}"), cx),
                Block::Table { header, rows } => render_md_table(header, rows, pal),
                Block::Rule => div().w_full().h(px(1.)).my(px(6.)).bg(pal.border).into_any_element(),
            });
        }
        div().w_full().min_w_0().flex().flex_col().gap(px(8.)).children(children).into_any_element()
    }

    fn render_md_text(&self, inline: &Inline, marker: Option<&str>, heading: Option<u8>, indent: usize, quote: bool, pal: &MdPalette) -> AnyElement {
        let size = heading.map_or(BODY, heading_size);
        let body = div()
            .flex_1()
            .min_w_0()
            .text_size(px(size))
            .line_height(px(size * 1.55))
            .text_color(if quote { pal.muted } else { pal.fg })
            .when(heading.is_some(), |body| body.font_weight(FontWeight::SEMIBOLD).text_color(pal.fg))
            .child(styled(inline, pal));
        let mut row = div()
            .w_full()
            .min_w_0()
            .flex()
            .gap(px(6.))
            .when(indent > 0, |row| row.pl(px(16. * indent as f32)))
            .when(heading == Some(1), |row| row.mt(px(10.)).mb(px(2.)))
            .when(heading == Some(2), |row| row.mt(px(8.)).mb(px(2.)))
            .when(heading.is_some_and(|h| h >= 3), |row| row.mt(px(6.)));
        if let Some(marker) = marker {
            row = row.child(div().flex_none().min_w(px(16.)).text_size(px(size)).line_height(px(size * 1.55)).text_color(pal.agent_accent).child(SharedString::from(marker.to_owned())));
        }
        let row = row.child(body);
        if quote {
            div().w_full().pl(px(10.)).border_l_2().border_color(pal.agent_accent).child(row).into_any_element()
        } else if heading.is_some() {
            div()
                .w_full()
                .pb(px(2.))
                .border_b_1()
                .border_color(with_alpha(pal.border, 0.55))
                .child(row)
                .into_any_element()
        } else {
            row.into_any_element()
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_md_code(&self, lang: &str, code: &str, tokens: &[(Range<usize>, Tok)], indent: usize, pal: &MdPalette, id: String, cx: &mut Context<Self>) -> AnyElement {
        let highlights: Vec<_> = tokens.iter().map(|(range, tok)| (range.clone(), HighlightStyle { color: Some(pal.tok(*tok).into()), ..Default::default() })).collect();
        let text = StyledText::new(SharedString::from(code.to_owned())).with_highlights(highlights);
        let label = if lang.is_empty() { "text".to_owned() } else { lang.to_owned() };
        let copied = self.agent_chat.copied.as_ref().is_some_and(|copied| copied.as_ref() == id);
        let copy_id = SharedString::from(id.clone());
        let to_copy = code.to_owned();
        let click_id = copy_id.clone();
        let header = div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .px(px(10.))
            .py(px(3.))
            .bg(with_alpha(pal.fg, 0.06))
            .border_b_1()
            .border_color(pal.border)
            .child(div().text_size(px(11.)).text_color(pal.muted).child(SharedString::from(label)))
            .child(
                div()
                    .id(copy_id)
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .px(px(5.))
                    .py(px(1.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .text_size(px(11.))
                    .text_color(if copied { pal.added } else { pal.muted })
                    .hover(|style| style.bg(with_alpha(pal.fg, 0.1)))
                    .child(self.icon(if copied { "check" } else { "copy" }, 14., 12., if copied { pal.added } else { pal.muted }))
                    .child(if copied { "Copied" } else { "Copy" })
                    .on_click(cx.listener(move |workbench, _: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        workbench.agent_copy_text(click_id.clone(), to_copy.clone(), window, cx);
                    })),
            );
        div()
            .w_full()
            .min_w_0()
            .when(indent > 0, |block| block.pl(px(16. * indent as f32)))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(pal.border)
                    .bg(pal.code_bg)
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(header)
                    .child(
                        div()
                            .id(SharedString::from(format!("{id}-body")))
                            .w_full()
                            .max_w_full()
                            .min_w_0()
                            .px(px(10.))
                            .py(px(8.))
                            .font_family(MONO)
                            .text_size(px(12.))
                            .line_height(px(17.))
                            .text_color(pal.fg)
                            .overflow_x_scroll()
                            .child(text),
                    ),
            )
            .into_any_element()
    }
}

fn render_md_table(header: &[Inline], rows: &[Vec<Inline>], pal: &MdPalette) -> AnyElement {
    let cell = |inline: &Inline, head: bool| {
        div()
            .flex_1()
            .min_w_0()
            .px(px(8.))
            .py(px(4.))
            .text_size(px(12.))
            .line_height(px(17.))
            .text_color(pal.fg)
            .when(head, |cell| cell.font_weight(FontWeight::SEMIBOLD))
            .child(styled(inline, pal))
    };
    let mut lines: Vec<AnyElement> = Vec::new();
    if !header.is_empty() {
        lines.push(div().w_full().flex().bg(with_alpha(pal.fg, 0.07)).children(header.iter().map(|inline| cell(inline, true))).into_any_element());
    }
    for row in rows {
        lines.push(div().w_full().flex().border_t_1().border_color(pal.border).children(row.iter().map(|inline| cell(inline, false))).into_any_element());
    }
    div().w_full().min_w_0().rounded(px(6.)).border_1().border_color(pal.border).overflow_hidden().flex().flex_col().children(lines).into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_blocks(blocks: &[Block]) -> Vec<(String, Option<String>)> {
        blocks
            .iter()
            .filter_map(|block| match block {
                Block::Text { inline, marker, .. } => Some((inline.text.clone(), marker.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn paragraph_keeps_single_line_breaks() {
        let blocks = parse("one\ntwo");
        assert_eq!(text_blocks(&blocks), vec![("one\ntwo".to_owned(), None)]);
    }

    #[test]
    fn lists_are_numbered_or_bulleted_and_nest() {
        let blocks = parse("1. first\n2. second\n   - inner\n- bullet\n");
        let items = text_blocks(&blocks);
        assert_eq!(items[0], ("first".to_owned(), Some("1.".to_owned())));
        assert_eq!(items[1], ("second".to_owned(), Some("2.".to_owned())));
        assert_eq!(items[2], ("inner".to_owned(), Some("•".to_owned())));
        assert_eq!(items[3], ("bullet".to_owned(), Some("•".to_owned())));
        match &blocks[2] {
            Block::Text { indent, .. } => assert_eq!(*indent, 1),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn task_list_markers_show_a_box() {
        let items = text_blocks(&parse("- [x] done\n- [ ] todo\n"));
        assert_eq!(items[0].1.as_deref(), Some("☑"));
        assert_eq!(items[1].1.as_deref(), Some("☐"));
    }

    #[test]
    fn inline_styles_become_spans_without_the_markers() {
        let blocks = parse("a **bold** and `code` and *it* and [link](http://x)");
        let Block::Text { inline, .. } = &blocks[0] else { panic!() };
        assert_eq!(inline.text, "a bold and code and it and link");
        let kinds: Vec<_> = inline.spans.iter().map(|(range, flags)| (&inline.text[range.clone()], flags.bold, flags.code, flags.italic, flags.link)).collect();
        assert_eq!(kinds, vec![("bold", true, false, false, false), ("code", false, true, false, false), ("it", false, false, true, false), ("link", false, false, false, true)]);
    }

    #[test]
    fn fenced_code_keeps_language_and_text() {
        let blocks = parse("before\n\n```rust\nfn main() {}\n```\n\nafter");
        assert_eq!(blocks.len(), 3);
        let Block::Code { lang, code, tokens, .. } = &blocks[1] else { panic!("{:?}", blocks[1]) };
        assert_eq!(lang, "rust");
        assert_eq!(code, "fn main() {}");
        assert_eq!(&code[tokens[0].0.clone()], "fn");
        assert_eq!(tokens[0].1, Tok::Keyword);
    }

    #[test]
    fn unclosed_fence_while_streaming_is_still_a_code_block() {
        let blocks = parse("```py\nprint(1)\n");
        assert!(matches!(&blocks[0], Block::Code { code, .. } if code == "print(1)"));
    }

    #[test]
    fn close_incomplete_fences_adds_closing_ticks() {
        let closed = close_incomplete_fences("```rs\nfn x() {}\n");
        assert!(closed.ends_with("```"));
        let blocks = parse_streaming("```rs\nfn x() {}\n");
        assert!(matches!(&blocks[0], Block::Code { lang, code, .. } if lang == "rs" && code.contains("fn x")));
    }

    #[test]
    fn tables_parse_into_header_and_rows() {
        let blocks = parse("| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n");
        let Block::Table { header, rows } = &blocks[0] else { panic!("{blocks:?}") };
        assert_eq!(header.iter().map(|cell| cell.text.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1][1].text, "4");
    }

    #[test]
    fn quote_headings_and_rules() {
        let blocks = parse("# Title\n\n> quoted\n\n---\n");
        assert!(matches!(&blocks[0], Block::Text { heading: Some(1), .. }));
        assert!(matches!(&blocks[1], Block::Text { quote: true, .. }));
        assert!(matches!(&blocks[2], Block::Rule));
    }

    #[test]
    fn highlight_finds_strings_comments_numbers_and_calls() {
        let code = "let x = foo(\"hi\", 42); // note";
        let tokens = highlight("rust", code);
        let seen: Vec<_> = tokens.iter().map(|(range, tok)| (&code[range.clone()], *tok)).collect();
        assert_eq!(seen, vec![("let", Tok::Keyword), ("foo", Tok::Function), ("\"hi\"", Tok::String), ("42", Tok::Number), ("// note", Tok::Comment)]);
    }

    #[test]
    fn highlight_tokens_are_sorted_and_on_char_boundaries() {
        for (lang, code) in [("python", "# é\nname = 'héllo' # ünï\nprint(\"a\\\"b\")"), ("rust", "fn f<'a>(x: &'a str) -> char { 'é' }"), ("json", "{\"k\": [1, true, null, \"é\"]}"), ("sql", "SELECT * FROM t -- é")] {
            let tokens = highlight(lang, code);
            let mut last = 0;
            for (range, _) in &tokens {
                assert!(range.start >= last, "{lang}: overlap");
                assert!(code.is_char_boundary(range.start) && code.is_char_boundary(range.end), "{lang}: boundary");
                last = range.end;
            }
        }
    }

    #[test]
    fn json_keys_differ_from_string_values() {
        let code = "{\"a\": \"b\"}";
        let tokens = highlight("json", code);
        assert_eq!(tokens[0].1, Tok::Type);
        assert_eq!(tokens[1].1, Tok::String);
    }

    #[test]
    fn diff_lines_are_colored_by_sign() {
        let tokens = highlight("diff", "--- a\n+++ b\n@@ -1 +1 @@\n-old\n+new\n same");
        let kinds: Vec<_> = tokens.iter().map(|(_, tok)| *tok).collect();
        assert_eq!(kinds, vec![Tok::Meta, Tok::Meta, Tok::Meta, Tok::Removed, Tok::Added]);
    }

    #[test]
    fn unknown_language_is_not_highlighted() {
        assert!(highlight("", "if (x) { return 1; }").is_empty());
        assert!(highlight("klingon", "# not a comment").is_empty());
    }
}
