//! Encrypted Matrix state. Never open a legacy store from normal startup.
use anyhow::{bail, ensure, Context, Result};
use matrix_sdk::{
    authentication::matrix::MatrixSession, store::StateStoreDataKey, Client, StateStore,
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
const SESSION: &str = "session";
const STORE: &str = "db";
const LOCK: &str = ".pokem.lock";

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

#[derive(Deserialize)]
struct SessionVersion {
    version: Option<u32>,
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
    for name in [STATE_STORE_DATABASE_NAME, "matrix-sdk-crypto.sqlite3"] {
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

fn validate_session(homeserver: &str, passphrase: &str, session: &MatrixSession) -> Result<()> {
    let url = url::Url::parse(homeserver).context("Invalid saved homeserver URL")?;
    ensure!(
        matches!(url.scheme(), "https" | "http")
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none(),
        "Invalid saved homeserver URL"
    );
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
    // Report legacy state before taking a lock or applying the new directory mode rules.
    let path = root.join(SESSION);
    if metadata(&path)?.is_some() {
        regular_file(&path)?;
        ensure!(read_session::<SessionVersion>(&fs::read(&path)?)?.version.is_some(), "Legacy Matrix state: migrate an offline snapshot with --migrate-legacy-state before starting Pokem");
    }
    private_dir(&root)?;
    let guard = lock(&root)?;
    let db = root.join(STORE);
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
        client
            .restore_session(saved.user_session)
            .await
            .context("Restoring saved Matrix session")?;
        return Ok((client, guard));
    }

    for entry in fs::read_dir(&root)? {
        ensure!(
            entry?.file_name() == LOCK,
            "Matrix state exists without a session; refusing password login"
        );
    }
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
    create_private_dir(&db)?;
    let passphrase = rand::random::<[u8; 32]>()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let client = client(&config.homeserver_url, &db, &passphrase).await?;
    client
        .matrix_auth()
        .login_username(&config.username, &password)
        .initial_device_display_name("headjack client")
        .await
        .context("Matrix password login failed")?;
    let user_session = client
        .matrix_auth()
        .session()
        .context("Missing Matrix session after login")?;
    let ed25519 = account_key(&db, &passphrase, &user_session).await?;
    write_session(
        &root,
        &SavedSession {
            version: VERSION,
            homeserver: client.homeserver().to_string(),
            passphrase,
            user_session,
            ed25519,
        },
    )?;
    Ok((client, guard))
}

/// Copy a quiescent legacy snapshot into a new, private directory before touching SQLite.
/// The source is never opened by the SDK and the original path in its JSON is not followed.
pub async fn migrate(source: &Path, dest: &Path) -> Result<()> {
    private_dir(source)?;
    let session = source.join(SESSION);
    regular_file(&session)?;
    let bytes = fs::read(session)?;
    if read_session::<SessionVersion>(&bytes)?.version.is_some() {
        bail!("Expected a legacy Matrix session");
    }
    let legacy: LegacySession = read_session(&bytes)?;
    let old = legacy.client_session;
    validate_session(&old.homeserver, &old.passphrase, &legacy.user_session)?;
    let source_db = source.join(
        old.db_path
            .file_name()
            .context("Invalid legacy database path")?,
    );
    validate_store(&source_db)?;
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    ensure!(
        !fs::canonicalize(parent)?.starts_with(fs::canonicalize(source)?),
        "Destination must be outside the legacy snapshot"
    );
    create_private_dir(dest).context("Migration needs a new destination directory")?;
    let _guard = lock(dest)?;
    let db = dest.join(STORE);
    create_private_dir(&db)?;
    for entry in fs::read_dir(source_db)? {
        let entry = entry?;
        let mut input = File::open(entry.path())?;
        let mut output = File::create_new(db.join(entry.file_name()))?;
        io::copy(&mut input, &mut output)?;
        output.set_permissions(fs::Permissions::from_mode(0o600))?;
        output.sync_all()?;
    }
    File::open(&db)?.sync_all()?;
    let ed25519 = account_key(&db, &old.passphrase, &legacy.user_session).await?;
    // Open only the local stores: no Matrix client or HTTP transport during migration.
    let store = SqliteStateStore::open(&db, Some(&old.passphrase)).await?;
    let cursor = store
        .get_kv_data(StateStoreDataKey::SyncToken)
        .await?
        .and_then(|data| data.into_sync_token());
    ensure!(
        cursor == legacy.sync_token,
        "Legacy JSON and SQLite sync cursors disagree; refusing migration"
    );
    drop(store);
    write_session(
        dest,
        &SavedSession {
            version: VERSION,
            homeserver: old.homeserver,
            passphrase: old.passphrase,
            user_session: legacy.user_session,
            ed25519,
        },
    )?;
    println!("Matrix state prepared. Keep the legacy snapshot untouched; configure state_dir to point at the new directory.");
    Ok(())
}
