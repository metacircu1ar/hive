//! Startup probes distinguish proven local absence from every ambiguous failure.
use super::{Client, async_frame, envelope, protocol, socket_path, unavailable};
use crate::{
    error::{Error, Result},
    runtime::api::Request,
};
use serde_json::Value;
use tokio::time::Instant;

impl Client<'_> {
    /// One deadline covers connect/write/read. Only the local connect result can
    /// prove absence; a daemon error reply is returned intact for the caller.
    pub async fn startup(&self, deadline: Instant) -> Result<Option<Value>> {
        tokio::time::timeout_at(deadline, self.startup_exchange())
            .await
            .map_err(|cause| {
                Error::daemon_start_timeout(
                    "Daemon observation timed out; inspect its status and stop it before \
                        retrying.",
                )
                .with_source(cause)
            })?
    }

    async fn startup_exchange(&self) -> Result<Option<Value>> {
        let stream = match tokio::net::UnixStream::connect(socket_path(self.root)).await {
            Ok(stream) => stream,
            Err(cause) if absent(&cause) => return Ok(None),
            Err(cause) => return Err(unavailable(cause)),
        };
        let pin = protocol::pinned()?;
        let version = pin.unwrap_or(crate::compatibility::CONTROL_PROTOCOL);
        let line = async_frame(stream, version, "startup-ping", &Request::Ping).await?;
        let value = envelope::parse(&line)?;
        if pin.is_none() && protocol::legacy_refusal(&value) {
            // A peer already answered. A second failed connection is an error.
            let line = self
                .async_exchange(protocol::LEGACY, "startup-ping", &Request::Ping)
                .await?;
            return envelope::parse(&line).map(Some);
        }
        Ok(Some(value))
    }
}

fn absent(cause: &std::io::Error) -> bool {
    matches!(
        cause.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
    )
}

#[cfg(test)]
mod tests;
