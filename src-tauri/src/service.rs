use crate::config::ConfigStore;
use crate::discord::DiscordPublisher;
use crate::models::{AppConfig, ConnectionStatus, Preset, ServiceSnapshot, TimerMode};
use crate::process_monitor::ProcessMonitor;
use crate::resolver;
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter};

const PRESENCE_HEARTBEAT: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<RwLock<AppConfig>>,
    pub snapshot: Arc<RwLock<ServiceSnapshot>>,
    pub store: ConfigStore,
}

impl AppState {
    pub fn new(config: AppConfig, store: ConfigStore) -> Self {
        Self {
            config: Arc::new(RwLock::new(config)),
            snapshot: Arc::new(RwLock::new(ServiceSnapshot::default())),
            store,
        }
    }
}

fn now_unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn publish_snapshot(app: &AppHandle, state: &AppState, next: ServiceSnapshot) {
    let should_emit = {
        let mut current = state.snapshot.write().expect("snapshot lock poisoned");
        if *current == next {
            false
        } else {
            *current = next.clone();
            true
        }
    };
    if should_emit {
        let _ = app.emit("service-snapshot", next);
    }
}

pub fn start(app: AppHandle, state: AppState) {
    thread::Builder::new()
        .name("activitymux-service".to_string())
        .spawn(move || run(app, state))
        .expect("failed to start ActivityMux background service");
}

#[derive(Default)]
struct Presence {
    active_preset_id: Option<String>,
    session_started_at: i64,
    last_signature: Option<String>,
    last_ack: Option<Instant>,
    last_published_at: Option<i64>,
}

impl Presence {
    fn select(&mut self, preset_id: Option<&str>) {
        if self.active_preset_id.as_deref() != preset_id {
            self.active_preset_id = preset_id.map(str::to_owned);
            self.session_started_at = now_unix_seconds();
        }
    }

    fn connected(&mut self) {
        // A new connection must send the desired state, even if it is a clear.
        self.last_ack = None;
    }

    fn sync(
        &mut self,
        preset: Option<&Preset>,
        now: Instant,
        send: impl FnOnce(Option<&Preset>, i64) -> Result<(), String>,
    ) -> Result<bool, String> {
        let signature = preset.map(|preset| {
            serde_json::to_string(&(preset, self.session_started_at))
                .unwrap_or_else(|_| preset.id.clone())
        });
        let changed = signature != self.last_signature;
        if !changed
            && self
                .last_ack
                .is_some_and(|ack| now.duration_since(ack) < PRESENCE_HEARTBEAT)
        {
            return Ok(false);
        }

        send(preset, self.session_started_at)?;
        self.last_signature = signature;
        self.last_ack = Some(now);
        self.last_published_at = Some(now_unix_seconds());
        Ok(changed)
    }
}

fn run(app: AppHandle, state: AppState) {
    let mut monitor = ProcessMonitor::new();
    let mut publisher: Option<DiscordPublisher> = None;
    let mut connected = false;
    let mut presence = Presence::default();

    loop {
        let config = state
            .config
            .read()
            .expect("configuration lock poisoned")
            .clone();
        let running_names = monitor.running_names();
        let resolution = resolver::resolve(&config, &running_names);

        presence.select(resolution.preset_id.as_deref());

        let application_id = config
            .discord_application_id_for(resolution.preset_id.as_deref())
            .to_string();
        if application_id.is_empty() {
            if let Some(mut current) = publisher.take() {
                current.disconnect();
            }
            connected = false;
            publish_snapshot(
                &app,
                &state,
                ServiceSnapshot {
                    connection: ConnectionStatus::SetupRequired,
                    resolution,
                    last_error: Some("Add a Discord application ID in Settings".to_string()),
                    last_published_at: presence.last_published_at,
                },
            );
            thread::sleep(Duration::from_millis(config.settings.poll_interval_ms));
            continue;
        }

        let application_changed = publisher
            .as_ref()
            .map(|current| current.application_id() != application_id)
            .unwrap_or(true);
        if application_changed {
            if let Some(mut current) = publisher.take() {
                current.disconnect();
            }
            publisher = Some(DiscordPublisher::new(application_id));
            connected = false;
        }

        if !connected {
            publish_snapshot(
                &app,
                &state,
                ServiceSnapshot {
                    connection: ConnectionStatus::Connecting,
                    resolution: resolution.clone(),
                    last_error: None,
                    last_published_at: presence.last_published_at,
                },
            );
            match publisher.as_mut().expect("publisher must exist").connect() {
                Ok(()) => {
                    connected = true;
                    presence.connected();
                }
                Err(error) => {
                    publish_snapshot(
                        &app,
                        &state,
                        ServiceSnapshot {
                            connection: ConnectionStatus::Disconnected,
                            resolution,
                            last_error: Some(format!("Discord desktop is unavailable: {error}")),
                            last_published_at: presence.last_published_at,
                        },
                    );
                    thread::sleep(Duration::from_millis(config.settings.poll_interval_ms));
                    continue;
                }
            }
        }

        let preset = resolution
            .preset_id
            .as_deref()
            .and_then(|id| config.preset(id));
        let current = publisher.as_mut().expect("publisher must exist");
        let operation = presence.sync(preset, Instant::now(), |target, started_at| match target {
            Some(preset) => current.publish(preset, started_at),
            None => current.clear(),
        });
        #[cfg(debug_assertions)]
        if let (Ok(true), Some(preset)) = (&operation, preset) {
            eprintln!(
                "ActivityMux published '{}' because {:?}",
                preset.label, resolution.reason
            );
        }

        if let Err(error) = operation {
            current.disconnect();
            connected = false;
            publish_snapshot(
                &app,
                &state,
                ServiceSnapshot {
                    connection: ConnectionStatus::Disconnected,
                    resolution,
                    last_error: Some(format!("Discord presence update failed: {error}")),
                    last_published_at: presence.last_published_at,
                },
            );
        } else {
            publish_snapshot(
                &app,
                &state,
                ServiceSnapshot {
                    connection: ConnectionStatus::Connected,
                    resolution,
                    last_error: None,
                    last_published_at: presence.last_published_at,
                },
            );
        }

        thread::sleep(Duration::from_millis(config.settings.poll_interval_ms));
    }
}

pub fn reset_persistent_timer(config: &mut AppConfig, preset_id: &str) -> Result<(), String> {
    let preset = config
        .presets
        .iter_mut()
        .find(|preset| preset.id == preset_id)
        .ok_or_else(|| "Preset does not exist".to_string())?;
    match &mut preset.activity.timer {
        TimerMode::Persistent { started_at } | TimerMode::Fixed { started_at } => {
            *started_at = now_unix_seconds();
            Ok(())
        }
        TimerMode::Disabled | TimerMode::Session => {
            Err("This preset does not have a persistent timer".to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_exit_clears_on_the_next_poll() {
        let mut presence = Presence::default();
        let config = AppConfig::default();
        let preset = &config.presets[0];
        let now = Instant::now();
        let mut sent = Vec::new();

        for (second, desired) in [Some(preset), None, None].into_iter().enumerate() {
            presence.select(desired.map(|p| p.id.as_str()));
            presence
                .sync(
                    desired,
                    now + Duration::from_secs(second as u64),
                    |target, _| {
                        sent.push((second, target.map(|p| p.id.clone())));
                        Ok(())
                    },
                )
                .unwrap();
        }

        assert_eq!(sent, [(0, Some(preset.id.clone())), (1, None)]);
    }

    #[test]
    fn failed_clear_is_retried_on_reconnect() {
        let mut presence = Presence::default();
        let config = AppConfig::default();
        let preset = &config.presets[0];
        let now = Instant::now();
        presence.select(Some(&preset.id));
        presence.sync(Some(preset), now, |_, _| Ok(())).unwrap();

        presence.select(None);
        let failed = presence.sync(None, now, |target, _| {
            assert!(target.is_none());
            Err("disconnected".into())
        });
        assert_eq!(failed, Err("disconnected".into()));

        presence.connected();
        let mut clears = 0;
        for expected_change in [true, false] {
            let changed = presence
                .sync(None, now, |target, _| {
                    assert!(target.is_none());
                    clears += 1;
                    Ok(())
                })
                .unwrap();
            assert_eq!(changed, expected_change);
        }
        assert_eq!(clears, 1);
    }

    #[test]
    fn reconnect_resends_unchanged_presence_before_the_heartbeat() {
        let config = AppConfig::default();
        let now = Instant::now();
        for desired in [Some(&config.presets[0]), None] {
            let mut presence = Presence::default();
            presence.select(desired.map(|p| p.id.as_str()));
            let mut sends = Vec::new();
            for second in [0, 1, 2, 16, 17] {
                if second == 2 {
                    presence.connected();
                }
                presence
                    .sync(desired, now + Duration::from_secs(second), |target, _| {
                        assert_eq!(target, desired);
                        sends.push(second);
                        Ok(())
                    })
                    .unwrap();
            }
            assert_eq!(sends, [0, 2, 17]);
        }
    }
}
