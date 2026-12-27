use super::protocol::Service;
use futures_util::{SinkExt, StreamExt};
use std::collections::BTreeSet;
use std::io::{self, Cursor};
use std::time::Duration;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, join,
};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::accept_async_with_config;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

const HEADER_LIMIT: usize = 8192;
const LINE_LIMIT: usize = 2048;
const FIELD_LIMIT: usize = 32;
const BODY_LIMIT: usize = 64 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(4);
const WS_IDLE: Duration = Duration::from_secs(30);
const WS_MESSAGES: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Rejection(&'static str);

const BAD_REQUEST: Rejection = Rejection("400 Bad Request");
const FORBIDDEN: Rejection = Rejection("403 Forbidden");
const NOT_FOUND: Rejection = Rejection("404 Not Found");
const UNSUPPORTED_METHOD: Rejection = Rejection("405 Method Not Allowed");
const BODY_TOO_LARGE: Rejection = Rejection("413 Payload Too Large");
const UNSUPPORTED_MEDIA: Rejection = Rejection("415 Unsupported Media Type");
const HEAD_TOO_LARGE: Rejection = Rejection("431 Request Header Fields Too Large");

#[derive(Debug, Eq, PartialEq)]
enum Request {
    Post(usize),
    Upgrade,
}

impl Service {
    pub async fn connection(&self, stream: TcpStream) -> io::Result<()> {
        let (reader, mut writer) = stream.into_split();
        let mut reader = BufReader::with_capacity(4096, reader);
        let (head, request) = match timeout(IO_TIMEOUT, read_head(&mut reader)).await {
            Ok(Ok(head)) => {
                let request = parse_head(&head, self.port);
                (head, request)
            }
            Ok(Err(error)) => (Vec::new(), Err(error)),
            Err(_) => (Vec::new(), Err(Rejection("408 Request Timeout"))),
        };
        match request {
            Err(rejection) => write_http(&mut writer, rejection.0, &[]).await,
            Ok(Request::Post(length)) => {
                let mut body = vec![0; length];
                match timeout(IO_TIMEOUT, reader.read_exact(&mut body)).await {
                    Ok(Ok(_)) => {}
                    Ok(Err(_)) => return write_http(&mut writer, BAD_REQUEST.0, &[]).await,
                    Err(_) => return write_http(&mut writer, "408 Request Timeout", &[]).await,
                }
                let response =
                    serde_json::to_vec(&self.handle(&body).await).map_err(io::Error::other)?;
                write_http(&mut writer, "200 OK", &response).await
            }
            Ok(Request::Upgrade) => {
                // Replay the head already checked, followed by any bytes buffered during that read.
                let stream = join(Cursor::new(head).chain(reader), writer);
                self.websocket(stream).await;
                Ok(())
            }
        }
    }

    async fn websocket<S>(&self, stream: S)
    where
        S: tokio::io::AsyncRead + AsyncWrite + Unpin,
    {
        let config = WebSocketConfig::default()
            .read_buffer_size(4096)
            .write_buffer_size(0)
            .max_write_buffer_size(320 * 1024)
            .max_frame_size(Some(BODY_LIMIT))
            .max_message_size(Some(BODY_LIMIT));
        let Ok(Ok(mut connection)) =
            timeout(IO_TIMEOUT, accept_async_with_config(stream, Some(config))).await
        else {
            return;
        };
        for index in 0..WS_MESSAGES {
            let idle = if index == 0 { IO_TIMEOUT } else { WS_IDLE };
            let Ok(Some(Ok(message))) = timeout(idle, connection.next()).await else {
                break;
            };
            match message {
                Message::Text(text) => {
                    let reply = self.handle(text.as_bytes()).await.to_string();
                    if !matches!(
                        timeout(IO_TIMEOUT, connection.send(Message::Text(reply.into()))).await,
                        Ok(Ok(()))
                    ) {
                        break;
                    }
                }
                Message::Ping(_) | Message::Pong(_) => {
                    if !matches!(timeout(IO_TIMEOUT, connection.flush()).await, Ok(Ok(()))) {
                        break;
                    }
                }
                _ => break,
            }
        }
        let _ = timeout(IO_TIMEOUT, connection.close(None)).await;
    }
}

async fn read_head(reader: &mut (impl AsyncBufRead + Unpin)) -> Result<Vec<u8>, Rejection> {
    let mut head = Vec::with_capacity(1024);
    let mut line_size = 0usize;
    loop {
        let buffer = reader.fill_buf().await.map_err(|_| BAD_REQUEST)?;
        if buffer.is_empty() {
            return Err(BAD_REQUEST);
        }
        let newline = buffer.iter().position(|byte| *byte == b'\n');
        let count = newline.map_or(buffer.len(), |position| position + 1);
        line_size += count;
        if line_size > LINE_LIMIT || head.len() + count > HEADER_LIMIT {
            return Err(HEAD_TOO_LARGE);
        }
        head.extend_from_slice(&buffer[..count]);
        reader.consume(count);
        if newline.is_some() {
            if !head.ends_with(b"\r\n") {
                return Err(BAD_REQUEST);
            }
            if line_size == 2 {
                return Ok(head);
            }
            line_size = 0;
        }
    }
}

fn parse_head(head: &[u8], port: u16) -> Result<Request, Rejection> {
    let text = std::str::from_utf8(head).map_err(|_| BAD_REQUEST)?;
    let (line, fields) = text
        .strip_suffix("\r\n\r\n")
        .and_then(|t| t.split_once("\r\n"))
        .ok_or(BAD_REQUEST)?;
    let mut parts = line.split(' ');
    let (Some(method), Some(path), Some("HTTP/1.1"), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(BAD_REQUEST);
    };
    if path != "/jsonrpc" {
        return Err(NOT_FOUND);
    }
    if !matches!(method, "POST" | "GET") {
        return Err(UNSUPPORTED_METHOD);
    }

    let mut names = BTreeSet::new();
    let mut host = None;
    let mut content_type = None;
    let mut length = None;
    let mut upgrade = None;
    let mut connection = None;
    for field in fields.split("\r\n") {
        let (name, raw) = field.split_once(':').ok_or(BAD_REQUEST)?;
        if !header_name(name)
            || !raw
                .bytes()
                .all(|b| b == b'\t' || b == b' ' || b.is_ascii_graphic())
        {
            return Err(BAD_REQUEST);
        }
        let name = name.to_ascii_lowercase();
        if names.len() >= FIELD_LIMIT {
            return Err(HEAD_TOO_LARGE);
        }
        if !names.insert(name.clone()) {
            return Err(BAD_REQUEST);
        }
        let value = raw.trim_matches([' ', '\t']);
        match name.as_str() {
            "host" => host = Some(value),
            "content-type" => content_type = Some(value),
            "content-length" => {
                if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(BAD_REQUEST);
                }
                length = Some(value.parse::<usize>().map_err(|_| BODY_TOO_LARGE)?);
            }
            "connection" => connection = Some(value),
            "upgrade" => upgrade = Some(value),
            "transfer-encoding" | "content-encoding" | "expect" => return Err(BAD_REQUEST),
            "origin" | "referer" | "cookie" | "forwarded" | "x-real-ip" => return Err(FORBIDDEN),
            _ if name.starts_with("sec-fetch-")
                || name.starts_with("access-control-request-")
                || name.starts_with("x-forwarded-") =>
            {
                return Err(FORBIDDEN);
            }
            _ => {}
        }
    }
    let expected_port = port.to_string();
    let allowed_host = host
        .and_then(|h| h.split_once(':'))
        .is_some_and(|(name, port)| {
            (name == "127.0.0.1" || name.eq_ignore_ascii_case("localhost")) && port == expected_port
        });
    if !allowed_host {
        return Err(FORBIDDEN);
    }
    let connection_upgrade = connection.is_some_and(|value| {
        value
            .split(',')
            .any(|v| v.trim().eq_ignore_ascii_case("upgrade"))
    });
    if method == "GET" {
        if length.is_some_and(|n| n != 0) {
            return Err(BAD_REQUEST);
        }
        return if connection_upgrade
            && upgrade.is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
        {
            Ok(Request::Upgrade)
        } else {
            Err(UNSUPPORTED_METHOD)
        };
    }
    if upgrade.is_some() || connection_upgrade {
        return Err(BAD_REQUEST);
    }
    let media_type = content_type
        .and_then(|value| value.split(';').next())
        .map(str::trim);
    if !media_type.is_some_and(|value| {
        value.eq_ignore_ascii_case("application/json")
            || value.eq_ignore_ascii_case("application/json-rpc")
    }) {
        return Err(UNSUPPORTED_MEDIA);
    }
    let length = length.filter(|n| *n > 0).ok_or(BAD_REQUEST)?;
    if length > BODY_LIMIT {
        return Err(BODY_TOO_LARGE);
    }
    Ok(Request::Post(length))
}

pub(super) fn header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
}

async fn write_http(
    writer: &mut (impl AsyncWrite + Unpin),
    status: &str,
    body: &[u8],
) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len(),
    );
    timeout(IO_TIMEOUT, async {
        writer.write_all(head.as_bytes()).await?;
        writer.write_all(body).await?;
        writer.shutdown().await
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "RPC response timed out"))?
}
