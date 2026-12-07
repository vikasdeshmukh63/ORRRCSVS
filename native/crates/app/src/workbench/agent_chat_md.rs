//! Lightweight Markdown → GPUI elements for the Orca Agent chat transcript.

use gpui::{AnyElement, FontWeight, HighlightStyle, IntoElement, ParentElement, Rgba, SharedString, Styled, StyledText, div, prelude::FluentBuilder, px};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

/// Render a chat message body as Markdown (headings, lists, code, emphasis). Falls back to plain text on empty.
pub(super) fn render_chat_markdown(text: &str, fg: Rgba, muted: Rgba, code_bg: Rgba) -> AnyElement {
    if text.trim().is_empty() {
        return div().into_any_element();
    }

    let options = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS | Options::ENABLE_GFM;
    let mut blocks: Vec<AnyElement> = Vec::new();
    let mut inline = InlineBuf::default();
    let mut list_depth: usize = 0;
    let mut in_code: Option<String> = None;

    for event in Parser::new_ext(text, options) {
        match event {
            Event::Start(Tag::Paragraph) | Event::Start(Tag::Heading { .. }) => {
                flush_inline(&mut blocks, &mut inline, fg);
            }
            Event::End(TagEnd::Paragraph) => {
                if let Some(element) = take_paragraph(&mut inline, fg, 13.) {
                    blocks.push(element);
                }
            }
            Event::End(TagEnd::Heading(level)) => {
                let size = match level {
                    pulldown_cmark::HeadingLevel::H1 => 16.,
                    pulldown_cmark::HeadingLevel::H2 => 15.,
                    _ => 14.,
                };
                if let Some(element) = take_paragraph(&mut inline, fg, size) {
                    blocks.push(div().mt(px(4.)).font_weight(FontWeight::SEMIBOLD).child(element).into_any_element());
                }
            }
            Event::Start(Tag::Item) => {
                flush_inline(&mut blocks, &mut inline, fg);
                inline.prefix = Some(format!("{}• ", "  ".repeat(list_depth.saturating_sub(1))));
            }
            Event::End(TagEnd::Item) => {
                if let Some(element) = take_paragraph(&mut inline, fg, 13.) {
                    blocks.push(element);
                }
            }
            Event::Start(Tag::List(_)) => {
                list_depth += 1;
            }
            Event::End(TagEnd::List(_)) => {
                list_depth = list_depth.saturating_sub(1);
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                flush_inline(&mut blocks, &mut inline, fg);
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => info.to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                in_code = Some(String::new());
                inline.code_lang = lang;
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some(code) = in_code.take() {
                    let code = code.trim_end_matches('\n').to_owned();
                    blocks.push(
                        div()
                            .w_full()
                            .mt(px(4.))
                            .mb(px(4.))
                            .px(px(8.))
                            .py(px(6.))
                            .rounded(px(4.))
                            .bg(code_bg)
                            .text_size(px(12.))
                            .text_color(fg)
                            .font_family("Consolas")
                            .child(SharedString::from(code))
                            .into_any_element(),
                    );
                }
                inline.code_lang.clear();
            }
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => {
                if let Some(code) = in_code.as_mut() {
                    code.push_str(&text);
                } else {
                    inline.push_text(&text, false, false);
                }
            }
            Event::Code(text) => {
                if in_code.is_some() {
                    if let Some(code) = in_code.as_mut() {
                        code.push_str(&text);
                    }
                } else {
                    inline.push_code(&text);
                }
            }
            Event::SoftBreak => {
                if in_code.is_none() {
                    inline.push_text(" ", false, false);
                }
            }
            Event::HardBreak => {
                if let Some(code) = in_code.as_mut() {
                    code.push('\n');
                } else if let Some(element) = take_paragraph(&mut inline, fg, 13.) {
                    blocks.push(element);
                }
            }
            Event::Start(Tag::Strong) => inline.bold = true,
            Event::End(TagEnd::Strong) => inline.bold = false,
            Event::Start(Tag::Emphasis) => inline.italic = true,
            Event::End(TagEnd::Emphasis) => inline.italic = false,
            Event::Rule => {
                flush_inline(&mut blocks, &mut inline, fg);
                blocks.push(div().w_full().h(px(1.)).my(px(8.)).bg(muted).into_any_element());
            }
            _ => {}
        }
    }
    flush_inline(&mut blocks, &mut inline, fg);

    div().flex().flex_col().gap(px(2.)).children(blocks).into_any_element()
}

#[derive(Default)]
struct InlineBuf {
    text: String,
    highlights: Vec<(std::ops::Range<usize>, HighlightStyle)>,
    bold: bool,
    italic: bool,
    prefix: Option<String>,
    code_lang: String,
}

impl InlineBuf {
    fn push_text(&mut self, piece: &str, bold: bool, italic: bool) {
        let start = self.text.len();
        self.text.push_str(piece);
        let end = self.text.len();
        if bold || italic || self.bold || self.italic {
            self.highlights.push((
                start..end,
                HighlightStyle {
                    font_weight: (bold || self.bold).then_some(FontWeight::BOLD),
                    font_style: (italic || self.italic).then_some(gpui::FontStyle::Italic),
                    ..Default::default()
                },
            ));
        }
    }

    fn push_code(&mut self, piece: &str) {
        let start = self.text.len();
        self.text.push('`');
        self.text.push_str(piece);
        self.text.push('`');
        let end = self.text.len();
        self.highlights.push((
            start..end,
            HighlightStyle {
                font_weight: Some(FontWeight::MEDIUM),
                ..Default::default()
            },
        ));
    }
}

fn take_paragraph(inline: &mut InlineBuf, fg: Rgba, size: f32) -> Option<AnyElement> {
    if inline.text.is_empty() && inline.prefix.is_none() {
        return None;
    }
    let mut text = inline.prefix.take().unwrap_or_default();
    let shift = text.len();
    text.push_str(&std::mem::take(&mut inline.text));
    let highlights: Vec<_> = std::mem::take(&mut inline.highlights)
        .into_iter()
        .map(|(range, style)| ((range.start + shift)..(range.end + shift), style))
        .collect();
    Some(
        div()
            .w_full()
            .text_size(px(size))
            .text_color(fg)
            .child(StyledText::new(text).with_highlights(highlights))
            .into_any_element(),
    )
}

fn flush_inline(blocks: &mut Vec<AnyElement>, inline: &mut InlineBuf, fg: Rgba) {
    if let Some(element) = take_paragraph(inline, fg, 13.) {
        blocks.push(element);
    }
}
