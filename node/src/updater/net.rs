use super::*;
use reqwest::{header, Client, Response, StatusCode, Url};
use std::{io::Write, time::Instant};

fn allowed(url: &Url, mirror: Option<&Url>) -> bool {
    url.username().is_empty()
        && url.password().is_none()
        && ((url.scheme() == "https"
            && url.port().is_none()
            && matches!(
                url.host_str(),
                Some(
                    "github.com"
                        | "api.github.com"
                        | "objects.githubusercontent.com"
                        | "release-assets.githubusercontent.com"
                )
            ))
            || mirror.is_some_and(|m| m.origin() == url.origin()))
}
pub(super) struct Network {
    client: Client,
    mirror: Option<Url>,
}
impl Network {
    pub fn new(cfg: &UpdaterConfig) -> Result<Self> {
        let mut validated = cfg.clone();
        validated.normalize()?;
        let mirror = cfg.mirror_base_url.as_deref().map(Url::parse).transpose()?;
        let origin = mirror.clone();
        let client = Client::builder()
            .no_proxy()
            .user_agent(concat!("quota-node/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() >= 6 || !allowed(attempt.url(), origin.as_ref()) {
                    attempt.error("forbidden_redirect")
                } else {
                    attempt.follow()
                }
            }))
            .build()?;
        Ok(Self { client, mirror })
    }
    fn get(&self, url: &str) -> Result<reqwest::RequestBuilder> {
        let u = Url::parse(url)?;
        if !allowed(&u, self.mirror.as_ref()) {
            return Err("forbidden_update_url".into());
        }
        Ok(self.client.get(u))
    }
    async fn metadata(&self, url: &str, max: usize) -> Result<Vec<u8>> {
        bounded(
            self.get(url)?
                .timeout(Duration::from_secs(30))
                .send()
                .await?,
            max,
        )
        .await
    }
}
async fn bounded(mut r: Response, max: usize) -> Result<Vec<u8>> {
    if r.status() != StatusCode::OK {
        return Err(format!("metadata_http_{}", r.status()).into());
    }
    let mut buf = vec![];
    while let Some(chunk) = r.chunk().await? {
        if buf.len() + chunk.len() > max {
            return Err("metadata_too_large".into());
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}
#[derive(Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<Link>,
    #[serde(default)]
    draft: bool,
}
#[derive(Deserialize)]
struct Link {
    name: String,
    browser_download_url: String,
}
impl Release {
    fn url(&self, name: &str) -> Result<&str> {
        self.assets
            .iter()
            .find(|l| l.name == name)
            .map(|l| l.browser_download_url.as_str())
            .ok_or("missing_asset".into())
    }
}
pub(super) struct Cache {
    url: String,
    etag: header::HeaderValue,
    body: Vec<u8>,
}
pub(super) async fn check(
    service: &Service,
    cfg: &UpdaterConfig,
    public: &[[u8; 32]],
) -> Result<Candidate> {
    let net = Network::new(cfg)?;
    let root = cfg
        .mirror_base_url
        .as_deref()
        .unwrap_or("https://api.github.com")
        .trim_end_matches('/');
    let stable = cfg.channel == UpdateChannel::Stable;
    let suffix = if stable { "/latest" } else { "?per_page=10" };
    let url = format!("{root}/repos/{}/releases{suffix}", cfg.repo);
    let mut request = net.get(&url)?.timeout(Duration::from_secs(30));
    if let Some(cache) = service
        .inner
        .lock()
        .unwrap()
        .cache
        .as_ref()
        .filter(|c| c.url == url)
    {
        request = request.header(header::IF_NONE_MATCH, cache.etag.clone());
    }
    let response = request.send().await?;
    let body = if response.status() == StatusCode::NOT_MODIFIED {
        service
            .inner
            .lock()
            .unwrap()
            .cache
            .as_ref()
            .filter(|c| c.url == url)
            .ok_or("missing_cache")?
            .body
            .clone()
    } else {
        let etag = response.headers().get(header::ETAG).cloned();
        let bytes = bounded(response, 2 * 1024 * 1024).await?;
        service.inner.lock().unwrap().cache = etag.map(|etag| Cache {
            url,
            etag,
            body: bytes.clone(),
        });
        bytes
    };
    let releases: Vec<Release> = if stable {
        vec![serde_json::from_slice(&body)?]
    } else {
        serde_json::from_slice(&body)?
    };
    let mut sorted = releases
        .into_iter()
        .take(10)
        .filter(|r| !r.draft)
        .filter_map(|r| {
            Some((
                version(r.tag_name.strip_prefix('v').unwrap_or(&r.tag_name)).ok()?,
                r,
            ))
        })
        .collect::<Vec<_>>();
    sorted.sort_by_key(|r| std::cmp::Reverse(r.0));
    let mut error: Error = "no_valid_release".into();
    for (tag, r) in sorted {
        let candidate: Result<Candidate> = async {
            let raw = net.metadata(r.url(MANIFEST)?, 256 * 1024).await?;
            let sig = net.metadata(r.url(SIG)?, 4096).await?;
            let manifest = verify_with_keys(&raw, &sig, public)?;
            if version(&manifest.version)? != tag {
                return Err("tag_mismatch".into());
            }
            eligibility(&manifest, CURRENT, cfg)?;
            let a = manifest.assets.get(&target()).ok_or("unsupported_target")?;
            let url = r.url(&a.filename)?.to_owned();
            let _ = net.get(&url)?;
            Ok(Candidate {
                raw,
                sig,
                manifest,
                url,
            })
        }
        .await;
        match candidate {
            Ok(c) => return Ok(c),
            Err(e) => error = e,
        }
    }
    Err(error)
}

pub(super) async fn transfer(
    net: &Network,
    url: &str,
    part: &Path,
    size: u64,
    progress: impl Fn(DownloadProgress),
) -> Result<()> {
    if size == 0 || size > MAX {
        return Err("invalid_asset_size".into());
    }
    let mut offset = match fs::symlink_metadata(part) {
        Ok(meta) if meta.is_file() && meta.len() <= size => meta.len(),
        Ok(_) => return Err("invalid_partial_file".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e.into()),
    };
    if offset == size {
        return Ok(());
    }
    let mut req = net.get(url)?;
    if offset > 0 {
        req = req.header(header::RANGE, format!("bytes={offset}-"));
    }
    let mut response = req.send().await?;
    match response.status() {
        StatusCode::OK => offset = 0,
        StatusCode::PARTIAL_CONTENT
            if response
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|h| h.to_str().ok())
                == Some(&format!("bytes {offset}-{}/{size}", size - 1)) => {}
        _ => return Err("invalid_download_response".into()),
    }
    if response
        .content_length()
        .is_some_and(|n| n != size - offset)
    {
        return Err("invalid_content_length".into());
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(offset == 0)
        .append(offset > 0)
        .open(part)?;
    let start = Instant::now();
    let mut done = offset;
    while let Some(chunk) = response.chunk().await? {
        done += chunk.len() as u64;
        if done > size {
            return Err("asset_too_large".into());
        }
        file.write_all(&chunk)?;
        progress(DownloadProgress {
            downloaded_bytes: done,
            total_bytes: size,
            speed_bps: ((done - offset) as f64 / start.elapsed().as_secs_f64().max(0.001)) as u64,
        });
    }
    if done != size {
        return Err("incomplete_download".into());
    }
    file.sync_all()?;
    Ok(())
}
#[test]
fn exact_download_origins() {
    let mirror = Url::parse("https://mirror.example:8443/releases").unwrap();
    for url in [
        "http://github.com/x",
        "https://github.com.evil.example/x",
        "https://mirror.example/x",
        "https://user@github.com/x",
        "https://github.com:8080/x",
        "http://127.0.0.1/x",
    ] {
        assert!(!allowed(&Url::parse(url).unwrap(), Some(&mirror)));
    }
    for url in [
        "https://release-assets.githubusercontent.com/x",
        "https://github.com/x",
        "https://mirror.example:8443/x",
    ] {
        assert!(allowed(&Url::parse(url).unwrap(), Some(&mirror)));
    }
}
