//! Minimal read-only RFB server with raw framebuffer encoding.
use bc1flut::SharedCanvas;
use std::io::{self, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

const DEFAULT_FORMAT: [u8; 16] = [32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0];

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}
fn read<const N: usize>(s: &mut TcpStream) -> io::Result<[u8; N]> {
    let mut b = [0; N];
    s.read_exact(&mut b)?;
    Ok(b)
}
fn u16be(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}

#[derive(Clone, Copy)]
struct PixelFormat {
    bytes: usize,
    big: bool,
    max: [u32; 3],
    shift: [u8; 3],
}
impl PixelFormat {
    fn parse(b: &[u8; 16]) -> io::Result<Self> {
        if ![8, 16, 32].contains(&b[0]) || b[1] == 0 || b[1] > b[0] || b[2] > 1 || b[3] != 1 {
            return Err(invalid("unsupported pixel format"));
        }
        let max = [
            u16be(&b[4..6]) as u32,
            u16be(&b[6..8]) as u32,
            u16be(&b[8..10]) as u32,
        ];
        let shift = [b[10], b[11], b[12]];
        let mut used = 0u64;
        for i in 0..3 {
            if max[i] == 0 || (max[i] & (max[i] + 1)) != 0 || shift[i] >= b[0] {
                return Err(invalid("invalid pixel format"));
            }
            let mask = (max[i] as u64) << shift[i];
            if mask >= (1u64 << b[0]) || used & mask != 0 {
                return Err(invalid("invalid pixel format"));
            }
            used |= mask;
        }
        Ok(Self {
            bytes: b[0] as usize / 8,
            big: b[2] != 0,
            max,
            shift,
        })
    }
    fn append(&self, pixel: &[u8], out: &mut Vec<u8>) {
        let mut value = 0u32;
        for (c, &channel) in pixel.iter().take(3).enumerate() {
            value |= ((channel as u32 * self.max[c] + 127) / 255) << self.shift[c];
        }
        let bytes = if self.big {
            value.to_be_bytes()
        } else {
            value.to_le_bytes()
        };
        if self.big {
            out.extend_from_slice(&bytes[4 - self.bytes..]);
        } else {
            out.extend_from_slice(&bytes[..self.bytes]);
        }
    }
}

pub fn serve(mut s: TcpStream, canvas: SharedCanvas) -> io::Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(120)))?;
    s.set_write_timeout(Some(Duration::from_secs(15)))?;
    s.write_all(b"RFB 003.008\n")?;
    let version = read::<12>(&mut s)?;
    let minor = match &version {
        b"RFB 003.003\n" => 3,
        b"RFB 003.007\n" => 7,
        b"RFB 003.008\n" => 8,
        _ => return Err(invalid("unsupported RFB version")),
    };
    if minor == 3 {
        s.write_all(&1u32.to_be_bytes())?;
    } else {
        s.write_all(&[1, 1])?;
        if read::<1>(&mut s)?[0] != 1 {
            return Err(invalid("unsupported security type"));
        }
        if minor >= 8 {
            s.write_all(&0u32.to_be_bytes())?;
        }
    }
    let _shared = read::<1>(&mut s)?;
    let (width, height) = {
        let c = canvas.lock().unwrap();
        (c.width, c.height)
    };
    let width = u16::try_from(width).map_err(|_| invalid("canvas too wide for VNC"))?;
    let height = u16::try_from(height).map_err(|_| invalid("canvas too high for VNC"))?;
    let name = b"BC1flut (read-only)";
    s.write_all(&width.to_be_bytes())?;
    s.write_all(&height.to_be_bytes())?;
    s.write_all(&DEFAULT_FORMAT)?;
    s.write_all(&(name.len() as u32).to_be_bytes())?;
    s.write_all(name)?;
    let mut format = PixelFormat::parse(&DEFAULT_FORMAT)?;
    let mut last_revision = None;
    loop {
        match read::<1>(&mut s)?[0] {
            0 => {
                let _padding = read::<3>(&mut s)?;
                format = PixelFormat::parse(&read::<16>(&mut s)?)?;
            }
            2 => {
                let h = read::<3>(&mut s)?;
                let count = u16be(&h[1..]) as usize;
                let mut encodings = vec![0; count * 4];
                s.read_exact(&mut encodings)?;
                // Raw encoding is mandatory in RFB, even if omitted from the list.
            }
            3 => {
                let req = read::<9>(&mut s)?;
                let x = u16be(&req[1..3]) as usize;
                let y = u16be(&req[3..5]) as usize;
                let w = u16be(&req[5..7]) as usize;
                let h = u16be(&req[7..9]) as usize;
                if w == 0 || h == 0 || x + w > width as usize || y + h > height as usize {
                    return Err(invalid("invalid update rectangle"));
                }
                let (revision, _, _, rgb) = canvas.snapshot_after(
                    if req[0] != 0 { last_revision } else { None },
                    Duration::from_secs(15),
                );
                last_revision = Some(revision);
                let mut reply = Vec::with_capacity(16 + w * h * format.bytes);
                reply.extend_from_slice(&[0, 0, 0, 1]);
                for v in [x as u16, y as u16, w as u16, h as u16] {
                    reply.extend_from_slice(&v.to_be_bytes());
                }
                reply.extend_from_slice(&0i32.to_be_bytes());
                for row in y..y + h {
                    for col in x..x + w {
                        let i = (row * width as usize + col) * 3;
                        format.append(&rgb[i..i + 3], &mut reply);
                    }
                }
                s.write_all(&reply)?;
            }
            4 => {
                let _ = read::<7>(&mut s)?;
            } // Keyboard input is ignored.
            5 => {
                let _ = read::<5>(&mut s)?;
            } // Pointer input is ignored.
            6 => {
                let header = read::<7>(&mut s)?;
                let len = u32::from_be_bytes(header[3..7].try_into().unwrap()) as usize;
                if len > 1024 * 1024 {
                    return Err(invalid("clipboard too large"));
                }
                if io::copy(&mut Read::by_ref(&mut s).take(len as u64), &mut io::sink())?
                    != len as u64
                {
                    return Err(io::Error::from(ErrorKind::UnexpectedEof));
                }
            }
            _ => return Err(invalid("unsupported client message")),
        }
    }
}
