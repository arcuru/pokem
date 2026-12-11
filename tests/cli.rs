use std::process::{Command, Stdio};

#[test]
fn no_room_specified() {
    let output = Command::new(env!("CARGO_BIN_EXE_pokem"))
        .arg("--config")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/empty-config.yaml"
        ))
        .stdin(Stdio::null())
        .output()
        .expect("run pokem");

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stderr, b"Error: No room specified\n");
}
