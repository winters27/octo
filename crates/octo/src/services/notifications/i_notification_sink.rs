//! The notification transport trait. Its records (`NotificationMessage`,
//! `NotificationTestResult`) are `octo_core::notifications`.

use async_trait::async_trait;
pub use octo_core::notifications::{NotificationMessage, NotificationTestResult};
use octo_core::settings::NotificationSettings;

/// One notification transport. Sinks MAY fail from `send`: the orchestrator owns the catch
/// for pipeline events, and the admin test endpoint wants the real error text rather than a
/// swallowed failure.
#[async_trait]
pub trait INotificationSink: Send + Sync {
    /// Stable short name for logs and the test endpoint ("ntfy", "discord").
    fn name(&self) -> &str;

    /// True when this sink's URL is non-empty in current settings. Reads the settings at call
    /// time, so toggling in the admin UI applies without a restart.
    fn is_configured(&self) -> bool;

    async fn send(&self, message: &NotificationMessage) -> anyhow::Result<()>;

    /// [`Self::is_configured`] over the given settings instead of the saved ones. A sink that
    /// reads no settings answers as `is_configured`.
    fn configured_in(&self, _settings: &NotificationSettings) -> bool {
        self.is_configured()
    }

    /// [`Self::send`] through the given settings instead of the saved ones, for the test button's
    /// typed values. A sink that reads no settings sends as `send`.
    async fn send_in(
        &self,
        _settings: &NotificationSettings,
        message: &NotificationMessage,
    ) -> anyhow::Result<()> {
        self.send(message).await
    }
}
