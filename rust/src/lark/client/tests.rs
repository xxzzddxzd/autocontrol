use std::fs::{self, Permissions};
use std::io::Write;
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, JoinHandle};

use super::fake::{client, client_at};
use super::*;

fn card(title: &str) -> Value {
    json!({"header": {"title": {"tag": "plain_text", "content": title}}})
}

fn sent_ok() -> Result<Value, DeliveryError> {
    Ok(json!({"code": 0, "data": {"message_id": "om_1"}}))
}

#[test]
fn the_config_must_be_a_private_regular_file() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("lark.json");
    let load = |path: &Path| Config::load(path).err().map(|error| error.code);
    assert_eq!(load(&path), Some("config_missing"));

    let text = json!({"app_id": "cli_test", "app_secret": "s", "chat_id": "oc_test"}).to_string();
    fs::write(&path, &text).unwrap();
    fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
    assert_eq!(load(&path), Some("config_permissions"));
    fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
    let config = Config::load(&path).ok().unwrap();
    assert_eq!(config.chat_id(), Some("oc_test"));

    let link = directory.path().join("link.json");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert_eq!(load(&link), Some("config_format"));
    fs::write(&path, text + &" ".repeat(16 * 1024)).unwrap();
    assert_eq!(load(&path), Some("config_format"));
    fs::write(&path, "{").unwrap();
    assert_eq!(load(&path), Some("config_format"));
}

#[test]
fn config_load_expands_a_leading_tilde() {
    use std::path::{Component, PathBuf};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("lark.json");
    let text = json!({"app_id": "cli_test", "app_secret": "s", "chat_id": "oc_tilde"}).to_string();
    fs::write(&path, &text).unwrap();
    fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();

    // Reach the temp file through `~/../..` without touching the real home directory.
    let home = crate::projects::home().unwrap();
    let depth = home
        .canonicalize()
        .unwrap_or(home)
        .components()
        .filter(|component| matches!(component, Component::Normal(_)))
        .count();
    let mut tilde = PathBuf::from("~");
    for _ in 0..depth {
        tilde.push("..");
    }
    tilde.push(path.strip_prefix("/").unwrap());

    let loaded = Config::load(&tilde).ok().unwrap();
    assert_eq!(loaded.chat_id(), Some("oc_tilde"));
}

#[test]
fn flagged_matches_python_truthiness() {
    for falsy in [
        None,
        Some(json!(null)),
        Some(json!(false)),
        Some(json!(0)),
        Some(json!(0.0)),
        Some(json!("")),
        Some(json!([])),
        Some(json!({})),
    ] {
        assert!(!flagged(falsy.as_ref()), "{falsy:?}");
    }
    for truthy in [
        json!(true),
        json!(1),
        json!(-1),
        json!(0.5),
        json!("yes"),
        json!([0]),
        json!({"a": 1}),
    ] {
        assert!(flagged(Some(&truthy)), "{truthy:?}");
    }

    // Falsy `has_more` ends pagination; falsy `deleted` does not hide a card.
    let (chats_client, _) = client(|_| {
        Ok(json!({"code": 0, "data": {
            "items": [{"chat_id": "oc_1", "name": "群"}],
            "has_more": 0,
        }}))
    });
    assert_eq!(chats_client.list_chats().unwrap().len(), 1);

    let (find_client, _) = client(|_| {
        Ok(json!({"code": 0, "data": {"items": [{
            "message_id": "om_live",
            "msg_type": "interactive",
            "deleted": 0,
            "sender": {"id": "cli_test"},
            "body": {"content": card("今日").to_string()},
        }]}}))
    });
    assert_eq!(
        find_client
            .find_card("oc_test", &card("今日"), 100.0)
            .unwrap()
            .as_deref(),
        Some("om_live")
    );
}

#[test]
fn config_fields_are_checked() {
    let check = |key: &str, value: Value| {
        let mut config = json!({"app_id": "cli_test", "app_secret": "s"});
        config[key] = value;
        Config::from_value(&config).err().map(|error| error.code)
    };
    assert_eq!(
        check("base_url", json!("https://open.larksuite.com/")),
        None
    );
    let elsewhere = check("base_url", json!("https://example.com"));
    assert_eq!(elsewhere, Some("config_url"));
    assert_eq!(check("base_url", json!(null)), Some("config_url"));
    assert_eq!(check("app_secret", json!(" ")), Some("config_credentials"));
    assert_eq!(check("app_id", json!(1)), Some("config_credentials"));
    assert_eq!(check("chat_id", json!(null)), None);
    assert_eq!(check("chat_id", json!(1)), Some("config_chat"));
    let list = Config::from_value(&json!([])).err();
    assert_eq!(list.unwrap().code, "config_format");
}

#[test]
fn cards_are_sent_and_updated_with_one_shared_token() {
    let (client, log) = client(|_| sent_ok());
    let card = card("今日");
    assert_eq!(client.send_card("oc_test", &card, "u-1").unwrap(), "om_1");
    client.update_card("om_a/b", &card).unwrap();

    let log = log.lock().unwrap();
    assert_eq!(log.len(), 3);
    assert!(log[0].is_login() && log[0].token.is_none());
    assert_eq!(log[0].json()["app_secret"], "test-secret");
    let (create, update) = (&log[1], &log[2]);
    assert_eq!(create.method, Method::Post);
    assert_eq!(
        create.url,
        "https://open.feishu.cn/open-apis/im/v1/messages?receive_id_type=chat_id"
    );
    assert_eq!(create.token.as_deref(), Some("t-1"));
    assert_eq!(
        create.json(),
        json!({"receive_id": "oc_test", "msg_type": "interactive", "uuid": "u-1",
               "content": card.to_string()})
    );
    assert_eq!(update.method, Method::Patch);
    assert!(update.url.ends_with("/im/v1/messages/om_a%2Fb"));
    assert_eq!(update.json(), json!({"content": card.to_string()}));
}

#[test]
fn bad_cards_and_ids_never_leave() {
    let (client, log) = client(|_| sent_ok());
    let good = card("x");
    let send =
        |chat: &str, card: &Value, uuid: &str| client.send_card(chat, card, uuid).unwrap_err().code;
    assert_eq!(send("ou_user", &good, "u"), "config_chat");
    assert_eq!(send("oc_test", &good, ""), "invalid_uuid");
    assert_eq!(send("oc_test", &good, &"u".repeat(51)), "invalid_uuid");
    assert_eq!(send("oc_test", &json!([]), "u"), "invalid_card");
    let large = card(&"大".repeat(10 * 1024));
    assert_eq!(send("oc_test", &large, "u"), "card_too_large");
    let update = client.update_card("x", &good).unwrap_err();
    assert_eq!(update.code, "invalid_message_id");
    assert!(log.lock().unwrap().is_empty());
}

#[test]
fn a_rejected_token_is_replaced_once_and_the_uuid_kept() {
    let (first, log) = client(|sent| {
        if sent.token.as_deref() == Some("t-1") {
            return Ok(json!({"code": 99991663}));
        }
        sent_ok()
    });
    assert_eq!(first.send_card("oc_test", &card("x"), "u").unwrap(), "om_1");
    let log = log.lock().unwrap();
    assert_eq!(log.len(), 4);
    assert_eq!(
        (&log[1].json()["uuid"], &log[3].json()["uuid"]),
        (&json!("u"), &json!("u"))
    );

    let (second, log) = client(|_| Ok(json!({"code": 99991663})));
    let error = second.send_card("oc_test", &card("x"), "u").unwrap_err();
    assert_eq!((error.code, error.uncertain), ("token_invalid", false));
    assert_eq!(log.lock().unwrap().len(), 4);
}

#[test]
fn a_token_is_renewed_a_minute_before_it_expires() {
    let (start, passed) = (Instant::now(), Arc::new(AtomicU64::new(0)));
    let seconds = Arc::clone(&passed);
    let clock = move || start + Duration::from_secs(seconds.load(Ordering::SeqCst));
    let (client, log) = client_at("cli_test", Box::new(clock), |_| sent_ok());
    for (at, logins) in [(0, 1), (7139, 1), (7140, 2)] {
        passed.store(at, Ordering::SeqCst);
        client.update_card("om_1", &card("x")).unwrap();
        let log = log.lock().unwrap();
        assert_eq!(log.iter().filter(|sent| sent.is_login()).count(), logins);
    }
}

#[test]
fn api_codes_map_to_fixed_categories() {
    for (code, category) in [
        (230027, "permission_denied"),
        (230020, "rate_limited"),
        (99991403, "quota_exhausted"),
        (230099, "api_error"),
    ] {
        let (client, _) = client(move |_| Ok(json!({"code": code, "msg": "private words"})));
        let error = client.update_card("om_1", &card("x")).unwrap_err();
        let expected = DeliveryError {
            code: category,
            api_code: Some(code),
            uncertain: false,
        };
        assert_eq!(error, expected);
        assert!(!format!("{error:?} {error}").contains("private"));
    }
    // A create answered without a usable id may have landed.
    for answer in [json!({"code": 0}), json!({"data": {}})] {
        let (client, _) = client(move |_| Ok(answer.clone()));
        let error = client.send_card("oc_test", &card("x"), "u").unwrap_err();
        assert_eq!((error.code, error.uncertain), ("invalid_response", true));
    }
}

#[test]
fn chats_are_listed_page_by_page() {
    let (client, log) = client(|sent| {
        Ok(if sent.url.contains("page_token=next%20%2F1") {
            json!({"code": 0, "data": {"items": [{"chat_id": "oc_2", "name": "名".repeat(300)}]}})
        } else {
            json!({"code": 0, "data": {
                "items": [{"chat_id": "oc_1", "name": "一群", "owner_id": "x"}, {"name": "无"}, 3],
                "has_more": true, "page_token": "next /1"}})
        })
    });
    let chat = |id: &str, name: String| Chat {
        chat_id: id.to_owned(),
        name,
    };
    let expected = [
        chat("oc_1", "一群".to_owned()),
        chat("oc_2", "名".repeat(200)),
    ];
    assert_eq!(client.list_chats().unwrap(), expected);
    let log = log.lock().unwrap();
    assert_eq!(log[1].method, Method::Get);
    assert!(log[1].url.ends_with("/im/v1/chats?page_size=100"));
}

#[test]
fn a_broken_cursor_ends_the_listing() {
    let listing = |data: Value| {
        let (client, _) = client(move |_| Ok(json!({"code": 0, "data": data})));
        client.list_chats().unwrap_err().code
    };
    let more = |token: Value| json!({"has_more": true, "page_token": token});
    assert_eq!(listing(more(json!("same"))), "invalid_pagination");
    assert_eq!(listing(more(json!(null))), "invalid_pagination");
    assert_eq!(listing(json!({"items": null})), "invalid_response");
    assert_eq!(listing(json!([])), "invalid_response");

    let page = AtomicU64::new(0);
    let (endless, log) = client(move |_| {
        let token = page.fetch_add(1, Ordering::SeqCst).to_string();
        Ok(json!({"code": 0, "data": {"has_more": true, "page_token": token}}))
    });
    let error = endless.find_card("oc_test", &card("x"), 0.0).unwrap_err();
    assert_eq!(error.code, "pagination_limit");
    assert_eq!(log.lock().unwrap().len(), 22); // the login and 21 pages
}

#[test]
fn only_this_apps_card_with_the_exact_title_is_found() {
    let message = |id: &str, app: &str, title: &str| {
        json!({"message_id": id, "msg_type": "interactive", "sender": {"id": app},
               "body": {"content": card(title).to_string()}})
    };
    let find = |items: Vec<Value>| {
        let (client, log) = client(move |_| Ok(json!({"code": 0, "data": {"items": items}})));
        let found = client.find_card("oc_test", &card("今日"), 1000.9);
        let url = log.lock().unwrap()[1].url.clone();
        assert!(url.contains("&start_time=940&") && url.contains("container_id=oc_test"));
        found
    };
    let mut deleted = message("om_deleted", "cli_test", "今日");
    deleted["deleted"] = json!(true);
    let mut unreadable = message("om_text", "cli_test", "今日");
    unreadable["body"]["content"] = json!("not json");
    let mut items = vec![
        message("om_other_app", "cli_other", "今日"),
        message("om_other_day", "cli_test", "昨日"),
        deleted,
        unreadable,
        json!(null),
    ];
    assert_eq!(find(items.clone()).unwrap(), None);
    items.push(message("om_mine", "cli_test", "今日"));
    items.push(message("om_mine", "cli_test", "今日"));
    assert_eq!(find(items.clone()).unwrap().as_deref(), Some("om_mine"));
    items.push(message("om_twin", "cli_test", "今日"));
    assert_eq!(find(items).unwrap_err().code, "card_lookup_ambiguous");

    let (untitled, _) = client(|_| sent_ok());
    let error = untitled.find_card("oc_test", &json!({}), 0.0).unwrap_err();
    assert_eq!(error.code, "card_lookup_unavailable");
}

#[test]
fn images_are_uploaded_as_a_form() {
    let (client, log) = client(|_| Ok(json!({"code": 0, "data": {"image_key": "img_v3_spinner"}})));
    let key = client.upload_image(b"RIFF", "spinner.webp", "image/webp");
    assert_eq!(key.unwrap(), "img_v3_spinner");
    let empty = client.upload_image(b"", "empty.webp", "image/webp");
    assert_eq!(empty.unwrap_err().code, "invalid_image");
    assert_eq!(client.app_fingerprint().len(), 16);
    assert_ne!(client.app_fingerprint(), "cli_test");

    let log = log.lock().unwrap();
    assert_eq!(log.len(), 2);
    assert!(log[1].url.ends_with("/open-apis/im/v1/images"));
    let boundary = log[1]
        .content_type
        .strip_prefix("multipart/form-data; boundary=")
        .unwrap();
    assert_eq!(boundary.len(), 32);
    let expected = [
        &format!("--{boundary}"),
        "Content-Disposition: form-data; name=\"image_type\"",
        "",
        "message",
        &format!("--{boundary}"),
        "Content-Disposition: form-data; name=\"image\"; filename=\"spinner.webp\"",
        "Content-Type: image/webp",
        "",
        "RIFF",
        &format!("--{boundary}--"),
        "",
    ];
    let body = String::from_utf8(log[1].body.clone()).unwrap();
    assert_eq!(body.split("\r\n").collect::<Vec<_>>(), expected);
}

#[test]
fn http_answers_map_to_fixed_errors() {
    let read = |status: u16, raw: &str| read_answer(status, raw.as_bytes(), true);
    let error = |code, api_code, uncertain| {
        Err(DeliveryError {
            code,
            api_code,
            uncertain,
        })
    };
    assert_eq!(read(200, r#"{"code":0}"#), Ok(json!({"code": 0})));
    assert_eq!(read(200, "[]"), error("invalid_response", None, true));
    assert_eq!(read(200, "<html>"), error("invalid_response", None, true));
    let large = format!(r#"{{"code":0,"x":"{}"}}"#, "x".repeat(1024 * 1024));
    assert_eq!(read(200, &large), error("invalid_response", None, true));
    assert_eq!(read(400, r#"{"code":7}"#), Ok(json!({"code": 7})));
    assert_eq!(read(400, r#"{"code":0}"#), error("http_error", None, false));
    assert_eq!(read(302, ""), error("http_error", None, false));
    assert_eq!(read(429, "busy"), error("rate_limited", None, false));
    let limited = read(429, r#"{"code":99991400}"#);
    assert_eq!(limited, error("rate_limited", Some(99991400), false));
    let quota = read(429, r#"{"code":99991403}"#);
    assert_eq!(quota, error("quota_exhausted", Some(99991403), false));
    assert_eq!(read(502, ""), error("server_error", None, true));
    let reading = read_answer(502, b"", false);
    assert_eq!(reading, error("server_error", None, false));
}

/// Answers one request on this machine; returns what it received.
fn serve(answer: &'static str) -> (String, JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/x", listener.local_addr().unwrap());
    let served = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let (mut seen, mut buffer) = (Vec::new(), [0; 4096]);
        while !seen.ends_with(b"}") {
            match stream.read(&mut buffer).unwrap() {
                0 => break,
                count => seen.extend_from_slice(&buffer[..count]),
            }
        }
        stream.write_all(answer.as_bytes()).unwrap();
        String::from_utf8(seen).unwrap()
    });
    (url, served)
}

fn post(url: String, timeout: Duration) -> Result<Value, DeliveryError> {
    let body = json!({"words": "今日"});
    let request = Request {
        method: Method::Post,
        url,
        content_type: JSON_TYPE,
        token: Some("t-1"),
        body: Body::Json(&body),
    };
    exchange_through(None, &request, timeout)
}

#[test]
fn an_exchange_carries_the_token_and_follows_no_redirect() {
    let limit = Duration::from_secs(10);
    let (url, served) =
        serve("HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n{\"code\":0}");
    assert_eq!(post(url, limit), Ok(json!({"code": 0})));
    let seen = served.join().unwrap();
    assert!(seen.starts_with("POST /x HTTP/1.1\r\n"));
    assert!(seen.to_lowercase().contains("authorization: bearer t-1"));
    assert!(seen.ends_with(r#"{"words":"今日"}"#));

    let (url, served) = serve(concat!(
        "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/\r\n",
        "Content-Length: 0\r\nConnection: close\r\n\r\n",
    ));
    assert_eq!(post(url, limit), Err(DeliveryError::new("http_error")));
    served.join().unwrap();
}

#[test]
fn a_write_without_an_answer_is_uncertain() {
    // Connected but never answered.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/x", listener.local_addr().unwrap());
    let silent = post(url.clone(), Duration::from_millis(200));
    assert_eq!(silent, Err(DeliveryError::after_sending("timeout", true)));
    drop(listener);
    let refused = post(url, Duration::from_secs(10));
    let expected = DeliveryError::after_sending("network_error", true);
    assert_eq!(refused, Err(expected));
}
