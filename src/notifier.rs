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

pub struct Notifier;

impl Notifier {
    pub async fn send(config: &NotifierConfig, notification: &Notification) -> Result<()> {
        match config {
            NotifierConfig::Gotify { url, token } => {
                send_gotify(url, token, notification).await
            }
            NotifierConfig::Ntfy { url, topic } => {
                send_ntfy(url, topic, notification).await
            }
            NotifierConfig::None => {
                debug!("Notifier disabled, skipping notification");
                Ok(())
            }
        }
    }
}

async fn send_gotify(url: &str, token: &str, notification: &Notification) -> Result<()> {
    let title = title(notification);
    let message = body(notification);

    let payload = serde_json::json!({
        "title": title,
        "message": message,
        "priority": match notification.action {
            NotificationAction::UpdateFailed => 8,
            NotificationAction::Update => 5,
            NotificationAction::NotifyOnly => 3,
        }
    });
    
    let client = reqwest::Client::new();
    let url = format!("{}/message?token={}", url.trim_end_matches('/'), token);
    
    let response = client.post(&url).json(&payload).send().await?;
    
    if !response.status().is_success() {
        warn!("Failed to send Gotify notification: {}", response.status());
        return Err(anyhow::anyhow!("Gotify notification failed: {}", response.status()));
    }
    
    debug!("Sent Gotify notification for {}", notification.service_name);
    Ok(())
}

async fn send_ntfy(url: &str, topic: &str, notification: &Notification) -> Result<()> {
    let title = title(notification);
    let message = body(notification);

    let client = reqwest::Client::new();
    let url = format!("{}/{}", url.trim_end_matches('/'), topic);
    
    let response = client
        .post(&url)
        .header("Title", &title)
        .body(message)
        .send()
        .await?;
    
    if !response.status().is_success() {
        warn!("Failed to send ntfy notification: {}", response.status());
        return Err(anyhow::anyhow!("ntfy notification failed: {}", response.status()));
    }
    
    debug!("Sent ntfy notification for {}", notification.service_name);
    Ok(())
}

fn title(n: &Notification) -> String {
    match n.action {
        NotificationAction::Update => format!("🐳 {} - Update Applied", n.service_name),
        NotificationAction::NotifyOnly => format!("ℹ️ {} - Update Available", n.service_name),
        NotificationAction::UpdateFailed => format!("⚠️ {} - Update Failed", n.service_name),
    }
}

// Image IDs/digests are deliberately left out; they are logged in full instead.
fn body(n: &Notification) -> String {
    match &n.detail {
        Some(d) => format!("Image: {}\n{}", n.image, d),
        None => format!("Image: {}", n.image),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(action: NotificationAction, detail: Option<&str>) -> Notification {
        Notification {
            service_name: "plex".into(),
            image: "plexinc/pms-docker:latest".into(),
            action,
            detail: detail.map(str::to_string),
        }
    }

    #[test]
    fn test_titles() {
        assert_eq!(title(&n(NotificationAction::Update, None)), "🐳 plex - Update Applied");
        assert_eq!(title(&n(NotificationAction::NotifyOnly, None)), "ℹ️ plex - Update Available");
        assert_eq!(title(&n(NotificationAction::UpdateFailed, None)), "⚠️ plex - Update Failed");
    }

    #[test]
    fn test_body_without_detail() {
        assert_eq!(body(&n(NotificationAction::Update, None)), "Image: plexinc/pms-docker:latest");
    }

    #[test]
    fn test_body_with_detail() {
        assert_eq!(
            body(&n(NotificationAction::UpdateFailed, Some("compose exited 1"))),
            "Image: plexinc/pms-docker:latest\ncompose exited 1"
        );
    }

    #[test]
    fn test_body_contains_no_digest() {
        assert!(!body(&n(NotificationAction::Update, None)).contains("sha256"));
    }
}
