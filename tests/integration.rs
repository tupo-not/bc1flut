use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

struct Server(Child);
fn bc1_message(x: usize, y: usize, width: usize, height: usize, data: &[u8]) -> Vec<u8> {
    [
        bc1flut::bc1_header(x, y, width, height).unwrap().as_slice(),
        data,
    ]
    .concat()
}
fn read_pixel(reader: &mut impl BufRead, x: usize, y: usize) -> [u8; 3] {
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let parts: Vec<_> = line.split_whitespace().collect();
    assert_eq!(parts.len(), 4);
    assert_eq!(parts[0], "PX");
    assert_eq!(parts[1].parse::<usize>().unwrap(), x);
    assert_eq!(parts[2].parse::<usize>().unwrap(), y);
    let rgb = u32::from_str_radix(parts[3], 16).unwrap();
    [(rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8]
}
fn websocket_frame(reader: &mut impl Read) -> (u8, Vec<u8>) {
    let mut h = [0; 2];
    reader.read_exact(&mut h).unwrap();
    assert_eq!(h[0] & 0x80, 0x80);
    assert_eq!(h[1] & 0x80, 0);
    let len = match h[1] {
        126 => {
            let mut b = [0; 2];
            reader.read_exact(&mut b).unwrap();
            u16::from_be_bytes(b) as usize
        }
        127 => {
            let mut b = [0; 8];
            reader.read_exact(&mut b).unwrap();
            u64::from_be_bytes(b) as usize
        }
        n => n as usize,
    };
    let mut payload = vec![0; len];
    reader.read_exact(&mut payload).unwrap();
    (h[0] & 15, payload)
}
fn websocket_frame_type(reader: &mut impl Read, target: u8) -> Vec<u8> {
    loop {
        let (opcode, payload) = websocket_frame(reader);
        if opcode == target {
            return payload;
        }
        assert_ne!(opcode, 8, "WebSocket closed");
    }
}
fn decode_web_patch(data: &[u8]) -> (Vec<u32>, Vec<u8>) {
    let read = |i: usize| u32::from_be_bytes(data[i..i + 4].try_into().unwrap());
    let header: Vec<u32> = (0..6).map(|i| read(i * 4)).collect();
    let (w, h) = (header[4] as usize, header[5] as usize);
    let count = w / 4 * (h / 4);
    let end = 24 + count * 8;
    let mut rgb = vec![0; w * h * 3];
    let mut apply = |index: usize, pixels: &[[u8; 3]; 16]| {
        for (p, pixel) in pixels.iter().enumerate() {
            let x = (index % (w / 4)) * 4 + p % 4;
            let y = (index / (w / 4)) * 4 + p / 4;
            rgb[(y * w + x) * 3..(y * w + x) * 3 + 3].copy_from_slice(pixel);
        }
    };
    for i in 0..count {
        apply(i, &bc1flut::decode_block(&data[24 + i * 8..32 + i * 8]));
    }
    let overrides = read(end) as usize;
    assert_eq!(data.len(), end + 4 + 52 * overrides);
    for i in 0..overrides {
        let offset = end + 4 + i * 52;
        let index = read(offset) as usize;
        assert!(index < count);
        let pixels = std::array::from_fn(|p| {
            data[offset + 4 + p * 3..offset + 7 + p * 3]
                .try_into()
                .unwrap()
        });
        apply(index, &pixels);
    }
    (header, rgb)
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn open_websocket(port: u16, path: &str) -> (TcpStream, BufReader<TcpStream>) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    write!(stream, "GET {path} HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n").unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut response = String::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" {
            break;
        }
        response.push_str(&line);
    }
    assert!(response.starts_with("HTTP/1.1 101"));
    (stream, reader)
}

fn send_ws(stream: &mut TcpStream, opcode: u8, fin: bool, data: &[u8]) {
    let mask = [1, 2, 3, 4];
    let mut frame = vec![opcode | if fin { 0x80 } else { 0 }];
    if data.len() < 126 {
        frame.push(0x80 | data.len() as u8);
    } else {
        assert!(data.len() <= u16::MAX as usize);
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(data.len() as u16).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    frame.extend(data.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    stream.write_all(&frame).unwrap();
}

#[test]
fn optional_stats_report_fractional_interval() {
    let port = free_port();
    let http = free_port();
    let vnc = free_port();
    let mut child = Command::new(env!("CARGO_BIN_EXE_bc1flut"))
        .args([
            "--port",
            &port.to_string(),
            "--http-port",
            &http.to_string(),
            "--vnc-port",
            &vnc.to_string(),
            "--width",
            "8",
            "--height",
            "8",
            "--stats",
            "0.05",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = child.stderr.take().unwrap();
    let _server = Server(child);
    let (sender, receiver) = std::sync::mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stderr).lines() {
            if let Ok(line) = line {
                if sender.send(line).is_err() {
                    break;
                }
            } else {
                break;
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut bc1 = loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(stream) => break stream,
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Err(e) => panic!("server did not start: {e}"),
        }
    };
    bc1.write_all(&bc1_message(0, 0, 4, 4, &[0; 8])).unwrap();
    let mut px = TcpStream::connect(("127.0.0.1", port)).unwrap();
    px.write_all(b"PX 1 1 FF0000\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let line = receiver
            .recv_timeout(remaining)
            .expect("no matching stats printed");
        if line.starts_with("stats: ") && line.contains("pixels_painted=17") {
            assert!(line.contains("bc1_blocks/s="));
            assert!(line.contains("connections="));
            break;
        }
    }
    for invalid in ["0", "-1", "NaN", "inf", "0.00000000001"] {
        let output = Command::new(env!("CARGO_BIN_EXE_bc1flut"))
            .args(["--stats", invalid])
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "accepted invalid interval {invalid}"
        );
    }
}

#[test]
fn change_feed_reports_each_block_and_pixel() {
    let port = free_port();
    let http = free_port();
    let vnc = free_port();
    let _server = Server(
        Command::new(env!("CARGO_BIN_EXE_bc1flut"))
            .args([
                "--port",
                &port.to_string(),
                "--http-port",
                &http.to_string(),
                "--vnc-port",
                &vnc.to_string(),
                "--width",
                "32",
                "--height",
                "8",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let stream = loop {
        match TcpStream::connect(("127.0.0.1", http)) {
            Ok(stream) => break stream,
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Err(e) => panic!("server did not start: {e}"),
        }
    };
    drop(stream);
    let (mut ws, mut ws_reader) = open_websocket(http, "/changes");
    let (mut bc1, mut bc1_reader) = open_websocket(http, "/draw");
    send_ws(&mut bc1, 1, true, b"SIZE");
    assert_eq!(
        websocket_frame(&mut bc1_reader),
        (1, b"SIZE 32 8\n".to_vec())
    );
    // An unchanged block is still an accepted drawing request.
    let command = bc1_message(0, 4, 8, 4, &[0; 16]);
    send_ws(&mut bc1, 2, false, &command[..5]);
    send_ws(&mut bc1, 9, true, b"x");
    assert_eq!(websocket_frame(&mut bc1_reader), (10, b"x".to_vec()));
    send_ws(&mut bc1, 0, true, &command[5..]);
    assert_eq!(
        websocket_frame(&mut ws_reader),
        (2, vec![1, 0, 0, 0, 4, 1, 0, 4, 0, 4])
    );
    let large = bc1_message(0, 0, 32, 8, &[0; 128]);
    send_ws(&mut bc1, 2, true, &large);
    let (kind, records) = websocket_frame(&mut ws_reader);
    assert_eq!(kind, 2);
    assert_eq!(records.len(), 80);
    assert_eq!(&records[..5], &[1, 0, 0, 0, 0]);
    assert_eq!(&records[75..], &[1, 0, 28, 0, 4]);
    send_ws(&mut bc1, 1, true, b"SIZE\n");
    assert_eq!(
        websocket_frame(&mut bc1_reader),
        (1, b"SIZE 32 8\n".to_vec())
    );
    let (mut px, mut px_reader) = open_websocket(http, "/draw");
    send_ws(&mut px, 1, true, b"PX 3 2 123456");
    assert_eq!(websocket_frame(&mut ws_reader), (2, vec![2, 0, 3, 0, 2]));
    let mut query = TcpStream::connect(("127.0.0.1", port)).unwrap();
    query.write_all(b"PX 3 2\n").unwrap();
    let mut query_reader = BufReader::new(query);
    assert_eq!(read_pixel(&mut query_reader, 3, 2), [0x12, 0x34, 0x56]);
    send_ws(&mut px, 2, true, &command);
    assert_eq!(
        websocket_frame(&mut px_reader),
        (8, 1008u16.to_be_bytes().to_vec())
    );
    send_ws(&mut bc1, 1, true, b"PX 1 1 FF0000");
    assert_eq!(
        websocket_frame(&mut bc1_reader),
        (8, 1008u16.to_be_bytes().to_vec())
    );
    let (mut malformed, mut malformed_reader) = open_websocket(http, "/draw");
    send_ws(&mut malformed, 2, true, &[1, 0, 0]);
    assert_eq!(
        websocket_frame(&mut malformed_reader),
        (8, 1008u16.to_be_bytes().to_vec())
    );
    ws.write_all(&[0x89, 0x81, 1, 2, 3, 4, b'x' ^ 1]).unwrap();
    assert_eq!(websocket_frame(&mut ws_reader), (10, b"x".to_vec()));
    let mut plain = TcpStream::connect(("127.0.0.1", http)).unwrap();
    plain
        .write_all(b"GET /changes HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    plain.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 400"));
    let mut old = TcpStream::connect(("127.0.0.1", http)).unwrap();
    old.write_all(b"GET /changes/ws HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    old.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 404"));
}

#[test]
fn server_tcp_udp_http() {
    let port = free_port();
    let http = free_port();
    let vnc = free_port();
    let _server = Server(
        Command::new(env!("CARGO_BIN_EXE_bc1flut"))
            .args([
                "--port",
                &port.to_string(),
                "--http-port",
                &http.to_string(),
                "--vnc-port",
                &vnc.to_string(),
                "--width",
                "8",
                "--height",
                "8",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut tcp = loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(s) => break s,
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Err(e) => panic!("server did not start: {e}"),
        }
    };
    tcp.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut reader = BufReader::new(tcp.try_clone().unwrap());
    tcp.write_all(b"SIZE\n").unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, "SIZE 8 8\n");

    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    udp.send_to(&bc1_message(4, 4, 4, 4, b"12345678"), ("127.0.0.1", port))
        .unwrap();
    loop {
        tcp.write_all(b"PX 4 4\n").unwrap();
        if read_pixel(&mut reader, 4, 4) == bc1flut::decode_block(b"12345678")[0] {
            break;
        }
        assert!(Instant::now() < deadline, "UDP draw not received");
        thread::sleep(Duration::from_millis(10));
    }
    let mut web = TcpStream::connect(("127.0.0.1", http)).unwrap();
    web.write_all(b"GET /canvas.png HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    let mut response = Vec::new();
    web.read_to_end(&mut response).unwrap();
    assert!(response.starts_with(b"HTTP/1.1 200 OK"));
    assert!(response.windows(8).any(|w| w == b"\x89PNG\r\n\x1a\n"));
    let mut page = TcpStream::connect(("127.0.0.1", http)).unwrap();
    page.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    let mut html = String::new();
    page.read_to_string(&mut html).unwrap();
    assert!(
        html.contains("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">")
    );
    assert!(html.contains("HOW IT WORKS"));
    assert!(html.contains("<code>/changes</code>"));
    assert!(html.contains("<code>/draw</code>"));
    assert!(html.contains("id=\"zoom-in\""));
    assert!(html.contains("id=\"zoom-out\""));
    assert!(html.contains("id=\"zoom-fit\""));
    assert!(html.contains("printf 'PX 10 10 FF0000\\n' | nc "));
    assert!(!html.contains("__PORT__"));

    let mut ws = TcpStream::connect(("127.0.0.1", http)).unwrap();
    ws.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    ws
        .write_all(b"GET /ws HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: keep-alive, Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n")
        .unwrap();
    let mut ws_reader = BufReader::new(ws.try_clone().unwrap());
    let mut headers = String::new();
    loop {
        let mut h = String::new();
        ws_reader.read_line(&mut h).unwrap();
        if h == "\r\n" {
            break;
        }
        headers.push_str(&h);
    }
    assert!(headers.starts_with("HTTP/1.1 101"));
    assert!(headers.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));
    let (opcode, initial) = websocket_frame(&mut ws_reader);
    assert_eq!(opcode, 2);
    assert_eq!(decode_web_patch(&initial).0, [8, 8, 0, 0, 8, 8]);
    let message = bc1_message(0, 0, 4, 4, b"abcdefgh");
    tcp.write_all(&message[..3]).unwrap();
    tcp.write_all(&message[3..]).unwrap();
    let event = websocket_frame_type(&mut ws_reader, 2);
    let (header, pixels) = decode_web_patch(&event);
    assert_eq!(header, [8, 8, 0, 0, 4, 4]);
    assert_eq!(&pixels[..3], &bc1flut::decode_block(b"abcdefgh")[0]);
    ws.write_all(&[0x89, 0x82, 1, 2, 3, 4, b'h' ^ 1, b'i' ^ 2])
        .unwrap();
    assert_eq!(websocket_frame_type(&mut ws_reader, 10), b"hi".to_vec());
    let mut px = TcpStream::connect(("127.0.0.1", port)).unwrap();
    px.write_all(b"PX 3 3 123456\n").unwrap();
    let px_event = websocket_frame_type(&mut ws_reader, 2);
    let (header, px_patch) = decode_web_patch(&px_event);
    assert_eq!(header, [8, 8, 0, 0, 4, 4]);
    assert_eq!(&px_patch[45..48], &[0x12, 0x34, 0x56]);
    loop {
        let stats = String::from_utf8(websocket_frame_type(&mut ws_reader, 1)).unwrap();
        assert!(stats.contains("\"blocks_per_second\":"));
        assert!(stats.contains("\"connections\":"));
        if stats.contains("\"painted_pixels\":33") {
            break;
        }
    }
    drop(px);

    let mut rfb = TcpStream::connect(("127.0.0.1", vnc)).unwrap();
    rfb.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut protocol = [0; 12];
    rfb.read_exact(&mut protocol).unwrap();
    assert_eq!(&protocol, b"RFB 003.008\n");
    rfb.write_all(b"RFB 003.008\n").unwrap();
    let mut security = [0; 2];
    rfb.read_exact(&mut security).unwrap();
    assert_eq!(security, [1, 1]);
    rfb.write_all(&[1]).unwrap();
    let mut result = [0; 4];
    rfb.read_exact(&mut result).unwrap();
    assert_eq!(result, [0; 4]);
    rfb.write_all(&[1]).unwrap();
    let mut init = [0; 24];
    rfb.read_exact(&mut init).unwrap();
    assert_eq!(&init[..4], &[0, 8, 0, 8]);
    let mut name = vec![0; u32::from_be_bytes(init[20..24].try_into().unwrap()) as usize];
    rfb.read_exact(&mut name).unwrap();
    rfb.write_all(&[3, 0, 0, 0, 0, 0, 0, 1, 0, 1]).unwrap();
    let mut update = [0; 20];
    rfb.read_exact(&mut update).unwrap();
    assert_eq!(
        &update[..16],
        &[0, 0, 0, 1, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0]
    );
    let rgb = bc1flut::decode_block(b"abcdefgh")[0];
    assert_eq!(&update[16..], &[rgb[2], rgb[1], rgb[0], 0]);
    // A pending incremental request must wake when the canvas changes.
    rfb.write_all(&[3, 1, 0, 0, 0, 0, 0, 1, 0, 1]).unwrap();
    tcp.write_all(&bc1_message(0, 0, 4, 4, b"12345678"))
        .unwrap();
    rfb.read_exact(&mut update).unwrap();
    let rgb = bc1flut::decode_block(b"12345678")[0];
    assert_eq!(&update[16..], &[rgb[2], rgb[1], rgb[0], 0]);

    let path = std::env::temp_dir().join(format!("bc1flut-test-{}.png", std::process::id()));
    image::RgbImage::from_pixel(7, 3, image::Rgb([255, 0, 0]))
        .save(&path)
        .unwrap();
    for mode in ["tcp", "udp", "ws"] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_bc1client"));
        if mode == "udp" {
            cmd.arg("--udp").arg("--image").arg(&path).args([
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--x",
                "0",
                "--y",
                "0",
                "--interval-ms",
                "20",
                "--batch-blocks",
                "2",
                "--send-delay-ms",
                "1",
            ]);
        } else if mode == "ws" {
            cmd.arg("--image").arg(&path).args([
                "--host",
                &format!("ws://127.0.0.1:{http}"),
                "--batch-blocks",
                "2",
                "--send-delay-ms",
                "1",
            ]);
        } else {
            cmd.arg(&path)
                .args(["127.0.0.1", &port.to_string(), "0", "0", "20"]);
        }
        let client = Server(
            cmd.stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            tcp.write_all(b"PX 0 0\n").unwrap();
            if read_pixel(&mut reader, 0, 0) == [255, 0, 0] {
                break;
            }
            assert!(Instant::now() < deadline, "{mode} client did not draw");
            thread::sleep(Duration::from_millis(10));
        }
        loop {
            tcp.write_all(b"PX 4 0\n").unwrap();
            if read_pixel(&mut reader, 4, 0) == [255, 0, 0] {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{mode} client did not draw second block"
            );
            thread::sleep(Duration::from_millis(10));
        }
        drop(client);
        tcp.write_all(&bc1_message(0, 0, 8, 4, &[0; 16])).unwrap();
        // A SIZE query acts as a barrier ensuring the reset has been applied.
        tcp.write_all(b"SIZE\n").unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line, "SIZE 8 8\n");
    }
    // A 7-pixel-wide image at x=4 is clipped to the final canvas block.
    let clipped = Server(
        Command::new(env!("CARGO_BIN_EXE_bc1client"))
            .arg("--image")
            .arg(&path)
            .args([
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--x",
                "4",
                "--y",
                "4",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        tcp.write_all(b"PX 4 4\n").unwrap();
        if read_pixel(&mut reader, 4, 4) == [255, 0, 0] {
            break;
        }
        assert!(Instant::now() < deadline, "clipped client did not draw");
        thread::sleep(Duration::from_millis(10));
    }
    drop(clipped);
    for mode in ["tcp", "ws"] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_bc1client"));
        command.arg("--image").arg(&path);
        if mode == "ws" {
            command.arg(format!("ws://127.0.0.1:{http}"));
        } else {
            command.args(["--port", &port.to_string()]);
        }
        let mut oneshot = command
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = oneshot.try_wait().unwrap() {
                assert!(status.success(), "{mode} one-shot failed");
                break;
            }
            if Instant::now() >= deadline {
                let _ = oneshot.kill();
                let _ = oneshot.wait();
                panic!("{mode} one-shot client did not exit");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
    for mode in ["tcp", "ws"] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_bc1client"));
        command
            .arg("--image")
            .arg(&path)
            .args(["--loop", "--interval-ms", "20"]);
        if mode == "ws" {
            command.args(["--host", &format!("ws://127.0.0.1:{http}/draw")]);
        } else {
            command.args(["--port", &port.to_string()]);
        }
        let looping = Server(
            command
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        for _ in 0..2 {
            tcp.write_all(&bc1_message(0, 0, 4, 4, &[0; 8])).unwrap();
            tcp.write_all(b"SIZE\n").unwrap();
            line.clear();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line, "SIZE 8 8\n");
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                tcp.write_all(b"PX 0 0\n").unwrap();
                if read_pixel(&mut reader, 0, 0) == [255, 0, 0] {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "{mode} looping client did not redraw"
                );
                thread::sleep(Duration::from_millis(10));
            }
        }
        drop(looping);
    }
    std::fs::remove_file(path).unwrap();
}
