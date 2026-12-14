//! Binary WebSocket notifications for drawing requests.
use super::websocket;
use bc1flut::{DrawChange, SharedCanvas};
use std::io::{self, BufReader};
use std::net::TcpStream;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

fn append_record(bytes: &mut Vec<u8>, kind: u8, x: usize, y: usize) {
    // Canvas dimensions are validated against the protocol's u16 limit.
    bytes.push(kind);
    bytes.extend_from_slice(&(x as u16).to_be_bytes());
    bytes.extend_from_slice(&(y as u16).to_be_bytes());
}

pub fn serve(
    reader: BufReader<TcpStream>,
    stream: TcpStream,
    canvas: SharedCanvas,
    request: &str,
) -> io::Result<()> {
    // Register before completing the upgrade so a client that draws as soon
    // as it receives the handshake cannot race with subscription.
    let subscription = canvas.subscribe_changes();
    let Some(peer) = websocket::upgrade(reader, stream, request)? else {
        return Ok(());
    };
    let mut last_ping = Instant::now();
    while !peer.is_closed() {
        match subscription.recv_timeout(Duration::from_millis(250)) {
            Ok(DrawChange::Px { x, y, .. }) => {
                let mut message = Vec::with_capacity(5);
                append_record(&mut message, 2, x, y);
                peer.send(2, &message)?;
            }
            Ok(DrawChange::Bc1 {
                x,
                y,
                width,
                height,
                ..
            }) => {
                let columns = width / 4;
                let count = columns * (height / 4);
                let mut message = Vec::with_capacity(count * 5);
                for index in 0..count {
                    append_record(
                        &mut message,
                        1,
                        x + index % columns * 4,
                        y + index / columns * 4,
                    );
                }
                peer.send(2, &message)?;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                // 1013: slow consumer should reconnect and resynchronize.
                let _ = peer.send(8, &1013u16.to_be_bytes());
                return Ok(());
            }
        }
        if last_ping.elapsed() >= Duration::from_secs(15) {
            peer.send(9, &[])?;
            last_ping = Instant::now();
        }
    }
    Ok(())
}
