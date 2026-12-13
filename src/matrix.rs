use std::{
    fs::File,
    future::Future,
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use matrix_sdk::{
    config::SyncSettings,
    ruma::{
        api::client::filter::FilterDefinition,
        events::room::{
            member::{MembershipState, StrippedRoomMemberEvent},
            message::{MessageType, OriginalSyncRoomMessageEvent, RoomMessageEventContent},
        },
        OwnedUserId,
    },
    Client, LoopCtrl, Room, RoomMemberships, RoomState,
};
use regex::Regex;
use tracing::{error, info, warn};

use crate::{config::MatrixConfig, session};

#[derive(Clone)]
pub struct Bot {
    client: Client,
    // Keep the exclusive store lock alive across CLI/daemon clones.
    _state_lock: Arc<File>,
    policy: Policy,
    help: Arc<Mutex<Vec<String>>>,
}

#[derive(Clone)]
struct Policy {
    allow: Option<Regex>,
    prefix: String,
    room_size_limit: Option<usize>,
}

impl Policy {
    fn allows(&self, client: &Client, sender: &matrix_sdk::ruma::UserId) -> bool {
        client.user_id() != Some(sender)
            && self
                .allow
                .as_ref()
                .is_some_and(|re| re.is_match(sender.as_str()))
    }
}

impl Bot {
    pub async fn login(config: MatrixConfig) -> anyhow::Result<Self> {
        let mut prefix = config
            .command_prefix
            .clone()
            .unwrap_or_else(|| "!pokem".to_owned());
        if prefix.len() != 1 && !prefix.ends_with(' ') {
            prefix.push(' ');
        }
        let policy = Policy {
            prefix,
            allow: config.allow_list.as_deref().map(Regex::new).transpose()?,
            room_size_limit: config.room_size_limit,
        };
        let (client, lock) = session::open(&config).await?;
        Ok(Self {
            client,
            _state_lock: Arc::new(lock),
            policy,
            help: Arc::default(),
        })
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    pub fn command_prefix(&self) -> String {
        self.policy.prefix.clone()
    }

    pub fn join_rooms_callback<F, Fut>(&self, callback: F)
    where
        F: Fn(Room) -> Fut + Send + Sync + Clone + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let policy = self.policy.clone();
        let lock = self._state_lock.clone();
        self.client.add_event_handler(move |event: StrippedRoomMemberEvent, client: Client, room: Room| {
            let policy = policy.clone();
            let callback = callback.clone();
            let lock = lock.clone();
            async move {
                if event.content.membership != MembershipState::Invite
                    || client.user_id() != Some(event.state_key.as_ref())
                    || !policy.allows(&client, &event.sender)
                {
                    return;
                }
                // The join waits for the next sync; do not block the sync handler.
                tokio::spawn(async move {
                    let _lock = lock;
                    let mut delay = 2;
                    while let Err(err) = room.join().await {
                        if delay > 3600 || room.state() != RoomState::Invited {
                            error!(room = %room.room_id(), %err, "Could not accept invite");
                            return;
                        }
                        warn!(room = %room.room_id(), %err, delay, "Retrying room join");
                        tokio::time::sleep(Duration::from_secs(delay)).await;
                        delay *= 2;
                    }
                    if let Some(limit) = policy.room_size_limit {
                        let allowed = match room.members(RoomMemberships::ACTIVE).await {
                            Ok(members) => members.len() <= limit,
                            Err(err) => {
                                warn!(room = %room.room_id(), %err, "Cannot check room size");
                                false
                            }
                        };
                        if !allowed {
                            warn!(room = %room.room_id(), "Refusing room based on member limit");
                            if let Err(err) = room.leave().await {
                                error!(room = %room.room_id(), %err, "Could not leave room");
                            }
                            return;
                        }
                    }
                    callback(room).await;
                });
            }
        });
    }

    pub fn register_text_command<F, Fut>(
        &self,
        command: &str,
        args: Option<&str>,
        description: &str,
        callback: F,
    ) where
        F: Fn(OwnedUserId, String, Room) -> Fut + Send + Sync + Clone + 'static,
        Fut: Future<Output = Result<(), ()>> + Send + 'static,
    {
        let args = args.map_or_else(String::new, |args| format!(" {args}"));
        self.help.lock().unwrap().push(format!(
            "`{}{command}{args}` - {description}",
            self.policy.prefix
        ));
        let command = command.to_owned();
        let policy = self.policy.clone();
        self.client.add_event_handler(
            move |event: OriginalSyncRoomMessageEvent, client: Client, room: Room| {
                let command = command.clone();
                let policy = policy.clone();
                let callback = callback.clone();
                async move {
                    if room.state() != RoomState::Joined
                        || !matches!(event.content.msgtype, MessageType::Text(_))
                        || !policy.allows(&client, &event.sender)
                    {
                        return;
                    }
                    let body = event.content.body().trim_start();
                    let input = body
                        .strip_prefix(&policy.prefix)
                        .and_then(|rest| rest.split_whitespace().next());
                    if input == Some(&command)
                        && callback(event.sender, body.to_owned(), room).await.is_err()
                    {
                        error!(command, "Error running command");
                    }
                }
            },
        );
    }

    pub fn register_help_command(&self) {
        let help = self.help.clone();
        let prefix = self.command_prefix();
        self.register_text_command("help", None, "Show this message", move |_, _, room| {
            let lines = help.lock().unwrap().join("\n");
            let message = format!("`{prefix}help`\n\nAvailable commands:\n{lines}");
            async move {
                room.send(RoomMessageEventContent::text_markdown(message))
                    .await
                    .map_err(|_| ())?;
                Ok(())
            }
        });
    }

    pub async fn sync(&self) -> anyhow::Result<()> {
        // SDK persists the cursor in the same SQLite update as the associated room state.
        self.client.sync_once(sync_settings()).await?;
        info!("Initial Matrix sync complete");
        Ok(())
    }

    /// Sync until an error. `failures` counts consecutive failed attempts; the
    /// first successful response after a failure logs the recovery and resets it.
    pub async fn run(&self, failures: Arc<AtomicU32>) -> matrix_sdk::Result<()> {
        self.client
            .sync_with_result_callback(sync_settings(), move |result| {
                let failures = failures.clone();
                async move {
                    result?;
                    let failed = failures.swap(0, Ordering::Relaxed);
                    if failed > 0 {
                        info!(failures = failed, "Matrix sync recovered");
                    }
                    Ok(LoopCtrl::Continue)
                }
            })
            .await
    }
}

fn sync_settings() -> SyncSettings {
    SyncSettings::default().filter(FilterDefinition::with_lazy_loading().into())
}
