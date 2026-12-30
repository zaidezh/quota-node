fn main() {
    println!("cargo:rerun-if-env-changed=QUOTA_BAR_ALLOW_DEV_RELEASE");
    if std::env::var("PROFILE").as_deref() == Ok("release") {
        let production = std::env::var_os("CARGO_FEATURE_CUSTOM_PROTOCOL").is_some();
        if production {
            println!("cargo:rerun-if-changed=../dist/index.html");
            assert!(
                std::path::Path::new("../dist/index.html").is_file(),
                "Missing ../dist/index.html. Run npm run build in desktop before building quota-bar."
            );
        } else if std::env::var("QUOTA_BAR_ALLOW_DEV_RELEASE").as_deref() != Ok("1") {
            panic!(
                "Refusing a dev-server-dependent quota-bar release. Run npm run build in desktop, \
                 then cargo build --release --locked --features custom-protocol in desktop/src-tauri. \
                 For local development only, set QUOTA_BAR_ALLOW_DEV_RELEASE=1."
            );
        }
    }
    tauri_build::build()
}
