//! Publish consumed donations to NATS JetStream.

use anyhow::{Context, Result};
use serde_json::Value;

/// The durable stream consumed donations are published to.
pub const STREAM: &str = "DONATIONS";

/// The subject bound to the DONATIONS stream.
pub const SUBJECT: &str = "donations.events";

/// The message body for a donation: the raw gateway JSON, re-encoded without
/// any field remapping so empty/null and unknown fields pass through unchanged.
pub fn message_body(donation: &Value) -> serde_json::Result<Vec<u8>> {
    serde_json::to_vec(donation)
}

/// A sink for donation message bodies.
pub trait Publisher {
    /// Publish one message body. An `Err` means the message was not published.
    async fn publish(&mut self, body: &[u8]) -> Result<()>;
}

/// Publish a donation, reporting and retrying once on failure.
///
/// A failed publish is reported on standard error and retried; if the retry
/// fails too, the donation is reported as unpublished. This never panics, so a
/// broker hiccup cannot tear down the donation stream.
pub async fn publish_with_retry<P: Publisher>(publisher: &mut P, body: &[u8]) {
    if let Err(e) = publisher.publish(body).await {
        eprintln!("publish failed: {e:#}; retrying");
        if let Err(e) = publisher.publish(body).await {
            eprintln!("publish failed again: {e:#}; donation not published");
            sentry::integrations::anyhow::capture_anyhow(&e);
        }
    }
}

fn nats_connect_options(dsn: &str) -> Result<(async_nats::ConnectOptions, async_nats::ServerAddr)> {
    let addr: async_nats::ServerAddr = dsn
        .parse()
        .map_err(|e| anyhow::anyhow!("parse nats url: {e}"))?;
    let options = match (addr.username(), addr.password()) {
        (Some(user), Some(pass)) => {
            async_nats::ConnectOptions::with_user_and_password(user.to_string(), pass.to_string())
        }
        _ => async_nats::ConnectOptions::default(),
    };
    Ok((options, addr))
}

/// Publishes donations to JetStream, (re)connecting on demand.
pub struct NatsPublisher {
    dsn: String,
    client: Option<async_nats::Client>,
}

impl NatsPublisher {
    /// Build a publisher for `dsn`. The broker is not contacted until the
    /// first publish (or [`NatsPublisher::preflight`]), so a broker outage
    /// at startup cannot tear down the donation stream.
    pub fn new(dsn: impl Into<String>) -> Self {
        Self {
            dsn: dsn.into(),
            client: None,
        }
    }

    /// Connect up front so a broker problem is visible before the first
    /// donation. A failure is not fatal: the next publish retries.
    pub async fn preflight(&mut self) -> Result<()> {
        self.ensure_connected().await
    }

    /// Open a connection unless one is already live.
    async fn ensure_connected(&mut self) -> Result<()> {
        if self.client.is_some() {
            return Ok(());
        }
        let (options, addr) = nats_connect_options(&self.dsn)?;
        let client = options
            .connect(addr)
            .await
            .map_err(|e| anyhow::anyhow!("connecting to NATS: {e}"))?;
        async_nats::jetstream::new(client.clone())
            .get_stream(STREAM)
            .await
            .map_err(|e| anyhow::anyhow!("opening {STREAM} stream: {e}"))?;
        self.client = Some(client);
        Ok(())
    }

    /// Drop the connection so the next publish reconnects.
    fn disconnect(&mut self) {
        self.client = None;
    }

    async fn try_publish(&mut self, body: &[u8]) -> Result<()> {
        self.ensure_connected().await?;
        let client = self.client.as_ref().expect("client exists after connect");
        client
            .publish(SUBJECT, body.to_vec().into())
            .await
            .map_err(|e| anyhow::anyhow!("publishing to NATS: {e}"))?;
        client
            .flush()
            .await
            .map_err(|e| anyhow::anyhow!("flushing NATS publish: {e}"))?;
        Ok(())
    }
}

impl Publisher for NatsPublisher {
    async fn publish(&mut self, body: &[u8]) -> Result<()> {
        let result = self.try_publish(body).await;
        if result.is_err() {
            self.disconnect();
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;
    use serde_json::json;

    #[test]
    fn subject_and_stream_names() {
        assert_eq!(SUBJECT, "donations.events");
        assert_eq!(STREAM, "DONATIONS");
    }

    #[test]
    fn extracts_credentials_from_nats_url() {
        let (_, addr) = nats_connect_options("nats://app:secret@host:4222").unwrap();
        assert_eq!(addr.username(), Some("app"));
        assert_eq!(addr.password(), Some("secret"));
    }

    #[test]
    fn accepts_nats_url_without_credentials() {
        let (_, addr) = nats_connect_options("nats://host:4222").unwrap();
        assert_eq!(addr.username(), None);
    }

    #[test]
    fn body_preserves_null_empty_and_unknown_fields() {
        let donation = json!({
            "id": 1,
            "name": null,
            "message": "",
            "amount": 333,
            "custom_unknown": { "a": 1 }
        });
        let body = message_body(&donation).unwrap();
        let round_tripped: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(round_tripped, donation);
        assert!(round_tripped["name"].is_null());
        assert_eq!(round_tripped["message"], "");
        assert_eq!(round_tripped["custom_unknown"]["a"], 1);
    }

    /// A publisher that records bodies and fails until `fail_first` calls have
    /// happened, so retry behaviour can be exercised without a broker.
    struct FakePublisher {
        calls: Vec<Vec<u8>>,
        fail_first: usize,
    }

    impl FakePublisher {
        fn new(fail_first: usize) -> Self {
            Self {
                calls: Vec::new(),
                fail_first,
            }
        }
    }

    impl Publisher for FakePublisher {
        async fn publish(&mut self, body: &[u8]) -> Result<()> {
            self.calls.push(body.to_vec());
            if self.calls.len() <= self.fail_first {
                return Err(anyhow!("broker unavailable"));
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn retry_republishes_after_a_failure() {
        let mut publisher = FakePublisher::new(1);
        publish_with_retry(&mut publisher, b"donation").await;
        assert_eq!(
            publisher.calls.len(),
            2,
            "the failed publish must be retried"
        );
        assert_eq!(publisher.calls[1], b"donation");
    }

    #[tokio::test]
    async fn a_healthy_publisher_is_called_once() {
        let mut publisher = FakePublisher::new(0);
        publish_with_retry(&mut publisher, b"donation").await;
        assert_eq!(publisher.calls.len(), 1);
    }

    #[tokio::test]
    async fn a_permanently_failing_broker_does_not_panic_the_loop() {
        let mut publisher = FakePublisher::new(usize::MAX);
        publish_with_retry(&mut publisher, b"donation").await;
        assert_eq!(
            publisher.calls.len(),
            2,
            "one retry is attempted, then the donation is reported as unpublished"
        );
    }
}
