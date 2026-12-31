use crate::{
    local_cli::{self, Request},
    updater::{apply, archive, verify::*},
};
use base64::{engine::general_purpose::STANDARD, Engine};
use ring::{
    rand::SystemRandom,
    signature::{Ed25519KeyPair, KeyPair},
};
use serde_json::json;
use std::{fs, io::Write, path::Path};

fn private_file(path: &Path, data: &[u8]) -> local_cli::Result<()> {
    let mut opts = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.share_mode(0);
    }
    let mut file = opts.write(true).create_new(true).open(path)?;
    #[cfg(windows)]
    {
        let path = std::path::absolute(path)?;
        const RESTRICT_KEY: &str = r#"
$acl = Get-Acl -LiteralPath $env:QUOTA_EXE
$acl.SetAccessRuleProtection($true,$false)
$id = [Security.Principal.WindowsIdentity]::GetCurrent().User
$acl.SetAccessRule([Security.AccessControl.FileSystemAccessRule]::new($id,'FullControl','Allow'))
Set-Acl -LiteralPath $env:QUOTA_EXE -AclObject $acl
"#;
        apply::powershell(RESTRICT_KEY, &path).map_err(|e| e.to_string())?;
    }
    file.write_all(data)?;
    file.sync_all()?;
    Ok(())
}

pub async fn run(args: &[String]) -> local_cli::Result<()> {
    let cmd = args.first().ok_or("missing update command")?.as_str();
    let args = &args[1..];
    let opt = |name: &str| {
        args.windows(2)
            .find(|w| w[0] == name)
            .map(|w| w[1].as_str())
    };
    let required = |k: &str| opt(k).ok_or_else(|| format!("missing {k}"));
    match cmd {
        "--run-apply-helper" => apply::helper().await.map_err(|e| e.to_string())?,
        "keygen" => {
            let doc = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
                .map_err(|_| "key generation failed")?;
            let pair = Ed25519KeyPair::from_pkcs8(doc.as_ref()).map_err(|_| "invalid key")?;
            private_file(
                Path::new(required("--out")?),
                STANDARD.encode(doc.as_ref()).as_bytes(),
            )?;
            println!("{}", STANDARD.encode(pair.public_key().as_ref()));
        }
        "pack" if args.first().is_some_and(|v| v == "--out") => {
            let asset = archive::pack(Path::new(required("--out")?), &args[2..])
                .map_err(|e| e.to_string())?;
            println!("{}", json!(asset));
        }
        "sign" => {
            let raw = fs::read(required("--manifest")?)?;
            let secret = match (opt("--key-file"), opt("--key-env")) {
                (Some(path), None) => fs::read_to_string(path)?,
                (None, Some(name)) => std::env::var(name).map_err(|_| "missing signing secret")?,
                _ => return Err("specify one of --key-env or --key-file".into()),
            };
            let pair = Ed25519KeyPair::from_pkcs8(&STANDARD.decode(secret.trim())?)
                .map_err(|_| "invalid PKCS#8 signing key")?;
            let sig = STANDARD.encode(pair.sign(&message(&raw)).as_ref());
            verify_manifest_bytes(&raw, sig.as_bytes(), pair.public_key().as_ref())
                .map_err(|e| e.to_string())?;
            fs::write(required("--out")?, sig)?;
        }
        "verify" => {
            let public = match opt("--pubkey") {
                Some(value) => decode_keys(&[value]),
                None => decode_keys(OFFICIAL_RELEASE_PUBKEYS_B64),
            }
            .map_err(|e| e.to_string())?;
            let manifest = verify_with_keys(
                &fs::read(required("--manifest")?)?,
                &fs::read(required("--sig")?)?,
                &public,
            )
            .map_err(|e| e.to_string())?;
            println!(
                "{}",
                json!({"version":manifest.version,"signature_verified":true})
            );
        }
        _ => {
            let mut req = Request {
                method: "POST",
                body: json!({}),
                config: opt("--config").map(Into::into),
                endpoint: opt("--endpoint").map(Into::into),
                ..Default::default()
            };
            req.path = match cmd {
                "status" => {
                    req.method = "GET";
                    "/api/node/update/status"
                }
                "check" => {
                    if let Some(channel) = opt("--channel") {
                        req.body = json!({"channel":channel})
                    }
                    "/api/node/update/check"
                }
                "download" => "/api/node/update/download",
                "cancel" => "/api/node/update/cancel",
                "apply" => {
                    req.body = json!({"relaunch_visible":args.iter().any(|v|v=="--visible")});
                    "/api/node/update/apply"
                }
                _ => return Err(
                    "expected status, check, download, cancel, apply, keygen, pack, sign or verify"
                        .into(),
                ),
            };
            let mut value = local_cli::send(&req).await?;
            while cmd == "check" && value["state"] == "checking" {
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                req.method = "GET";
                req.path = "/api/node/update/status";
                value = local_cli::send(&req).await?;
            }
            println!("{value}");
            if value["ok"] == false || value["state"] == "error" {
                return Err("update request failed".into());
            }
        }
    }
    Ok(())
}
