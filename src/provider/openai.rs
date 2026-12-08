use super::account_event;
use crate::collection::{CollectionBudget, MAX_ITEMS};
use futures_util::{StreamExt, stream};
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use serde::{Deserialize, Serialize};

use super::{
    ConversationItem, ModelEvent, ModelRequest, ModelStream, ModelToolCall, ModelUsage, Provider,
    ResponseMode, Role,
};
use crate::error::ProviderError;

mod sse;

const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

const API_URL: &str = "https://api.openai.com/v1/responses";

pub struct OpenAI {
    client: reqwest::Client,
    api_key: String,
    endpoint: String,
}

#[derive(Serialize)]
struct OpenAIRequest<'a> {
    model: &'a str,

    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<&'a str>,

    input: Vec<OpenAIInput<'a>>,
    stream: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<OpenAITool<'a>>,
}

#[derive(Serialize)]
struct OpenAITool<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    name: &'a str,
    description: &'a str,
    parameters: &'a serde_json::Value,
    strict: bool,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum OpenAIInput<'a> {
    Message {
        role: &'static str,
        content: &'a str,
    },
    FunctionCall {
        call_id: &'a str,
        name: &'a str,
        arguments: String,
    },
    FunctionCallOutput {
        call_id: &'a str,
        output: String,
    },
}

impl<'a> OpenAIRequest<'a> {
    fn new(request: &'a ModelRequest, mode: ResponseMode) -> Result<Self, ProviderError> {
        let mut input = Vec::with_capacity(request.messages.len());
        for item in &request.messages {
            input.push(match item {
                ConversationItem::Message(message) => OpenAIInput::Message {
                    role: match message.role {
                        Role::System => "system",
                        Role::Developer => "developer",
                        Role::User => "user",
                        Role::Assistant => "assistant",
                        Role::Tool => return Err(ProviderError::UnsupportedOpenAIToolMessage),
                    },
                    content: &message.content,
                },
                ConversationItem::ToolCall {
                    call_id,
                    name,
                    arguments,
                } => OpenAIInput::FunctionCall {
                    call_id,
                    name,
                    arguments: arguments.to_string(),
                },
                ConversationItem::ToolResult { call_id, output } => {
                    OpenAIInput::FunctionCallOutput {
                        call_id,
                        output: output.to_string(),
                    }
                }
            });
        }

        Ok(Self {
            model: &request.model,
            instructions: request.instructions.as_deref(),
            input,
            stream: mode == ResponseMode::Streaming,
            tools: request
                .tools
                .iter()
                .map(|tool| OpenAITool {
                    kind: "function",
                    name: &tool.name,
                    description: &tool.description,
                    parameters: &tool.parameters,
                    strict: false,
                })
                .collect(),
        })
    }
}

#[derive(Deserialize)]
struct OpenAIResponse {
    status: String,
    output: Vec<OpenAIOutput>,
    #[serde(flatten)]
    completion: OpenAICompletion,
}

/// The subset shared by buffered responses and streamed completion events.
#[derive(Deserialize)]
struct OpenAICompletion {
    usage: Option<OpenAIUsage>,
}

#[derive(Deserialize)]
struct OpenAIUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    input_tokens_details: Option<OpenAIInputUsage>,
}

#[derive(Deserialize)]
struct OpenAIInputUsage {
    cached_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
}

impl OpenAICompletion {
    fn into_event(self) -> ModelEvent {
        let Some(usage) = self.usage else {
            return ModelEvent::Completed;
        };
        let details = usage.input_tokens_details;
        ModelEvent::CompletedWithUsage(ModelUsage {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_read_input_tokens: details.as_ref().and_then(|value| value.cached_tokens),
            cache_write_input_tokens: details.and_then(|value| value.cache_write_tokens),
        })
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum OpenAIOutput {
    Message { content: Vec<OpenAIContent> },
    Reasoning,
    FunctionCall(OpenAIFunctionCall),
}

#[derive(Deserialize)]
struct OpenAIFunctionCall {
    call_id: String,
    name: String,
    arguments: String,
    status: Option<String>,
}

impl OpenAIFunctionCall {
    fn into_event(self) -> Result<ModelEvent, ProviderError> {
        if self
            .status
            .as_deref()
            .is_some_and(|status| status != "completed")
        {
            return Err(ProviderError::IncompleteOpenAIToolCall(self.call_id));
        }
        let arguments = serde_json::from_str(&self.arguments).map_err(|source| {
            ProviderError::InvalidOpenAIToolArguments {
                tool: self.name.clone(),
                source,
            }
        })?;
        Ok(ModelEvent::ToolCall(ModelToolCall {
            call_id: self.call_id,
            name: self.name,
            arguments,
        }))
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum OpenAIContent {
    OutputText { text: String },
    Refusal { refusal: String },
}

impl OpenAIResponse {
    fn into_stream(self) -> Result<ModelStream, ProviderError> {
        if self.status != "completed" {
            return Err(ProviderError::OpenAIResponseNotCompleted {
                status: self.status,
            });
        }

        let mut events = Vec::new();
        let mut budget = CollectionBudget::default();
        let mut items = MAX_ITEMS;
        for output in self.output {
            items = items
                .checked_sub(1)
                .ok_or(ProviderError::ResponseCollectionLimit)?;
            match output {
                OpenAIOutput::Message { content } => {
                    for part in content {
                        let text = match part {
                            OpenAIContent::OutputText { text } => text,
                            OpenAIContent::Refusal { refusal } => refusal,
                        };
                        let event = ModelEvent::TextDelta(text);
                        account_event(&mut budget, &event)?;
                        events.push(Ok(event));
                    }
                }
                OpenAIOutput::FunctionCall(call) => {
                    let event = call.into_event()?;
                    account_event(&mut budget, &event)?;
                    events.push(Ok(event));
                }
                OpenAIOutput::Reasoning => {}
            }
        }
        events.push(Ok(self.completion.into_event()));
        Ok(Box::pin(stream::iter(events)))
    }
}

impl OpenAI {
    pub fn from_env() -> Result<Self, crate::error::ProviderError> {
        let api_key = std::env::var("OPENAI_API_KEY").map_err(|_| ProviderError::MissingApiKey)?;

        Ok(Self {
            client: reqwest::Client::new(),
            api_key,
            endpoint: API_URL.into(),
        })
    }

    fn build_request(
        &self,
        request: &ModelRequest,
        mode: ResponseMode,
    ) -> Result<reqwest::Request, ProviderError> {
        let body = OpenAIRequest::new(request, mode)?;
        let accept = match mode {
            ResponseMode::Streaming => "text/event-stream",
            ResponseMode::Buffered => "application/json",
        };
        Ok(self
            .client
            .post(self.endpoint.as_str())
            .bearer_auth(&self.api_key)
            .header(ACCEPT, accept)
            .json(&body)
            .build()?)
    }
}

impl Provider for OpenAI {
    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        self.stream_with_mode(request, ResponseMode::Streaming)
            .await
    }

    async fn stream_with_mode(
        &self,
        request: ModelRequest,
        mode: ResponseMode,
    ) -> Result<ModelStream, ProviderError> {
        let http = self.build_request(&request, mode)?;
        let response = self.client.execute(http).await?.error_for_status()?;
        match mode {
            ResponseMode::Streaming => {
                let content_type = response
                    .headers()
                    .get(CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.split(';').next());
                if !content_type
                    .is_some_and(|value| value.trim().eq_ignore_ascii_case("text/event-stream"))
                {
                    return Err(ProviderError::UnexpectedOpenAIContentType);
                }
                Ok(sse::model_events(response.bytes_stream()))
            }
            ResponseMode::Buffered => {
                let mut chunks = response.bytes_stream();
                let mut body = Vec::new();
                while let Some(chunk) = chunks.next().await {
                    let chunk = chunk?;
                    if chunk.len() > MAX_BODY_BYTES - body.len() {
                        return Err(ProviderError::ResponseCollectionLimit);
                    }
                    body.extend_from_slice(&chunk);
                }
                serde_json::from_slice::<OpenAIResponse>(&body)
                    .map_err(ProviderError::InvalidOpenAIBufferedResponse)?
                    .into_stream()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use reqwest::Method;
    use reqwest::header::AUTHORIZATION;
    use serde_json::{json, to_value};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::time::timeout;

    use super::*;
    use crate::ToolDiscovery::Eager;
    use crate::provider::{Message, collect_response};
    use crate::tools::tool;
    use crate::{Agent, AgentRuntime};

    fn local_provider(listener: &TcpListener) -> OpenAI {
        OpenAI {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            api_key: "local-test-key".into(),
            endpoint: format!("http://{}/v1/responses", listener.local_addr().unwrap()),
        }
    }

    async fn local_exchange(
        listener: &TcpListener,
        content_type: &str,
        response_body: &str,
    ) -> serde_json::Value {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        let mut line = String::new();
        socket.read_line(&mut line).await.unwrap();
        assert_eq!(line.trim_end(), "POST /v1/responses HTTP/1.1");

        let mut headers = reqwest::header::HeaderMap::new();
        loop {
            line.clear();
            assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.split_once(':').unwrap();
            headers.insert(
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                value.trim().parse().unwrap(),
            );
        }
        assert_eq!(headers[ACCEPT], content_type);
        assert_eq!(headers[AUTHORIZATION], "Bearer local-test-key");
        let length = headers[reqwest::header::CONTENT_LENGTH]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        let mut body = vec![0; length];
        socket.read_exact(&mut body).await.unwrap();
        let request = serde_json::from_slice(&body).unwrap();

        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
            response_body.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
        request
    }

    #[test]
    fn builds_authenticated_posts_with_mode_specific_headers_and_body() {
        let provider = OpenAI {
            client: reqwest::Client::new(),
            api_key: "test-key".into(),
            endpoint: API_URL.into(),
        };
        let request = ModelRequest {
            model: "test-model".into(),
            instructions: None,
            tools: Vec::new(),
            messages: vec![
                Message {
                    role: Role::User,
                    content: "Say hello.".into(),
                }
                .into(),
            ],
        };

        let http = provider
            .build_request(&request, ResponseMode::Streaming)
            .unwrap();
        assert_eq!(http.method(), Method::POST);
        assert_eq!(http.url().as_str(), "https://api.openai.com/v1/responses");
        assert_eq!(http.headers()[AUTHORIZATION], "Bearer test-key");
        assert_eq!(http.headers()[ACCEPT], "text/event-stream");
        assert_eq!(http.headers()[CONTENT_TYPE], "application/json");
        let body = http.body().and_then(reqwest::Body::as_bytes).unwrap();
        let body: serde_json::Value = serde_json::from_slice(body).unwrap();
        assert_eq!(body["stream"], true);

        let http = provider
            .build_request(&request, ResponseMode::Buffered)
            .unwrap();
        assert_eq!(http.headers()[ACCEPT], "application/json");
        let body = http.body().and_then(reqwest::Body::as_bytes).unwrap();
        let body: serde_json::Value = serde_json::from_slice(body).unwrap();
        assert_eq!(body["stream"], false);
    }

    #[tokio::test]
    async fn runtime_uses_openai_adapter_over_local_http_in_both_modes() {
        let cases = [
            (
                ResponseMode::Streaming,
                "text/event-stream",
                concat!(
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hello\"}\n\n",
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\" from localhost\"}\n\n",
                    "data: {\"type\":\"response.completed\"}\n\n",
                ),
            ),
            (
                ResponseMode::Buffered,
                "application/json",
                r#"{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"Hello from localhost"}]}]}"#,
            ),
        ];

        for (mode, content_type, response_body) in cases {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let agent = Agent::builder()
                .provider(local_provider(&listener))
                .model("local-test-model")
                .response_mode(mode)
                .build()
                .unwrap();
            let runtime = AgentRuntime::new();

            let server = async {
                let request = local_exchange(&listener, content_type, response_body).await;
                assert_eq!(request["model"], "local-test-model");
                assert_eq!(request["input"][0]["content"], "Say hello.");
                assert_eq!(request["stream"], mode == ResponseMode::Streaming);
            };

            let (_, reply) = timeout(Duration::from_secs(5), async {
                tokio::join!(server, runtime.run(&agent, "Say hello."))
            })
            .await
            .expect("localhost HTTP exchange timed out");
            let reply = reply.unwrap();
            assert_eq!(reply.text(), "Hello from localhost");
            assert_eq!(reply.turn_usage(), &[None]);
        }
    }

    #[crate::tool(description = "Add two integers")]
    async fn add(a: i64, b: i64) -> Result<i64, &'static str> {
        a.checked_add(b).ok_or("integer overflow")
    }

    #[tokio::test]
    async fn local_openai_tool_round_trip_in_both_modes() {
        assert_eq!(add(19, 23).await.unwrap(), 42);
        let call = json!({
            "type": "function_call", "id": "fc_1", "call_id": "call_1",
            "name": "add", "arguments": "{\"a\":19,\"b\":23}", "status": "completed"
        });
        let first_usage = json!({
            "input_tokens": 1234,
            "output_tokens": 22,
            "input_tokens_details": { "cached_tokens": 1024, "cache_write_tokens": 0 }
        });
        let buffered_call =
            json!({"status":"completed", "output":[call], "usage":first_usage}).to_string();
        let streamed_call = format!(
            "data: {{\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"delta\":\"{{\"}}\n\n\
             data: {{\"type\":\"response.output_item.done\",\"item\":{call}}}\n\n\
             data: {{\"type\":\"response.completed\",\"response\":{{\"usage\":{first_usage}}}}}\n\n"
        );
        let final_usage = json!({"input_tokens": 1300, "output_tokens": 3});
        let streamed_final = format!(
            "data: {{\"type\":\"response.output_text.delta\",\"delta\":\"42\"}}\n\n\
             data: {{\"type\":\"response.completed\",\"response\":{{\"usage\":{final_usage}}}}}\n\n"
        );
        let buffered_final = json!({
            "status": "completed",
            "output": [{"type":"message", "content":[{"type":"output_text", "text":"42"}]}],
            "usage": final_usage
        })
        .to_string();
        let cases = [
            (
                ResponseMode::Streaming,
                "text/event-stream",
                streamed_call.as_str(),
                streamed_final.as_str(),
            ),
            (
                ResponseMode::Buffered,
                "application/json",
                buffered_call.as_str(),
                buffered_final.as_str(),
            ),
        ];
        for (mode, content_type, first_response, final_response) in cases {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let agent = Agent::builder()
                .provider(local_provider(&listener))
                .model("local-test-model")
                .response_mode(mode)
                .tool(tool!(self::add), Eager)
                .build()
                .unwrap();
            let runtime = AgentRuntime::new();
            let server = async {
                let first = local_exchange(&listener, content_type, first_response).await;
                let tool = &first["tools"][0];
                assert_eq!(tool["type"], "function");
                assert_eq!(tool["name"], "add");
                assert_eq!(tool["description"], "Add two integers");
                assert_eq!(tool["parameters"]["properties"]["a"]["type"], "integer");
                assert_eq!(tool["parameters"]["required"], json!(["a", "b"]));
                assert_eq!(first["input"].as_array().unwrap().len(), 1);

                let next = local_exchange(&listener, content_type, final_response).await;
                assert_eq!(next["tools"], first["tools"]);
                let input = next["input"].as_array().unwrap();
                assert_eq!(input.len(), 3);
                assert_eq!(input[0]["content"], "What's 19 + 23?");
                assert_eq!(input[1]["type"], "function_call");
                assert_eq!(input[1]["call_id"], "call_1");
                assert_eq!(
                    input[2],
                    json!({
                        "type": "function_call_output", "call_id": "call_1", "output": "42"
                    })
                );
            };
            let (_, reply) = timeout(Duration::from_secs(5), async {
                tokio::join!(server, runtime.run(&agent, "What's 19 + 23?"))
            })
            .await
            .expect("localhost tool round trip timed out");
            let reply = reply.unwrap();
            assert_eq!(reply.text(), "42");
            assert_eq!(
                reply.turn_usage(),
                &[
                    Some(ModelUsage {
                        input_tokens: Some(1234),
                        output_tokens: Some(22),
                        cache_read_input_tokens: Some(1024),
                        cache_write_input_tokens: Some(0),
                    }),
                    Some(ModelUsage {
                        input_tokens: Some(1300),
                        output_tokens: Some(3),
                        ..ModelUsage::default()
                    }),
                ]
            );
        }
    }

    #[test]
    fn serializes_ordered_messages_as_streaming_responses_input() {
        let request = ModelRequest {
            model: "test-model".into(),
            instructions: Some("Keep greetings brief.".into()),
            tools: Vec::new(),
            messages: vec![
                Message {
                    role: Role::User,
                    content: "Say hello.".into(),
                }
                .into(),
                Message {
                    role: Role::Assistant,
                    content: "Hello!".into(),
                }
                .into(),
            ],
        };

        let body =
            to_value(OpenAIRequest::new(&request, ResponseMode::Streaming).unwrap()).unwrap();
        assert_eq!(
            body,
            json!({
                "model": "test-model",
                "instructions": "Keep greetings brief.",
                "input": [
                    { "type": "message", "role": "user", "content": "Say hello." },
                    { "type": "message", "role": "assistant", "content": "Hello!" }
                ],
                "stream": true
            })
        );
    }

    #[test]
    fn serializes_tool_history_with_matching_call_ids() {
        let request = ModelRequest {
            model: "test-model".into(),
            instructions: None,
            tools: Vec::new(),
            messages: vec![
                Message {
                    role: Role::User,
                    content: "What's 19 + 23?".into(),
                }
                .into(),
                ConversationItem::ToolCall {
                    call_id: "call_1".into(),
                    name: "add".into(),
                    arguments: json!({ "a": 19, "b": 23 }),
                },
                ConversationItem::ToolResult {
                    call_id: "call_1".into(),
                    output: json!(42),
                },
            ],
        };

        let body =
            to_value(OpenAIRequest::new(&request, ResponseMode::Streaming).unwrap()).unwrap();
        assert_eq!(
            body["input"],
            json!([
                { "type": "message", "role": "user", "content": "What's 19 + 23?" },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "add",
                    "arguments": "{\"a\":19,\"b\":23}"
                },
                { "type": "function_call_output", "call_id": "call_1", "output": "42" }
            ])
        );
    }

    #[test]
    fn omits_absent_instructions() {
        let request = ModelRequest {
            model: "test-model".into(),
            instructions: None,
            tools: Vec::new(),
            messages: vec![
                Message {
                    role: Role::User,
                    content: "Say hello.".into(),
                }
                .into(),
            ],
        };

        let body =
            to_value(OpenAIRequest::new(&request, ResponseMode::Streaming).unwrap()).unwrap();
        assert!(body.get("instructions").is_none());
    }

    #[test]
    fn rejects_plain_text_tool_messages() {
        let request = ModelRequest {
            model: "test-model".into(),
            instructions: None,
            tools: Vec::new(),
            messages: vec![
                Message {
                    role: Role::Tool,
                    content: "Tool result".into(),
                }
                .into(),
            ],
        };

        assert!(matches!(
            OpenAIRequest::new(&request, ResponseMode::Streaming),
            Err(ProviderError::UnsupportedOpenAIToolMessage)
        ));
    }

    #[tokio::test]
    async fn buffered_response_collects_visible_text_in_order() {
        let response: OpenAIResponse = serde_json::from_value(json!({
            "status": "completed",
            "output": [
                { "type": "reasoning", "summary": [] },
                { "type": "message", "content": [
                    { "type": "output_text", "text": "Hello" },
                    { "type": "output_text", "text": ", world!" }
                ] }
            ]
        }))
        .unwrap();

        let reply = collect_response(response.into_stream().unwrap())
            .await
            .unwrap();
        assert_eq!(reply.text(), "Hello, world!");
    }

    #[test]
    fn buffered_response_checks_visible_item_limit_before_returning_stream() {
        let response = |count| OpenAIResponse {
            status: "completed".into(),
            output: vec![OpenAIOutput::Message {
                content: (0..count)
                    .map(|_| OpenAIContent::OutputText {
                        text: String::new(),
                    })
                    .collect(),
            }],
            completion: OpenAICompletion { usage: None },
        };
        assert!(response(MAX_ITEMS).into_stream().is_ok());
        assert!(matches!(
            response(MAX_ITEMS + 1).into_stream(),
            Err(ProviderError::ResponseCollectionLimit)
        ));
    }

    #[test]
    fn buffered_response_requires_completed_status() {
        let response: OpenAIResponse = serde_json::from_value(json!({
            "status": "incomplete",
            "output": []
        }))
        .unwrap();

        assert!(matches!(
            response.into_stream(),
            Err(ProviderError::OpenAIResponseNotCompleted { status }) if status == "incomplete"
        ));
    }
}
