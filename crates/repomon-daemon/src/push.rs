//! Sends APNs alerts directly with lane, session, and prompt routing data, and evicts tokens Apple
//! reports as invalid.

use a2::{
    Client, ClientConfig, CollapseId, DefaultNotificationBuilder, Endpoint, ErrorReason,
    NotificationBuilder, NotificationOptions, Priority,
};
use futures::StreamExt;
use repomon_core::config::PushConfig;
use serde_json::Value;

use crate::Ctx;

/// Notification categories the app registers actions for.
pub const CATEGORY_PROMPT: &str = "AGENT_PROMPT";
pub const CATEGORY_ALERT: &str = "AGENT_ALERT";

/// Whether `token` has the shape of an APNs device token: hex, 64 characters today, at most 200
/// (Apple's documented ceiling of 100 bytes). `push.register` is reachable from a paired device,
/// and anything else is not a token Apple will accept, only text to store and fan out to.
pub fn valid_device_token(token: &str) -> bool {
    (64..=200).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A ready APNs sender, built from a complete `[push]` config. `None` when push isn't
/// (fully) configured - callers just skip sending.
pub struct Push {
    client: Client,
    topic: String,
}

impl Push {
    /// Build a sender from the config: needs team id, key id, p8 path, and bundle id.
    pub fn from_config(cfg: &PushConfig) -> Option<Push> {
        let (team, key, p8, topic) = (
            cfg.team_id.as_deref()?,
            cfg.key_id.as_deref()?,
            cfg.p8_path.as_deref()?,
            cfg.bundle_id.as_deref()?,
        );
        let pem = match std::fs::File::open(p8) {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!("push: cannot open p8 key {}: {e}", p8.display());
                return None;
            }
        };
        let endpoint = if cfg.sandbox {
            Endpoint::Sandbox
        } else {
            Endpoint::Production
        };
        match Client::token(pem, key, team, ClientConfig::new(endpoint)) {
            Ok(client) => Some(Push {
                client,
                topic: topic.to_string(),
            }),
            Err(e) => {
                tracing::warn!("push: APNs client init failed: {e}");
                None
            }
        }
    }

    /// Send one alert to one device. Returns `Ok(false)` when APNs says the token is dead
    /// (the caller should evict it), `Ok(true)` on success.
    pub async fn send(
        &self,
        device_token: &str,
        title: &str,
        body: &str,
        category: &str,
        data: &Value,
    ) -> Result<bool, a2::Error> {
        let builder = DefaultNotificationBuilder::new()
            .set_title(title)
            .set_body(body)
            .set_sound("default")
            .set_category(category);
        // Stable activity IDs collapse duplicate alerts; cap the APNs identifier at a UTF-8
        // boundary.
        let collapse = data
            .get("id")
            .and_then(|v| v.as_str())
            .map(|s| {
                // Respect the 64-byte APNs limit without slicing through a UTF-8 character.
                let mut end = s.len().min(64);
                while end > 0 && !s.is_char_boundary(end) {
                    end -= 1;
                }
                &s[..end]
            })
            .and_then(|s| CollapseId::new(s).ok());
        let options = NotificationOptions {
            apns_topic: Some(&self.topic),
            apns_priority: Some(Priority::High),
            apns_collapse_id: collapse,
            ..Default::default()
        };
        let mut payload = builder.build(device_token, options);
        let _ = payload.add_custom_data("repomon", data);
        match self.client.send(payload).await {
            Ok(_) => Ok(true),
            Err(a2::Error::ResponseError(resp)) => {
                let dead = resp.error.as_ref().is_some_and(|e| {
                    matches!(
                        e.reason,
                        ErrorReason::Unregistered | ErrorReason::BadDeviceToken
                    )
                });
                if dead {
                    Ok(false)
                } else {
                    Err(a2::Error::ResponseError(resp))
                }
            }
            Err(e) => Err(e),
        }
    }
}

/// Push `title`/`body` to every registered device, evicting tokens APNs reports dead.
/// Builds the sender fresh per call - alerts are rare and the key parse is cheap, and this
/// way `[push]` config changes apply immediately.
pub async fn send_all(ctx: &Ctx, title: &str, body: &str, category: &str, data: &Value) {
    let devices = ctx.store.list_devices().await.unwrap_or_default();
    if devices.is_empty() {
        return;
    }
    let cfg = ctx.config.read().await.push.clone();
    let Some(push) = Push::from_config(&cfg) else {
        return;
    };
    // Send concurrently (bounded) rather than serially, so N devices don't add N round-trips of
    // latency to every alert; the device cap keeps N small regardless.
    const SEND_CONCURRENCY: usize = 8;
    futures::stream::iter(devices)
        .for_each_concurrent(SEND_CONCURRENCY, |token| {
            let push = &push;
            async move {
                match push.send(&token, title, body, category, data).await {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::info!(
                            "push: evicting dead device token {}…",
                            token.chars().take(8).collect::<String>()
                        );
                        let _ = ctx.store.unregister_device(token).await;
                    }
                    Err(e) => tracing::warn!("push: send failed: {e}"),
                }
            }
        })
        .await;
}

#[cfg(test)]
mod tests {
    use super::valid_device_token;

    #[test]
    fn only_hex_tokens_of_a_plausible_length_are_accepted() {
        assert!(valid_device_token(&"a1".repeat(32)));
        assert!(valid_device_token(&"AB".repeat(100)));
        assert!(!valid_device_token(&"a".repeat(63)));
        assert!(!valid_device_token(&"a".repeat(201)));
        assert!(!valid_device_token(""));
        // A multi-byte character must be refused, not sliced into later.
        let mut odd = "a".repeat(63);
        odd.push('é');
        assert!(!valid_device_token(&odd));
        assert!(!valid_device_token(&format!("{}zz", "a".repeat(62))));
    }
}
