//! Provider-agnostic request and response types and the [`AiProvider`] trait.

use std::ops::AddAssign;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::Result;

/// Who wrote a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Instructions.
    System,
    /// The user.
    User,
    /// The model.
    Assistant,
    /// A tool result.
    Tool,
}

/// A tool invocation requested by the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    /// Provider-assigned id, echoed in the result.
    pub id: String,
    /// Tool name.
    pub name: String,
    /// JSON arguments.
    pub arguments: serde_json::Value,
}

/// One chat message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    /// Author.
    pub role: Role,
    /// Text content.
    pub content: String,
    /// Tool calls (assistant messages only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    /// Call this message answers (tool messages only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    fn new(role: Role, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }

    /// A system message.
    #[must_use]
    pub fn system(content: impl Into<String>) -> Self {
        Self::new(Role::System, content)
    }

    /// A user message.
    #[must_use]
    pub fn user(content: impl Into<String>) -> Self {
        Self::new(Role::User, content)
    }

    /// An assistant message.
    #[must_use]
    pub fn assistant(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            tool_calls,
            ..Self::new(Role::Assistant, content)
        }
    }

    /// A tool result.
    #[must_use]
    pub fn tool(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            tool_call_id: Some(call_id.into()),
            ..Self::new(Role::Tool, content)
        }
    }
}

/// A tool the model may call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    /// Tool name.
    pub name: String,
    /// What it does.
    pub description: String,
    /// JSON Schema of the arguments.
    pub parameters: serde_json::Value,
}

/// A completion request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AiRequest {
    /// Conversation so far.
    pub messages: Vec<ChatMessage>,
    /// Tools for agentic loops.
    pub tools: Vec<ToolSpec>,
    /// Sampling temperature.
    pub temperature: f32,
    /// Output token limit.
    pub max_tokens: u32,
}

/// Why the model stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StopReason {
    /// Finished normally.
    End,
    /// Wants tool results.
    ToolUse,
    /// Hit `max_tokens`.
    Length,
    /// Anything else.
    Other,
}

/// Token counts reported by an AI provider.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    /// Prompt / input tokens.
    pub input_tokens: u64,
    /// Completion / output tokens.
    pub output_tokens: u64,
}

impl TokenUsage {
    /// Total tokens (`input_tokens + output_tokens`), saturating on overflow.
    #[must_use]
    pub const fn total(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    /// Whether both token counts are zero.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.input_tokens == 0 && self.output_tokens == 0
    }
}

impl AddAssign for TokenUsage {
    fn add_assign(&mut self, rhs: Self) {
        self.input_tokens = self.input_tokens.saturating_add(rhs.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(rhs.output_tokens);
    }
}

/// Incremental event emitted during a streaming provider call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEvent {
    /// A chunk of assistant text as soon as it arrives from the provider.
    TextDelta(String),
    /// The provider is retrying after a transient failure.
    Retry {
        /// 1-based retry attempt number.
        attempt: u32,
        /// Delay before the retry in milliseconds.
        wait_ms: u64,
    },
}

/// A completion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AiResponse {
    /// Text output.
    pub content: String,
    /// Requested tool calls.
    pub tool_calls: Vec<ToolCall>,
    /// Stop reason.
    pub stop: StopReason,
    /// Token usage reported by the provider, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
}

impl AiResponse {
    pub(crate) fn require_complete(self) -> Result<Self> {
        if self.stop == StopReason::Length {
            return Err(crate::Error::BadResponse(
                "model reached its output limit before finishing".into(),
            ));
        }
        Ok(self)
    }
}

/// A chat model backend.
#[async_trait]
pub trait AiProvider: Send + Sync {
    /// Runs one completion.
    async fn complete(&self, req: AiRequest) -> Result<AiResponse>;

    /// Runs one completion, streaming text deltas to `on_delta` when `Some`.
    ///
    /// Providers that do not override this fall back to [`Self::complete`] and
    /// emit the completed content as a single delta.
    async fn complete_stream(
        &self,
        req: AiRequest,
        on_delta: Option<mpsc::UnboundedSender<String>>,
    ) -> Result<AiResponse> {
        let res = self.complete(req).await?;
        if let Some(tx) = on_delta
            && !res.content.is_empty()
        {
            let _ = tx.send(res.content.clone());
        }
        Ok(res)
    }

    /// Runs one completion, emitting both text deltas and retry notifications
    /// to `on_event` when `Some`.
    async fn complete_events(
        &self,
        req: AiRequest,
        on_event: Option<mpsc::UnboundedSender<StreamEvent>>,
    ) -> Result<AiResponse> {
        match on_event {
            None => self.complete_stream(req, None).await,
            Some(tx) => {
                let (dtx, mut drx) = mpsc::unbounded_channel();
                let fwd = tokio::spawn(async move {
                    while let Some(chunk) = drx.recv().await {
                        if tx.send(StreamEvent::TextDelta(chunk)).is_err() {
                            break;
                        }
                    }
                });
                let res = self.complete_stream(req, Some(dtx)).await;
                let _ = fwd.await;
                res
            }
        }
    }

    /// Provider name, such as `openai`.
    fn name(&self) -> &str;
}

impl std::fmt::Debug for dyn AiProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AiProvider({})", self.name())
    }
}

/// Cuts `text` to at most `max` bytes on a character boundary, keeping the end.
#[must_use]
pub fn tail(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text.get(start..).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_keeps_char_boundaries() {
        assert_eq!(tail("héllo", 100), "héllo");
        assert_eq!(tail("héllo", 4), "llo");
        assert_eq!(tail("日本語", 4), "語");
        assert_eq!(tail("日本語", 2), "");
        assert_eq!(tail("abc", 0), "");
    }
}
