use taru::provider::OpenAI;
use taru::{Agent, AgentRuntime};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let model = std::env::args()
        .nth(1)
        .ok_or("usage: cargo run --example openai -- <model>")?;
    let agent = Agent::builder()
        .provider(OpenAI::from_env()?)
        .model(model)
        .system_prompt("Keep your answer to one sentence.")
        .build()?;
    let reply = AgentRuntime::new()
        .run(&agent, "Say hello and introduce yourself.")
        .await?;
    println!("{}", reply.text());
    Ok(())
}
