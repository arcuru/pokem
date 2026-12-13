#![cfg(unix)]

use http_body_util::{BodyExt, Full};
use hyper::{body::Bytes, server::conn::http1, service::service_fn, Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use std::{
    convert::Infallible,
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Output, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{net::TcpListener, process::Command, task::JoinHandle, time::timeout};

const USER: &str = "@pokem:spike.invalid";
const TOKEN: &str = "only-a-disposable-fixture-token";
const ROOM: &str = "!encrypted:spike.invalid";

#[derive(Debug)]
struct Call {
    method: String,
    path: String,
    since: Option<String>,
    auth: bool,
    body: Value,
}

struct Server {
    url: String,
    calls: Arc<Mutex<Vec<Call>>>,
    task: JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    async fn start(reply: impl Fn(&Call) -> Option<Value> + Send + Sync + 'static) -> Self {
        Self::start_with_status(move |call| reply(call).map(|body| (200, body))).await
    }

    async fn start_with_status(
        reply: impl Fn(&Call) -> Option<(u16, Value)> + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let requests = calls.clone();
        let reply = Arc::new(reply);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let requests = requests.clone();
                let reply = reply.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |req: Request<hyper::body::Incoming>| {
                        let requests = requests.clone();
                        let reply = reply.clone();
                        async move {
                            let (parts, body) = req.into_parts();
                            let body = body.collect().await.unwrap().to_bytes();
                            let since = url::form_urlencoded::parse(
                                parts.uri.query().unwrap_or_default().as_bytes(),
                            )
                            .find_map(|(key, value)| (key == "since").then(|| value.into_owned()));
                            let call = Call {
                                method: parts.method.to_string(),
                                path: parts
                                    .uri
                                    .path()
                                    .replace("%21", "!")
                                    .replace("%3A", ":")
                                    .replace("%40", "@"),
                                since,
                                auth: parts
                                    .headers
                                    .get("authorization")
                                    .is_some_and(|v| v == format!("Bearer {TOKEN}").as_str()),
                                body: serde_json::from_slice(&body).unwrap_or_default(),
                            };
                            let answer =
                                reply(&call).or_else(|| standard(&call).map(|body| (200, body)));
                            requests.lock().unwrap().push(call);
                            let (status, body) = answer.unwrap_or_else(||
                                (404, json!({"errcode":"M_NOT_FOUND","error":"not in loopback fixture"})));
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(status)
                                    .header("Content-Type", "application/json")
                                    .body(Full::new(Bytes::from(body.to_string())))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Self { url, calls, task }
    }
}

fn standard(call: &Call) -> Option<Value> {
    let path = &call.path;
    if path.ends_with("/versions") {
        return Some(json!({"versions":["v1.1","v1.12"]}));
    }
    if !call.auth {
        return None;
    }
    if path.ends_with("/keys/upload") {
        Some(json!({"one_time_key_counts":{"signed_curve25519":50}}))
    } else if path.ends_with("/keys/query") {
        Some(json!({"device_keys":{},"failures":{}}))
    } else if path.contains("/send/m.room.message/") {
        Some(json!({"event_id":"$sent"}))
    } else {
        None
    }
}

fn config(temp: &Path, state: &Path, server: &Server) -> PathBuf {
    let config = temp.join("config.json");
    fs::write(
        &config,
        json!({"matrix": {
        "homeserver_url": server.url, "username": "pokem", "password": "synthetic-only",
        "state_dir": state, "allow_list": "^@operator:spike\\.invalid$", "room_size_limit": 1
    }, "daemon": {"addr":"127.0.0.1","port":0}})
        .to_string(),
    )
    .unwrap();
    config
}

fn command() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pokem"));
    // Rustls loads a trust store even for loopback HTTP. Nix's sandbox has no
    // system roots; use a test-only CA whose private key was discarded.
    cmd.env(
        "SSL_CERT_FILE",
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/loopback-ca.pem"
        ),
    )
    .env_remove("SSL_CERT_DIR")
    .env_remove("HTTP_PROXY")
    .env_remove("HTTPS_PROXY")
    .env_remove("ALL_PROXY")
    .env_remove("http_proxy")
    .env_remove("https_proxy")
    .env_remove("all_proxy")
    .kill_on_drop(true)
    .stdin(Stdio::null());
    cmd
}

async fn run(cmd: &mut Command) -> Output {
    timeout(Duration::from_secs(20), cmd.output())
        .await
        .expect("Pokem exited within timeout")
        .unwrap()
}

fn success(output: Output) {
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn room(events: Vec<Value>, tags: Value) -> Value {
    json!({"timeline":{"events":events,"limited":false,"prev_batch":"previous"},
        "state":{"events":[{"type":"m.room.create","sender":"@operator:spike.invalid","state_key":"","event_id":"$create","origin_server_ts":1,"content":{"creator":"@operator:spike.invalid","room_version":"10"}},
            {"type":"m.room.member","sender":USER,"state_key":USER,"event_id":"$join","origin_server_ts":2,"content":{"membership":"join"}}]},
        "account_data":{"events":tags}})
}

fn invite(sender: &str) -> Value {
    json!({"invite_state":{"events":[{"type":"m.room.member","sender":sender,"state_key":USER,"content":{"membership":"invite"}}]}})
}

#[tokio::test]
async fn upgrade_legacy_state_and_run_daemon_with_retained_room_key() {
    const ALLOWED: &str = "!large:spike.invalid";
    const DENIED: &str = "!denied:spike.invalid";
    const OPERATOR: &str = "@operator:spike.invalid";
    const STATE_BYTES: &[u8] = include_bytes!("fixtures/legacy/matrix-sdk-state.sqlite3");
    const CRYPTO_BYTES: &[u8] = include_bytes!("fixtures/legacy/matrix-sdk-crypto.sqlite3");
    let encrypted =
        serde_json::from_str::<Value>(include_str!("fixtures/legacy/event.json")).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let saved_path = state.join("pokem-session.json");
    // Set if any request reaches the homeserver before the upgraded session exists.
    let early = Arc::new(AtomicBool::new(false));
    let (published, too_early) = (saved_path.clone(), early.clone());
    let server = Server::start(move |call| {
        if !published.exists() {
            too_early.store(true, Ordering::SeqCst);
        }
        if !call.auth {
            return None;
        }
        if call.path.ends_with("/sync") {
            match call.since.as_deref() {
                Some("legacy-next") => Some(json!({"next_batch":"invites","rooms":{"join":{ROOM:room(vec![], json!([]))},"invite":{ALLOWED:invite(OPERATOR),DENIED:invite("@stranger:spike.invalid")}}})),
                Some("invites") => Some(json!({"next_batch":"encrypted","rooms":{"join":{ROOM:room(vec![encrypted.clone()], json!([]))}}})),
                _ => None,
            }
        } else if call.path.ends_with(&format!("/rooms/{ALLOWED}/join")) {
            Some(json!({"room_id":ALLOWED}))
        } else if call.path.ends_with(&format!("/rooms/{ALLOWED}/members")) {
            let member = |user: &str, id: &str| json!({"type":"m.room.member","room_id":ALLOWED,"sender":user,"state_key":user,"event_id":id,"origin_server_ts":4,"content":{"membership":"join"}});
            Some(json!({"chunk":[member(USER, "$member1"),member(OPERATOR, "$member2")]}))
        } else if call.path.ends_with(&format!("/rooms/{ALLOWED}/leave")) {
            Some(json!({}))
        } else {
            None
        }
    }).await;

    let old_db = state.join("old-db");
    // Headjack created world-readable state; the upgrade tightens it.
    fs::DirBuilder::new().mode(0o755).create(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir(&old_db).unwrap();
    fs::write(old_db.join("matrix-sdk-state.sqlite3"), STATE_BYTES).unwrap();
    fs::write(old_db.join("matrix-sdk-crypto.sqlite3"), CRYPTO_BYTES).unwrap();
    let legacy_with = |cursor: &str| {
        json!({"client_session":{"homeserver":server.url,"db_path":"/elsewhere/original/old-db","passphrase":"legacy-fixture-passphrase"},"user_session":{"user_id":USER,"device_id":"POKEMPROBE","access_token":TOKEN},"sync_token":cursor}).to_string()
    };
    let legacy = legacy_with("legacy-next");
    let config = config(tmp.path(), &state, &server);
    let unchanged = |legacy: &str| {
        assert_eq!(fs::read_to_string(state.join("session")).unwrap(), legacy);
        assert_eq!(
            fs::read(old_db.join("matrix-sdk-state.sqlite3")).unwrap(),
            STATE_BYTES
        );
        assert_eq!(
            fs::read(old_db.join("matrix-sdk-crypto.sqlite3")).unwrap(),
            CRYPTO_BYTES
        );
        assert!(!saved_path.exists());
    };

    let stale = legacy_with("stale-cursor");
    fs::write(state.join("session"), &stale).unwrap();
    let mismatch = run(command().arg("--daemon").arg("--config").arg(&config)).await;
    assert!(!mismatch.status.success());
    assert!(String::from_utf8_lossy(&mismatch.stderr).contains("sync cursors disagree"));
    unchanged(&stale);
    assert!(!state.join("db").exists() && !state.join("db.upgrading").exists());
    assert_eq!(
        fs::metadata(&state).unwrap().permissions().mode() & 0o777,
        0o700
    );

    fs::write(state.join("session"), &legacy).unwrap();
    fs::create_dir(state.join("db")).unwrap();
    let interrupted = run(command().arg("--daemon").arg("--config").arg(&config)).await;
    assert!(String::from_utf8_lossy(&interrupted.stderr)
        .contains("exists without a session next to legacy state"));
    unchanged(&legacy);
    fs::remove_dir(state.join("db")).unwrap();
    assert!(
        server.calls.lock().unwrap().is_empty(),
        "refused upgrades must stay offline"
    );

    // Unknown contents in the staging directory are never removed, even next to
    // files an upgrade writes.
    let staging = state.join("db.upgrading");
    fs::create_dir(&staging).unwrap();
    fs::write(staging.join("matrix-sdk-crypto.sqlite3"), b"partial").unwrap();
    for foreign in ["unknown", "other.sqlite3-wal"] {
        fs::write(staging.join(foreign), b"keep").unwrap();
        let refused = run(command().arg("--daemon").arg("--config").arg(&config)).await;
        assert!(String::from_utf8_lossy(&refused.stderr).contains("Unexpected contents"));
        assert!(staging.join(foreign).exists());
        assert!(staging.join("matrix-sdk-crypto.sqlite3").exists());
        fs::remove_file(staging.join(foreign)).unwrap();
    }
    // A leftover partial copy from an earlier attempt is discarded below.
    // A contended start must not touch the directory before it holds the lock.
    fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).unwrap();
    let locked = fs::File::options()
        .read(true)
        .write(true)
        .open(state.join(".pokem.lock"))
        .unwrap();
    locked.try_lock().unwrap();
    let busy = run(command().arg("--daemon").arg("--config").arg(&config)).await;
    assert!(String::from_utf8_lossy(&busy.stderr).contains("already in use"));
    assert_eq!(
        fs::metadata(&state).unwrap().permissions().mode() & 0o777,
        0o755
    );
    drop(locked);
    assert!(server.calls.lock().unwrap().is_empty());

    let mut daemon = command()
        .env("RUST_LOG", "warn")
        .arg("--daemon")
        .arg("--config")
        .arg(&config)
        .spawn()
        .unwrap();
    let observed = timeout(Duration::from_secs(20), async {
        loop {
            {
                let calls = server.calls.lock().unwrap();
                let left = calls
                    .iter()
                    .any(|c| c.path.ends_with(&format!("/rooms/{ALLOWED}/leave")));
                let decrypted = calls.iter().any(|c| {
                    c.path
                        .contains(&format!("/rooms/{ROOM}/send/m.room.message/"))
                        && c.body["body"] == format!("This Room's ID is: {ROOM}")
                });
                if left && decrypted {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    daemon.kill().await.unwrap();
    // Take the calls so later runs can check they stay offline.
    let calls: Vec<Call> = server.calls.lock().unwrap().drain(..).collect();
    assert!(
        observed.is_ok(),
        "expected leave and response to encrypted info command; got {calls:?}"
    );
    assert!(!calls.iter().any(|c| c.path.contains(DENIED)
        || c.path.ends_with("/login")
        || c.path.contains(&format!("/rooms/{ALLOWED}/send/"))));
    assert_eq!(
        calls
            .iter()
            .find(|c| c.path.ends_with("/sync"))
            .unwrap()
            .since
            .as_deref(),
        Some("legacy-next")
    );

    assert!(!early.load(Ordering::SeqCst), "network before upgrade");
    assert_eq!(fs::read_to_string(state.join("session")).unwrap(), legacy);
    for (name, bytes) in [
        ("matrix-sdk-state.sqlite3", STATE_BYTES),
        ("matrix-sdk-crypto.sqlite3", CRYPTO_BYTES),
    ] {
        assert_eq!(fs::read(old_db.join(name)).unwrap(), bytes);
    }
    assert_eq!(fs::read_dir(&old_db).unwrap().count(), 2);
    assert!(!state.join("db.upgrading").exists());
    assert_eq!(
        fs::metadata(&state).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let original = fs::read(&saved_path).unwrap();
    let mut saved: Value = serde_json::from_slice(&original).unwrap();
    assert_eq!(
        saved["ed25519"],
        "/Gp8WZjDVTRPQNnSxcFMeO+ofxVHd1uipoBywfzLhjk"
    );
    assert_eq!(
        fs::metadata(&saved_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    saved["passphrase"] = json!("deliberately-wrong");
    fs::write(&saved_path, saved.to_string()).unwrap();
    let invalid = run(command().arg("--daemon").arg("--config").arg(&config)).await;
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("Opening saved Matrix crypto store"));
    assert!(server.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn password_login_then_restore_cursor_tags_and_send() {
    let server = Server::start_with_status(|call| {
        if call.path.ends_with("/login") && call.method == "POST" {
            if call.body["password"] == "rejected-password" {
                return Some((403, json!({"errcode":"M_FORBIDDEN","error":"Invalid password"})));
            }
            assert_eq!(call.body["password"], "synthetic-only");
            Some((200, json!({"user_id":USER,"device_id":"POKEMPROBE","access_token":TOKEN})))
        } else if call.path.ends_with("/sync") && call.auth {
            let body = match call.since.as_deref() {
                None => Some(json!({"next_batch":"first","rooms":{"join":{ROOM:room(vec![], json!([{"type":"m.tag","content":{"tags":{"dev.pokem.auth.fixture":{}}}}]))}}})),
                Some("first") => Some(json!({"next_batch":"second"})),
                Some("second") => Some(json!({"next_batch":"third"})),
                _ => None,
            };
            body.map(|body| (200, body))
        } else {
            None
        }
    }).await;
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let config = config(tmp.path(), &state, &server);
    let original = fs::read_to_string(&config).unwrap();
    let start = |message: &str| {
        let mut cmd = command();
        cmd.arg("--config")
            .arg(&config)
            .args(["--room", ROOM, "--auth", "fixture", message]);
        cmd
    };
    fs::write(&config, original.replace(&server.url, "invalid-url")).unwrap();
    let bad_url = run(&mut start("nope")).await;
    assert!(!bad_url.status.success());
    assert!(server.calls.lock().unwrap().is_empty());
    assert!(!state.join("db").exists(), "preflight left a partial store");

    fs::write(
        &config,
        original.replace("synthetic-only", "rejected-password"),
    )
    .unwrap();
    let rejected = run(&mut start("nope")).await;
    assert!(!rejected.status.success());
    assert!(!state.join("db").exists(), "rejection left a partial store");
    assert!(!state.join("pokem-session.json").exists());
    let diagnostic = String::from_utf8_lossy(&rejected.stderr);
    assert!(
        diagnostic.contains("password login was rejected"),
        "{diagnostic}"
    );
    fs::write(&config, original).unwrap();
    for message in ["**first**", "second"] {
        success(run(&mut start(message)).await);
    }
    let denied = run(command()
        .arg("--config")
        .arg(&config)
        .args(["--room", ROOM, "unauthorized"]))
    .await;
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("Incorrect Authentication Token"));
    let calls = server.calls.lock().unwrap();
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.path.ends_with("/login"))
            .map(|c| c.body["password"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["rejected-password", "synthetic-only"]
    );
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.path.ends_with("/sync"))
            .map(|c| c.since.as_deref())
            .collect::<Vec<_>>(),
        [None, Some("first"), Some("second")]
    );
    let sends = calls
        .iter()
        .filter(|c| c.path.contains("/send/m.room.message/"))
        .collect::<Vec<_>>();
    assert_eq!(sends.len(), 2);
    assert!(sends.iter().all(|call| call.auth));
    assert!(sends[0].body["formatted_body"]
        .as_str()
        .unwrap()
        .contains("<strong>first</strong>"));
    assert_eq!(sends[1].body["body"], "second");
}

#[tokio::test]
async fn ambiguous_login_is_not_retried_or_discarded() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let attempts = AtomicUsize::new(0);
    let server = Server::start_with_status(move |call| {
        if !call.path.ends_with("/login") || call.method != "POST" {
            return None;
        }
        // Even if a replay would be definitively rejected, the first POST
        // might already have registered a device.
        Some(if attempts.fetch_add(1, Ordering::Relaxed) == 0 {
            (
                500,
                json!({"errcode":"M_UNKNOWN","error":"Uncertain outcome"}),
            )
        } else {
            (
                403,
                json!({"errcode":"M_FORBIDDEN","error":"Invalid password"}),
            )
        })
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let config = config(tmp.path(), &state, &server);
    let start = || {
        let mut cmd = command();
        cmd.arg("--config")
            .arg(&config)
            .args(["--room", ROOM, "nope"]);
        cmd
    };
    let failed = run(&mut start()).await;
    assert!(!failed.status.success());
    assert_eq!(
        server
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.path.ends_with("/login"))
            .count(),
        1
    );
    let diagnostic = String::from_utf8_lossy(&failed.stderr);
    assert!(
        diagnostic.contains("may have created a device"),
        "{diagnostic}"
    );
    assert!(state.join("db").is_dir());
    assert!(!state.join("pokem-session.json").exists());

    let calls = server.calls.lock().unwrap().len();
    let refused = run(&mut start()).await;
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("state exists without a session"));
    assert_eq!(server.calls.lock().unwrap().len(), calls);
    assert!(state.join("db").is_dir());
}

#[tokio::test]
async fn incomplete_state_never_falls_back_to_login() {
    let server = Server::start(|_| None).await;
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    fs::DirBuilder::new().mode(0o700).create(&state).unwrap();
    let config = config(tmp.path(), &state, &server);
    fs::create_dir(state.join("old-database")).unwrap();
    let start = || {
        let mut cmd = command();
        cmd.arg("--config")
            .arg(&config)
            .args(["--room", ROOM, "nope"]);
        cmd
    };
    let output = run(&mut start()).await;
    assert!(String::from_utf8_lossy(&output.stderr).contains("state exists without a session"));
    fs::write(state.join("pokem-session.json"), b"broken JSON").unwrap();
    fs::set_permissions(
        state.join("pokem-session.json"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let output = run(&mut start()).await;
    assert!(String::from_utf8_lossy(&output.stderr).contains("Invalid Matrix session file"));
    fs::remove_file(state.join("pokem-session.json")).unwrap();
    fs::write(state.join("session"), b"{}").unwrap();
    let output = run(&mut start()).await;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Invalid Matrix session file"));
    assert!(!state.join("pokem-session.json").exists());
    assert!(server.calls.lock().unwrap().is_empty());
    assert!(!state.join("db").exists());
}
