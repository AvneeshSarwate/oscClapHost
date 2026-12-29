//! OSC over UDP, and over WebSocket for web pages, which cannot send UDP:
//! each binary message is one OSC packet, and answers come back the same way.
use crate::control::{Reply, Router, ToMain};
use anyhow::{Context, Result};
use crossbeam_channel::Sender;
use rosc::OscPacket;
use std::io::ErrorKind;
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::protocol::WebSocketConfig;
use tungstenite::Message;

const UDP: u64 = 0;
static NEXT_CLIENT: AtomicU64 = AtomicU64::new(1);

pub fn start_udp(port: u16, router: Arc<Mutex<Router>>) -> Result<()> {
    let socket = UdpSocket::bind(("127.0.0.1", port)).with_context(|| format!("Failed to bind OSC socket on port {port}"))?;
    log::info!("OSC receiver listening on 127.0.0.1:{port}");
    thread::spawn(move || {
        let mut buf = vec![0u8; 65536];
        loop {
            match socket.recv_from(&mut buf) {
                Ok((size, from)) => {
                    let Ok(back) = socket.try_clone() else { continue };
                    let send = Arc::new(move |packet: &OscPacket| {
                        if let Ok(bytes) = rosc::encoder::encode(packet) {
                            let _ = back.send_to(&bytes, from);
                        }
                    });
                    match rosc::decoder::decode_udp(&buf[..size]) {
                        Ok((_, packet)) => router.lock().unwrap().packet(&packet, &Reply { client: UDP, trusted: true, send }),
                        Err(e) => log::warn!("not OSC, from {from}: {e}"),
                    }
                }
                Err(e) => {
                    log::error!("OSC receive error: {e}");
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }
    });
    Ok(())
}

/// Any web page can try to connect to a local port, so only pages from this
/// machine, or from an origin that was allowed, may. Programs send no origin.
fn origin_ok(origin: Option<&str>, allowed: &[String]) -> bool {
    let Some(origin) = origin else { return true };
    if allowed.iter().any(|a| a == origin || a == "*") {
        return true;
    }
    let Some((_, host)) = origin.split_once("://") else { return false };
    let host = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => host.split(':').next().unwrap_or(""),
    };
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

pub fn start_websocket(port: u16, allowed: Vec<String>, router: Arc<Mutex<Router>>, main: Sender<ToMain>) -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", port)).with_context(|| format!("Failed to bind WebSocket on port {port}"))?;
    log::info!("WebSocket listening on ws://127.0.0.1:{port}");
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (router, main, allowed) = (router.clone(), main.clone(), allowed.clone());
            thread::spawn(move || {
                let client = NEXT_CLIENT.fetch_add(1, Ordering::Relaxed);
                if let Err(e) = serve(stream, client, &allowed, &router) {
                    log::info!("WebSocket client {client}: {e}");
                }
                let _ = main.send(ToMain::Gone(client));
            });
        }
    });
    Ok(())
}

#[allow(clippy::result_large_err)]
fn serve(stream: TcpStream, client: u64, allowed: &[String], router: &Mutex<Router>) -> Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let check = |request: &Request, response: Response| -> Result<Response, ErrorResponse> {
        let origin = request.headers().get("origin").map(|o| o.to_str().unwrap_or("?"));
        if origin_ok(origin, allowed) {
            return Ok(response);
        }
        log::warn!("refused a WebSocket from {origin:?} (see --allow-origin)");
        let mut refusal = ErrorResponse::new(Some("origin not allowed".into()));
        *refusal.status_mut() = tungstenite::http::StatusCode::FORBIDDEN;
        Err(refusal)
    };
    let config = WebSocketConfig { max_message_size: Some(64 << 20), max_frame_size: Some(64 << 20), ..Default::default() };
    let mut socket = tungstenite::accept_hdr_with_config(stream, check, Some(config)).map_err(|e| anyhow::anyhow!("{e}"))?;
    log::info!("WebSocket client {client} connected");
    // Reading returns this often to let answers out; what comes in is taken at once.
    socket.get_ref().set_read_timeout(Some(Duration::from_millis(5)))?;
    socket.get_ref().set_write_timeout(Some(Duration::from_secs(2)))?;
    let (out, answers) = crossbeam_channel::unbounded::<Vec<u8>>();
    let send = Arc::new(move |packet: &OscPacket| {
        if let Ok(bytes) = rosc::encoder::encode(packet) {
            let _ = out.send(bytes);
        }
    });
    let reply = Reply { client, trusted: false, send };
    loop {
        match socket.read() {
            Ok(Message::Binary(bytes)) => match rosc::decoder::decode_udp(&bytes) {
                Ok((_, packet)) => router.lock().unwrap().packet(&packet, &reply),
                Err(e) => log::warn!("not OSC, from WebSocket client {client}: {e}"),
            },
            Ok(Message::Close(_)) | Err(tungstenite::Error::ConnectionClosed) => return Ok(()),
            Ok(_) => {}
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) => return Err(e.into()),
        }
        for bytes in answers.try_iter() {
            socket.write(Message::Binary(bytes))?;
        }
        match socket.flush() {
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            other => other?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn origins() {
        for ok in [None, Some("http://localhost:5194"), Some("http://127.0.0.1:5192"), Some("http://[::1]:80"), Some("http://pad.local:5192")] {
            assert!(origin_ok(ok, &["http://pad.local:5192".into()]), "{ok:?}");
        }
        for bad in ["https://example.com", "http://localhost.example.com", "null", "http://192.168.0.2:5192"] {
            assert!(!origin_ok(Some(bad), &[]), "{bad}");
        }
    }
}
