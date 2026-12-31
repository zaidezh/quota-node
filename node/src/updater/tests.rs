use super::*;
use crate::regression::TestDir;
use axum::{
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::get,
    Router,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use ring::{
    rand::SystemRandom,
    signature::{Ed25519KeyPair, KeyPair},
};
use std::sync::atomic::{AtomicUsize, Ordering};

fn pair() -> Ed25519KeyPair {
    let doc = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
    Ed25519KeyPair::from_pkcs8(doc.as_ref()).unwrap()
}
fn bundle(dir: &Path) -> (Vec<u8>, Vec<u8>) {
    let exe = dir.join(if cfg!(windows) {
        "quota-node.exe"
    } else {
        "quota-node"
    });
    fs::write(&exe, b"test binary").unwrap();
    let path = dir.join("node.tar.zst");
    let args = [exe.to_str().unwrap().to_string()];
    let a = archive::pack(&path, &args).unwrap();
    let copy = archive::pack(&dir.join("copy.tar.zst"), &args).unwrap();
    assert_eq!(a.sha256, copy.sha256);
    let raw=serde_json::to_vec(&json!({"schema_version":1,"channel":"stable","version":"99.0.0","published_at":"2026-01-01T00:00:00Z","notes":"release","assets":{(target()):a}})).unwrap();
    (raw, fs::read(path).unwrap())
}
#[test]
fn official_pins_are_configured() {
    assert!(pubkey_configured());
    let pins = decode_keys(OFFICIAL_RELEASE_PUBKEYS_B64).unwrap();
    assert!(!pins.is_empty());
    assert_eq!(pins.len(), OFFICIAL_RELEASE_PUBKEYS_B64.len());
    for (pin, encoded) in pins.iter().zip(OFFICIAL_RELEASE_PUBKEYS_B64) {
        assert_eq!(STANDARD.encode(pin), *encoded);
    }
}

#[test]
fn rotation_accepts_either_signer_and_rejects_unknown_signatures() {
    let (raw, _) = bundle(&TestDir::new().0);
    let first = pair();
    let second = pair();
    let pins = [&first, &second].map(|k| STANDARD.encode(k.public_key().as_ref()));
    let keys = decode_keys(&[&pins[0], &pins[1]]).unwrap();
    let sign = |k: &Ed25519KeyPair| STANDARD.encode(k.sign(&message(&raw)).as_ref());
    for k in [&first, &second] {
        verify_with_keys(&raw, sign(k).as_bytes(), &keys).unwrap();
    }
    for sig in [sign(&pair()), String::new(), "invalid!".into()] {
        assert_eq!(
            verify_with_keys(&raw, sig.as_bytes(), &keys)
                .unwrap_err()
                .to_string(),
            "invalid_release_signature"
        );
    }
    assert_eq!(
        verify_with_keys(&raw, sign(&first).as_bytes(), &[])
            .unwrap_err()
            .to_string(),
        KEY_ERROR
    );
}

#[test]
fn empty_or_corrupt_pin_set_fails_closed() {
    assert_eq!(decode_keys(&[]).unwrap_err().to_string(), KEY_ERROR);
    let valid = OFFICIAL_RELEASE_PUBKEYS_B64[0];
    for bad in ["", "not-base64!", &STANDARD.encode([0u8; 31])] {
        assert_eq!(
            decode_keys(&[valid, bad]).unwrap_err().to_string(),
            KEY_ERROR
        );
    }
}

#[test]
fn signed_pack_and_tamper() {
    let dir = TestDir::new();
    let (mut raw, _) = bundle(&dir.0);
    let k = pair();
    let public = k.public_key().as_ref();
    let mut sig = STANDARD
        .encode(k.sign(&message(&raw)).as_ref())
        .into_bytes();
    let m = verify_manifest_bytes(&raw, &sig, public).unwrap();
    let a = &m.assets[&target()];
    let files = dir.0.join("files");
    archive::extract(&dir.0.join(&a.filename), &files, a).unwrap();
    fs::write(files.join(a.files.keys().next().unwrap()), "modified").unwrap();
    assert!(archive::verify_files(&files, a).is_err());
    for wrong in [&[][..], &[0; 31]] {
        assert_eq!(
            verify_manifest_bytes(&raw, &sig, wrong)
                .unwrap_err()
                .to_string(),
            KEY_ERROR
        )
    }
    assert!(key("").is_err());
    assert!(verify_manifest_bytes(&raw, &sig, pair().public_key().as_ref()).is_err());
    raw[0] ^= 1;
    assert!(verify_manifest_bytes(&raw, &sig, public).is_err());
    raw[0] ^= 1;
    sig[0] = if sig[0] == b'A' { b'B' } else { b'A' };
    assert!(verify_manifest_bytes(&raw, &sig, public).is_err());
}
#[test]
fn precedence_and_policy() {
    let versions = [
        "1.0.0-alpha.1",
        "1.0.0-beta.2",
        "1.0.0-beta.10",
        "1.0.0-rc.0",
        "1.0.0",
        "1.0.1",
    ];
    for w in versions.windows(2) {
        assert!(version(w[0]).unwrap() < version(w[1]).unwrap())
    }
    for s in [
        "01.0.0",
        "1.0",
        "1.0.0-dev.1",
        "1.0.0-rc.01",
        "1.0.0+foo",
        "+1.0.0",
    ] {
        assert!(version(s).is_err())
    }
    let mut m: ReleaseManifest = serde_json::from_slice(&bundle(&TestDir::new().0).0).unwrap();
    let cfg = UpdaterConfig::default();
    assert_eq!(eligibility(&m, "100.0.0", &cfg).unwrap(), "up_to_date");
    assert_eq!(eligibility(&m, "99.0.0", &cfg).unwrap(), "up_to_date");
    m.min_updater_version = Some("98.0.0".into());
    assert_eq!(
        eligibility(&m, "1.0.0", &cfg).unwrap(),
        "manual_upgrade_required"
    );
    m.channel = UpdateChannel::Beta;
    assert!(eligibility(&m, "98.0.0", &cfg).is_err());
}
#[tokio::test]
async fn resume_restart_and_invalid_range() {
    let dir = TestDir::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route(
            "/resume",
            get(|h: HeaderMap| async move {
                assert_eq!(h["range"], "bytes=2-");
                (
                    StatusCode::PARTIAL_CONTENT,
                    [("content-range", "bytes 2-4/5")],
                    "cde",
                )
            }),
        )
        .route("/restart", get(|| async { "abcde" }))
        .route(
            "/wrong",
            get(|| async {
                (
                    StatusCode::PARTIAL_CONTENT,
                    [("content-range", "bytes 1-4/5")],
                    "bcde",
                )
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let net = net::Network::new(&UpdaterConfig {
        mirror_base_url: Some(root.clone()),
        ..Default::default()
    })
    .unwrap();
    let part = dir.0.join("asset.part");
    for path in ["resume", "restart", "wrong"] {
        fs::write(&part, if path == "restart" { "xx" } else { "ab" }).unwrap();
        let r = net::transfer(&net, &format!("{root}/{path}"), &part, 5, |_| {}).await;
        if path == "wrong" {
            assert!(r.is_err())
        } else {
            r.unwrap();
            assert_eq!(fs::read(&part).unwrap(), b"abcde")
        }
    }
}
#[tokio::test]
async fn signed_check_etag_stage_cancel_and_mismatch() {
    let dir = TestDir::new();
    let (raw, bytes) = bundle(&dir.0);
    let key = pair();
    let sig = STANDARD.encode(key.sign(&message(&raw)).as_ref());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    let links = [MANIFEST, SIG, "node.tar.zst"]
        .map(|name| json!({"name":name,"browser_download_url":format!("{root}/{name}")}));
    let body = json!({"tag_name":"v99.0.0","assets":links});
    let list =
        json!([{"tag_name":"invalid","assets":[]},body,{"tag_name":"v100.0.0","assets":links}]);
    let count = Arc::new(AtomicUsize::new(0));
    let calls = count.clone();
    let mut corrupt = bytes.clone();
    corrupt[0] ^= 1;
    let app = Router::new()
        .route(
            "/repos/zaidezh/quota-node/releases",
            get(move |uri: axum::http::Uri| async move {
                assert_eq!(uri.query(), Some("per_page=10"));
                axum::Json(list)
            }),
        )
        .route(
            "/repos/zaidezh/quota-node/releases/latest",
            get(move |h: HeaderMap| {
                let body = body.clone();
                let calls = calls.clone();
                async move {
                    assert!(h["user-agent"].to_str().unwrap().starts_with("quota-node/"));
                    if calls.fetch_add(1, Ordering::SeqCst) > 0 {
                        assert_eq!(h["if-none-match"], "test");
                        StatusCode::NOT_MODIFIED.into_response()
                    } else {
                        ([("etag", "test")], axum::Json(body)).into_response()
                    }
                }
            }),
        )
        .route(&format!("/{MANIFEST}"), get(move || async move { raw }))
        .route(&format!("/{SIG}"), get(move || async move { sig }))
        .route("/node.tar.zst", get(move || async move { bytes }))
        .route("/bad", get(move || async move { corrupt }))
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(20)).await;
                "slow"
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let config = NodeConfig {
        data_dir: dir.0.to_string_lossy().into(),
        updater: UpdaterConfig {
            mirror_base_url: Some(root.clone()),
            ..Default::default()
        },
        ..Default::default()
    };
    let s = Service::new(&config);
    let cfg = &config.updater;
    let public = &[key.public_key().as_ref().try_into().unwrap()];
    net::check(&s, cfg, public).await.unwrap();
    let mut c = net::check(&s, cfg, public).await.unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 2);
    let mut beta = cfg.clone();
    beta.channel = UpdateChannel::Beta;
    assert_eq!(
        net::check(&s, &beta, public)
            .await
            .unwrap()
            .manifest
            .version,
        "99.0.0"
    );
    let stage = s.root.join("staging/99.0.0");
    let mut candidate = Arc::new(c);
    assert!(s
        .stage(cfg, &candidate, stage.clone(), Default::default())
        .await
        .unwrap());
    assert!(stage.join(SIG).is_file());
    c = Arc::into_inner(candidate).unwrap();
    c.url = format!("{root}/bad");
    candidate = Arc::new(c);
    assert_eq!(
        s.stage(cfg, &candidate, stage, Default::default())
            .await
            .unwrap_err()
            .to_string(),
        "archive_digest_mismatch"
    );
    Arc::get_mut(&mut candidate).unwrap().url = format!("{root}/slow");
    s.inner.lock().unwrap().status.state = "available";
    s.inner.lock().unwrap().candidate = Some(candidate);
    s.start("download", json!({}), false).unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    s.start("cancel", json!({}), false).unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while s.snapshot()["state"] == "downloading" {
            tokio::task::yield_now().await
        }
    })
    .await
    .unwrap();
    assert_eq!(s.snapshot()["state"], "available");
}
#[tokio::test(start_paused = true)]
async fn default_has_no_timer_or_outbound() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = NodeConfig::default();
    cfg.updater.mirror_base_url = Some(format!("http://{}", listener.local_addr().unwrap()));
    let s = Service::new(&cfg);
    tokio::spawn(s.clone().background());
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(3600 * 365 * 24)).await;
    tokio::task::yield_now().await;
    assert_eq!(s.snapshot()["state"], "idle");
    assert!(s.snapshot()["last_checked_at"].is_null());
    assert!(
        tokio::time::timeout(Duration::from_secs(1), listener.accept())
            .await
            .is_err()
    );
}
