mod binary_changes;
mod draw;
mod vnc;
mod websocket;
use bc1flut::{apply_datagram, handle_tcp, Canvas, CanvasState, SharedCanvas};
use image::{codecs::png::PngEncoder, ExtendedColorType, ImageEncoder};
use std::env;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::thread;
use std::time::{Duration, Instant};

const PAGE: &str = include_str!("view.html");

type ServerOptions = (String, u16, u16, u16, usize, usize, Option<Duration>);

fn options() -> Result<ServerOptions, String> {
    let mut host = "127.0.0.1".to_string();
    let (mut port, mut http, mut width, mut height) = (1337, 8080, 512, 512);
    let mut vnc = 5900;
    let mut stats = None;
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--help" {
            println!("Usage: bc1flut [--host HOST] [--port PORT] [--http-port PORT] [--vnc-port PORT] [--width N] [--height N] [--stats SECONDS]\n\n--stats SECONDS  Print server statistics at a positive floating-point interval (disabled by default).");
            std::process::exit(0);
        }
        let value = args
            .next()
            .ok_or_else(|| format!("missing value for {arg}"))?;
        match arg.as_str() {
            "--host" => host = value,
            "--port" => port = value.parse().map_err(|_| "invalid port")?,
            "--http-port" => http = value.parse().map_err(|_| "invalid HTTP port")?,
            "--vnc-port" => vnc = value.parse().map_err(|_| "invalid VNC port")?,
            "--width" => width = value.parse().map_err(|_| "invalid width")?,
            "--height" => height = value.parse().map_err(|_| "invalid height")?,
            "--stats" => {
                let seconds: f64 = value.parse().map_err(|_| "invalid stats interval")?;
                let interval = Duration::try_from_secs_f64(seconds)
                    .map_err(|_| "stats interval must be finite, positive and in range")?;
                if interval.is_zero() {
                    return Err("stats interval must be at least one nanosecond".into());
                }
                stats = Some(interval);
            }
            _ => return Err(format!("unknown option {arg}")),
        }
    }
    Ok((host, port, http, vnc, width, height, stats))
}

fn png(width: usize, height: usize, rgb: &[u8]) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    PngEncoder::new(&mut bytes)
        .write_image(rgb, width as u32, height as u32, ExtendedColorType::Rgb8)
        .map_err(io::Error::other)?;
    Ok(bytes)
}

fn http(mut stream: TcpStream, canvas: SharedCanvas, drawing_port: u16) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.by_ref().take(4096).read_line(&mut line)?;
    let path = line
        .split_whitespace()
        .nth(1)
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("");
    if path == "/ws" {
        return websocket::serve(reader, stream, canvas, &line);
    }
    if path == "/changes" {
        return binary_changes::serve(reader, stream, canvas, &line);
    }
    if path == "/draw" {
        return draw::serve(reader, stream, canvas, &line);
    }
    let (status, content_type, body) = match path {
        "/" => (
            "200 OK",
            "text/html; charset=utf-8",
            PAGE.replace("__PORT__", &drawing_port.to_string())
                .into_bytes(),
        ),
        "/canvas.png" => {
            let (width, height, rgb) = {
                let c = canvas.lock().unwrap();
                (c.width, c.height, c.rgb())
            };
            let bytes = png(width, height, &rgb)?;
            ("200 OK", "image/png", bytes)
        }
        _ => ("404 Not Found", "text/plain", b"Not found\n".to_vec()),
    };
    write!(stream, "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n", body.len())?;
    stream.write_all(&body)
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let (host, port, http_port, vnc_port, width, height, stats_interval) = options()?;
    if width > u16::MAX as usize || height > u16::MAX as usize {
        return Err("canvas dimensions must fit the VNC protocol".into());
    }
    let canvas = CanvasState::new(Canvas::new(width, height)?);
    let tcp = TcpListener::bind((host.as_str(), port))?;
    let actual_port = tcp.local_addr()?.port();
    let udp = UdpSocket::bind((host.as_str(), actual_port))?;
    let viewer = TcpListener::bind((host.as_str(), http_port))?;
    let vnc_listener = TcpListener::bind((host.as_str(), vnc_port))?;
    eprintln!(
        "TCP and UDP: {}; viewer: http://{}/; VNC: {}",
        tcp.local_addr()?,
        viewer.local_addr()?,
        vnc_listener.local_addr()?
    );

    if let Some(interval) = stats_interval {
        let c = canvas.clone();
        thread::spawn(move || {
            let mut last_time = Instant::now();
            let mut last_blocks = c.stats().0;
            loop {
                thread::sleep(interval);
                let elapsed = last_time.elapsed().as_secs_f64();
                let (blocks, connections, pixels) = c.stats();
                let rate = blocks.saturating_sub(last_blocks) as f64 / elapsed;
                eprintln!("stats: bc1_blocks/s={rate:.1} connections={connections} pixels_painted={pixels}");
                last_blocks = blocks;
                last_time = Instant::now();
            }
        });
    }

    let udp_canvas = canvas.clone();
    thread::spawn(move || {
        let mut buf = vec![0; 65535];
        loop {
            match udp.recv_from(&mut buf) {
                Ok((n, _)) => {
                    let _ = apply_datagram(&udp_canvas, &buf[..n]);
                }
                Err(e) => eprintln!("UDP receive error: {e}"),
            }
        }
    });
    let vnc_canvas = canvas.clone();
    thread::spawn(move || {
        for stream in vnc_listener.incoming() {
            match stream {
                Ok(stream) => {
                    let c = vnc_canvas.clone();
                    thread::spawn(move || {
                        let _connection = c.connection();
                        let _ = vnc::serve(stream, c);
                    });
                }
                Err(e) => eprintln!("VNC accept error: {e}"),
            }
        }
    });
    let http_canvas = canvas.clone();
    thread::spawn(move || {
        for stream in viewer.incoming() {
            match stream {
                Ok(stream) => {
                    let c = http_canvas.clone();
                    thread::spawn(move || {
                        let _connection = c.connection();
                        let _ = http(stream, c, actual_port);
                    });
                }
                Err(e) => eprintln!("HTTP accept error: {e}"),
            }
        }
    });
    for stream in tcp.incoming() {
        match stream {
            Ok(mut stream) => {
                let c = canvas.clone();
                thread::spawn(move || {
                    let _connection = c.connection();
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
                    if let Ok(read_stream) = stream.try_clone() {
                        let _ = handle_tcp(&mut BufReader::new(read_stream), &mut stream, &c);
                    }
                });
            }
            Err(e) => eprintln!("TCP accept error: {e}"),
        }
    }
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("Error: {e}");
        std::process::exit(1);
    }
}
