use crate::config::NotifierConfig;
use anyhow::Result;
use tracing::{debug, warn};

#[derive(Debug, Clone)]
pub struct Notification {
    pub service_name: String,
    /// Image reference as written in the container config, e.g. `nginx:latest`.
    pub image: String,
    pub action: NotificationAction,
    /// Extra text, e.g. the error when an update failed.
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationAction {
    Update,
    NotifyOnly,
    UpdateFailed,
}

/// One message covering a whole poll cycle.
#[derive(Debug, PartialEq, Eq)]
pub struct Summary {
    pub title: String,
    pub message: String,
    pub priority: u8,
}

/// Builds the single per-poll message. Returns None if there is nothing to say.
/// Image IDs/digests are deliberately left out; they are logged in full instead.
pub fn summarize(items: &[Notification]) -> Option<Summary> {
    if items.is_empty() {
        return None;
    }
    let count = |a| items.iter().filter(|n| n.action == a).count();
    let (updated, failed, available) = (
        count(NotificationAction::Update),
        count(NotificationAction::UpdateFailed),
        count(NotificationAction::NotifyOnly),
    );

    let mut parts = Vec::new();
    if failed > 0 {
        parts.push(format!("{} failed", failed));
    }
    if updated > 0 {
        parts.push(format!("{} updated", updated));
    }
    if available > 0 {
        parts.push(format!("{} available", available));
    }
    let icon = if failed > 0 { "⚠️" } else if updated > 0 { "🐾" } else { "ℹ️" };
    let title = format!("{} rawrr: {}", icon, parts.join(", "));

    let mut sections = Vec::new();
    for (action, heading) in [
        (NotificationAction::UpdateFailed, "Failed"),
        (NotificationAction::Update, "Updated"),
        (NotificationAction::NotifyOnly, "Update available"),
    ] {
        let lines: Vec<String> = items
            .iter()
            .filter(|n| n.action == action)
            .map(|n| match &n.detail {
                Some(d) => format!("• {} ({}): {}", n.service_name, n.image, d),
                None => format!("• {} ({})", n.service_name, n.image),
            })
            .collect();
        if !lines.is_empty() {
            sections.push(format!("{}:\n{}", heading, lines.join("\n")));
        }
    }

    let priority = if failed > 0 { 8 } else if updated > 0 { 5 } else { 3 };
    Some(Summary { title, message: sections.join("\n\n"), priority })
}

pub struct Notifier;

impl Notifier {
    /// Sends one message summarising `items`; a no-op when `items` is empty.
    pub async fn send_summary(config: &NotifierConfig, items: &[Notification]) -> Result<()> {
        let Some(summary) = summarize(items) else { return Ok(()) };
        match config {
            NotifierConfig::Gotify { url, token } => send_gotify(url, token, &summary).await,
            NotifierConfig::Ntfy { url, topic } => send_ntfy(url, topic, &summary).await,
            NotifierConfig::None => {
                debug!("Notifier disabled, skipping notification");
                Ok(())
            }
        }
    }
}

async fn send_gotify(url: &str, token: &str, summary: &Summary) -> Result<()> {
    let payload = serde_json::json!({
        "title": summary.title,
        "message": summary.message,
        "priority": summary.priority,
    });

    let client = reqwest::Client::new();
    let url = format!("{}/message?token={}", url.trim_end_matches('/'), token);
    let response = client.post(&url).json(&payload).send().await?;

    if !response.status().is_success() {
        warn!("Failed to send Gotify notification: {}", response.status());
        return Err(anyhow::anyhow!("Gotify notification failed: {}", response.status()));
    }
    debug!("Sent Gotify notification: {}", summary.title);
    Ok(())
}

async fn send_ntfy(url: &str, topic: &str, summary: &Summary) -> Result<()> {
    let client = reqwest::Client::new();
    let url = format!("{}/{}", url.trim_end_matches('/'), topic);
    let response = client
        .post(&url)
        .header("Title", &summary.title)
        .body(summary.message.clone())
        .send()
        .await?;

    if !response.status().is_success() {
        warn!("Failed to send ntfy notification: {}", response.status());
        return Err(anyhow::anyhow!("ntfy notification failed: {}", response.status()));
    }
    debug!("Sent ntfy notification: {}", summary.title);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(name: &str, action: NotificationAction, detail: Option<&str>) -> Notification {
        Notification {
            service_name: name.into(),
            image: format!("{}:latest", name),
            action,
            detail: detail.map(str::to_string),
        }
    }

    #[test]
    fn test_empty_is_none() {
        assert_eq!(summarize(&[]), None);
    }

    #[test]
    fn test_single_update() {
        let s = summarize(&[n("plex", NotificationAction::Update, None)]).unwrap();
        assert_eq!(s.title, "🐾 rawrr: 1 updated");
        assert_eq!(s.message, "Updated:\n• plex (plex:latest)");
        assert_eq!(s.priority, 5);
    }

    #[test]
    fn test_mixed_summary() {
        let s = summarize(&[
            n("a", NotificationAction::NotifyOnly, None),
            n("b", NotificationAction::Update, None),
            n("c", NotificationAction::UpdateFailed, Some("restart failed; rolled back")),
        ])
        .unwrap();
        assert_eq!(s.title, "⚠️ rawrr: 1 failed, 1 updated, 1 available");
        assert_eq!(s.priority, 8);
        assert_eq!(
            s.message,
            "Failed:\n• c (c:latest): restart failed; rolled back\n\nUpdated:\n• b (b:latest)\n\nUpdate available:\n• a (a:latest)"
        );
    }

    #[test]
    fn test_notify_only_priority() {
        assert_eq!(summarize(&[n("a", NotificationAction::NotifyOnly, None)]).unwrap().priority, 3);
    }

    #[test]
    fn test_summary_contains_no_digest() {
        let s = summarize(&[n("a", NotificationAction::Update, None)]).unwrap();
        assert!(!s.message.contains("sha256"));
    }
}
