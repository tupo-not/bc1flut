//! WebSocket drawing endpoint. Each message is exactly one drawing command.
use super::websocket;
use bc1flut::{apply_datagram, SharedCanvas, MAX_LINE};
use std::io::{self, BufReader};
use std::net::TcpStream;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Bc1,
    Px,
}

pub fn serve(
    reader: BufReader<TcpStream>,
    stream: TcpStream,
    canvas: SharedCanvas,
    request: &str,
) -> io::Result<()> {
    let mut mode = None;
    let handler = Box::new(move |opcode: u8, data: &[u8]| -> io::Result<()> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid drawing message");
        match opcode {
            2 => {
                if mode == Some(Mode::Px) {
                    return Err(invalid());
                }
                apply_datagram(&canvas, data).map_err(|_| invalid())?;
                mode = Some(Mode::Bc1);
            }
            1 => {
                if mode == Some(Mode::Bc1) || data.len() > MAX_LINE {
                    return Err(invalid());
                }
                let text = std::str::from_utf8(data).map_err(|_| invalid())?;
                let fields: Vec<_> = text.split_whitespace().collect();
                let ["PX", x, y, color] = fields.as_slice() else {
                    return Err(invalid());
                };
                if color.len() != 6 || !color.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(invalid());
                }
                let x = x.parse().map_err(|_| invalid())?;
                let y = y.parse().map_err(|_| invalid())?;
                let rgb = u32::from_str_radix(color, 16).map_err(|_| invalid())?;
                canvas
                    .paint_pixel(x, y, [(rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8])
                    .map_err(|_| invalid())?;
                mode = Some(Mode::Px);
            }
            _ => return Err(invalid()),
        }
        Ok(())
    });
    if let Some(peer) = websocket::upgrade_with_messages(reader, stream, request, Some(handler))? {
        peer.wait();
    }
    Ok(())
}
