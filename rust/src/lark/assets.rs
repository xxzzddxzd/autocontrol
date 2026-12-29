//! Card images uploaded once per bot: the animated running icon.
//! Port of `autocontrol/lark/assets.py`; both use the same cache file.
//!
//! Image keys belong to the bot that uploaded them, so each private directory caches
//! `{"spinner": {"app": <bot digest>, "asset": <file digest>, "key": ...}}` in
//! `lark_assets.json` (0600) and uploads again only when the bot or the image changes. Nothing
//! secret is stored: the bot is named by a digest.

use std::io::Read;
use std::path::Path;

use serde_json::{Map, Value, json};

use super::client::{DeliveryError, FeishuClient};
use super::{open_private, replace_private, short_digest};

const SPINNER: &[u8] = include_bytes!("../../assets/spinner.webp");
const CACHE_NAME: &str = "lark_assets.json";
const MAX_CACHE_BYTES: u64 = 64 * 1024;

/// The cached keys; nothing when the file is missing, too large or no JSON object.
fn read(path: &Path) -> Map<String, Value> {
    let mut data = Vec::new();
    let found = open_private(path)
        .and_then(|file| file.take(MAX_CACHE_BYTES + 1).read_to_end(&mut data))
        .is_ok();
    if !found || data.len() as u64 > MAX_CACHE_BYTES {
        return Map::new();
    }
    serde_json::from_slice(&data).unwrap_or_default()
}

/// The cached key of this bot's upload of this image.
fn cached<'c>(cache: &'c Map<String, Value>, app: &str, asset: &str) -> Option<&'c str> {
    let entry = cache.get("spinner")?;
    let text = |field: &str| entry.get(field).and_then(Value::as_str);
    text("key").filter(|key| {
        key.starts_with("img_") && text("app") == Some(app) && text("asset") == Some(asset)
    })
}

/// The bot's image key for the spinner, uploading it on first use.
pub fn spinner_key(private: &Path, client: &FeishuClient) -> Result<String, DeliveryError> {
    let (app, asset) = (client.app_fingerprint(), short_digest(SPINNER));
    let path = private.join(CACHE_NAME);
    let mut cache = read(&path);
    if let Some(key) = cached(&cache, &app, &asset) {
        return Ok(key.to_owned());
    }
    let key = client.upload_image(SPINNER, "spinner.webp", "image/webp")?;
    let entry = json!({"app": app, "asset": asset, "key": key});
    cache.insert("spinner".to_owned(), entry);
    // Without the cache the key still works for this process.
    let _ = replace_private(&path, &Value::Object(cache));
    Ok(key)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    use super::super::client::fake::{Log, client_at};
    use super::*;

    fn bot(app: &str, key: &'static str) -> (FeishuClient, Log) {
        client_at(app, Box::new(Instant::now), move |_| {
            Ok(json!({"code": 0, "data": {"image_key": key}}))
        })
    }

    fn uploads(log: &Log) -> usize {
        let log = log.lock().unwrap();
        log.iter().filter(|sent| !sent.is_login()).count()
    }

    #[test]
    fn the_spinner_is_uploaded_once_per_bot() {
        let private = tempfile::tempdir().unwrap();
        let (first, sent) = bot("bot-a", "img_v3_a");
        for _ in 0..2 {
            assert_eq!(spinner_key(private.path(), &first).unwrap(), "img_v3_a");
        }
        assert_eq!(uploads(&sent), 1);

        let path = private.path().join(CACHE_NAME);
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(!fs::read_to_string(&path).unwrap().contains("bot-a"));
        assert_eq!(fs::read_dir(private.path()).unwrap().count(), 1);

        let (other, sent) = bot("bot-b", "img_v3_b");
        assert_eq!(spinner_key(private.path(), &other).unwrap(), "img_v3_b");
        assert_eq!(uploads(&sent), 1);
    }

    #[test]
    fn a_failed_upload_caches_nothing_and_a_failed_write_is_harmless() {
        let private = tempfile::tempdir().unwrap();
        let (denied, _) = client_at("bot-a", Box::new(Instant::now), |_| {
            Err(DeliveryError::new("permission_denied"))
        });
        let error = spinner_key(private.path(), &denied).unwrap_err();
        assert_eq!(error.code, "permission_denied");
        assert_eq!(fs::read_dir(private.path()).unwrap().count(), 0);

        let (client, _) = bot("bot-a", "img_v3_a");
        let missing = private.path().join("missing");
        assert_eq!(spinner_key(&missing, &client).unwrap(), "img_v3_a");
    }

    #[test]
    fn a_damaged_cache_is_replaced() {
        let private = tempfile::tempdir().unwrap();
        let path = private.path().join(CACHE_NAME);
        for text in ["{", "[]", r#"{"spinner": 3}"#] {
            fs::write(&path, text).unwrap();
            let (client, sent) = bot("bot-a", "img_v3_a");
            for _ in 0..2 {
                assert_eq!(spinner_key(private.path(), &client).unwrap(), "img_v3_a");
            }
            assert_eq!(uploads(&sent), 1);
        }
    }

    #[test]
    fn the_asset_is_an_animated_webp() {
        assert!(SPINNER.starts_with(b"RIFF") && &SPINNER[8..12] == b"WEBP");
        assert!(SPINNER[..64].windows(4).any(|chunk| chunk == b"ANIM"));
    }
}
