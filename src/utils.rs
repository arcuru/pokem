/// Common utils for pok'em
use crate::config::*;
use crate::matrix::Bot;

use matrix_sdk::ruma::events::room::message::RoomMessageEventContent;

use matrix_sdk::ruma::events::tag::TagInfo;
use matrix_sdk::ruma::events::Mentions;
use matrix_sdk::{Room, RoomMemberships, RoomState};

use tracing::{debug, info, warn};

use hyper::HeaderMap;

/// Write the Room config into the tags
pub async fn set_room_config(room: &Room, config: RoomConfig) {
    if config.block {
        room.set_tag("dev.pokem.block".into(), TagInfo::default())
            .await
            .unwrap();
    } else {
        room.remove_tag("dev.pokem.block".into()).await.unwrap();
    }
    // Grab the auth token from the option for ergonomics
    let auth_token = config.auth.clone().unwrap_or("".to_string());
    // Remove any existing auth token
    let mut placed = false;
    let tags = room.tags().await.unwrap_or_default();
    for (tag, _) in tags.unwrap_or_default() {
        if tag.to_string().starts_with("dev.pokem.pass.") {
            // Old format, remove it, we'll be replacing with the new value
            room.remove_tag(tag).await.unwrap();
        } else if tag.to_string().starts_with("dev.pokem.auth.") {
            if config.auth.is_some()
                && tag.to_string().trim_start_matches("dev.pokem.auth.") == auth_token
            {
                // Already in place
                placed = true;
            } else {
                // If this tag doesn't match the new one, remove it
                room.remove_tag(tag).await.unwrap();
            }
        };
    }
    if config.auth.is_some() && !placed {
        room.set_tag(
            format!("dev.pokem.auth.{}", auth_token).into(),
            TagInfo::default(),
        )
        .await
        .unwrap();
    }
}

// Get all the current set room configs from the tags.
pub async fn get_room_config(room: &Room) -> RoomConfig {
    let mut config = RoomConfig::default();
    let tags = room.tags().await.unwrap_or_default();
    let mut should_update = false;
    for (tag, _) in tags.unwrap_or_default() {
        if tag.to_string() == "dev.pokem.block" {
            config.block = true;
        } else if tag.to_string().starts_with("dev.pokem.auth.") {
            if config.auth.is_some() {
                // We only want one auth token, this is a warning
                // It probably means we failed to remove a token on a change
                warn!(
                    "Multiple Auth Tokens set for room: {}",
                    room.room_id().as_str()
                );
                continue;
            }
            // Get the auth token
            config.auth = Some(
                tag.to_string()
                    .trim_start_matches("dev.pokem.auth.")
                    .to_string(),
            );
        } else if tag.to_string().starts_with("dev.pokem.pass.") {
            // TODO(2.0): Remove this in 2.0
            // Old format, support for now
            // It will be removed immediately and replaced
            should_update = true;
            if config.auth.is_some() {
                // We only want one password, this is a warning
                // It probably means we failed to remove a password on a password change
                warn!(
                    "Multiple Auth Tokens set for room: {}",
                    room.room_id().as_str()
                );
                continue;
            }
            // Get the auth token
            config.auth = Some(
                tag.to_string()
                    .trim_start_matches("dev.pokem.pass.")
                    .to_string(),
            );
        }
    }
    // Update the settings if there are old formatted auth tokens
    if should_update {
        set_room_config(room, config.clone()).await;
    }
    config
}

/// Get command prefix
pub fn get_command_prefix() -> String {
    GLOBAL_BOT
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .command_prefix()
}

/// Check if we can message the room
pub async fn can_message_room(room: &Room) -> bool {
    // Always send to the example room
    if room.room_id().as_str() == "!JYrjsPjErpFSDdpwpI:jackson.dev" {
        debug!("Sending to example room");
        return true;
    }

    // Check if we're blocked from sending messages
    if room
        .tags()
        .await
        .unwrap_or_default()
        .is_some_and(|x| x.contains_key(&"dev.pokem.block".into()))
    {
        debug!(
            "Blocked from sending messages to {}",
            room.room_id().as_str()
        );
        return false;
    }
    true
}

/// Send the help message with the room id
pub async fn send_help(room: &Room) {
    if can_message_room(room).await {
        if let Some(alias) = room.canonical_alias() {
            room.send(RoomMessageEventContent::text_plain(format!(
                "This Room's Alias is: {}",
                alias.as_str()
            )))
            .await
            .expect("Failed to send message");
        }
        room.send(RoomMessageEventContent::text_plain(format!(
            "This Room's ID is: {}",
            room.room_id().as_str()
        )))
        .await
        .expect("Failed to send message");
        let config = get_room_config(room).await;
        if let Some(pass) = config.auth {
            room.send(RoomMessageEventContent::text_plain(format!(
                "This Room's Authentication token is: {}",
                pass
            )))
            .await
            .expect("Failed to send message");
        }
    }
}

/// Why a poke was not delivered. Kept coarse so logs can count outcomes
/// without recording room names, tokens or message contents.
#[derive(Debug)]
pub enum PokeError {
    RoomNotFound,
    JoinTimeout,
    Unauthorized,
}

impl PokeError {
    pub fn kind(&self) -> &'static str {
        match self {
            PokeError::RoomNotFound => "room_not_found",
            PokeError::JoinTimeout => "join_timeout",
            PokeError::Unauthorized => "unauthorized",
        }
    }
}

impl std::fmt::Display for PokeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            PokeError::RoomNotFound => "Failed to find room",
            PokeError::JoinTimeout => "Failed to join room",
            PokeError::Unauthorized => "Incorrect Authentication Token",
        })
    }
}

impl std::error::Error for PokeError {}

/// Classify a `ping_room` error for logging.
pub fn poke_error_kind(error: &anyhow::Error) -> &'static str {
    error
        .downcast_ref::<PokeError>()
        .map_or("send_failed", PokeError::kind)
}

/// What happened to a poke that was accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    Sent,
    /// The room has blocked Pok'em; the message is dropped.
    Blocked,
}

impl Delivery {
    pub fn kind(self) -> &'static str {
        match self {
            Delivery::Sent => "sent",
            Delivery::Blocked => "blocked",
        }
    }
}

/// Send a message to a room.
pub async fn ping_room(
    bot: &Bot,
    room_id: &str,
    headers: &HeaderMap,
    message: &str,
    mention_room: bool,
) -> anyhow::Result<Delivery> {
    let Some(r) = get_room_from_name(bot, room_id).await else {
        debug!("Failed to find room with name: {}", room_id);
        return Err(PokeError::RoomNotFound.into());
    };

    // If we're in an invited state, we need to wait for the invite to be accepted
    let mut delay = 2;
    while r.state() == RoomState::Invited {
        if delay > 60 {
            return Err(PokeError::JoinTimeout.into());
        }
        tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
        delay *= 2;
    }

    let mut msg: String = message.to_string();

    let room_config = get_room_config(&r).await;

    // Validate the authentication token and remove it from the message
    if let Ok(cleaned_msg) = validate_authentication(room_config, headers, &msg) {
        msg = cleaned_msg;
    } else {
        return Err(PokeError::Unauthorized.into());
    }

    // Get the message formatting
    let mut msg = format_message(headers, &msg);
    if mention_room {
        msg = msg.add_mentions(Mentions::with_room_mention());
    }

    if !can_message_room(&r).await {
        return Ok(Delivery::Blocked);
    }
    if let Err(e) = r.send(msg).await {
        return Err(anyhow::anyhow!("Failed to send message: {}", e));
    }
    Ok(Delivery::Sent)
}

/// Get the appropriate message formatting.
fn format_message(headers: &HeaderMap, msg: &str) -> RoomMessageEventContent {
    // Get the default format from the config
    let mut format = if let Some(default_format) = GLOBAL_CONFIG
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .matrix
        .as_ref()
        .unwrap()
        .format
        .clone()
    {
        default_format
    } else {
        "markdown".to_string()
    };
    if let Some(header_format) = headers.get("format") {
        format = header_format.to_str().unwrap_or_default().to_string();
    };
    match format.to_lowercase().as_str() {
        "markdown" => RoomMessageEventContent::text_markdown(msg),
        "plain" => RoomMessageEventContent::text_plain(msg),
        _ => {
            debug!("Unknown format: {}", format);
            RoomMessageEventContent::text_markdown(msg)
        }
    }
}

/// Translate a provided room name into an actual Room struct.
/// This looks up by either the Room Internal ID or the Room Alias.
/// Any alias, main or alt, will be checked.
pub async fn get_room_from_name(bot: &Bot, name: &str) -> Option<Room> {
    if name.is_empty() {
        return None;
    }

    // Is this a room internal id?
    if let Ok(id) = matrix_sdk::ruma::RoomId::parse(name) {
        return bot.client().get_room(&id);
    }

    // Is this a user address?
    let re = regex::Regex::new(r"^@.*:.*\..*").unwrap();
    if re.is_match(name) {
        // This looks like a user name
        // unsupported at this time
        return None;
    }

    // #@patrick:jackson.dev is a valid _room_ name
    // We will be careful to not allow that, and ignore all room names that look like user names

    // If name does not start with a '#', add it
    // This is to get around oddities with specifying the '#' in the URL
    // It's annoying to reference it, so we support the room name without the '#'
    let name = if name.starts_with('#') {
        name.to_string()
    } else {
        format!("#{}", name)
    };

    // Is this a room address?
    let re = regex::Regex::new(r"^#.*:.*\..*").unwrap();
    if re.is_match(&name) {
        // We're just going to scan every room we're in to look for this room name
        // Effective? Sure.
        // Efficient? Absolutely not.
        let rooms = bot.client().joined_rooms();
        for r in &rooms {
            let room_alias = r.canonical_alias();
            if let Some(alias) = room_alias {
                if alias.as_str() == name {
                    return Some(r.clone());
                }
            }
            // Check the alt aliases
            for alias in r.alt_aliases() {
                if alias.as_str() == name {
                    return Some(r.clone());
                }
            }
        }
        return None;
    }
    debug!("Failed to find room: {}", name);
    None
}

/// Validate the authentication token
///
/// Returns the message with the authentication token removed
pub fn validate_authentication(
    room_config: RoomConfig,
    headers: &HeaderMap,
    msg: &str,
) -> anyhow::Result<String> {
    if let Some(auth) = room_config.auth {
        // Check if the authentication token is in the headers
        let token = {
            // Allow both "authentication" and "auth"
            if let Some(h) = headers.get("authentication") {
                h.to_str().unwrap_or_default()
            } else if let Some(h) = headers.get("auth") {
                h.to_str().unwrap_or_default()
            } else {
                ""
            }
        };
        if token == auth {
            return Ok(msg.to_string());
        }

        // Allow the authentication token to be the first word in the message

        // Check if the message starts with the password
        if !msg.starts_with(&auth) {
            return Err(anyhow::anyhow!("Incorrect Authentication Token"));
        }
        // Remove the password and any leading whitespace
        Ok(msg.trim_start_matches(&auth).trim_start().to_string())
    } else {
        Ok(msg.to_string())
    }
}

/// Check a room to see if we should leave it.
/// It applies if we're the only ones left in the room.
#[allow(dead_code)]
async fn should_leave_room(room: &Room) -> bool {
    // Check if we are joined to the room, and there is only 1 member
    // This means we are the only member
    if let Ok(members) = room.members(RoomMemberships::ACTIVE).await {
        // We'd be the only member
        if members.len() == 1 {
            info!("Found empty room");
            true
        } else {
            false
        }
    } else {
        false
    }
}

/// Login as a bot
pub async fn connect(config: MatrixConfig) -> anyhow::Result<Bot> {
    let bot = Bot::login(config).await?;

    // React to invites.
    let prefix = bot.command_prefix();
    let welcome = format!("Welcome to Pok'em!\n\nSend `{prefix}help` to see available commands.");
    bot.join_rooms_callback(move |room: matrix_sdk::Room| {
        let welcome = welcome.clone();
        async move {
            info!("Joined room: {}", room.room_id().as_str());
            if can_message_room(&room).await {
                room.send(RoomMessageEventContent::text_markdown(welcome))
                    .await
                    .expect("Failed to send message");
            }
            send_help(&room).await;
        }
    });

    // Do not proceed with stale data if initial sync fails.
    bot.sync().await?;

    info!("The client is ready! Listening to new messages…");

    Ok(bot)
}
