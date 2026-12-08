use futures_util::{StreamExt, stream};
use taru::error::ProviderError;
use taru::provider::{ModelEvent, ModelRequest, ModelStream, Provider};
use taru::{Agent, AgentRuntime};

struct FakeProvider;

impl Provider for FakeProvider {
    async fn stream(&self, _request: ModelRequest) -> Result<ModelStream, ProviderError> {
        let events = [
            Ok(ModelEvent::TextDelta("Hello".into())),
            Ok(ModelEvent::TextDelta(", world!".into())),
            Ok(ModelEvent::Completed),
        ];
        Ok(Box::pin(stream::iter(events).inspect(|event| {
            println!("{event:?}");
        })))
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let agent = Agent::builder()
        .provider(FakeProvider)
        .model("fake-model")
        .system_prompt("Keep greetings brief.")
        .build()?;
    let response = AgentRuntime::new().run(&agent, "Say hello.").await?;
    println!("Response: {}", response.text());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use taru::provider::generate;

    #[tokio::test]
    async fn fake_provider_assembles_text_deltas() {
        let request = ModelRequest {
            model: "fake-model".into(),
            instructions: None,
            messages: Vec::new(),
            tools: Vec::new(),
        };
        let response = generate(&FakeProvider, request).await.unwrap();
        assert_eq!(response.text, "Hello, world!");
    }
}
