//! Ring buffer for streaming stdout/stderr from managed processes.

use std::collections::VecDeque;

#[derive(Clone, Debug, Default)]
pub struct StreamRingBuffer {
    max_chars: usize,
    chunks: VecDeque<String>,
    total_chars: usize,
}

impl StreamRingBuffer {
    pub fn new(max_chars: usize) -> Self {
        Self {
            max_chars: max_chars.max(1),
            chunks: VecDeque::new(),
            total_chars: 0,
        }
    }

    pub fn push(&mut self, chunk: impl Into<String>) {
        let chunk = chunk.into();
        if chunk.is_empty() {
            return;
        }
        self.total_chars += chunk.chars().count();
        self.chunks.push_back(chunk);
        while self.total_chars > self.max_chars {
            if let Some(old) = self.chunks.pop_front() {
                self.total_chars = self.total_chars.saturating_sub(old.chars().count());
            } else {
                break;
            }
        }
    }

    pub fn snapshot(&self) -> String {
        self.chunks.iter().cloned().collect()
    }

    pub fn clear(&mut self) {
        self.chunks.clear();
        self.total_chars = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_oldest_when_over_capacity() {
        let mut buf = StreamRingBuffer::new(20);
        buf.push("abcdefghij"); // 10
        buf.push("klmnopqrst"); // 20
        buf.push("UV"); // evicts first chunk
        let text = buf.snapshot();
        assert!(!text.contains('a'));
        assert!(text.contains("klmnopqrst"));
        assert!(text.contains("UV"));
    }
}
