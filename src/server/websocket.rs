use base64::{engine::general_purpose::STANDARD, Engine};
use bc1flut::SharedCanvas;
use sha1::{Digest, Sha1};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

type MessageHandler = Box<dyn FnMut(u8, &[u8]) -> io::Result<Option<(u8, Vec<u8>)>> + Send>;

fn send_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8]) -> io::Result<()> {
    let mut header = vec![0x80 | opcode];
    match payload.len() {
        n @ 0..=125 => header.push(n as u8),
        n @ 126..=65535 => {
            header.push(126);
            header.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            header.push(127);
            header.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    stream.write_all(&header)?;
    stream.write_all(payload)
}

fn read_controls(
    mut reader: BufReader<TcpStream>,
    writer: Arc<Mutex<TcpStream>>,
    closed: Arc<AtomicBool>,
    mut handler: Option<MessageHandler>,
) {
    let result = (|| -> io::Result<()> {
        const MAX_MESSAGE: usize = 9 + bc1flut::MAX_BLOCKS * 8;
        let mut fragmented: Option<(u8, Vec<u8>)> = None;
        loop {
            let mut header = [0; 2];
            reader.read_exact(&mut header)?;
            let opcode = header[0] & 15;
            let fin = header[0] & 0x80 != 0;
            let control = opcode >= 8;
            if header[0] & 0x70 != 0
                || header[1] & 0x80 == 0
                || !matches!(opcode, 0 | 1 | 2 | 8 | 9 | 10)
                || (control && (!fin || header[1] & 0x7f > 125))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid WebSocket frame",
                ));
            }
            let code = header[1] & 0x7f;
            let len = match code {
                126 => {
                    let mut b = [0; 2];
                    reader.read_exact(&mut b)?;
                    let n = u16::from_be_bytes(b) as u64;
                    if n < 126 {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid length"));
                    }
                    n
                }
                127 => {
                    let mut b = [0; 8];
                    reader.read_exact(&mut b)?;
                    let n = u64::from_be_bytes(b);
                    if n < 65536 || n >> 63 != 0 {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid length"));
                    }
                    n
                }
                n => n as u64,
            };
            if len > MAX_MESSAGE as u64 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "message too large",
                ));
            }
            let mut mask = [0; 4];
            reader.read_exact(&mut mask)?;
            let mut data = vec![0; len as usize];
            reader.read_exact(&mut data)?;
            for (i, byte) in data.iter_mut().enumerate() {
                *byte ^= mask[i % 4];
            }
            match opcode {
                8 => {
                    let _ = send_frame(&mut writer.lock().unwrap(), 8, &data);
                    return Ok(());
                }
                9 => send_frame(&mut writer.lock().unwrap(), 10, &data)?,
                10 => {}
                0..=2 => {
                    if handler.is_none() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "unexpected data",
                        ));
                    }
                    if opcode == 0 {
                        let (original, buffer) = fragmented.as_mut().ok_or_else(|| {
                            io::Error::new(io::ErrorKind::InvalidData, "unexpected continuation")
                        })?;
                        if buffer.len() + data.len() > MAX_MESSAGE {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "message too large",
                            ));
                        }
                        buffer.extend_from_slice(&data);
                        if fin {
                            let kind = *original;
                            if let Some((opcode, response)) =
                                handler.as_mut().unwrap()(kind, buffer)?
                            {
                                send_frame(&mut writer.lock().unwrap(), opcode, &response)?;
                            }
                            fragmented = None;
                        }
                    } else {
                        if fragmented.is_some() {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "unexpected message",
                            ));
                        }
                        if fin {
                            if let Some((opcode, response)) =
                                handler.as_mut().unwrap()(opcode, &data)?
                            {
                                send_frame(&mut writer.lock().unwrap(), opcode, &response)?;
                            }
                        } else {
                            fragmented = Some((opcode, data));
                        }
                    }
                }
                _ => unreachable!(),
            }
        }
    })();
    if result.is_err() {
        let _ = send_frame(&mut writer.lock().unwrap(), 8, &1008u16.to_be_bytes());
    }
    closed.store(true, Ordering::Release);
    let _ = reader.get_ref().shutdown(Shutdown::Both);
}

pub struct Peer {
    writer: Arc<Mutex<TcpStream>>,
    closed: Arc<AtomicBool>,
    reader: Option<thread::JoinHandle<()>>,
}
impl Peer {
    pub fn send(&self, opcode: u8, data: &[u8]) -> io::Result<()> {
        send_frame(&mut self.writer.lock().unwrap(), opcode, data)
    }
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
    pub fn wait(mut self) {
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}
impl Drop for Peer {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        let _ = self.writer.lock().unwrap().shutdown(Shutdown::Both);
    }
}

pub fn upgrade(
    reader: BufReader<TcpStream>,
    stream: TcpStream,
    request: &str,
) -> io::Result<Option<Peer>> {
    upgrade_with_messages(reader, stream, request, None)
}

pub fn upgrade_with_messages(
    mut reader: BufReader<TcpStream>,
    mut stream: TcpStream,
    request: &str,
    handler: Option<MessageHandler>,
) -> io::Result<Option<Peer>> {
    let mut key = None;
    let mut upgrade = false;
    let mut connection = false;
    let mut version = false;
    let mut total = request.len();
    loop {
        let mut line = String::new();
        let n = reader.by_ref().take(8193).read_line(&mut line)?;
        total += n;
        if n == 0 || total > 16384 || n > 8192 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid HTTP headers",
            ));
        }
        if line == "\r\n" {
            break;
        }
        let (name, value) = line
            .trim_end_matches(['\r', '\n'])
            .split_once(':')
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid HTTP header"))?;
        let value = value.trim();
        if name.eq_ignore_ascii_case("sec-websocket-key") {
            if key.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "duplicate WebSocket key",
                ));
            }
            key = Some(value.to_string());
        } else if name.eq_ignore_ascii_case("sec-websocket-version") {
            version = value == "13";
        } else if name.eq_ignore_ascii_case("upgrade") {
            upgrade |= value
                .split(',')
                .any(|s| s.trim().eq_ignore_ascii_case("websocket"));
        } else if name.eq_ignore_ascii_case("connection") {
            connection |= value
                .split(',')
                .any(|s| s.trim().eq_ignore_ascii_case("upgrade"));
        }
    }
    let key = key.filter(|k| STANDARD.decode(k).is_ok_and(|v| v.len() == 16));
    if !request.starts_with("GET ") || !upgrade || !connection || !version || key.is_none() {
        stream.write_all(
            b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )?;
        return Ok(None);
    }
    let mut hash = Sha1::new();
    hash.update(key.unwrap().as_bytes());
    hash.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    let accept = STANDARD.encode(hash.finalize());
    write!(stream, "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n")?;
    stream.set_write_timeout(Some(Duration::from_secs(15)))?;
    // The reader uses the existing BufReader so already-buffered frames are not lost.
    reader.get_ref().set_read_timeout(None)?;
    let closed = Arc::new(AtomicBool::new(false));
    let writer = Arc::new(Mutex::new(stream));
    let reader_writer = writer.clone();
    let reader_closed = closed.clone();
    let reader =
        thread::spawn(move || read_controls(reader, reader_writer, reader_closed, handler));
    Ok(Some(Peer {
        writer,
        closed,
        reader: Some(reader),
    }))
}

pub fn serve(
    reader: BufReader<TcpStream>,
    stream: TcpStream,
    canvas: SharedCanvas,
    request: &str,
) -> io::Result<()> {
    let Some(peer) = upgrade(reader, stream, request)? else {
        return Ok(());
    };
    (|| -> io::Result<()> {
        let mut previous = None;
        let mut last_stats = Instant::now();
        let mut last_ping = Instant::now();
        let mut last_blocks = canvas.stats().0;
        while !peer.is_closed() {
            match canvas.patch_after(previous, Duration::from_millis(250)) {
                None => {}
                Some(patch) => {
                    let mut data =
                        Vec::with_capacity(28 + patch.blocks.len() + patch.overrides.len() * 52);
                    for n in [
                        patch.canvas_width,
                        patch.canvas_height,
                        patch.x,
                        patch.y,
                        patch.width,
                        patch.height,
                    ] {
                        data.extend_from_slice(&(n as u32).to_be_bytes());
                    }
                    data.extend_from_slice(&patch.blocks);
                    data.extend_from_slice(&(patch.overrides.len() as u32).to_be_bytes());
                    for (index, pixels) in &patch.overrides {
                        data.extend_from_slice(&index.to_be_bytes());
                        for pixel in pixels {
                            data.extend_from_slice(pixel);
                        }
                    }
                    peer.send(2, &data)?;
                    previous = Some(patch.revision);
                }
            }
            let elapsed = last_stats.elapsed();
            if elapsed >= Duration::from_secs(1) {
                let (blocks, connections, pixels) = canvas.stats();
                let rate = blocks.saturating_sub(last_blocks) as f64 / elapsed.as_secs_f64();
                let stats = format!("{{\"blocks_per_second\":{rate:.3},\"connections\":{connections},\"painted_pixels\":{pixels}}}");
                peer.send(1, stats.as_bytes())?;
                last_blocks = blocks;
                last_stats = Instant::now();
            }
            if last_ping.elapsed() >= Duration::from_secs(15) {
                peer.send(9, &[])?;
                last_ping = Instant::now();
            }
        }
        Ok(())
    })()
}
