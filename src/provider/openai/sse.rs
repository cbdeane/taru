use bytes::{Buf, Bytes};
use futures_core::Stream;
use futures_util::{StreamExt, stream};
use serde::Deserialize;

use crate::error::ProviderError;
use crate::provider::{ModelEvent, ModelStream};

use super::{MAX_BODY_BYTES, OpenAICompletion, OpenAIFunctionCall};
use crate::collection::{CollectionBudget, MAX_ITEMS};
use crate::provider::account_event;

const MAX_EVENT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Default)]
struct SseDecoder {
    line: Vec<u8>,
    data: String,
    skip_lf: bool,
    saw_first_line: bool,
    total_bytes: usize,
    frames: usize,
}

impl SseDecoder {
    fn next_data(&mut self, chunk: &mut Bytes) -> Result<Option<String>, ProviderError> {
        while chunk.has_remaining() {
            if self.total_bytes == MAX_BODY_BYTES {
                return Err(ProviderError::ResponseCollectionLimit);
            }
            self.total_bytes += 1;
            let byte = chunk.get_u8();
            if std::mem::take(&mut self.skip_lf) && byte == b'\n' {
                continue;
            }
            match byte {
                b'\r' | b'\n' => {
                    self.skip_lf = byte == b'\r';
                    if let Some(data) = self.finish_line()? {
                        return Ok(Some(data));
                    }
                }
                _ => {
                    if self.line.len() == MAX_EVENT_BYTES {
                        return Err(ProviderError::OpenAIEventTooLarge);
                    }
                    self.line.push(byte);
                }
            }
        }
        Ok(None)
    }

    fn finish_line(&mut self) -> Result<Option<String>, ProviderError> {
        let line =
            std::str::from_utf8(&self.line).map_err(ProviderError::InvalidOpenAIStreamEncoding)?;
        let line = if std::mem::replace(&mut self.saw_first_line, true) {
            line
        } else {
            line.strip_prefix('\u{feff}').unwrap_or(line)
        };
        let mut event = None;
        if line.is_empty() {
            if self.data.pop().is_some() {
                if self.frames == MAX_ITEMS {
                    return Err(ProviderError::ResponseCollectionLimit);
                }
                self.frames += 1;
                event = Some(std::mem::take(&mut self.data));
            }
        } else {
            let (field, value) = line.split_once(':').unwrap_or((line, ""));
            if field == "data" {
                let value = value.strip_prefix(' ').unwrap_or(value);
                if self.data.len() + value.len() + 1 > MAX_EVENT_BYTES {
                    return Err(ProviderError::OpenAIEventTooLarge);
                }
                self.data.push_str(value);
                self.data.push('\n');
            }
        }
        self.line.clear();
        Ok(event)
    }
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum OpenAIEvent {
    #[serde(rename = "response.output_text.delta")]
    TextDelta { delta: String },
    #[serde(rename = "response.refusal.delta")]
    RefusalDelta { delta: String },
    #[serde(rename = "response.completed")]
    Completed { response: Option<OpenAICompletion> },
    #[serde(rename = "response.output_item.done")]
    OutputItemDone { item: FinalOutputItem },
    #[serde(rename = "response.incomplete")]
    Incomplete,
    #[serde(rename = "response.failed")]
    Failed,
    #[serde(rename = "error")]
    Error,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum FinalOutputItem {
    FunctionCall(OpenAIFunctionCall),
    #[serde(other)]
    Other,
}

pub(super) fn model_events(
    chunks: impl Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static,
) -> ModelStream {
    let state = (
        Box::pin(chunks),
        Bytes::new(),
        SseDecoder::default(),
        CollectionBudget::default(),
    );
    Box::pin(stream::try_unfold(Some(state), |state| async move {
        let Some((mut chunks, mut chunk, mut decoder, mut budget)) = state else {
            return Ok(None);
        };

        loop {
            if let Some(data) = decoder.next_data(&mut chunk)? {
                let event =
                    serde_json::from_str(&data).map_err(ProviderError::InvalidOpenAIStreamEvent)?;
                let event = match event {
                    OpenAIEvent::TextDelta { delta } | OpenAIEvent::RefusalDelta { delta } => {
                        ModelEvent::TextDelta(delta)
                    }
                    OpenAIEvent::OutputItemDone {
                        item: FinalOutputItem::FunctionCall(call),
                    } => call.into_event()?,
                    OpenAIEvent::Completed { response } => {
                        let event =
                            response.map_or(ModelEvent::Completed, OpenAICompletion::into_event);
                        return Ok(Some((event, None)));
                    }
                    OpenAIEvent::Incomplete => {
                        return Err(ProviderError::OpenAIResponseNotCompleted {
                            status: "incomplete".into(),
                        });
                    }
                    OpenAIEvent::Failed => {
                        return Err(ProviderError::OpenAIResponseNotCompleted {
                            status: "failed".into(),
                        });
                    }
                    OpenAIEvent::Error => return Err(ProviderError::OpenAIStreamError),
                    OpenAIEvent::OutputItemDone {
                        item: FinalOutputItem::Other,
                    }
                    | OpenAIEvent::Other => continue,
                };
                account_event(&mut budget, &event)?;
                return Ok(Some((event, Some((chunks, chunk, decoder, budget)))));
            }
            let Some(next_chunk) = chunks.next().await else {
                return Err(ProviderError::IncompleteStream);
            };
            chunk = next_chunk?;
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::collect_response;

    #[test]
    fn decoder_checks_aggregate_wire_and_frame_limits() {
        let mut decoder = SseDecoder {
            total_bytes: MAX_BODY_BYTES - 1,
            frames: MAX_ITEMS - 1,
            ..Default::default()
        };
        assert!(decoder.next_data(&mut Bytes::from_static(b":")).is_ok());
        assert!(matches!(
            decoder.next_data(&mut Bytes::from_static(b"\n")),
            Err(ProviderError::ResponseCollectionLimit)
        ));
        decoder.total_bytes = 0;
        assert_eq!(
            decoder
                .next_data(&mut Bytes::from_static(b"\ndata: {}\n\n"))
                .unwrap(),
            Some("{}".into())
        );
        assert!(matches!(
            decoder.next_data(&mut Bytes::from_static(b"data: {}\n\n")),
            Err(ProviderError::ResponseCollectionLimit)
        ));
    }

    #[tokio::test]
    async fn parses_events_across_every_chunk_boundary() {
        let wire = Bytes::from(concat!(
            "\u{feff}: heartbeat\r\n\r\n",
            "data: {\"type\":\"response.created\"}\r\n\r\n",
            "event: response.output_text.delta\r\n",
            "data: {\"type\":\"response.output_text.delta\",\r\n",
            "data: \"delta\":\"Héllo\"}\r\n\r\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"!\"}\r\r",
            "data: {\"type\":\"response.completed\"}\n\n",
        ));
        for split in 0..=wire.len() {
            let chunks = stream::iter([Ok(wire.slice(..split)), Ok(wire.slice(split..))]);
            let reply = collect_response(model_events(chunks)).await.unwrap();
            assert_eq!(reply.text(), "Héllo!", "split at byte {split}");
        }
    }

    #[tokio::test]
    async fn eof_does_not_complete_an_unterminated_frame() {
        let wire = Bytes::from_static(b"data: {\"type\":\"response.completed\"}\n");
        let result = collect_response(model_events(stream::iter([Ok(wire)]))).await;
        assert!(matches!(result, Err(ProviderError::IncompleteStream)));
    }

    #[tokio::test]
    async fn reports_stream_errors_and_malformed_json() {
        let mut events = model_events(stream::iter([Ok(Bytes::from_static(
            b"data: {\"type\":\"error\",\"message\":\"test error\"}\n\n",
        ))]));
        assert!(matches!(
            events.next().await,
            Some(Err(ProviderError::OpenAIStreamError))
        ));

        let mut events = model_events(stream::iter([Ok(Bytes::from_static(b"data: {\n\n"))]));
        assert!(matches!(
            events.next().await,
            Some(Err(ProviderError::InvalidOpenAIStreamEvent(_)))
        ));
    }

    #[tokio::test]
    async fn partial_text_does_not_hide_an_incomplete_response() {
        let wire = Bytes::from_static(
            concat!(
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Partial\"}\n\n",
                "data: {\"type\":\"response.incomplete\"}\n\n",
            )
            .as_bytes(),
        );
        let reply = collect_response(model_events(stream::iter([Ok(wire)]))).await;
        assert!(matches!(
            reply,
            Err(ProviderError::OpenAIResponseNotCompleted { status }) if status == "incomplete"
        ));
    }
}
