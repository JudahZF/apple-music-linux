//! Downloads public Apple motion-cover fragments for local MP4 remuxing.

use std::time::Duration;

use adam_hls::{Master, Media};
use reqwest::{Client, StatusCode, Url, header::RANGE, redirect::Policy};
use tokio_util::sync::CancellationToken;

const MAX_MANIFEST: usize = 256 * 1024;
const MAX_COVER: usize = 24 * 1024 * 1024;
const MAX_SEGMENTS: usize = 64;
const TIMEOUT: Duration = Duration::from_secs(25);

fn cdn_url(value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    let host = url.host_str()?;
    (url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && ["mzstatic.com", "itunes.apple.com"].iter().any(|domain| {
            host == *domain || host.strip_suffix(*domain).is_some_and(|prefix| prefix.ends_with('.'))
        }))
    .then_some(url)
}

fn byte_range(fragment: &str) -> Option<(&str, usize)> {
    let range = fragment.strip_prefix("bytes=")?;
    let (first, last) = range.split_once('-')?;
    let (first, last) = (first.parse::<u64>().ok()?, last.parse::<u64>().ok()?);
    let length = last.checked_sub(first)?.checked_add(1)?;
    Some((fragment, usize::try_from(length).ok()?))
}

// URLs returned by a playlist are validated again. FFmpeg only receives the local file.
async fn fetch(client: &Client, mut url: Url, cap: usize) -> Option<Vec<u8>> {
    let (request, range_length) = if let Some(fragment) = url.fragment() {
        let (range, length) = byte_range(fragment)?;
        if length > cap {
            return None;
        }
        let range = range.to_owned();
        url.set_fragment(None);
        (client.get(url).header(RANGE, range), Some(length))
    } else {
        (client.get(url), None)
    };
    let mut response = request.send().await.ok()?;
    let wanted = if range_length.is_some() { StatusCode::PARTIAL_CONTENT } else { StatusCode::OK };
    if response.status() != wanted || response.content_length().is_some_and(|n| n > cap as u64) {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > cap - bytes.len() {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.is_empty() || range_length.is_some_and(|length| length != bytes.len()) {
        return None;
    }
    Some(bytes)
}

fn clear_playlist(body: &str) -> bool {
    !body.lines().any(|line| {
        let line = line.trim();
        line.starts_with("#EXT-X-KEY:")
            || line.starts_with("#EXT-X-SESSION-KEY:")
            || line == "#EXT-X-DISCONTINUITY"
    })
}

async fn download(url: Url) -> Option<Vec<u8>> {
    let client = Client::builder().redirect(Policy::none()).build().ok()?;
    let body = String::from_utf8(fetch(&client, url.clone(), MAX_MANIFEST).await?).ok()?;
    if !clear_playlist(&body) {
        return None;
    }
    let master = Master::parse(&url, &body).ok()?;
    let variant = cdn_url(&master.select_video_variant(1080).ok()?.url)?;
    let media = if variant == url {
        Media::parse(&url, &body).ok()?
    } else {
        let body = String::from_utf8(fetch(&client, variant.clone(), MAX_MANIFEST).await?).ok()?;
        if !clear_playlist(&body) {
            return None;
        }
        Media::parse(&variant, &body).ok()?
    };
    if media.segments.is_empty() || media.segments.len() > MAX_SEGMENTS || media.encryption.is_some() {
        return None;
    }
    let mut cover = Vec::new();
    for segment in media.all_urls() {
        let bytes = fetch(&client, cdn_url(&segment)?, MAX_COVER - cover.len()).await?;
        cover.extend(bytes);
    }
    Some(cover)
}

pub(crate) async fn cover(cancel: &CancellationToken, raw_url: &str) -> Option<Vec<u8>> {
    let url = cdn_url(raw_url)?;
    cancel.run_until_cancelled(tokio::time::timeout(TIMEOUT, download(url)))
        .await?.ok()?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_https_apple_cdn_resources_are_allowed() {
        assert!(cdn_url("https://mvod.itunes.apple.com/cover.m3u8").is_some());
        assert!(cdn_url("https://is1-ssl.mzstatic.com/cover/segment.m4s#bytes=0-7").is_some());
        for url in [
            "http://mvod.itunes.apple.com/cover",
            "https://mzstatic.com.example.org/cover",
            "https://evilmzstatic.com/cover",
            "https://127.0.0.1/cover",
            "file:///tmp/cover",
            "https://user@mvod.itunes.apple.com/cover",
            "https://mvod.itunes.apple.com:8080/cover",
        ] {
            assert!(cdn_url(url).is_none(), "{url}");
        }
        assert_eq!(byte_range("bytes=5-9"), Some(("bytes=5-9", 5)));
        assert!(byte_range("bytes=9-5").is_none());
        assert!(byte_range("bytes=0-1,2-3").is_none());
    }

    #[tokio::test]
    #[ignore = "requires a public Apple motion cover and FFmpeg"]
    async fn apple_cdn_motion_cover_can_be_remuxed() {
        let url = std::env::var("ADAM_PUBLIC_MOTION_HLS").expect("public Apple motion playlist URL");
        let ffmpeg = std::env::var("FFMPEG").unwrap_or_else(|_| "ffmpeg".to_owned());
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("cover.input");
        let output = dir.path().join("cover.motion.mp4");
        let cancel = CancellationToken::new();
        let bytes = cover(&cancel, &url).await.expect("download a clear Apple motion cover");
        std::fs::write(&source, bytes).unwrap();
        crate::ffmpeg::motion_cover(&cancel, &ffmpeg, &source, &output).await.unwrap();
        let result = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-show_entries", "stream=codec_type", "-of", "csv=p=0"])
            .arg(output)
            .output().unwrap();
        assert!(result.status.success());
        assert_eq!(String::from_utf8(result.stdout).unwrap().trim(), "video");
    }

    #[test]
    fn refuses_protected_and_discontinuous_playlists() {
        assert!(clear_playlist("#EXTM3U\n#EXTINF:1,\ncover.m4s"));
        assert!(!clear_playlist("#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key\""));
        assert!(!clear_playlist("#EXT-X-SESSION-KEY:METHOD=SAMPLE-AES"));
        assert!(!clear_playlist("#EXT-X-DISCONTINUITY"));
    }
}
