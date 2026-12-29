//! Output as WebSocket messages (RFC 6455), for clients that cannot read a plain stream.

use std::io;

use aws_lc_rs::digest::{SHA1_FOR_LEGACY_USE_ONLY, digest};
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{
    CONNECTION, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_PROTOCOL,
    SEC_WEBSOCKET_VERSION, UPGRADE,
};
use axum::http::{Method, StatusCode};
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tracing::debug;

use crate::api::ApiError;

/// Defined by the protocol.
const KEY_SUFFIX: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const BINARY: &str = "binary.k8s.io";
/// The same as text, for clients that only support that.
const BASE64: &str = "base64.binary.k8s.io";

const TEXT_FRAME: u8 = 1;
const BINARY_FRAME: u8 = 2;
const CLOSE_FRAME: u8 = 8;
const PING_FRAME: u8 = 9;
const PONG_FRAME: u8 = 10;
/// The status code of a normal end.
const NORMAL: u16 = 1000;
/// The most that a frame which controls the connection can contain.
const MAX_CONTROL: u64 = 125;

pub(super) fn is_wanted(request: &Request) -> bool {
    let upgrade = request.headers().get(UPGRADE);
    upgrade.is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"websocket"))
}

/// Accept the connection, and send each piece as a message.
pub(super) fn send(
    mut request: Request,
    pieces: mpsc::Receiver<Vec<u8>>,
) -> Result<Response, ApiError> {
    let headers = request.headers();
    let key = headers.get(SEC_WEBSOCKET_KEY);
    let key = key.and_then(|key| key.to_str().ok());
    let is_supported = headers
        .get(SEC_WEBSOCKET_VERSION)
        .is_some_and(|version| version == "13");
    let Some(key) = key.filter(|_| is_supported && request.method() == Method::GET) else {
        return Err(ApiError::bad_request("invalid websocket handshake"));
    };
    let wanted: Vec<_> = headers
        .get_all(SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .collect();
    let protocol = wanted
        .iter()
        .find_map(|name| [BINARY, BASE64].into_iter().find(|known| known == name));
    if protocol.is_none() && !wanted.is_empty() {
        let message = format!("none of the protocols {wanted:?} is supported");
        return Err(ApiError::bad_request(message));
    }

    let mut response = Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(CONNECTION, "Upgrade")
        .header(UPGRADE, "websocket")
        .header(SEC_WEBSOCKET_ACCEPT, accept(key));
    if let Some(protocol) = protocol {
        response = response.header(SEC_WEBSOCKET_PROTOCOL, protocol);
    }
    let response = response.body(Body::empty());
    let response = response.map_err(|error| ApiError::internal(&error))?;
    let is_text = protocol == Some(BASE64);
    let client = hyper::upgrade::on(&mut request);
    tokio::spawn(async move {
        let result = match client.await {
            Ok(client) => serve(TokioIo::new(client), pieces, is_text).await,
            Err(error) => Err(io::Error::other(error)),
        };
        if let Err(error) = result {
            debug!("a websocket ended: {error}");
        }
    });
    Ok(response)
}

/// Prove that this server understood the request.
fn accept(key: &str) -> String {
    let text = format!("{key}{KEY_SUFFIX}");
    STANDARD.encode(digest(&SHA1_FOR_LEGACY_USE_ONLY, text.as_bytes()))
}

async fn serve(
    client: impl AsyncRead + AsyncWrite + Send + 'static,
    mut pieces: mpsc::Receiver<Vec<u8>>,
    is_text: bool,
) -> io::Result<()> {
    let (mut reader, mut writer) = tokio::io::split(client);
    // The payloads of pings. The channel ends when the client closes the connection.
    let (sender, mut pings) = mpsc::channel(1);
    let reading = tokio::spawn(async move {
        while let Ok(Some(ping)) = next_ping(&mut reader).await {
            if sender.send(ping).await.is_err() {
                return;
            }
        }
    });
    let result = async {
        loop {
            let frame = tokio::select! {
                piece = pieces.recv() => match piece {
                    Some(piece) if is_text => frame(TEXT_FRAME, STANDARD.encode(piece).as_bytes()),
                    Some(piece) => frame(BINARY_FRAME, &piece),
                    None => break,
                },
                ping = pings.recv() => match ping {
                    Some(ping) => frame(PONG_FRAME, &ping),
                    None => break,
                },
            };
            writer.write_all(&frame).await?;
            writer.flush().await?;
        }
        writer
            .write_all(&frame(CLOSE_FRAME, &NORMAL.to_be_bytes()))
            .await?;
        writer.shutdown().await
    }
    .await;
    reading.abort();
    result
}

/// A complete message of the server.
fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = vec![0x80 | kind];
    match (u8::try_from(payload.len()), u16::try_from(payload.len())) {
        (Ok(length @ ..126), _) => frame.push(length),
        (_, Ok(length)) => {
            frame.push(126);
            frame.extend(length.to_be_bytes());
        }
        _ => {
            frame.push(127);
            frame.extend((payload.len() as u64).to_be_bytes());
        }
    }
    frame.extend(payload);
    frame
}

/// Read until the next ping, and ignore everything else. `None` if the client is done.
async fn next_ping(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<Vec<u8>>> {
    loop {
        let kind = reader.read_u8().await? & 0x0f;
        let length = reader.read_u8().await?;
        let is_masked = length & 0x80 != 0;
        let length = match length & 0x7f {
            126 => reader.read_u16().await?.into(),
            127 => reader.read_u64().await?,
            length => length.into(),
        };
        // Clients have to hide their messages from broken proxies.
        if !is_masked || kind == CLOSE_FRAME || (kind == PING_FRAME && length > MAX_CONTROL) {
            return Ok(None);
        }
        let mut mask = [0; 4];
        reader.read_exact(&mut mask).await?;
        let mut payload = (&mut *reader).take(length);
        if kind != PING_FRAME {
            tokio::io::copy(&mut payload, &mut tokio::io::sink()).await?;
            continue;
        }
        let mut ping = Vec::new();
        payload.read_to_end(&mut ping).await?;
        for (byte, mask) in ping.iter_mut().zip(mask.into_iter().cycle()) {
            *byte ^= mask;
        }
        return Ok(Some(ping));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_is_confirmed() {
        // The example in the standard.
        let answer = accept("dGhlIHNhbXBsZSBub25jZQ==");
        assert_eq!(answer, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn long_frames_have_long_lengths() {
        assert_eq!(frame(BINARY_FRAME, b"ab"), [0x82, 2, b'a', b'b']);
        assert_eq!(frame(TEXT_FRAME, &[0; 126])[..4], [0x81, 126, 0, 126]);
        let start = [0x82, 127, 0, 0, 0, 0, 0, 1, 0, 0];
        assert_eq!(frame(BINARY_FRAME, &[0; 65536])[..10], start);
    }

    #[tokio::test]
    async fn output_and_pings_are_answered() {
        let (mut client, server) = tokio::io::duplex(1024);
        let (sender, pieces) = mpsc::channel(1);
        let server = tokio::spawn(serve(server, pieces, true));
        // A message that is ignored, and a ping.
        let input = [
            0x81,
            0x81,
            1,
            2,
            3,
            4,
            5,
            0x89,
            0x82,
            1,
            2,
            3,
            4,
            b'h' ^ 1,
            b'i' ^ 2,
        ];
        client.write_all(&input).await.expect("write");
        let mut answer = [0; 4];
        client.read_exact(&mut answer).await.expect("pong");
        assert_eq!(answer, [0x8a, 2, b'h', b'i']);
        sender.send(b"log".to_vec()).await.expect("send");
        drop(sender);
        let mut rest = Vec::new();
        client.read_to_end(&mut rest).await.expect("read");
        assert_eq!(rest, [&b"\x81\x04bG9n"[..], &[0x88, 2, 3, 0xe8]].concat());
        server.await.expect("task").expect("serve");
    }
}
