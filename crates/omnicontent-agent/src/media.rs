//! SSRF-hardened HTTPS media downloader.
//!
//! Every redirect is revalidated, DNS results are checked and pinned to the
//! request connection, proxy environment variables are disabled, and files
//! are written under a caller-controlled storage root using generated names.

use reqwest::{redirect::Policy, Client, StatusCode};
use std::{
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};
use thiserror::Error;
use tokio::{fs, io::AsyncWriteExt, net::lookup_host};
use url::Url;
use uuid::Uuid;

pub const MAX_MEDIA_BYTES: u64 = 512 * 1024 * 1024;
const MAX_REDIRECTS: usize = 3;

#[derive(Debug, Error)]
pub enum MediaDownloadError {
    #[error("invalid media URL: {0}")]
    InvalidUrl(String),
    #[error("only public HTTPS media URLs are allowed")]
    UnsafeDestination,
    #[error("DNS resolution failed or returned no addresses")]
    DnsFailure,
    #[error("media download failed: {0}")]
    Request(String),
    #[error("media server returned HTTP {0}")]
    HttpStatus(u16),
    #[error("unsupported media content type: {0}")]
    UnsupportedContentType(String),
    #[error("media exceeds the {MAX_MEDIA_BYTES}-byte download limit")]
    TooLarge,
    #[error("media storage failed: {0}")]
    Storage(String),
}

#[derive(Debug, Clone)]
pub struct DownloadedMedia {
    pub id: Uuid,
    pub path: PathBuf,
    pub content_type: String,
    pub bytes: u64,
}

#[derive(Debug, Clone)]
pub struct MediaDownloader {
    storage_root: PathBuf,
}

impl MediaDownloader {
    pub fn new(storage_root: impl Into<PathBuf>) -> Self {
        Self {
            storage_root: storage_root.into(),
        }
    }

    /// Download a public HTTPS media resource with DNS pinning and bounded IO.
    pub async fn download(&self, raw_url: &str) -> Result<DownloadedMedia, MediaDownloadError> {
        let mut url = validate_public_url(raw_url)?;
        let id = Uuid::new_v4();
        fs::create_dir_all(&self.storage_root)
            .await
            .map_err(|error| MediaDownloadError::Storage(error.to_string()))?;
        let final_path = self.storage_root.join(format!("{id}.media"));
        let partial_path = self.storage_root.join(format!("{id}.part"));

        let result = self.download_to_path(&mut url, &partial_path).await;
        match result {
            Ok((content_type, bytes)) => {
                if let Err(error) = fs::rename(&partial_path, &final_path).await {
                    let _ = fs::remove_file(&partial_path).await;
                    return Err(MediaDownloadError::Storage(error.to_string()));
                }
                Ok(DownloadedMedia {
                    id,
                    path: final_path,
                    content_type,
                    bytes,
                })
            }
            Err(error) => {
                let _ = fs::remove_file(&partial_path).await;
                Err(error)
            }
        }
    }

    async fn download_to_path(
        &self,
        url: &mut Url,
        partial_path: &Path,
    ) -> Result<(String, u64), MediaDownloadError> {
        for redirect_count in 0..=MAX_REDIRECTS {
            validate_public_url(url.as_str())?;
            let host = url
                .host_str()
                .ok_or_else(|| MediaDownloadError::InvalidUrl("missing host".into()))?;
            let port = url
                .port_or_known_default()
                .ok_or_else(|| MediaDownloadError::InvalidUrl("missing port".into()))?;
            let addresses = resolve_public_addresses(host, port).await?;

            let client = Client::builder()
                .redirect(Policy::none())
                .no_proxy()
                .timeout(Duration::from_secs(120))
                .connect_timeout(Duration::from_secs(15))
                .resolve_to_addrs(host, &addresses)
                .build()
                .map_err(|error| MediaDownloadError::Request(error.to_string()))?;

            let response = client
                .get(url.clone())
                .send()
                .await
                .map_err(|error| MediaDownloadError::Request(error.to_string()))?;

            if response.status().is_redirection() {
                if redirect_count == MAX_REDIRECTS {
                    return Err(MediaDownloadError::Request("too many redirects".into()));
                }
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .ok_or_else(|| {
                        MediaDownloadError::Request(
                            "redirect omitted a valid Location header".into(),
                        )
                    })?;
                *url = url
                    .join(location)
                    .map_err(|error| MediaDownloadError::InvalidUrl(error.to_string()))?;
                validate_public_url(url.as_str())?;
                continue;
            }

            if response.status() != StatusCode::OK {
                return Err(MediaDownloadError::HttpStatus(response.status().as_u16()));
            }

            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("application/octet-stream")
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if !(content_type.starts_with("video/")
                || content_type.starts_with("audio/")
                || content_type == "application/octet-stream")
            {
                return Err(MediaDownloadError::UnsupportedContentType(content_type));
            }
            if response
                .content_length()
                .is_some_and(|length| length > MAX_MEDIA_BYTES)
            {
                return Err(MediaDownloadError::TooLarge);
            }

            let mut file = fs::File::create(partial_path)
                .await
                .map_err(|error| MediaDownloadError::Storage(error.to_string()))?;
            let mut response = response;
            let mut total = 0_u64;
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|error| MediaDownloadError::Request(error.to_string()))?
            {
                total = total.saturating_add(chunk.len() as u64);
                if total > MAX_MEDIA_BYTES {
                    drop(file);
                    let _ = fs::remove_file(partial_path).await;
                    return Err(MediaDownloadError::TooLarge);
                }
                file.write_all(&chunk)
                    .await
                    .map_err(|error| MediaDownloadError::Storage(error.to_string()))?;
            }
            file.flush()
                .await
                .map_err(|error| MediaDownloadError::Storage(error.to_string()))?;
            return Ok((content_type, total));
        }
        Err(MediaDownloadError::Request(
            "redirect processing failed".into(),
        ))
    }
}

fn validate_public_url(raw: &str) -> Result<Url, MediaDownloadError> {
    let url = Url::parse(raw).map_err(|error| MediaDownloadError::InvalidUrl(error.to_string()))?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.host_str().is_none()
    {
        return Err(MediaDownloadError::UnsafeDestination);
    }
    if let Some(host) = url.host_str() {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        if host == "localhost"
            || host.ends_with(".localhost")
            || host.ends_with(".local")
            || host == "metadata.google.internal"
        {
            return Err(MediaDownloadError::UnsafeDestination);
        }
        if let Ok(ip) = host.parse::<IpAddr>() {
            if !is_public_ip(ip) {
                return Err(MediaDownloadError::UnsafeDestination);
            }
        }
    }
    Ok(url)
}

async fn resolve_public_addresses(
    host: &str,
    port: u16,
) -> Result<Vec<SocketAddr>, MediaDownloadError> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !is_public_ip(ip) {
            return Err(MediaDownloadError::UnsafeDestination);
        }
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let addresses = lookup_host((host, port))
        .await
        .map_err(|_| MediaDownloadError::DnsFailure)?
        .collect::<Vec<_>>();
    if addresses.is_empty() || addresses.iter().any(|address| !is_public_ip(address.ip())) {
        return Err(MediaDownloadError::UnsafeDestination);
    }
    Ok(addresses)
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(a == 0
                || a == 10
                || a == 127
                || a >= 224
                || (a == 100 && (64..=127).contains(&b))
                || (a == 169 && b == 254)
                || (a == 172 && (16..=31).contains(&b))
                || (a == 192 && b == 168)
                || (a == 192 && b == 0 && c == 0)
                || (a == 192 && b == 0 && c == 2)
                || (a == 198 && (b == 18 || b == 19 || (b == 51 && c == 100)))
                || (a == 203 && b == 0 && c == 113))
        }
        IpAddr::V6(ip) => {
            let segments = ip.segments();
            let global_unicast = (segments[0] & 0xe000) == 0x2000;
            global_unicast
                && !(segments[0] == 0x2001 && segments[1] == 0x0db8)
                && ip
                    .to_ipv4_mapped()
                    .map_or(true, |mapped| is_public_ip(IpAddr::V4(mapped)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_https_and_private_destinations() {
        assert!(validate_public_url("http://example.com/video.mp4").is_err());
        assert!(validate_public_url("https://127.0.0.1/video.mp4").is_err());
        assert!(validate_public_url("https://10.1.2.3/video.mp4").is_err());
        assert!(validate_public_url("https://169.254.169.254/latest/meta-data").is_err());
        assert!(validate_public_url("https://localhost/video.mp4").is_err());
        assert!(validate_public_url("https://user:pass@example.com/video.mp4").is_err());
    }

    #[test]
    fn accepts_public_https_and_rejects_reserved_ip_ranges() {
        assert!(validate_public_url("https://example.com/video.mp4").is_ok());
        assert!(is_public_ip("8.8.8.8".parse().unwrap()));
        assert!(!is_public_ip("100.64.0.1".parse().unwrap()));
        assert!(!is_public_ip("192.0.2.1".parse().unwrap()));
        assert!(!is_public_ip("2001:db8::1".parse().unwrap()));
    }
}
