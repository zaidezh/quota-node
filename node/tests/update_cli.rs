use base64::{engine::general_purpose::STANDARD, Engine};
use ring::{
    rand::SystemRandom,
    signature::{Ed25519KeyPair, KeyPair},
};
use serde_json::{json, Value};
use std::{fs, process::Command};

#[test]
fn offline_release_roundtrip() {
    let dir = std::env::temp_dir().join(format!("quota-cli-{}", rand::random::<u64>()));
    fs::create_dir(&dir).unwrap();
    let doc = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
    let signer = Ed25519KeyPair::from_pkcs8(doc.as_ref()).unwrap();
    let public = STANDARD.encode(signer.public_key().as_ref());
    let command = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_quota-node"));
        if args[0] == "sign" {
            cmd.env("TEST_SIGNING_KEY", STANDARD.encode(doc.as_ref()));
        }
        cmd.current_dir(&dir)
            .arg("update")
            .args(args)
            .output()
            .unwrap()
    };
    let run = |args: &[&str]| {
        let output = command(args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let generated = run(&["keygen", "--out", "test.key"]);
    assert_eq!(STANDARD.decode(generated.trim()).unwrap().len(), 32);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(dir.join("test.key"))
                .unwrap()
                .permissions()
                .mode()
                & 0o077,
            0
        );
    }
    fs::write(dir.join("quota-node"), b"fake").unwrap();
    let a: Value =
        serde_json::from_str(&run(&["pack", "--out", "linux.tar.zst", "quota-node"])).unwrap();
    let m = json!({"schema_version":1,"version":"1.0.0-rc.1","channel":"beta","published_at":"2026-01-01T00:00:00Z","notes":"","assets":{"linux-x86_64":a}});
    fs::write(dir.join("manifest"), m.to_string()).unwrap();
    run(&[
        "sign",
        "--manifest",
        "manifest",
        "--key-env",
        "TEST_SIGNING_KEY",
        "--out",
        "sig",
    ]);
    fs::remove_file(dir.join("test.key")).unwrap();
    let rejected = command(&["verify", "--manifest", "manifest", "--sig", "sig"]);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("invalid_release_signature"));
    let result = run(&[
        "verify",
        "--manifest",
        "manifest",
        "--sig",
        "sig",
        "--pubkey",
        public.trim(),
    ]);
    assert_eq!(
        serde_json::from_str::<Value>(&result).unwrap()["signature_verified"],
        true
    );
    fs::remove_dir_all(dir).unwrap();
}
