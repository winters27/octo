//! Push notifications to ntfy and a Discord webhook. The event, the rendering and the wire
//! shapes are `octo_core::notifications`.

pub mod discord_sink;
pub mod i_notification_sink;
pub mod notification_service;
pub mod ntfy_sink;

pub use discord_sink::DiscordSink;
pub use i_notification_sink::INotificationSink;
pub use notification_service::NotificationService;
pub use ntfy_sink::NtfySink;

/// How a sink's send failed, for the test button's words: the status it answered, or no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinkFailure {
    Status(u16),
    NoAnswer,
}

/// A sink's refusal: its status, told in the plain words the test button's `detail` shows.
#[derive(Debug)]
pub(crate) struct StatusRefused {
    status: u16,
    words: String,
}

impl std::fmt::Display for StatusRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.words)
    }
}

impl std::error::Error for StatusRefused {}

/// Fails on a status that is not a success, in plain words: the admin test button shows the
/// message verbatim.
pub(crate) fn ensure_success_status_code(status: reqwest::StatusCode) -> anyhow::Result<()> {
    if status.is_success() {
        return Ok(());
    }
    Err(StatusRefused {
        status: status.as_u16(),
        words: crate::services::http_client_factory::status_failure_message(status),
    }
    .into())
}

/// The kind of a sink's failure: a refusal's status, else no answer.
pub fn failure_of(error: &anyhow::Error) -> SinkFailure {
    match error.downcast_ref::<StatusRefused>() {
        Some(refused) => SinkFailure::Status(refused.status),
        None => SinkFailure::NoAnswer,
    }
}
