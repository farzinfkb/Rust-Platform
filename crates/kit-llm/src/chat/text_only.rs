//! The simple port on top of the rich one.

use std::sync::Arc;

use async_trait::async_trait;
use ports::{
    llm::{LlmError, LlmPort, LlmRequest, LlmResponse, LlmRole, LlmStopReason, LlmUsage},
    llm_chat::{
        CallMeta, ChatError, ChatMessage, ChatRequest, ChatStop, ContentPart, LlmChatPort,
        ModelSelector, OutputFormat,
    },
};

/// [`LlmPort`] for callers that need text only, with one model of an [`LlmChatPort`]. Contact details are withheld.
pub struct TextOnly {
    chat: Arc<dyn LlmChatPort>,
    model: ModelSelector,
    meta: CallMeta,
}

impl TextOnly {
    /// Every completion goes to `model`, for the tenant and the task of `meta`.
    #[must_use]
    pub fn new(chat: Arc<dyn LlmChatPort>, model: ModelSelector, meta: CallMeta) -> Self {
        TextOnly { chat, model, meta }
    }
}

impl std::fmt::Debug for TextOnly {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TextOnly")
            .field("model", &self.model)
            .field("meta", &self.meta)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl LlmPort for TextOnly {
    fn is_configured(&self) -> bool {
        self.chat.is_configured()
    }

    async fn complete(&self, request: LlmRequest) -> Result<LlmResponse, LlmError> {
        let messages = request.messages.into_iter().map(|m| match m.role {
            LlmRole::User => ChatMessage::user(m.content),
            LlmRole::Assistant => ChatMessage::assistant(vec![ContentPart::Text(m.content)]),
        });
        let mut chat = ChatRequest::new(
            self.model.route.clone(),
            self.meta.clone(),
            messages.collect(),
            request.max_tokens,
        );
        chat.model.fallbacks.clone_from(&self.model.fallbacks);
        chat.system = request.system;
        chat.temperature = request.temperature;
        if let Some(schema) = request.response_format {
            let name = "response".to_owned();
            chat.output = OutputFormat::JsonSchema { name, schema };
        }
        let answer = self.chat.chat(chat).await.map_err(simple)?;
        // A provider without schemas gives the value and no text.
        let text = match &answer.structured {
            Some(value) => value.to_string(),
            None => answer.text(),
        };
        Ok(LlmResponse {
            text,
            usage: LlmUsage {
                input_tokens: answer.usage.input_tokens,
                output_tokens: answer.usage.output_tokens,
            },
            stop_reason: match answer.stop {
                ChatStop::EndTurn => LlmStopReason::EndTurn,
                ChatStop::MaxTokens => LlmStopReason::MaxTokens,
                ChatStop::Refusal => LlmStopReason::Refusal,
                ChatStop::Other(reason) => LlmStopReason::Other(reason),
                _ => LlmStopReason::Other("tool_use".to_owned()),
            },
        })
    }
}

fn simple(error: ChatError) -> LlmError {
    match error {
        ChatError::NotConfigured | ChatError::KeyMissing(_) => LlmError::NotConfigured,
        ChatError::Busy | ChatError::KeysUnavailable => LlmError::Busy,
        ChatError::Timeout => LlmError::Timeout,
        ChatError::Transport => LlmError::Transport,
        ChatError::Provider(status) => LlmError::Provider(status),
        ChatError::BadResponse => LlmError::BadResponse,
        ChatError::InvalidRequest(why) => LlmError::InvalidRequest(why),
        ChatError::Unsupported(_) => LlmError::InvalidRequest("not supported by the provider"),
        _ => LlmError::InvalidRequest("refused by the application"),
    }
}
