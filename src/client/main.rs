use bc1flut::{bc1_header, encode_block};
use std::env;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpStream, UdpSocket};
use std::thread;
use std::time::Duration;

const USAGE: &str = "\
Usage: bc1client [OPTIONS] [image.png [host [port [x [y [interval_ms]]]]]

Options:
  --image PATH       PNG image to send
  --host HOST        TCP/UDP host or ws://HOST[:PORT] (default: 127.0.0.1)
  --port PORT        TCP/UDP server port (default: 1337)
  --x X              Horizontal position, multiple of 4 (default: 0)
  --y Y              Vertical position, multiple of 4 (default: 0)
  --interval-ms MS   Delay between image sends when looping (default: 100)
  --batch-blocks N   Maximum adjacent blocks per command, 1–128 (default: 16)
  --send-delay-ms MS Delay between commands; fractions allowed (default: 0)
  --resize WxH       Resize to exact pixel dimensions before drawing
  --fit              Scale down to fit available canvas, preserving aspect ratio
  --loop             Repeat the image continuously (default: send once)
  --udp              Send drawing commands over UDP (default: TCP)
  --help             Show this help

Value options accept --name value or --name=value. Positional arguments remain
supported, but cannot duplicate the corresponding named option.";

#[derive(Debug)]
struct Options {
    image: String,
    host: String,
    port: u16,
    x: u32,
    y: u32,
    interval: u64,
    batch_blocks: u32,
    send_delay: Duration,
    udp: bool,
    ws_target: Option<WebSocketTarget>,
    resize: Option<(u32, u32)>,
    fit: bool,
    repeat: bool,
}

#[derive(Debug)]
struct WebSocketTarget {
    host: String,
    port: u16,
    url: String,
}

fn websocket_target(input: &str) -> Result<Option<WebSocketTarget>, String> {
    if !input.starts_with("ws://") {
        if input.contains("://") {
            return Err("only ws:// URLs are supported".into());
        }
        return Ok(None);
    }
    let uri: tungstenite::http::Uri = input.parse().map_err(|_| "invalid WebSocket URL")?;
    let authority = uri.authority().ok_or("WebSocket URL needs a host")?;
    if authority.as_str().contains('@') || authority.host().is_empty() {
        return Err("invalid WebSocket host".into());
    }
    if uri.query().is_some() || !matches!(uri.path(), "" | "/" | "/draw") {
        return Err("WebSocket URL path must be / or /draw, without a query".into());
    }
    let raw_authority = authority.as_str();
    let port_text = if raw_authority.starts_with('[') {
        let (_, suffix) = raw_authority
            .split_once(']')
            .ok_or("invalid WebSocket host")?;
        if suffix.is_empty() {
            None
        } else {
            Some(suffix.strip_prefix(':').ok_or("invalid WebSocket port")?)
        }
    } else {
        raw_authority.split_once(':').map(|(_, port)| port)
    };
    let port = match port_text {
        Some(p) => p.parse::<u16>().map_err(|_| "invalid WebSocket port")?,
        None => 80,
    };
    if port == 0 {
        return Err("WebSocket port must be nonzero".into());
    }
    let host = authority
        .host()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    Ok(Some(WebSocketTarget {
        host,
        port,
        url: format!("ws://{authority}/draw"),
    }))
}

fn parse_options(args: impl IntoIterator<Item = String>) -> Result<Option<Options>, String> {
    let mut udp = false;
    let mut fit = false;
    let mut repeat = false;
    let mut positional = Vec::new();
    let mut named: [Option<String>; 9] = Default::default();
    let mut args = args.into_iter();
    let mut positional_only = false;
    while let Some(arg) = args.next() {
        if positional_only {
            positional.push(arg);
            continue;
        }
        if arg == "--" {
            positional_only = true;
            continue;
        }
        if arg == "--udp" {
            udp = true;
        } else if arg == "--fit" {
            fit = true;
        } else if arg == "--loop" {
            repeat = true;
        } else if arg == "--help" {
            return Ok(None);
        } else if arg.starts_with("--") {
            let (name, inline) = arg
                .split_once('=')
                .map_or((arg.as_str(), None), |(n, v)| (n, Some(v)));
            let index = match name {
                "--image" => 0,
                "--host" => 1,
                "--port" => 2,
                "--x" => 3,
                "--y" => 4,
                "--interval-ms" => 5,
                "--batch-blocks" => 6,
                "--send-delay-ms" => 7,
                "--resize" => 8,
                _ => return Err(format!("unknown option: {name}")),
            };
            let value = match inline {
                Some(v) => v.to_string(),
                None => args
                    .next()
                    .filter(|v| !v.starts_with("--"))
                    .ok_or_else(|| format!("missing value for {name}"))?,
            };
            if value.is_empty() {
                return Err(format!("missing value for {name}"));
            }
            if named[index].replace(value).is_some() {
                return Err(format!("option {name} specified more than once"));
            }
        } else {
            positional.push(arg);
        }
    }
    if let Some(index) = positional
        .iter()
        .position(|s| s.starts_with("ws://") || s.starts_with("wss://"))
    {
        let url = positional.remove(index);
        if named[1].replace(url).is_some() {
            return Err("WebSocket URL duplicates --host".into());
        }
    }
    if positional.len() > 6 {
        return Err("too many positional arguments".into());
    }
    for (index, value) in positional.into_iter().enumerate() {
        if named[index].replace(value).is_some() {
            return Err(format!(
                "positional argument {} duplicates a named option",
                index + 1
            ));
        }
    }
    let [image, host, port, x, y, interval, batch_blocks, send_delay, resize] = named;
    let image = image.ok_or("missing image; use --image PATH or provide a positional image")?;
    let host = host.unwrap_or_else(|| "127.0.0.1".into());
    let ws_target = websocket_target(&host)?;
    if ws_target.is_some() && udp {
        return Err("--udp cannot be used with a WebSocket URL".into());
    }
    if ws_target.is_some() && port.is_some() {
        return Err("specify the WebSocket port in the URL, not --port".into());
    }
    let port: u16 = port
        .as_deref()
        .unwrap_or("1337")
        .parse()
        .map_err(|_| "invalid port")?;
    if port == 0 {
        return Err("port must be nonzero".into());
    }
    let x: u32 = x
        .as_deref()
        .unwrap_or("0")
        .parse()
        .map_err(|_| "invalid x")?;
    let y: u32 = y
        .as_deref()
        .unwrap_or("0")
        .parse()
        .map_err(|_| "invalid y")?;
    let interval: u64 = interval
        .as_deref()
        .unwrap_or("100")
        .parse()
        .map_err(|_| "invalid interval")?;
    let batch_blocks: u32 = batch_blocks
        .as_deref()
        .unwrap_or("16")
        .parse()
        .map_err(|_| "invalid batch size")?;
    if !(1..=128).contains(&batch_blocks) {
        return Err("batch size must be between 1 and 128 blocks".into());
    }
    let send_delay_ms: f64 = send_delay
        .as_deref()
        .unwrap_or("0")
        .parse()
        .map_err(|_| "invalid send delay")?;
    let send_delay = Duration::try_from_secs_f64(send_delay_ms / 1000.0)
        .map_err(|_| "send delay must be finite, nonnegative, and in range")?;
    let resize = resize
        .map(|value| {
            let (w, h) = value.split_once('x').ok_or("resize must be WIDTHxHEIGHT")?;
            let w: u32 = w.parse().map_err(|_| "invalid resize width")?;
            let h: u32 = h.parse().map_err(|_| "invalid resize height")?;
            if w == 0 || h == 0 {
                return Err("resize dimensions must be positive");
            }
            Ok((w, h))
        })
        .transpose()?;
    if !x.is_multiple_of(4) || !y.is_multiple_of(4) {
        return Err("x and y must be multiples of four".into());
    }
    Ok(Some(Options {
        image,
        host,
        port,
        x,
        y,
        interval,
        batch_blocks,
        send_delay,
        udp,
        ws_target,
        resize,
        fit,
        repeat,
    }))
}

fn prepare_image(
    mut image: image::RgbImage,
    resize: Option<(u32, u32)>,
    fit: bool,
    available_width: u32,
    available_height: u32,
) -> image::RgbImage {
    use image::imageops::{crop_imm, resize as resize_image, FilterType};
    if let Some((w, h)) = resize {
        image = resize_image(&image, w, h, FilterType::Lanczos3);
    }
    let (w, h) = image.dimensions();
    if fit && (w > available_width || h > available_height) {
        let (new_w, new_h) =
            if (available_width as u64) * (h as u64) <= (available_height as u64) * (w as u64) {
                (
                    available_width,
                    ((h as u64 * available_width as u64) / w as u64).max(1) as u32,
                )
            } else {
                (
                    ((w as u64 * available_height as u64) / h as u64).max(1) as u32,
                    available_height,
                )
            };
        image = resize_image(&image, new_w, new_h, FilterType::Lanczos3);
    }
    let (w, h) = image.dimensions();
    if w > available_width || h > available_height {
        image = crop_imm(
            &image,
            0,
            0,
            w.min(available_width),
            h.min(available_height),
        )
        .to_image();
    }
    image
}

fn encode_messages(image: &image::RgbImage, x: u32, y: u32, batch_blocks: u32) -> Vec<Vec<u8>> {
    let (width, height) = image.dimensions();
    let columns = width.div_ceil(4);
    let mut messages = Vec::new();
    for by in 0..height.div_ceil(4) {
        let mut bx = 0;
        while bx < columns {
            let count = batch_blocks.min(columns - bx);
            let mut message = bc1_header(
                x as usize + bx as usize * 4,
                y as usize + by as usize * 4,
                count as usize * 4,
                4,
            )
            .expect("validated canvas dimensions")
            .to_vec();
            for block_x in bx..bx + count {
                let mut pixels = [[0u8; 3]; 16];
                for py in 0..4 {
                    for px in 0..4 {
                        pixels[(py * 4 + px) as usize] = image
                            .get_pixel(
                                (block_x * 4 + px).min(width - 1),
                                (by * 4 + py).min(height - 1),
                            )
                            .0;
                    }
                }
                message.extend_from_slice(&encode_block(&pixels));
            }
            messages.push(message);
            bx += count;
        }
    }
    messages
}

enum Transport {
    Tcp(TcpStream),
    Udp(UdpSocket),
    WebSocket(Box<tungstenite::WebSocket<TcpStream>>),
}
impl Transport {
    fn send(&mut self, message: &[u8]) -> Result<(), Box<dyn std::error::Error>> {
        match self {
            Self::Tcp(stream) => stream.write_all(message)?,
            Self::Udp(socket) => {
                if socket.send(message)? != message.len() {
                    return Err("partial UDP send".into());
                }
            }
            Self::WebSocket(socket) => {
                socket.send(tungstenite::Message::Binary(message.to_vec().into()))?
            }
        }
        Ok(())
    }
    fn name(&self) -> &'static str {
        match self {
            Self::Tcp(_) => "TCP",
            Self::Udp(_) => "UDP",
            Self::WebSocket(_) => "WebSocket",
        }
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let Some(Options {
        image,
        host,
        port,
        x,
        y,
        interval,
        batch_blocks,
        send_delay,
        udp,
        ws_target,
        resize,
        fit,
        repeat,
    }) = parse_options(env::args().skip(1))?
    else {
        println!("{USAGE}");
        return Ok(());
    };
    let image = image::open(&image)?.to_rgb8();
    let (width, height) = image.dimensions();
    if width == 0 || height == 0 {
        return Err("empty image".into());
    }
    let (mut transport, response) = if let Some(target) = ws_target {
        let stream = TcpStream::connect((target.host.as_str(), target.port))?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        let (mut socket, _) = tungstenite::client(target.url, stream)?;
        socket.send(tungstenite::Message::Text("SIZE\n".into()))?;
        let response = loop {
            match socket.read()? {
                tungstenite::Message::Text(text) => break text.to_string(),
                tungstenite::Message::Ping(_) => socket.flush()?,
                tungstenite::Message::Pong(_) => {}
                _ => return Err("invalid WebSocket SIZE response".into()),
            }
        };
        (Transport::WebSocket(Box::new(socket)), response)
    } else {
        let mut tcp = TcpStream::connect((host.as_str(), port))?;
        tcp.set_read_timeout(Some(Duration::from_secs(30)))?;
        tcp.set_nodelay(true)?;
        tcp.write_all(b"SIZE\n")?;
        let mut response = String::new();
        BufReader::new(tcp.try_clone()?).read_line(&mut response)?;
        let transport = if udp {
            let remote = tcp.peer_addr()?;
            let socket = UdpSocket::bind(if remote.is_ipv4() {
                "0.0.0.0:0"
            } else {
                "[::]:0"
            })?;
            socket.connect(remote)?;
            Transport::Udp(socket)
        } else {
            Transport::Tcp(tcp)
        };
        (transport, response)
    };
    let fields: Vec<_> = response.split_whitespace().collect();
    if fields.len() != 3 || fields[0] != "SIZE" {
        return Err("invalid SIZE response".into());
    }
    let (cw, ch): (u64, u64) = (fields[1].parse()?, fields[2].parse()?);
    if cw == 0
        || ch == 0
        || cw > u16::MAX as u64
        || ch > u16::MAX as u64
        || cw % 4 != 0
        || ch % 4 != 0
    {
        return Err("invalid canvas dimensions".into());
    }
    if x as u64 >= cw || y as u64 >= ch {
        eprintln!("Image is entirely outside the canvas; nothing to send.");
        return Ok(());
    }
    let available_width = (cw - x as u64).min(u32::MAX as u64 - 3) as u32;
    let available_height = (ch - y as u64).min(u32::MAX as u64 - 3) as u32;
    let image = prepare_image(image, resize, fit, available_width, available_height);
    let messages = encode_messages(&image, x, y, batch_blocks);
    eprintln!(
        "Sending {} commands over {}{}.",
        messages.len(),
        transport.name(),
        if repeat {
            " repeatedly; Ctrl-C to stop"
        } else {
            " once"
        }
    );
    loop {
        for (index, message) in messages.iter().enumerate() {
            if index > 0 && !send_delay.is_zero() {
                thread::sleep(send_delay);
            }
            transport.send(message)?;
        }
        if !repeat {
            if let Transport::WebSocket(socket) = &mut transport {
                socket.close(None)?;
            }
            return Ok(());
        }
        thread::sleep(Duration::from_millis(interval));
    }
}

fn main() {
    if let Err(e) = run() {
        eprintln!("Error: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse(args: &[&str]) -> Result<Option<Options>, String> {
        parse_options(args.iter().map(|s| s.to_string()))
    }
    #[test]
    fn named_options_and_defaults() {
        let o = parse(&[
            "--image=picture.png",
            "--host",
            "example.org",
            "--port=42",
            "--x",
            "4",
            "--y=8",
            "--interval-ms",
            "10",
            "--batch-blocks",
            "8",
            "--send-delay-ms",
            "5",
            "--udp",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(
            (
                o.image.as_str(),
                o.host.as_str(),
                o.port,
                o.x,
                o.y,
                o.interval,
                o.udp
            ),
            ("picture.png", "example.org", 42, 4, 8, 10, true)
        );
        assert_eq!(
            (o.batch_blocks, o.send_delay),
            (8, Duration::from_millis(5))
        );
        let o = parse(&["picture.png", "--host", "localhost"])
            .unwrap()
            .unwrap();
        assert_eq!(
            (o.host.as_str(), o.port, o.interval),
            ("localhost", 1337, 100)
        );
        assert_eq!(o.batch_blocks, 16);
        assert!(!o.repeat);
        assert!(o.ws_target.is_none());
        assert!(parse(&["picture.png", "--loop"]).unwrap().unwrap().repeat);
        let o = parse(&["--image", "picture.png", "ws://example.org:9000"])
            .unwrap()
            .unwrap();
        let target = o.ws_target.unwrap();
        assert_eq!(
            (target.host.as_str(), target.port, target.url.as_str()),
            ("example.org", 9000, "ws://example.org:9000/draw")
        );
        let target = parse(&["picture.png", "--host", "ws://[::1]"])
            .unwrap()
            .unwrap()
            .ws_target
            .unwrap();
        assert_eq!((target.host.as_str(), target.port), ("::1", 80));
    }
    #[test]
    fn invalid_options() {
        assert!(parse(&["--image", "a.png", "--host"]).is_err());
        assert!(parse(&["a.png", "--port", "0"]).is_err());
        assert!(parse(&["a.png", "--x", "3"]).is_err());
        assert!(parse(&["a.png", "--image", "b.png"]).is_err());
        assert!(parse(&["a.png", "--host", "x", "--host", "y"]).is_err());
        assert!(parse(&["a.png", "--bad"]).is_err());
        assert!(parse(&["a.png", "--udp", "--host", "ws://example.org"]).is_err());
        assert!(parse(&["a.png", "--host", "ws://example.org", "--port", "9"]).is_err());
        assert!(parse(&["a.png", "--host", "ws://example.org:0"]).is_err());
        assert!(parse(&["a.png", "--host", "ws://example.org:99999"]).is_err());
        assert!(parse(&["a.png", "--host", "ws://example.org/other"]).is_err());
        assert!(parse(&["a.png", "--host", "wss://example.org"]).is_err());
        assert!(parse(&["a.png", "--ws"]).is_err());
        assert!(parse(&["a.png", "--batch-blocks", "0"]).is_err());
        assert!(parse(&["a.png", "--batch-blocks", "129"]).is_err());
        assert!(parse(&["a.png", "--send-delay-ms", "-1"]).is_err());
        assert!(parse(&["a.png", "--send-delay-ms", "NaN"]).is_err());
        assert!(parse(&["a.png", "--resize", "0x10"]).is_err());
        assert!(parse(&["a.png", "--resize", "bad"]).is_err());
        let resized = parse(&["a.png", "--resize=20x10", "--fit"])
            .unwrap()
            .unwrap();
        assert_eq!(resized.resize, Some((20, 10)));
        assert!(resized.fit);
        assert_eq!(
            parse(&["a.png", "--send-delay-ms", "0.5"])
                .unwrap()
                .unwrap()
                .send_delay,
            Duration::from_micros(500)
        );
        assert!(parse(&["--help"]).unwrap().is_none());
    }
    #[test]
    fn batching_respects_rows_and_padding() {
        let image = image::RgbImage::from_pixel(9, 5, image::Rgb([255, 0, 0]));
        let messages = encode_messages(&image, 4, 8, 2);
        assert_eq!(messages.len(), 4);
        for (message, header, count) in [
            (&messages[0], (4, 8, 8, 4), 2),
            (&messages[1], (12, 8, 4, 4), 1),
            (&messages[2], (4, 12, 8, 4), 2),
            (&messages[3], (12, 12, 4, 4), 1),
        ] {
            assert_eq!(bc1flut::parse_bc1_header(&message[..9]), Some(header));
            assert_eq!(message.len(), 9 + count * 8);
            for block in message[9..].as_chunks::<8>().0 {
                assert_eq!(bc1flut::decode_block(block), [[255, 0, 0]; 16]);
            }
        }
        assert_eq!(encode_messages(&image, 0, 0, 1).len(), 6);
    }
    #[test]
    fn resize_fit_and_clip() {
        let image = image::RgbImage::from_pixel(20, 10, image::Rgb([1, 2, 3]));
        assert_eq!(
            prepare_image(image.clone(), None, false, 8, 8).dimensions(),
            (8, 8)
        );
        assert_eq!(
            prepare_image(image.clone(), None, true, 8, 8).dimensions(),
            (8, 4)
        );
        assert_eq!(
            prepare_image(image.clone(), Some((4, 6)), false, 8, 8).dimensions(),
            (4, 6)
        );
        assert_eq!(
            prepare_image(image, Some((40, 20)), true, 8, 8).dimensions(),
            (8, 4)
        );
    }
}
