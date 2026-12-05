//! Fetches one remote image because the user clicked "Load image" on it.
//!
//! The webview's content security policy lets no image, script or request leave the app, so an
//! image address in agent output cannot be loaded just by being rendered. This is the one way
//! out, and it is narrow: `http` and `https` only, public addresses only, a size cap, and the
//! bytes are returned only when they are a raster image.

use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::time::Duration;

use base64::Engine;
use serde::Serialize;
use tauri::Url;

/// Large enough for a screenshot, small enough to cross the IPC bridge as base64.
const MAX_BYTES: u64 = 10 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_REDIRECTS: u32 = 5;

#[derive(Debug, Serialize)]
pub struct RemoteImage {
    pub mime: &'static str,
    pub base64: String,
}

/// The address to fetch, or why it will not be fetched. Credentials in the address are refused:
/// they have no place in an image link and are a common way to disguise the real host.
pub(crate) fn checked_url(raw: &str) -> Result<Url, String> {
    let url = Url::parse(raw.trim()).map_err(|_| "This is not a web address.".to_string())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("Only http and https images can be loaded.".into());
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err("This is not a web address.".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Addresses with a sign-in name are not loaded.".into());
    }
    Ok(url)
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    !(ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        // "This network", carrier-grade NAT (where Tailscale addresses live), and reserved space.
        || a == 0
        || (a == 100 && (64..128).contains(&b))
        || a >= 240)
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_public_v4(mapped);
    }
    let first = ip.segments()[0];
    !(ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        // Unique local fc00::/7 and link local fe80::/10.
        || (first & 0xfe00) == 0xfc00
        || (first & 0xffc0) == 0xfe80)
}

/// Whether an address is on the public internet. Loading an image must never be a way to make
/// this machine call itself, the local network or a tailnet.
pub(crate) fn is_public_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => is_public_v6(ip),
    }
}

/// Resolve a host and keep only its public addresses. Used for every connection the fetch makes,
/// so a redirect to a private address is refused the same way a direct one is.
fn resolve_public(netloc: &str) -> std::io::Result<Vec<SocketAddr>> {
    let public: Vec<SocketAddr> = netloc
        .to_socket_addrs()?
        .filter(|address| is_public_address(address.ip()))
        .collect();
    if public.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "the address is not on the public internet",
        ));
    }
    Ok(public)
}

/// The image type, decided by the bytes themselves. The server's own label is ignored: only
/// formats that cannot carry script are accepted, so SVG and HTML never come back as an image.
pub(crate) fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.len() >= 12
        && &bytes[4..8] == b"ftyp"
        && (&bytes[8..12] == b"avif" || &bytes[8..12] == b"avis")
    {
        Some("image/avif")
    } else if bytes.starts_with(b"BM") && bytes.len() >= 26 {
        Some("image/bmp")
    } else {
        None
    }
}

fn fetch(url: &Url) -> Result<RemoteImage, String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout(TOTAL_TIMEOUT)
        .redirects(MAX_REDIRECTS)
        .resolver(resolve_public)
        .user_agent(concat!("Repomon/", env!("CARGO_PKG_VERSION")))
        .build();
    let response = agent
        .get(url.as_str())
        .set("Accept", "image/*")
        .call()
        .map_err(|error| match error {
            ureq::Error::Status(code, _) => format!("The server answered {code}."),
            ureq::Error::Transport(transport) => format!("Could not load the image: {transport}"),
        })?;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("Could not load the image: {error}"))?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("The image is larger than 10 MB.".into());
    }
    let mime = image_mime(&bytes).ok_or("The address did not return an image.")?;
    Ok(RemoteImage {
        mime,
        base64: base64::engine::general_purpose::STANDARD.encode(bytes),
    })
}

/// Load one remote image for the markdown renderer. Called only from the "Load image" button.
#[tauri::command]
pub async fn load_remote_image(url: String) -> Result<RemoteImage, String> {
    let url = checked_url(&url)?;
    tauri::async_runtime::spawn_blocking(move || fetch(&url))
        .await
        .map_err(|error| format!("Could not load the image: {error}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_web_addresses_are_fetched() {
        assert_eq!(
            checked_url(" https://example.com/a.png?x=1 ")
                .unwrap()
                .as_str(),
            "https://example.com/a.png?x=1"
        );
        assert!(checked_url("http://example.com/a.png").is_ok());
        for refused in [
            "file:///etc/passwd",
            "data:image/png;base64,AAAA",
            "javascript:alert(1)",
            "ftp://example.com/a.png",
            "asset://localhost/tmp/a.png",
            "tauri://localhost/index.html",
            "/tmp/a.png",
            "a.png",
            "",
            "https://",
            "https://user@example.com/a.png",
            "https://user:secret@example.com/a.png",
        ] {
            assert!(checked_url(refused).is_err(), "{refused} should be refused");
        }
    }

    #[test]
    fn local_private_and_tailnet_addresses_are_never_reached() {
        for refused in [
            "127.0.0.1",
            "127.8.9.10",
            "10.0.0.5",
            "172.16.4.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.254",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "::1",
            "::",
            "fe80::1",
            "fd12:3456::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
        ] {
            assert!(
                !is_public_address(refused.parse().unwrap()),
                "{refused} should be refused"
            );
        }
        for allowed in [
            "93.184.216.34",
            "8.8.8.8",
            "100.63.255.255",
            "100.128.0.1",
            "2606:4700:4700::1111",
            "::ffff:8.8.8.8",
        ] {
            assert!(
                is_public_address(allowed.parse().unwrap()),
                "{allowed} should be allowed"
            );
        }
    }

    #[test]
    fn a_host_that_resolves_only_to_this_machine_is_refused() {
        let error = resolve_public("127.0.0.1:80").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(resolve_public("localhost:80").is_err());
    }

    #[test]
    fn the_image_type_comes_from_the_bytes_and_never_admits_markup() {
        assert_eq!(image_mime(b"\x89PNG\r\n\x1a\n0000"), Some("image/png"));
        assert_eq!(image_mime(&[0xff, 0xd8, 0xff, 0xe0]), Some("image/jpeg"));
        assert_eq!(image_mime(b"GIF89a...."), Some("image/gif"));
        assert_eq!(image_mime(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(image_mime(b"\0\0\0\x1cftypavif\0\0"), Some("image/avif"));
        assert_eq!(image_mime(&[b'B', b'M'].repeat(13)), Some("image/bmp"));
        for refused in [
            &b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script/></svg>"[..],
            b"<?xml version=\"1.0\"?><svg/>",
            b"<!doctype html><script>alert(1)</script>",
            b"BM",
            b"",
            b"RIFF\0\0\0\0WAVEfmt ",
        ] {
            assert_eq!(image_mime(refused), None);
        }
    }
}
