use std::future::Future;

use futures_util::StreamExt;
use futures_util::future::BoxFuture;

use crate::collection::CollectionBudget;
use crate::error::ProviderError;

mod openai;
mod types;

pub use openai::OpenAI;
pub use types::{
    ConversationItem, Message, ModelEvent, ModelRequest, ModelResponse, ModelStream, ModelToolCall,
    ModelUsage, ResponseMode, Role,
};

pub trait Provider: Send + Sync {
    /// Estimates input tokens for this model and request before sending it.
    ///
    /// The default uses a conservative byte-based heuristic. Providers can
    /// override it with a local tokenizer and their own message framing.
    fn estimate_input_tokens(&self, request: &ModelRequest) -> usize {
        crate::compaction::estimate_input_tokens(request)
    }

    fn stream(
        &self,
        request: ModelRequest,
    ) -> impl Future<Output = Result<ModelStream, ProviderError>> + Send;

    /// Opens a response in the requested mode, yielding the same model events
    /// in either mode. Providers may override this to support buffered responses.
    fn stream_with_mode(
        &self,
        request: ModelRequest,
        mode: ResponseMode,
    ) -> impl Future<Output = Result<ModelStream, ProviderError>> + Send {
        async move {
            match mode {
                ResponseMode::Streaming => self.stream(request).await,
                ResponseMode::Buffered => Err(ProviderError::UnsupportedBufferedResponse),
            }
        }
    }
}

// Agent stores providers through this private, object-safe interface.
pub(crate) trait ErasedProvider: Send + Sync {
    fn estimated_input_tokens(&self, request: &ModelRequest) -> usize;

    fn open_stream(
        &self,
        request: ModelRequest,
        mode: ResponseMode,
    ) -> BoxFuture<'_, Result<ModelStream, ProviderError>>;
}

impl<P: Provider> ErasedProvider for P {
    fn estimated_input_tokens(&self, request: &ModelRequest) -> usize {
        self.estimate_input_tokens(request)
    }

    fn open_stream(
        &self,
        request: ModelRequest,
        mode: ResponseMode,
    ) -> BoxFuture<'_, Result<ModelStream, ProviderError>> {
        Box::pin(self.stream_with_mode(request, mode))
    }
}

/// Opens a model stream and collects its text into a completed response.
///
/// Returns an error if opening or reading the stream fails, the stream ends
/// without a completion event, or the model requests a tool call.
pub async fn generate(
    provider: &impl Provider,
    request: ModelRequest,
) -> Result<ModelResponse, ProviderError> {
    collect_response(provider.stream(request).await?).await
}

pub(crate) async fn collect_response(events: ModelStream) -> Result<ModelResponse, ProviderError> {
    let turn = collect_turn(events).await?;
    if !turn.tool_calls.is_empty() {
        return Err(ProviderError::UnexpectedToolCalls);
    }
    Ok(ModelResponse::new(turn.text, vec![turn.usage]))
}

#[derive(Default)]
pub(crate) struct ModelTurn {
    pub(crate) text: String,
    pub(crate) tool_calls: Vec<ModelToolCall>,
    pub(crate) usage: Option<ModelUsage>,
}

pub(crate) fn account_event(
    budget: &mut CollectionBudget,
    event: &ModelEvent,
) -> Result<(), ProviderError> {
    fn charge(budget: &mut CollectionBudget, event: &ModelEvent) -> Result<(), ()> {
        match event {
            ModelEvent::TextDelta(delta) => {
                budget.item()?;
                budget.bytes(delta.len())
            }
            ModelEvent::ToolCall(call) => {
                budget.item()?;
                budget.bytes(call.call_id.len())?;
                budget.bytes(call.name.len())?;
                budget.value(&call.arguments)
            }
            _ => Ok(()),
        }
    }
    charge(budget, event).map_err(|_| ProviderError::ResponseCollectionLimit)
}

pub(crate) async fn collect_turn(mut events: ModelStream) -> Result<ModelTurn, ProviderError> {
    let mut turn = ModelTurn::default();
    let mut budget = CollectionBudget::default();
    while let Some(event) = events.next().await {
        let event = event?;
        account_event(&mut budget, &event)?;
        match event {
            ModelEvent::TextDelta(delta) => turn.text.push_str(&delta),
            ModelEvent::ToolCall(call) => turn.tool_calls.push(call),
            ModelEvent::Completed => return Ok(turn),
            ModelEvent::CompletedWithUsage(usage) => {
                turn.usage = Some(usage);
                return Ok(turn);
            }
        }
    }
    Err(ProviderError::IncompleteStream)
}

#[cfg(test)]
mod tests {
    use futures_util::stream;
    use serde_json::json;

    use super::*;

    struct CalculatorProvider {
        completes: bool,
    }

    impl Provider for CalculatorProvider {
        async fn stream(&self, _request: ModelRequest) -> Result<ModelStream, ProviderError> {
            let events = [
                Ok(ModelEvent::TextDelta("Let me calculate.".into())),
                Ok(ModelEvent::ToolCall(ModelToolCall {
                    call_id: "call_1".into(),
                    name: "add".into(),
                    arguments: json!({ "a": 19, "b": 23 }),
                })),
            ];
            let completion = self.completes.then_some(Ok(ModelEvent::Completed));
            Ok(Box::pin(stream::iter(events.into_iter().chain(completion))))
        }
    }

    fn calculator_request() -> ModelRequest {
        ModelRequest {
            model: "fake-model".into(),
            instructions: None,
            tools: Vec::new(),
            messages: vec![
                Message {
                    role: Role::User,
                    content: "What's 19 + 23?".into(),
                }
                .into(),
            ],
        }
    }

    #[tokio::test]
    async fn completed_turn_preserves_the_tool_call() {
        let provider = CalculatorProvider { completes: true };
        let events = provider.stream(calculator_request()).await.unwrap();
        let turn = collect_turn(events).await.unwrap();

        assert_eq!(turn.text, "Let me calculate.");
        assert_eq!(
            turn.tool_calls,
            [ModelToolCall {
                call_id: "call_1".into(),
                name: "add".into(),
                arguments: json!({ "a": 19, "b": 23 }),
            }]
        );
        assert!(matches!(
            generate(&provider, calculator_request()).await,
            Err(ProviderError::UnexpectedToolCalls)
        ));
    }

    #[tokio::test]
    async fn a_tool_call_does_not_complete_the_turn() {
        let provider = CalculatorProvider { completes: false };
        assert!(matches!(
            generate(&provider, calculator_request()).await,
            Err(ProviderError::IncompleteStream)
        ));
    }

    #[tokio::test]
    async fn stream_without_completion_is_an_error() {
        let events = stream::iter([Ok(ModelEvent::TextDelta("Partial reply".into()))]);
        assert!(matches!(
            collect_response(Box::pin(events)).await,
            Err(ProviderError::IncompleteStream)
        ));
    }

    #[tokio::test]
    async fn text_collection_accepts_exact_byte_limit() {
        use crate::collection::MAX_BYTES;
        let events = stream::iter([
            Ok(ModelEvent::TextDelta("a".repeat(MAX_BYTES - 2))),
            Ok(ModelEvent::TextDelta("é".into())),
            Ok(ModelEvent::Completed),
        ]);
        assert_eq!(
            collect_response(Box::pin(events))
                .await
                .unwrap()
                .text()
                .len(),
            MAX_BYTES
        );
    }

    #[tokio::test]
    async fn collection_stops_at_item_limit() {
        use crate::collection::MAX_ITEMS;
        let events =
            stream::iter((0..=MAX_ITEMS).map(|_| Ok(ModelEvent::TextDelta(String::new())))).chain(
                stream::once(async { panic!("collector must stop on overflow") }),
            );
        assert!(matches!(
            collect_response(Box::pin(events)).await,
            Err(ProviderError::ResponseCollectionLimit)
        ));
    }

    #[tokio::test]
    async fn combined_text_and_call_bytes_are_bounded() {
        use crate::collection::MAX_BYTES;
        let events = stream::iter([
            Ok(ModelEvent::TextDelta("a".repeat(MAX_BYTES))),
            Ok(ModelEvent::ToolCall(ModelToolCall {
                call_id: "id".into(),
                name: "tool".into(),
                arguments: json!({}),
            })),
        ]);
        assert!(matches!(
            collect_turn(Box::pin(events)).await,
            Err(ProviderError::ResponseCollectionLimit)
        ));
    }
}
