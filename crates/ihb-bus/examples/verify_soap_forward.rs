//! Verify the isolated SOAP smoke fixture's egress (spec/08 §8.5, spec/18 §2).

use std::time::Duration;

use ihb_bus::{Endpoint, LiveBus, message::Outcome};

/// Read back the synthetic message before the disposable emulator goes away.
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tokio::time::timeout(Duration::from_secs(60), Box::pin(verify())).await?
}

/// Connect only to the loopback fixture. Never print a body on mismatch.
async fn verify() -> Result<(), Box<dyn std::error::Error>> {
    let endpoint = Endpoint::from_config(
        Some(
            "Endpoint=sb://127.0.0.1;SharedAccessKeyName=RootManageSharedAccessKey;SharedAccessKey=SAS_KEY_VALUE;UseDevelopmentEmulator=true;",
        ),
        None,
    )?;
    let bus = Box::pin(LiveBus::connect(&endpoint)).await?;
    let receiver =
        Box::pin(bus.session_receiver("local-inthub-phw-transformer-ingress", "soap-smoke"))
            .await?;
    let messages = Box::pin(receiver.receive(2)).await?;
    let [message] = messages.as_slice() else {
        return Err("expected one SOAP egress message".into());
    };
    if !message.body.starts_with(b"MSH|")
        || message.message_id.as_deref() != Some("6778031837018553261z82215")
    {
        return Err("unexpected SOAP egress format or control ID".into());
    }
    Box::pin(receiver.settle(message, Outcome::Accepted)).await?;
    Box::pin(receiver.close()).await?;
    Box::pin(bus.close()).await?;
    Ok(())
}
