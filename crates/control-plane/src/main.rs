use aws_config::BehaviorVersion;
use control_plane::{Error, Platform, Settings};
use lambda_runtime::{LambdaEvent, service_fn};
use serde_json::Value;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Error> {
    lambda_runtime::tracing::init_default_subscriber();
    let function = &std::env::var("PIPE_FUNCTION")?;
    let settings = Settings::read(|name| std::env::var(name).ok())?;
    let config = aws_config::load_defaults(BehaviorVersion::latest()).await;
    let platform = &Platform::new(&config, settings);
    lambda_runtime::run(service_fn(move |event: LambdaEvent<Value>| {
        platform.handle(function, event.payload)
    }))
    .await
}
