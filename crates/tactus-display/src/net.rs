//! Talking to tactusd: the state WebSocket (`/ws`) and the loopback-only
//! `/api/system/*` endpoints, each on its own thread so the UI never blocks.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::mpsc::{Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use tactus_protocol::{AppState, EngineCommand};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

const RECONNECT_DELAY: Duration = Duration::from_secs(1);
const WS_POLL: Duration = Duration::from_millis(20);
/// Same as the web page: reconnect if tactusd goes quiet.
const STALE_TIMEOUT: Duration = Duration::from_secs(6);
const HTTP_TIMEOUT: Duration = Duration::from_secs(3);

pub enum WsEvent {
    Connected,
    State(Box<AppState>, Instant),
    Disconnected,
}

/// Runs forever: connects to `ws://{host}/ws`, reports every state message, sends
/// queued commands, and reconnects when the socket closes or goes quiet.
pub fn spawn_ws(
    host: String,
    commands: Receiver<String>,
    events: impl Fn(WsEvent) + Send + 'static,
) {
    thread::Builder::new()
        .name("ws".into())
        .spawn(move || loop {
            let url = format!("ws://{host}/ws");
            if let Ok((mut socket, _)) = tungstenite::connect(url.as_str()) {
                if let MaybeTlsStream::Plain(stream) = socket.get_ref() {
                    let _ = stream.set_read_timeout(Some(WS_POLL));
                    let _ = stream.set_nodelay(true);
                }
                while commands.try_recv().is_ok() {}
                events(WsEvent::Connected);
                serve(&mut socket, &commands, &events);
                let _ = socket.close(None);
            }
            events(WsEvent::Disconnected);
            thread::sleep(RECONNECT_DELAY);
        })
        .expect("spawn ws thread");
}

fn serve(
    socket: &mut WebSocket<MaybeTlsStream<TcpStream>>,
    commands: &Receiver<String>,
    events: &impl Fn(WsEvent),
) {
    let mut last_message = Instant::now();
    loop {
        while let Ok(cmd) = commands.try_recv() {
            if socket.send(Message::text(cmd)).is_err() {
                return;
            }
        }
        match socket.read() {
            Ok(Message::Text(text)) => {
                let received = Instant::now();
                last_message = received;
                if let Ok(state) = serde_json::from_str::<AppState>(text.as_str()) {
                    events(WsEvent::State(Box::new(state), received));
                }
            }
            Ok(Message::Close(_)) => return,
            Ok(_) => last_message = Instant::now(),
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => return,
        }
        if last_message.elapsed() > STALE_TIMEOUT {
            return;
        }
    }
}

/// Queue a command for the WebSocket thread (dropped while disconnected).
pub fn send(tx: &Sender<String>, cmd: &EngineCommand) {
    if let Ok(json) = serde_json::to_string(cmd) {
        let _ = tx.send(json);
    }
}

pub struct HttpJob {
    pub method: &'static str,
    pub path: &'static str,
    pub body: Option<serde_json::Value>,
    pub done: Box<dyn FnOnce(Option<serde_json::Value>) + Send>,
}

/// One worker thread runs HTTP requests in order; each result goes to its callback.
pub fn spawn_http(host: String, jobs: Receiver<HttpJob>) {
    thread::Builder::new()
        .name("http".into())
        .spawn(move || {
            for job in jobs {
                let result = request(&host, job.method, job.path, job.body.as_ref());
                (job.done)(result);
            }
        })
        .expect("spawn http thread");
}

/// Minimal HTTP/1.1 client for tactusd's small JSON endpoints.
fn request(
    host: &str,
    method: &str,
    path: &str,
    body: Option<&serde_json::Value>,
) -> Option<serde_json::Value> {
    let addr = host.to_socket_addrs().ok()?.next()?;
    let mut stream = TcpStream::connect_timeout(&addr, HTTP_TIMEOUT).ok()?;
    stream.set_read_timeout(Some(HTTP_TIMEOUT)).ok()?;
    stream.set_write_timeout(Some(HTTP_TIMEOUT)).ok()?;
    let body = body.map(serde_json::Value::to_string).unwrap_or_default();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nCache-Control: no-store\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).ok()?;
    stream.write_all(body.as_bytes()).ok()?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).ok()?;
    parse_response(&raw)
}

fn parse_response(raw: &[u8]) -> Option<serde_json::Value> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..split]).ok()?;
    let status: u16 = head.split_whitespace().nth(1)?.parse().ok()?;
    if !(200..300).contains(&status) {
        return None;
    }
    let chunked = head.lines().any(|l| {
        l.to_ascii_lowercase().starts_with("transfer-encoding:")
            && l.to_ascii_lowercase().contains("chunked")
    });
    let body = &raw[split + 4..];
    if chunked {
        serde_json::from_slice(&dechunk(body)?).ok()
    } else {
        serde_json::from_slice(body).ok()
    }
}

fn dechunk(mut body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = body.windows(2).position(|w| w == b"\r\n")?;
        let size = usize::from_str_radix(
            std::str::from_utf8(&body[..line_end])
                .ok()?
                .split(';')
                .next()?
                .trim(),
            16,
        )
        .ok()?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(body.get(..size)?);
        body = body.get(size + 2..)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_and_chunked_json() {
        let plain = b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 13\r\n\r\n{\"local\":true}";
        assert_eq!(
            parse_response(plain),
            Some(serde_json::json!({"local": true}))
        );
        let chunked = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n6\r\n{\"a\":1\r\n1\r\n}\r\n0\r\n\r\n";
        assert_eq!(parse_response(chunked), Some(serde_json::json!({"a": 1})));
        assert_eq!(parse_response(b"HTTP/1.1 403 Forbidden\r\n\r\n{}"), None);
    }
}
