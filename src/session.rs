//! Encrypted Matrix state. Legacy Headjack state is copied, never opened in place.
use anyhow::{bail, ensure, Context, Result};
use matrix_sdk::{
    authentication::matrix::MatrixSession,
    config::RequestConfig,
    reqwest,
    ruma::api::{
        client::{
            session::login::v3 as login,
            uiaa::{MatrixUserIdentifier, UserIdentifier},
        },
        error::ErrorKind,
    },
    store::StateStoreDataKey,
    Client, HttpError, StateStore,
};
use matrix_sdk_crypto::store::CryptoStore;
use matrix_sdk_sqlite::{SqliteCryptoStore, SqliteStateStore, STATE_STORE_DATABASE_NAME};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, DirBuilder, File},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

use crate::config::MatrixConfig;

const VERSION: u32 = 1;
const SESSION: &str = "pokem-session.json";
const STORE: &str = "db";
const LOCK: &str = ".pokem.lock";
const LEGACY_SESSION: &str = "session";
const STAGING: &str = "db.upgrading";
const CRYPTO_STORE_DATABASE_NAME: &str = "matrix-sdk-crypto.sqlite3";

#[derive(Deserialize, Serialize)]
struct SavedSession {
    version: u32,
    homeserver: String,
    passphrase: String,
    user_session: MatrixSession,
    ed25519: String,
}

#[derive(Deserialize)]
struct LegacySession {
    client_session: LegacyClient,
    user_session: MatrixSession,
    sync_token: Option<String>,
}

#[derive(Deserialize)]
struct LegacyClient {
    homeserver: String,
    db_path: PathBuf,
    passphrase: String,
}

fn read_session<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    // Saved credentials must never be included in parse diagnostics.
    serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("Invalid Matrix session file"))
}

fn create_private_dir(path: &Path) -> io::Result<()> {
    DirBuilder::new().mode(0o700).create(path)
}

fn metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn private_dir(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_dir() && meta.mode() & 0o077 == 0,
        "Matrix state directory must be a private directory (chmod 700): {}",
        path.display()
    );
    Ok(())
}

fn regular_file(path: &Path) -> Result<fs::Metadata> {
    let meta =
        fs::symlink_metadata(path).with_context(|| format!("Checking {}", path.display()))?;
    ensure!(
        meta.is_file() && meta.nlink() == 1,
        "Expected a regular file without other links at {}",
        path.display()
    );
    Ok(meta)
}

fn lock(root: &Path) -> Result<File> {
    let path = root.join(LOCK);
    let file = match File::create_new(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            regular_file(&path)?;
            File::options().read(true).write(true).open(&path)?
        }
        Err(e) => return Err(e.into()),
    };
    file.try_lock()
        .context("Matrix state directory is already in use or cannot be locked")?;
    Ok(file)
}

fn validate_store(db: &Path) -> Result<()> {
    ensure!(
        fs::symlink_metadata(db)?.is_dir(),
        "Expected a Matrix store directory"
    );
    for name in [STATE_STORE_DATABASE_NAME, CRYPTO_STORE_DATABASE_NAME] {
        ensure!(
            regular_file(&db.join(name))?.len() > 0,
            "Empty Matrix store database: {name}"
        );
    }
    for entry in fs::read_dir(db)? {
        regular_file(&entry?.path())?;
    }
    Ok(())
}

fn write_session(root: &Path, session: &SavedSession) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer(tmp.as_file_mut(), session)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(root.join(SESSION))?;
    File::open(root)?.sync_all()?;
    Ok(())
}

fn homeserver_url(homeserver: &str) -> Result<url::Url> {
    let url = url::Url::parse(homeserver).context("Invalid Matrix homeserver URL")?;
    ensure!(
        matches!(url.scheme(), "https" | "http")
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none(),
        "Invalid Matrix homeserver URL"
    );
    Ok(url)
}

fn validate_session(homeserver: &str, passphrase: &str, session: &MatrixSession) -> Result<()> {
    homeserver_url(homeserver)?;
    ensure!(
        !passphrase.is_empty()
            && !session.meta.device_id.as_str().is_empty()
            && !session.tokens.access_token.is_empty(),
        "Incomplete saved Matrix session"
    );
    Ok(())
}

async fn account_key(db: &Path, passphrase: &str, session: &MatrixSession) -> Result<String> {
    // SDK restore can create an Olm account if none exists. Verify the persisted one first.
    let store = SqliteCryptoStore::open(db, Some(passphrase))
        .await
        .context("Opening saved Matrix crypto store")?;
    let account = store
        .load_account()
        .await?
        .context("Saved Matrix crypto account missing")?;
    store.close().await?;
    ensure!(
        account.user_id() == session.meta.user_id && account.device_id() == session.meta.device_id,
        "Matrix crypto account does not match the saved session"
    );
    Ok(account.identity_keys().ed25519.to_base64())
}

async fn client(homeserver: &str, db: &Path, passphrase: &str) -> Result<Client> {
    Ok(Client::builder()
        .homeserver_url(homeserver)
        .sqlite_store(db, Some(passphrase))
        .build()
        .await?)
}

fn state_dir(config: &MatrixConfig) -> Result<PathBuf> {
    if let Some(dir) = &config.state_dir {
        if let Some(rest) = dir.strip_prefix("~/") {
            return Ok(dirs::home_dir().context("No home directory")?.join(rest));
        }
        ensure!(!dir.is_empty(), "Empty Matrix state directory");
        return Ok(PathBuf::from(dir));
    }
    ensure!(
        Path::new(&config.username)
            .file_name()
            .is_some_and(|name| name == config.username.as_str()),
        "Set state_dir explicitly for this Matrix username"
    );
    Ok(dirs::state_dir()
        .context("No default Matrix state directory")?
        .join(&config.username))
}

pub async fn open(config: &MatrixConfig) -> Result<(Client, File)> {
    let root = state_dir(config)?;
    if metadata(&root)?.is_none() {
        if let Some(parent) = root.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        match create_private_dir(&root) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.into()),
        }
    }
    let path = root.join(SESSION);
    let legacy = root.join(LEGACY_SESSION);
    let db = root.join(STORE);
    let upgrade = metadata(&path)?.is_none() && metadata(&legacy)?.is_some();
    let guard = if upgrade {
        ensure!(
            fs::symlink_metadata(&root)?.is_dir(),
            "Matrix state directory must be a directory: {}",
            root.display()
        );
        let guard = lock(&root)?;
        // Headjack left its directory readable by others; the upgraded copy must not be.
        if fs::symlink_metadata(&root)?.mode() & 0o077 != 0 {
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        }
        private_dir(&root)?;
        if metadata(&path)?.is_none() {
            upgrade_legacy(&root, &db).await?;
        }
        guard
    } else {
        private_dir(&root)?;
        lock(&root)?
    };
    if metadata(&path)?.is_some() {
        ensure!(
            regular_file(&path)?.permissions().mode() & 0o077 == 0,
            "Matrix session file must be private (chmod 600)"
        );
        let saved: SavedSession = read_session(&fs::read(&path)?)?;
        ensure!(saved.version == VERSION, "Unsupported Matrix state version");
        validate_session(&saved.homeserver, &saved.passphrase, &saved.user_session)?;
        validate_store(&db)?;
        ensure!(
            account_key(&db, &saved.passphrase, &saved.user_session).await? == saved.ed25519,
            "Matrix crypto identity changed"
        );
        let client = client(&saved.homeserver, &db, &saved.passphrase).await?;
        let device = saved.user_session.meta.device_id.clone();
        client
            .restore_session(saved.user_session)
            .await
            .context("Restoring saved Matrix session")?;
        tracing::info!(%device, "Restored Matrix session");
        return Ok((client, guard));
    }

    for entry in fs::read_dir(&root)? {
        ensure!(
            entry?.file_name() == LOCK,
            "Matrix state exists without a session at {}; refusing password login. Preserve this directory and check the homeserver device list and any matching backup before proceeding",
            root.display()
        );
    }
    Ok((initialize(config, &root, &db).await?, guard))
}

async fn initialize(config: &MatrixConfig, root: &Path, db: &Path) -> Result<Client> {
    let password = match &config.password {
        Some(password) => password.clone(),
        None => {
            print!("Password: ");
            io::stdout().flush()?;
            let mut password = String::new();
            ensure!(
                io::stdin().read_line(&mut password)? > 0,
                "No Matrix password provided"
            );
            password.trim().to_owned()
        }
    };
    let homeserver = homeserver_url(&config.homeserver_url)?;
    // The SDK's login builder retries. Use an unauthenticated client for one
    // typed POST instead, and finish version discovery before arming the store.
    let transport = reqwest::Client::builder()
        .user_agent("matrix-rust-sdk")
        .min_tls_version(reqwest::tls::Version::TLS_1_2)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .context("Preparing Matrix login transport")?;
    let login_client = Client::builder()
        .homeserver_url(homeserver.as_str())
        .http_client(transport)
        .request_config(RequestConfig::new().disable_retry())
        .build()
        .await
        .context("Preparing Matrix login client")?;
    login_client
        .server_versions()
        .await
        .context("Checking Matrix server versions before login")?;
    let mut request = login::Request::new(login::LoginInfo::Password(login::Password::new(
        UserIdentifier::Matrix(MatrixUserIdentifier::new(config.username.clone())),
        password,
    )));
    request.initial_device_display_name = Some("headjack client".into());

    // Reserve the final store path under the lock before any request that
    // could register a device. Even an empty db blocks later password login.
    let root_dir = File::open(root)?;
    create_private_dir(db)?;
    if let Err(error) = root_dir.sync_all() {
        fs::remove_dir(db).context("Could not remove the unused Matrix store directory")?;
        return Err(error).context("Preparing the Matrix store directory before login");
    }
    let inspect = || {
        format!(
        "Matrix login may have created a device; preserve the state at {} and check the homeserver device list before any new login",
        root.display()
    )
    };
    let response = match login_client.send(request).await {
        Ok(response) => response,
        Err(error) => {
            let rejected = error.as_client_api_error().is_some_and(|error| {
                error.status_code == 403 && matches!(error.error_kind(), Some(ErrorKind::Forbidden))
            });
            if rejected || matches!(error, HttpError::IntoHttp(_)) {
                // This is only the empty directory we just reserved. Never
                // recursively remove state, even on a definitive rejection.
                fs::remove_dir(db).context("Could not remove the unused Matrix store directory")?;
                root_dir
                    .sync_all()
                    .context("Saving removal of the unused Matrix store directory")?;
                if rejected {
                    bail!("Matrix password login was rejected; check the username and password and try again");
                }
                return Err(error).context("Preparing the Matrix password request");
            }
            bail!("{}", inspect());
        }
    };
    let client = save_new_session(root, db, homeserver, response)
        .await
        .with_context(inspect)?;
    tracing::info!(
        device = ?client.device_id(),
        "Logged in as a new Matrix device"
    );
    Ok(client)
}

async fn save_new_session(
    root: &Path,
    db: &Path,
    homeserver: url::Url,
    response: login::Response,
) -> Result<Client> {
    let delegated = response
        .well_known
        .as_ref()
        .map(|info| info.homeserver.base_url.as_str());
    let homeserver = login_homeserver(homeserver, delegated)?;
    let user_session = MatrixSession::from(&response);
    let passphrase = rand::random::<[u8; 32]>()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    validate_session(homeserver.as_str(), &passphrase, &user_session)?;
    let client = client(homeserver.as_str(), db, &passphrase).await?;
    client
        .restore_session(user_session.clone())
        .await
        .context("Activating new Matrix session")?;
    let ed25519 = account_key(db, &passphrase, &user_session).await?;
    write_session(
        root,
        &SavedSession {
            version: VERSION,
            homeserver: client.homeserver().to_string(),
            passphrase,
            user_session,
            ed25519,
        },
    )?;
    Ok(client)
}

fn login_homeserver(configured: url::Url, delegated: Option<&str>) -> Result<url::Url> {
    // Like the SDK login builder, fall back to the configured URL if discovery is absent or unparseable.
    let Some(delegated) = delegated.and_then(|url| url::Url::parse(url).ok()) else {
        return Ok(configured);
    };
    ensure!(
        configured.scheme() != "https" || delegated.scheme() != "http",
        "Refusing Matrix login homeserver downgrade from HTTPS to HTTP"
    );
    Ok(delegated)
}

/// Copy Headjack state into the current layout under the state lock. The legacy
/// files are only read, so the previous release can still start from them.
async fn upgrade_legacy(root: &Path, db: &Path) -> Result<()> {
    let legacy_path = root.join(LEGACY_SESSION);
    regular_file(&legacy_path)?;
    let legacy: LegacySession = read_session(&fs::read(legacy_path)?)?;
    let old = &legacy.client_session;
    validate_session(&old.homeserver, &old.passphrase, &legacy.user_session)?;
    // Use only the directory name: the JSON may hold a path from another host.
    let name = old
        .db_path
        .file_name()
        .context("Invalid legacy database path")?;
    ensure!(
        ![STORE, STAGING, SESSION, LEGACY_SESSION, LOCK]
            .iter()
            .any(|reserved| name == *reserved),
        "Invalid legacy database path"
    );
    let source_db = root.join(name);
    validate_store(&source_db)?;
    ensure!(
        metadata(db)?.is_none(),
        "Matrix store {} exists without a session next to legacy state; refusing to upgrade. If it is left from an interrupted upgrade, the legacy files are untouched and it can be removed to retry",
        db.display()
    );
    let staging = root.join(STAGING);
    if metadata(&staging)?.is_some() {
        discard_staging(&staging)?;
    }
    create_private_dir(&staging)?;
    // Headjack kept no separate record of the identity key, so this pins the key
    // in the copied account. Later starts refuse if it changes.
    let ed25519 = match copy_legacy_store(&source_db, &staging, &legacy).await {
        Ok(key) => key,
        Err(error) => {
            let _ = discard_staging(&staging);
            return Err(
                error.context("Upgrading legacy Matrix state; the legacy files are unchanged")
            );
        }
    };
    fs::rename(&staging, db)?;
    File::open(root)?.sync_all()?;
    let device = legacy.user_session.meta.device_id.clone();
    write_session(
        root,
        &SavedSession {
            version: VERSION,
            homeserver: legacy.client_session.homeserver,
            passphrase: legacy.client_session.passphrase,
            user_session: legacy.user_session,
            ed25519,
        },
    )?;
    tracing::info!(%device, "Upgraded legacy Matrix state");
    Ok(())
}

/// Copy the legacy databases and check them without any Matrix client or HTTP transport.
async fn copy_legacy_store(source: &Path, db: &Path, legacy: &LegacySession) -> Result<String> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        if !store_file(&entry.file_name()) {
            continue;
        }
        let mut input = File::open(entry.path())?;
        let mut output = File::create_new(db.join(entry.file_name()))?;
        io::copy(&mut input, &mut output)?;
        output.set_permissions(fs::Permissions::from_mode(0o600))?;
        output.sync_all()?;
    }
    File::open(db)?.sync_all()?;
    let passphrase = &legacy.client_session.passphrase;
    let ed25519 = account_key(db, passphrase, &legacy.user_session).await?;
    let store = SqliteStateStore::open(db, Some(passphrase)).await?;
    let cursor = store
        .get_kv_data(StateStoreDataKey::SyncToken)
        .await?
        .and_then(|data| data.into_sync_token());
    ensure!(
        cursor == legacy.sync_token,
        "Legacy JSON and SQLite sync cursors disagree; refusing upgrade"
    );
    store.close().await?;
    // Opening the stores can run schema migrations; persist them before publishing.
    for entry in fs::read_dir(db)? {
        match File::open(entry?.path()) {
            Ok(file) => file.sync_all()?,
            // SQLite may remove a journal once its last connection closes.
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    File::open(db)?.sync_all()?;
    Ok(ed25519)
}

/// The legacy store files an upgrade copies: the two databases and their SQLite journals.
fn store_file(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        [STATE_STORE_DATABASE_NAME, CRYPTO_STORE_DATABASE_NAME]
            .iter()
            .any(|db| {
                name.strip_prefix(db)
                    .is_some_and(|rest| ["", "-wal", "-shm", "-journal"].contains(&rest))
            })
    })
}

/// Remove an unfinished upgrade copy, but only if it holds nothing an upgrade does not write.
fn discard_staging(staging: &Path) -> Result<()> {
    let unexpected = || {
        format!(
            "Unexpected contents in {}; refusing to remove it",
            staging.display()
        )
    };
    ensure!(fs::symlink_metadata(staging)?.is_dir(), unexpected());
    let mut files = Vec::new();
    for entry in fs::read_dir(staging)? {
        let entry = entry?;
        ensure!(
            entry.file_type()?.is_file() && store_file(&entry.file_name()),
            unexpected()
        );
        files.push(entry.path());
    }
    for file in files {
        fs::remove_file(file)?;
    }
    fs::remove_dir(staging)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{homeserver_url, login_homeserver};

    #[test]
    fn login_rejects_https_to_http_delegation() {
        let configured = homeserver_url("https://login.example").unwrap();
        let error = login_homeserver(configured, Some("http://127.0.0.1:8080")).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Refusing Matrix login homeserver downgrade from HTTPS to HTTP"
        );
    }

    #[test]
    fn login_preserves_https_delegation_and_explicit_loopback() {
        let configured = homeserver_url("https://login.example").unwrap();
        let delegated = "https://matrix.example/";
        assert_eq!(
            login_homeserver(configured, Some(delegated))
                .unwrap()
                .as_str(),
            delegated
        );

        let loopback = homeserver_url("http://127.0.0.1:8080").unwrap();
        assert_eq!(login_homeserver(loopback.clone(), None).unwrap(), loopback);
    }
}
