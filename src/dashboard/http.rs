//! One small exchange with Feishu for the board: sign-in and the group bot.

use std::io::Read;
use std::time::Duration;

use ureq::Agent;

const TIMEOUT: Duration = Duration::from_secs(10);

/// What a request carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask<'a> {
    /// POST this JSON text.
    Post(&'a str),
    /// GET with this access token.
    Get(&'a str),
}

/// The status and at most `limit` bytes of the answer. Redirects are not followed. The error is a
/// fixed word: an address may hold a secret.
pub(super) fn exchange(
    url: &str,
    ask: Ask<'_>,
    limit: u64,
) -> Result<(u16, Vec<u8>), &'static str> {
    let config = Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        .max_redirects(0)
        .build();
    let agent = Agent::new_with_config(config);
    let kind = "application/json; charset=utf-8";
    let answer = match ask {
        Ask::Post(body) => agent.post(url).header("Content-Type", kind).send(body),
        Ask::Get(token) => agent
            .get(url)
            .header("Content-Type", kind)
            .header("Authorization", format!("Bearer {token}"))
            .call(),
    }
    .map_err(|error| match error {
        ureq::Error::Timeout(_) => "timeout",
        _ => "network",
    })?;
    let status = answer.status().as_u16();
    let mut raw = Vec::new();
    answer
        .into_body()
        .into_reader()
        .take(limit)
        .read_to_end(&mut raw)
        .map_err(|_| "network")?;
    Ok((status, raw))
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::net::TcpListener;
    use std::thread::{self, JoinHandle};

    use super::*;

    /// A server that answers one request; it returns what it was asked.
    fn answer_once(reply: &'static str) -> (String, JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/x", listener.local_addr().unwrap());
        let served = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = String::new();
            let mut part = [0; 4096];
            while !request
                .split_once("\r\n\r\n")
                .is_some_and(|(head, body)| head.starts_with("GET") || body.ends_with('}'))
            {
                let count = stream.read(&mut part).unwrap();
                assert!(count > 0, "the request ended early");
                request.push_str(std::str::from_utf8(&part[..count]).unwrap());
            }
            stream.write_all(reply.as_bytes()).unwrap();
            request
        });
        (url, served)
    }

    #[test]
    fn a_redirect_is_returned_and_not_followed() {
        let (url, served) = answer_once(
            "HTTP/1.1 302 Found\r\nLocation: /other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        let answer = exchange(&url, Ask::Post("{\"a\":1}"), 100);
        assert_eq!(answer, Ok((302, Vec::new())));
        let request = served.join().unwrap();
        assert!(request.starts_with("POST /x ") && request.ends_with("{\"a\":1}"));
    }

    #[test]
    fn an_error_keeps_its_text_up_to_the_limit() {
        let (url, served) = answer_once(
            "HTTP/1.1 400 Bad Request\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabcdef",
        );
        assert_eq!(
            exchange(&url, Ask::Get("token-1"), 4),
            Ok((400, b"abcd".to_vec()))
        );
        let request = served.join().unwrap().to_lowercase();
        assert!(request.contains("authorization: bearer token-1\r\n"));
    }
}
