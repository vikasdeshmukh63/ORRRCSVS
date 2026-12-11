//! Incremental HTTP Server-Sent Events (SSE) decoder and streaming message assemblers
//! for OpenAI-compatible (`/chat/completions`) and Anthropic (`/v1/messages`) streaming APIs.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::provider::ProviderStream;
use crate::types::{ContentPart, Message, Role, ToolCall};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SseFrame {
    pub event: Option<String>,
    pub data: String,
}

/// Byte-chunk-safe SSE frame decoder. Buffers incomplete UTF-8 sequences and partial lines across TCP reads.
#[derive(Default)]
pub struct SseDecoder {
    raw_buf: Vec<u8>,
    event_name: Option<String>,
    data_lines: Vec<String>,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_bytes(&mut self, chunk: &[u8]) -> Vec<SseFrame> {
        self.raw_buf.extend_from_slice(chunk);
        let mut frames = Vec::new();
        while let Some(nl_pos) = self.raw_buf.iter().position(|&b| b == b'\n') {
            let mut line_bytes: Vec<u8> = self.raw_buf.drain(..=nl_pos).collect();
            if line_bytes.last() == Some(&b'\n') {
                line_bytes.pop();
            }
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop();
            }
            let line = String::from_utf8_lossy(&line_bytes).into_owned();
            if let Some(frame) = self.process_line(&line) {
                frames.push(frame);
            }
        }
        frames
    }

    pub fn finish(&mut self) -> Vec<SseFrame> {
        let mut frames = Vec::new();
        if !self.raw_buf.is_empty() {
            let leftover = std::mem::take(&mut self.raw_buf);
            let line = String::from_utf8_lossy(&leftover).trim_end_matches(['\r', '\n']).to_owned();
            if let Some(frame) = self.process_line(&line) {
                frames.push(frame);
            }
        }
        if let Some(frame) = self.flush_frame() {
            frames.push(frame);
        }
        frames
    }

    fn process_line(&mut self, line: &str) -> Option<SseFrame> {
        if line.is_empty() {
            return self.flush_frame();
        }
        if line.starts_with(':') {
            return None;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            self.event_name = Some(rest.trim().to_owned());
        } else if let Some(rest) = line.strip_prefix("data:") {
            let payload = rest.strip_prefix(' ').unwrap_or(rest);
            self.data_lines.push(payload.to_owned());
        }
        None
    }

    fn flush_frame(&mut self) -> Option<SseFrame> {
        if self.data_lines.is_empty() {
            self.event_name = None;
            return None;
        }
        let data = self.data_lines.join("\n");
        self.data_lines.clear();
        let event = self.event_name.take();
        Some(SseFrame { event, data })
    }
}

#[derive(Default)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments_raw: String,
}

/// Incremental OpenAI Chat Completions SSE assembler (`choices[0].delta`).
#[derive(Default)]
pub struct OpenAiStreamAssembler {
    text: String,
    tool_calls: BTreeMap<usize, PartialToolCall>,
    done: bool,
}

impl OpenAiStreamAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn on_frame(&mut self, frame: &SseFrame) -> Vec<ProviderStream> {
        let trimmed = frame.data.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        if trimmed == "[DONE]" {
            return self.finish();
        }
        let Ok(payload) = serde_json::from_str::<Value>(trimmed) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let Some(delta) = payload.pointer("/choices/0/delta") else {
            return out;
        };
        if let Some(piece) = delta.get("content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            self.text.push_str(piece);
            out.push(ProviderStream::Delta(piece.to_owned()));
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for (fallback_idx, call) in calls.iter().enumerate() {
                let idx = call.get("index").and_then(Value::as_u64).map(|n| n as usize).unwrap_or(fallback_idx);
                let entry = self.tool_calls.entry(idx).or_default();
                if let Some(id) = call.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    entry.id = id.to_owned();
                }
                if let Some(name) = call.pointer("/function/name").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    entry.name.push_str(name);
                }
                if let Some(args_piece) = call.pointer("/function/arguments").and_then(Value::as_str) {
                    entry.arguments_raw.push_str(args_piece);
                }
            }
        }
        out
    }

    pub fn finish(&mut self) -> Vec<ProviderStream> {
        if self.done {
            return Vec::new();
        }
        self.done = true;
        let calls: Vec<ToolCall> = std::mem::take(&mut self.tool_calls)
            .into_iter()
            .filter_map(|(idx, partial)| {
                if partial.name.is_empty() {
                    return None;
                }
                let id = if partial.id.is_empty() { format!("call_sse_{idx}") } else { partial.id };
                let arguments = if partial.arguments_raw.trim().is_empty() {
                    json!({})
                } else {
                    serde_json::from_str(&partial.arguments_raw).unwrap_or_else(|_| json!({}))
                };
                Some(ToolCall { id, name: partial.name, arguments })
            })
            .collect();
        let message = Message {
            role: Role::Assistant,
            content: vec![ContentPart::Text { text: self.text.clone() }],
            tool_calls: (!calls.is_empty()).then_some(calls),
            tool_call_id: None,
            name: None,
        };
        vec![ProviderStream::Finished(message)]
    }
}

/// Incremental Anthropic Messages SSE assembler (`content_block_start`, `content_block_delta`, `message_stop`).
#[derive(Default)]
pub struct AnthropicStreamAssembler {
    text: String,
    blocks: BTreeMap<usize, PartialToolCall>,
    done: bool,
}

impl AnthropicStreamAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn on_frame(&mut self, frame: &SseFrame) -> Vec<ProviderStream> {
        let trimmed = frame.data.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let Ok(payload) = serde_json::from_str::<Value>(trimmed) else {
            return Vec::new();
        };
        let event_type = payload
            .get("type")
            .and_then(Value::as_str)
            .or(frame.event.as_deref())
            .unwrap_or("");
        let mut out = Vec::new();
        match event_type {
            "content_block_start" => {
                let idx = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(block) = payload.get("content_block") {
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(t) = block.get("text").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                self.text.push_str(t);
                                out.push(ProviderStream::Delta(t.to_owned()));
                            }
                        }
                        Some("tool_use") => {
                            let id = block.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
                            let name = block.get("name").and_then(Value::as_str).unwrap_or("").to_owned();
                            let initial_input = block
                                .get("input")
                                .filter(|v| v.is_object() && !v.as_object().unwrap().is_empty())
                                .map(Value::to_string)
                                .unwrap_or_default();
                            self.blocks.insert(idx, PartialToolCall { id, name, arguments_raw: initial_input });
                        }
                        _ => {}
                    }
                }
            }
            "content_block_delta" => {
                let idx = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(delta) = payload.get("delta") {
                    match delta.get("type").and_then(Value::as_str) {
                        Some("text_delta") => {
                            if let Some(t) = delta.get("text").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                self.text.push_str(t);
                                out.push(ProviderStream::Delta(t.to_owned()));
                            }
                        }
                        Some("input_json_delta") => {
                            if let Some(part) = delta.get("partial_json").and_then(Value::as_str) {
                                self.blocks.entry(idx).or_default().arguments_raw.push_str(part);
                            }
                        }
                        _ => {}
                    }
                }
            }
            "message_stop" => {
                out.extend(self.finish());
            }
            _ => {}
        }
        out
    }

    pub fn finish(&mut self) -> Vec<ProviderStream> {
        if self.done {
            return Vec::new();
        }
        self.done = true;
        let calls: Vec<ToolCall> = std::mem::take(&mut self.blocks)
            .into_iter()
            .filter_map(|(idx, partial)| {
                if partial.name.is_empty() {
                    return None;
                }
                let id = if partial.id.is_empty() { format!("toolu_sse_{idx}") } else { partial.id };
                let arguments = if partial.arguments_raw.trim().is_empty() {
                    json!({})
                } else {
                    serde_json::from_str(&partial.arguments_raw).unwrap_or_else(|_| json!({}))
                };
                Some(ToolCall { id, name: partial.name, arguments })
            })
            .collect();
        let message = Message {
            role: Role::Assistant,
            content: vec![ContentPart::Text { text: self.text.clone() }],
            tool_calls: (!calls.is_empty()).then_some(calls),
            tool_call_id: None,
            name: None,
        };
        vec![ProviderStream::Finished(message)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_sse_streams_tokens_and_reassembles_fragmented_tool_calls() {
        let mut decoder = SseDecoder::new();
        let mut asm = OpenAiStreamAssembler::new();
        let raw = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hello \"}}]}\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"world!\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"target_\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"file\\\":\\\"src/lib.rs\\\"}\"}}]}}]}\n\n",
            "data: [DONE]\n\n"
        );
        // Feed in small arbitrary 19-byte TCP chunks to exercise split lines.
        let mut events = Vec::new();
        for chunk in raw.as_bytes().chunks(19) {
            for frame in decoder.push_bytes(chunk) {
                events.extend(asm.on_frame(&frame));
            }
        }
        for frame in decoder.finish() {
            events.extend(asm.on_frame(&frame));
        }

        assert_eq!(events[0], ProviderStream::Delta("Hello ".into()));
        assert_eq!(events[1], ProviderStream::Delta("world!".into()));
        let Some(ProviderStream::Finished(msg)) = events.last() else { panic!("missing Finished") };
        assert_eq!(msg.plain_text(), "Hello world!");
        let calls = msg.tool_calls.as_ref().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].name, "read_file");
        assert_eq!(calls[0].arguments["target_file"], "src/lib.rs");
    }

    #[test]
    fn anthropic_sse_streams_text_and_tool_use_deltas() {
        let mut decoder = SseDecoder::new();
        let mut asm = AnthropicStreamAssembler::new();
        let raw = concat!(
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Checking file.\"}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_9\",\"name\":\"grep_search\",\"input\":{}}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"query\\\":\\\"Agent\"}}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"Loop\\\"}\"}}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        );
        let mut events = Vec::new();
        for frame in decoder.push_bytes(raw.as_bytes()) {
            events.extend(asm.on_frame(&frame));
        }
        assert_eq!(events[0], ProviderStream::Delta("Checking file.".into()));
        let Some(ProviderStream::Finished(msg)) = events.last() else { panic!("missing Finished") };
        assert_eq!(msg.plain_text(), "Checking file.");
        let calls = msg.tool_calls.as_ref().unwrap();
        assert_eq!(calls[0].name, "grep_search");
    }
}
