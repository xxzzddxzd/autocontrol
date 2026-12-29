//! HTTP/1.1 on 127.0.0.1, one thread per connection: just what a browser and the tunnel need.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use jiff::Timestamp;
use jiff::tz::TimeZone;

use super::{App, Incoming, MAX_BODY, Response, log};
use crate::stop::Stop;

/// How long a connection may be silent.
const PATIENCE: Duration = Duration::from_secs(30);
const MAX_HEAD: usize = 64 * 1024;

/// Serve the board until asked to stop.
pub fn serve(app: Arc<App>, port: u16, stop: &Stop) -> io::Result<()> {
    run(TcpListener::bind((Ipv4Addr::LOCALHOST, port))?, app, stop)
}

fn run(listener: TcpListener, app: Arc<App>, stop: &Stop) -> io::Result<()> {
    let address = listener.local_addr()?;
    let preview = if app.dev {
        "（本机预览，不登录）"
    } else {
        ""
    };
    let closing = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&closing);
    let accepting = thread::Builder::new()
        .name("board-accept".to_owned())
        .spawn(move || accept(&listener, &app, &seen))?;
    log(&format!("看板启动：http://{address}{preview}"));
    while !stop.wait(Duration::from_secs(3600)) {}
    closing.store(true, Ordering::SeqCst);
    // One more connection ends the wait for the next one.
    if TcpStream::connect_timeout(&address, Duration::from_secs(1)).is_ok() {
        let _ = accepting.join();
    }
    log("看板停止");
    Ok(())
}

fn accept(listener: &TcpListener, app: &Arc<App>, closing: &AtomicBool) {
    for stream in listener.incoming() {
        if closing.load(Ordering::SeqCst) {
            return;
        }
        let app = Arc::clone(app);
        let started = stream.and_then(|stream| {
            thread::Builder::new()
                .name("board-visit".to_owned())
                .spawn(move || {
                    // A visitor who leaves early is nobody's problem.
                    let _ = converse(&stream, &app);
                })
        });
        if started.is_err() {
            // Too many files or threads: wait for some to end.
            thread::sleep(Duration::from_millis(100));
        }
    }
}

#[derive(Debug)]
enum Problem {
    /// The visitor left or fell silent.
    Gone,
    Refused(u16, &'static str),
}

impl From<io::Error> for Problem {
    fn from(_: io::Error) -> Self {
        Self::Gone
    }
}

fn converse(stream: &TcpStream, app: &App) -> io::Result<()> {
    stream.set_read_timeout(Some(PATIENCE))?;
    stream.set_write_timeout(Some(PATIENCE))?;
    let mut reader = BufReader::new(stream);
    loop {
        let (incoming, keep) = match read(&mut reader, stream) {
            Ok(read) => read,
            Err(Problem::Gone) => return Ok(()),
            Err(Problem::Refused(status, why)) => {
                log(&format!("请求无效：{status} {why}"));
                send(stream, &Response::text(status, why), false, false)?;
                // Closing with unread input would discard the answer on its way.
                stream.shutdown(Shutdown::Write)?;
                stream.set_read_timeout(Some(Duration::from_secs(1)))?;
                io::copy(&mut reader.take(1 << 20), &mut io::sink())?;
                return Ok(());
            }
        };
        let response = app.handle(&incoming);
        // Page loads and failures only, not the refreshes; and the path only: a query may carry
        // an authorization code.
        let path = incoming.path();
        if response.status >= 400 || !(incoming.is_partial() || path == "/healthz") {
            let path: String = path.chars().take(120).collect();
            log(&format!("{} {path} {}", incoming.method, response.status));
        }
        send(stream, &response, incoming.method == "HEAD", keep)?;
        if !keep {
            return Ok(());
        }
    }
}

/// The next request, and whether the connection stays open after it.
fn read(
    reader: &mut impl BufRead,
    mut stream: &TcpStream,
) -> std::result::Result<(Incoming, bool), Problem> {
    let bad = Problem::Refused(400, "bad request");
    let head = read_head(reader)?;
    let head = String::from_utf8_lossy(&head);
    let mut lines = head.lines();
    let mut words = lines.next().unwrap_or_default().split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (words.next(), words.next(), words.next(), words.next())
    else {
        return Err(bad);
    };
    if !matches!(version, "HTTP/1.1" | "HTTP/1.0") {
        return Err(Problem::Refused(505, "version not supported"));
    }
    let mut headers = Vec::new();
    for line in lines.take_while(|line| !line.is_empty()) {
        match line.split_once(':') {
            Some((name, value)) if !name.is_empty() && !name.contains([' ', '\t']) => {
                headers.push((name.to_owned(), value.trim().to_owned()));
            }
            _ => return Err(bad),
        }
    }
    let mut incoming = Incoming {
        method: method.to_owned(),
        target: target.to_owned(),
        headers,
        body: Vec::new(),
    };
    if incoming.header("Transfer-Encoding").is_some() {
        return Err(Problem::Refused(501, "not implemented"));
    }
    let lengths: Vec<&str> = incoming
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("Content-Length"))
        .map(|(_, value)| value.as_str())
        .collect();
    let length = match lengths[..] {
        [] => 0,
        [length] if !length.is_empty() && length.bytes().all(|byte| byte.is_ascii_digit()) => {
            length.parse().unwrap_or(usize::MAX)
        }
        _ => return Err(bad),
    };
    if length > MAX_BODY {
        return Err(Problem::Refused(413, "too large"));
    }
    let waits = incoming
        .header("Expect")
        .is_some_and(|value| value.eq_ignore_ascii_case("100-continue"));
    if waits && length > 0 {
        stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
    }
    incoming.body = vec![0; length];
    reader.read_exact(&mut incoming.body)?;
    let closes = incoming.headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("Connection")
            && value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("close"))
    });
    Ok((incoming, version == "HTTP/1.1" && !closes))
}

/// Everything up to the empty line, with that line.
fn read_head(reader: &mut impl BufRead) -> std::result::Result<Vec<u8>, Problem> {
    let mut head = Vec::new();
    let mut skipped_blank = false;
    loop {
        let start = head.len();
        let left = MAX_HEAD.saturating_sub(start) as u64;
        let read = reader.by_ref().take(left).read_until(b'\n', &mut head)?;
        if read == 0 {
            return Err(Problem::Gone);
        }
        if head.len() >= MAX_HEAD {
            return Err(Problem::Refused(431, "headers too large"));
        }
        if !head.ends_with(b"\n") {
            return Err(Problem::Gone);
        }
        if matches!(&head[start..], b"\r\n" | b"\n") {
            if start > 0 {
                return Ok(head);
            }
            if skipped_blank {
                return Err(Problem::Refused(400, "bad request"));
            }
            // RFC 9112 §2.2: ignore at most one leading empty line before a request.
            skipped_blank = true;
            head.clear();
        }
    }
}

fn send(mut stream: &TcpStream, response: &Response, bare: bool, keep: bool) -> io::Result<()> {
    let date = Timestamp::now().to_zoned_datetime(TimeZone::UTC);
    let mut out = format!(
        "HTTP/1.1 {} {}\r\nServer: autocontrol-board\r\nDate: {}\r\nContent-Type: {}\r\n\
         Content-Length: {}\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n\
         Cache-Control: no-store\r\n",
        response.status,
        reason(response.status),
        date.strftime("%a, %d %b %Y %H:%M:%S GMT"),
        response.kind,
        response.body.len()
    );
    for (name, value) in &response.headers {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    if !keep {
        out.push_str("Connection: close\r\n");
    }
    out.push_str("\r\n");
    let mut out = out.into_bytes();
    if !bare {
        out.extend_from_slice(&response.body);
    }
    stream.write_all(&out)
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Content Too Large",
        414 => "URI Too Long",
        421 => "Misdirected Request",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        505 => "HTTP Version Not Supported",
        _ => "Status",
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use super::super::tests::FakeSource;
    use super::*;

    /// Send a text and read everything until the service closes the connection.
    fn exchange(address: SocketAddr, text: &str) -> String {
        let mut stream = TcpStream::connect(address).unwrap();
        stream.write_all(text.as_bytes()).unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    }

    #[test]
    fn requests_are_read_one_after_another_until_the_stop() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("dashboard.json");
        let app = App::new(&path, Box::new(FakeSource::default()), true).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let stop = Stop::new().unwrap();
        thread::scope(|scope| {
            let served = scope.spawn(|| run(listener, Arc::new(app), &stop));
            let both = exchange(
                address,
                "GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n\
                 HEAD / HTTP/1.1\r\nHost: localhost:1\r\nConnection: close\r\n\r\n",
            );
            assert_eq!(both.matches("HTTP/1.1 200 OK\r\n").count(), 2, "{both}");
            assert!(both.contains("\r\n\r\nokHTTP/1.1"));
            assert!(both.contains("Cache-Control: no-store\r\n") && !both.contains("<html"));

            let refused = [
                ("GET /\r\n\r\n".to_owned(), "400"),
                ("GET / HTTP/2.0\r\n\r\n".to_owned(), "505"),
                ("GET / HTTP/1.1\r\nbad line\r\n\r\n".to_owned(), "400"),
                (
                    "POST / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n".to_owned(),
                    "400",
                ),
                (
                    "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n".to_owned(),
                    "501",
                ),
                (
                    format!(
                        "POST / HTTP/1.1\r\nContent-Length: 9000\r\n\r\n{}",
                        "x".repeat(9000)
                    ),
                    "413",
                ),
                (
                    format!("GET / HTTP/1.1\r\nA: {}", "x".repeat(MAX_HEAD)),
                    "431",
                ),
            ];
            for (text, status) in refused {
                let answer = exchange(address, &text);
                let start: String = text.chars().take(60).collect();
                assert!(
                    answer.starts_with(&format!("HTTP/1.1 {status} ")),
                    "{start}: {answer}"
                );
            }
            stop.set();
            served.join().unwrap().unwrap();
        });
        assert!(TcpStream::connect(address).is_err());
    }

    #[test]
    fn mid_header_eof_and_framing_edge_cases_are_handled_safely() {
        // Direct read_head tests: mid-header EOF returns Gone without spinning.
        let mut partial = io::Cursor::new(b"GET / HTTP/1.1\r\n");
        assert!(matches!(read_head(&mut partial), Err(Problem::Gone)));
        let mut with_header = io::Cursor::new(b"GET / HTTP/1.1\r\nHost: x\r\n");
        assert!(matches!(read_head(&mut with_header), Err(Problem::Gone)));
        // At most one leading empty line is ignored (RFC 9112 §2.2).
        let mut one_blank = io::Cursor::new(b"\r\nGET /healthz HTTP/1.1\r\nHost: x\r\n\r\n");
        let head = read_head(&mut one_blank).unwrap();
        assert!(head.starts_with(b"GET /healthz HTTP/1.1\r\n"));
        let mut two_blanks = io::Cursor::new(b"\r\n\r\nGET /healthz HTTP/1.1\r\nHost: x\r\n\r\n");
        assert!(matches!(
            read_head(&mut two_blanks),
            Err(Problem::Refused(400, _))
        ));

        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("dashboard.json");
        let app = App::new(&path, Box::new(FakeSource::default()), true).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let stop = Stop::new().unwrap();
        thread::scope(|scope| {
            let served = scope.spawn(|| run(listener, Arc::new(app), &stop));

            // Mid-header EOF over a real socket must end the handler immediately.
            {
                let mut stream = TcpStream::connect(address).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                stream.write_all(b"GET / HTTP/1.1\r\n").unwrap();
                stream.shutdown(Shutdown::Write).unwrap();
                let mut reply = String::new();
                stream.read_to_string(&mut reply).unwrap();
                assert!(reply.is_empty(), "{reply}");
            }

            // A second Connection: close header must close the connection after the first response.
            let closed = exchange(
                address,
                "GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: keep-alive\r\nConnection: close\r\n\r\n\
                 GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
            );
            assert_eq!(closed.matches("HTTP/1.1 200 OK\r\n").count(), 1, "{closed}");
            assert!(closed.contains("Connection: close\r\n"), "{closed}");

            // Keep-alive reuses one connection across multiple requests.
            let reused = exchange(
                address,
                "GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n\
                 GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n\
                 GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: keep-alive, close\r\n\r\n",
            );
            assert_eq!(reused.matches("HTTP/1.1 200 OK\r\n").count(), 3, "{reused}");

            // Leading `//` is NOT collapsed: //p/alpha is 404 and ////... > MAX_URL is 414.
            let double_slash = exchange(
                address,
                "GET //p/alpha HTTP/1.1\r\nHost: localhost:1\r\nConnection: close\r\n\r\n",
            );
            assert!(double_slash.starts_with("HTTP/1.1 404 "), "{double_slash}");
            let long_slashes = exchange(
                address,
                &format!(
                    "GET {}p/alpha HTTP/1.1\r\nHost: localhost:1\r\nConnection: close\r\n\r\n",
                    "/".repeat(super::super::MAX_URL + 10)
                ),
            );
            assert!(long_slashes.starts_with("HTTP/1.1 414 "), "{long_slashes}");

            // Bad Content-Length (non-digit) returns 400.
            let bad_len = exchange(
                address,
                "POST / HTTP/1.1\r\nContent-Length: abc\r\nConnection: close\r\n\r\n",
            );
            assert!(bad_len.starts_with("HTTP/1.1 400 "), "{bad_len}");

            // Double leading empty line returns 400.
            let extra_blank = exchange(
                address,
                "\r\n\r\nGET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
            );
            assert!(extra_blank.starts_with("HTTP/1.1 400 "), "{extra_blank}");

            stop.set();
            served.join().unwrap().unwrap();
        });
    }
}
