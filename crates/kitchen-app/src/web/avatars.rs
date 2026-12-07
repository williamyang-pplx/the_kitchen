//! Profile pictures for comment cards. A picture's URL is downloaded once
//! (`curl`, on a background thread) into `state_dir()/cache/avatars/` and
//! handed out as a `data:` URL, so a card's snapshot never waits on the
//! network and pictures survive restarts and offline spells. Until one is
//! there, cards draw initials; a repaint follows when it lands, and the
//! card is drawn again with it. A cached picture older than a day is still
//! used while a fresh copy downloads.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

/// A cached picture is downloaded again after this long.
const STALE: Duration = Duration::from_secs(24 * 3600);
/// A failed download is tried again after this long.
const RETRY: Duration = Duration::from_secs(600);

#[derive(Default)]
struct State {
    /// `data:` URLs by picture URL.
    ready: HashMap<String, Arc<str>>,
    /// Downloads queued or running.
    queued: HashSet<String>,
    /// When a download last failed.
    failed: HashMap<String, Instant>,
}

/// Bumped whenever a picture lands: cards drawn with initials redraw.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// See [`GENERATION`].
pub fn generation() -> u64 {
    GENERATION.load(Ordering::Relaxed)
}

fn state() -> &'static Mutex<State> {
    static S: OnceLock<Mutex<State>> = OnceLock::new();
    S.get_or_init(Default::default)
}

fn lock() -> std::sync::MutexGuard<'static, State> {
    state().lock().unwrap_or_else(|e| e.into_inner())
}

/// The picture at `url` (https only) as a `data:` URL, once it is cached;
/// `None` queues its download (unless one is running or just failed).
pub fn img(url: &str) -> Option<Arc<str>> {
    if !url.starts_with("https://") {
        return None;
    }
    if let Some(d) = lock().ready.get(url) {
        return Some(d.clone());
    }
    let path = cache_path(url);
    let cached = std::fs::read(&path).ok().and_then(|b| data_url(&b)).map(Arc::<str>::from);
    let stale = std::fs::metadata(&path).and_then(|m| m.modified()).map_or(true, |t| SystemTime::now().duration_since(t).unwrap_or_default() > STALE);
    let mut s = lock();
    if let Some(d) = &cached {
        s.ready.insert(url.to_string(), d.clone());
    }
    let recently_failed = s.failed.get(url).is_some_and(|t| t.elapsed() < RETRY);
    if (cached.is_none() || stale) && !recently_failed && s.queued.insert(url.to_string()) {
        let _ = fetcher().send(url.to_string());
    }
    cached
}

/// Where the picture at `url` is kept between runs.
fn cache_path(url: &str) -> PathBuf {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    url.hash(&mut h);
    kitchen_proto::state_dir().join("cache").join("avatars").join(format!("{:016x}", h.finish()))
}

/// The download thread: one picture at a time, into the cache, then a repaint.
fn fetcher() -> &'static Sender<String> {
    static TX: OnceLock<Sender<String>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = channel::<String>();
        let _ = std::thread::Builder::new().name("avatars".into()).spawn(move || {
            for url in rx {
                let got = download(&url);
                let mut s = lock();
                s.queued.remove(&url);
                match got {
                    Some(d) => {
                        s.ready.insert(url, d.into());
                        drop(s);
                        GENERATION.fetch_add(1, Ordering::Relaxed);
                        super::html::repaint();
                    }
                    None => {
                        s.failed.insert(url, Instant::now());
                    }
                }
            }
        });
        tx
    })
}

/// Download `url` into its cache file; its `data:` URL.
fn download(url: &str) -> Option<String> {
    let path = cache_path(url);
    std::fs::create_dir_all(path.parent()?).ok()?;
    let tmp = path.with_extension("part");
    let ok = std::process::Command::new("curl")
        .args(["-sfL", "--max-time", "15", "-o"])
        .arg(&tmp)
        .arg(url)
        .status()
        .is_ok_and(|s| s.success());
    let bytes = std::fs::read(&tmp).ok().filter(|_| ok);
    let data = bytes.as_deref().and_then(data_url);
    if data.is_some() {
        std::fs::rename(&tmp, &path).ok()?;
    } else {
        let _ = std::fs::remove_file(&tmp);
        log::debug!(target: "kitchen::web", "avatar {url}: download failed");
    }
    data
}

/// `bytes` (a PNG, JPEG, GIF or WebP picture) as a `data:` URL.
fn data_url(bytes: &[u8]) -> Option<String> {
    let mime = match bytes {
        [0x89, b'P', b'N', b'G', ..] => "image/png",
        [0xff, 0xd8, 0xff, ..] => "image/jpeg",
        [b'G', b'I', b'F', b'8', ..] => "image/gif",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "image/webp",
        _ => return None,
    };
    Some(format!("data:{mime};base64,{}", base64(bytes)))
}

/// Standard base64, padded.
fn base64(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() { A[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_standard() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn pictures_are_sniffed() {
        assert!(data_url(&[0x89, b'P', b'N', b'G', 0, 0]).unwrap().starts_with("data:image/png;base64,"));
        assert!(data_url(&[0xff, 0xd8, 0xff, 0xe0]).unwrap().starts_with("data:image/jpeg;base64,"));
        assert_eq!(data_url(b"<html>not found</html>"), None, "an error page is no picture");
    }

    /// A picture in the cache is handed out as is; a URL that isn't https never is.
    #[test]
    fn cached_pictures_are_used_and_only_https_ones() {
        let url = format!("https://avatars.example/{}.png", kitchen_core::util::new_id());
        let path = cache_path(&url);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, [0x89, b'P', b'N', b'G', 1, 2, 3]).unwrap();
        assert!(img(&url).unwrap().starts_with("data:image/png;base64,"));
        assert_eq!(img("file:///etc/passwd"), None);
        let _ = std::fs::remove_file(&path);
    }
}
