use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, Read, Write};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, LockResult, Mutex, MutexGuard, Weak};
use std::time::Duration;

pub const MAX_BLOCKS: usize = 65536;
pub const MAX_LINE: usize = 256;
pub type SharedCanvas = Arc<CanvasState>;
const HISTORY_LIMIT: usize = 4096;
const CHANGE_QUEUE_CAPACITY: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawChange {
    Bc1 {
        sequence: u64,
        x: usize,
        y: usize,
        width: usize,
        height: usize,
    },
    Px {
        sequence: u64,
        x: usize,
        y: usize,
    },
}

#[derive(Default)]
struct ChangeListeners {
    next_id: u64,
    listeners: HashMap<u64, mpsc::SyncSender<DrawChange>>,
}

pub struct ChangeSubscription {
    state: Weak<CanvasState>,
    id: u64,
    pub after_sequence: u64,
    receiver: mpsc::Receiver<DrawChange>,
}

impl ChangeSubscription {
    pub fn recv_timeout(&self, timeout: Duration) -> Result<DrawChange, mpsc::RecvTimeoutError> {
        self.receiver.recv_timeout(timeout)
    }
}
impl Drop for ChangeSubscription {
    fn drop(&mut self) {
        if let Some(state) = self.state.upgrade() {
            let mut listeners = state.listeners.lock().unwrap();
            listeners.listeners.remove(&self.id);
            state
                .listener_count
                .store(listeners.listeners.len(), Ordering::Release);
        }
    }
}

pub struct CanvasPatch {
    pub revision: u64,
    pub canvas_width: usize,
    pub canvas_height: usize,
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
    /// Original BC1 blocks in row-major order.
    pub blocks: Vec<u8>,
    /// Exact RGB blocks for regions modified by PX, indexed within `blocks`.
    pub overrides: Vec<(u32, [[u8; 3]; 16])>,
}

struct Change {
    revision: u64,
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

pub struct CanvasState {
    canvas: Mutex<Canvas>,
    changed: Condvar,
    bc1_blocks: AtomicU64,
    painted_pixels: AtomicU64,
    connections: AtomicU64,
    listeners: Mutex<ChangeListeners>,
    listener_count: AtomicUsize,
}

pub struct ConnectionGuard(SharedCanvas);
impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.connections.fetch_sub(1, Ordering::Relaxed);
    }
}

impl CanvasState {
    pub fn new(canvas: Canvas) -> SharedCanvas {
        Arc::new(Self {
            canvas: Mutex::new(canvas),
            changed: Condvar::new(),
            bc1_blocks: AtomicU64::new(0),
            painted_pixels: AtomicU64::new(0),
            connections: AtomicU64::new(0),
            listeners: Mutex::new(ChangeListeners::default()),
            listener_count: AtomicUsize::new(0),
        })
    }
    pub fn lock(&self) -> LockResult<MutexGuard<'_, Canvas>> {
        self.canvas.lock()
    }
    pub fn put(
        &self,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        data: &[u8],
    ) -> Result<(), &'static str> {
        let mut canvas = self.canvas.lock().unwrap();
        let before = canvas.revision;
        canvas.put(x, y, w, h, data)?;
        self.bc1_blocks
            .fetch_add((w / 4 * (h / 4)) as u64, Ordering::Relaxed);
        self.painted_pixels
            .fetch_add((w * h) as u64, Ordering::Relaxed);
        canvas.draw_sequence = canvas.draw_sequence.wrapping_add(1);
        self.publish(DrawChange::Bc1 {
            sequence: canvas.draw_sequence,
            x,
            y,
            width: w,
            height: h,
        });
        if canvas.revision != before {
            self.changed.notify_all();
        }
        Ok(())
    }
    pub fn paint_pixel(&self, x: usize, y: usize, rgb: [u8; 3]) -> Result<(), &'static str> {
        let mut canvas = self.canvas.lock().unwrap();
        let before = canvas.revision;
        canvas.paint_pixel(x, y, rgb)?;
        self.painted_pixels.fetch_add(1, Ordering::Relaxed);
        canvas.draw_sequence = canvas.draw_sequence.wrapping_add(1);
        self.publish(DrawChange::Px {
            sequence: canvas.draw_sequence,
            x,
            y,
        });
        if canvas.revision != before {
            self.changed.notify_all();
        }
        Ok(())
    }
    pub fn connection(self: &Arc<Self>) -> ConnectionGuard {
        self.connections.fetch_add(1, Ordering::Relaxed);
        ConnectionGuard(self.clone())
    }
    pub fn stats(&self) -> (u64, u64, u64) {
        (
            self.bc1_blocks.load(Ordering::Relaxed),
            self.connections.load(Ordering::Relaxed),
            self.painted_pixels.load(Ordering::Relaxed),
        )
    }
    /// Subscribe at the current draw sequence. No historical changes are replayed.
    pub fn subscribe_changes(self: &Arc<Self>) -> ChangeSubscription {
        // Draws and subscriptions acquire these locks in the same order so
        // the cursor and registration cannot miss an intervening request.
        let canvas = self.canvas.lock().unwrap();
        let mut listeners = self.listeners.lock().unwrap();
        let id = listeners.next_id;
        listeners.next_id = listeners.next_id.wrapping_add(1);
        let (sender, receiver) = mpsc::sync_channel(CHANGE_QUEUE_CAPACITY);
        listeners.listeners.insert(id, sender);
        self.listener_count
            .store(listeners.listeners.len(), Ordering::Release);
        ChangeSubscription {
            state: Arc::downgrade(self),
            id,
            after_sequence: canvas.draw_sequence,
            receiver,
        }
    }
    fn publish(&self, change: DrawChange) {
        if self.listener_count.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut listeners = self.listeners.lock().unwrap();
        listeners
            .listeners
            .retain(|_, sender| sender.try_send(change).is_ok());
        self.listener_count
            .store(listeners.listeners.len(), Ordering::Release);
    }
    /// Wait for a change, or return a snapshot after the timeout for keepalive.
    pub fn snapshot_after(
        &self,
        revision: Option<u64>,
        timeout: Duration,
    ) -> (u64, usize, usize, Vec<u8>) {
        let canvas = self.canvas.lock().unwrap();
        let canvas = if let Some(rev) = revision {
            self.changed
                .wait_timeout_while(canvas, timeout, |c| c.revision == rev)
                .unwrap()
                .0
        } else {
            canvas
        };
        (canvas.revision, canvas.width, canvas.height, canvas.rgb())
    }

    /// Return the next changed rectangle, or a full frame when history was lost.
    /// A timeout without changes returns None so the caller can send a heartbeat.
    pub fn patch_after(&self, revision: Option<u64>, timeout: Duration) -> Option<CanvasPatch> {
        let canvas = self.canvas.lock().unwrap();
        let canvas = if let Some(rev) = revision {
            self.changed
                .wait_timeout_while(canvas, timeout, |c| c.revision == rev)
                .unwrap()
                .0
        } else {
            canvas
        };
        if revision == Some(canvas.revision) {
            return None;
        }
        let change = revision.and_then(|rev| {
            let next = rev.checked_add(1)?;
            canvas.history.iter().find(|change| change.revision == next)
        });
        let (rev, x, y, width, height) = match change {
            Some(c) => (c.revision, c.x, c.y, c.width, c.height),
            None => (canvas.revision, 0, 0, canvas.width, canvas.height),
        };
        let mut blocks = Vec::with_capacity(width / 4 * (height / 4) * 8);
        let mut overrides = Vec::new();
        for row in 0..height / 4 {
            for col in 0..width / 4 {
                let index = (y / 4 + row) * (canvas.width / 4) + x / 4 + col;
                blocks.extend_from_slice(&canvas.blocks[index * 8..index * 8 + 8]);
                if let Some(pixels) = canvas.overrides.get(&index) {
                    overrides.push(((row * (width / 4) + col) as u32, *pixels));
                }
            }
        }
        Some(CanvasPatch {
            revision: rev,
            canvas_width: canvas.width,
            canvas_height: canvas.height,
            x,
            y,
            width,
            height,
            blocks,
            overrides,
        })
    }
}

pub struct Canvas {
    pub width: usize,
    pub height: usize,
    blocks: Vec<u8>,
    revision: u64,
    history: VecDeque<Change>,
    overrides: HashMap<usize, [[u8; 3]; 16]>,
    draw_sequence: u64,
}

impl Canvas {
    pub fn new(width: usize, height: usize) -> Result<Self, &'static str> {
        if width == 0 || height == 0 || !width.is_multiple_of(4) || !height.is_multiple_of(4) {
            return Err("canvas dimensions must be positive multiples of four");
        }
        let len = (width / 4)
            .checked_mul(height / 4)
            .and_then(|v| v.checked_mul(8))
            .filter(|&v| v <= 512 * 1024 * 1024)
            .ok_or("canvas too large")?;
        Ok(Self {
            width,
            height,
            blocks: vec![0; len],
            revision: 0,
            history: VecDeque::new(),
            overrides: HashMap::new(),
            draw_sequence: 0,
        })
    }

    pub fn region(&self, x: usize, y: usize, w: usize, h: usize) -> Result<usize, &'static str> {
        if w == 0
            || h == 0
            || !x.is_multiple_of(4)
            || !y.is_multiple_of(4)
            || !w.is_multiple_of(4)
            || !h.is_multiple_of(4)
            || x.checked_add(w).is_none_or(|end| end > self.width)
            || y.checked_add(h).is_none_or(|end| end > self.height)
        {
            return Err("invalid region");
        }
        let count = (w / 4)
            .checked_mul(h / 4)
            .filter(|&n| n <= MAX_BLOCKS)
            .ok_or("region too large")?;
        Ok(count * 8)
    }

    pub fn put(
        &mut self,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        data: &[u8],
    ) -> Result<(), &'static str> {
        if self.region(x, y, w, h)? != data.len() {
            return Err("invalid payload length");
        }
        let stride = self.width / 4;
        let row_len = w / 4 * 8;
        let mut changed = false;
        for row in 0..h / 4 {
            let dst = ((y / 4 + row) * stride + x / 4) * 8;
            changed |= self.blocks[dst..dst + row_len] != data[row * row_len..(row + 1) * row_len];
            for col in 0..w / 4 {
                changed |= self.overrides.remove(&(dst / 8 + col)).is_some();
            }
            self.blocks[dst..dst + row_len]
                .copy_from_slice(&data[row * row_len..(row + 1) * row_len]);
        }
        if changed {
            self.record_change(x, y, w, h);
        }
        Ok(())
    }
    fn record_change(&mut self, x: usize, y: usize, width: usize, height: usize) {
        self.revision = self.revision.wrapping_add(1);
        if self.revision == 0 {
            self.history.clear();
        }
        self.history.push_back(Change {
            revision: self.revision,
            x,
            y,
            width,
            height,
        });
        if self.history.len() > HISTORY_LIMIT {
            self.history.pop_front();
        }
    }
    pub fn paint_pixel(&mut self, x: usize, y: usize, rgb: [u8; 3]) -> Result<(), &'static str> {
        if x >= self.width || y >= self.height {
            return Err("invalid pixel");
        }
        let index = (y / 4) * (self.width / 4) + x / 4;
        let position = (y % 4) * 4 + x % 4;
        let mut pixels = self
            .overrides
            .get(&index)
            .copied()
            .unwrap_or_else(|| decode_block(&self.blocks[index * 8..index * 8 + 8]));
        if pixels[position] == rgb {
            return Ok(());
        }
        pixels[position] = rgb;
        self.overrides.insert(index, pixels);
        self.record_change(x / 4 * 4, y / 4 * 4, 4, 4);
        Ok(())
    }

    pub fn get(
        &self,
        x: usize,
        y: usize,
        size: usize,
    ) -> Result<(usize, usize, usize, usize, Vec<u8>), &'static str> {
        if size == 0
            || x.checked_add(size).is_none_or(|n| n > self.width)
            || y.checked_add(size).is_none_or(|n| n > self.height)
        {
            return Err("invalid query");
        }
        let left = x / 4 * 4;
        let top = y / 4 * 4;
        let right = (x + size).div_ceil(4) * 4;
        let bottom = (y + size).div_ceil(4) * 4;
        let (w, h) = (right - left, bottom - top);
        let mut data = Vec::with_capacity(self.region(left, top, w, h)?);
        for row in 0..h / 4 {
            let start = ((top / 4 + row) * (self.width / 4) + left / 4) * 8;
            for col in 0..w / 4 {
                let offset = start + col * 8;
                if let Some(pixels) = self.overrides.get(&(offset / 8)) {
                    data.extend_from_slice(&encode_block(pixels));
                } else {
                    data.extend_from_slice(&self.blocks[offset..offset + 8]);
                }
            }
        }
        Ok((left, top, w, h, data))
    }

    pub fn rgb(&self) -> Vec<u8> {
        self.rgb_region(0, 0, self.width, self.height)
    }

    pub fn query_rgb(&self, x: usize, y: usize, size: usize) -> Result<Vec<u8>, &'static str> {
        if size == 0
            || x.checked_add(size).is_none_or(|end| end > self.width)
            || y.checked_add(size).is_none_or(|end| end > self.height)
        {
            return Err("invalid query");
        }
        let left = x / 4 * 4;
        let top = y / 4 * 4;
        let width = (x + size).div_ceil(4) * 4 - left;
        let height = (y + size).div_ceil(4) * 4 - top;
        self.region(left, top, width, height)?;
        let decoded = self.rgb_region(left, top, width, height);
        let mut result = Vec::with_capacity(size * size * 3);
        for row in 0..size {
            let start = ((y - top + row) * width + x - left) * 3;
            result.extend_from_slice(&decoded[start..start + size * 3]);
        }
        Ok(result)
    }

    fn rgb_region(&self, x: usize, y: usize, width: usize, height: usize) -> Vec<u8> {
        let mut pixels = vec![0; width * height * 3];
        for by in 0..height / 4 {
            for bx in 0..width / 4 {
                let i = ((y / 4 + by) * (self.width / 4) + x / 4 + bx) * 8;
                let decoded = self
                    .overrides
                    .get(&(i / 8))
                    .copied()
                    .unwrap_or_else(|| decode_block(&self.blocks[i..i + 8]));
                for py in 0..4 {
                    for px in 0..4 {
                        let dst = ((by * 4 + py) * width + bx * 4 + px) * 3;
                        pixels[dst..dst + 3].copy_from_slice(&decoded[py * 4 + px]);
                    }
                }
            }
        }
        pixels
    }
}

fn color(c: u16) -> [u8; 3] {
    let (r, g, b) = ((c >> 11) as u8, ((c >> 5) & 63) as u8, (c & 31) as u8);
    [
        (r << 3) | (r >> 2),
        (g << 2) | (g >> 4),
        (b << 3) | (b >> 2),
    ]
}

pub fn decode_block(block: &[u8]) -> [[u8; 3]; 16] {
    let a = u16::from_le_bytes([block[0], block[1]]);
    let b = u16::from_le_bytes([block[2], block[3]]);
    let indices = u32::from_le_bytes(block[4..8].try_into().unwrap());
    let (first, second) = (color(a), color(b));
    let mut palette = [first, second, [0; 3], [0; 3]];
    for (c, (&x, &y)) in first.iter().zip(&second).enumerate() {
        let (x, y) = (x as u16, y as u16);
        if a > b {
            palette[2][c] = ((2 * x + y) / 3) as u8;
            palette[3][c] = ((x + 2 * y) / 3) as u8;
        } else {
            palette[2][c] = ((x + y) / 2) as u8;
        }
    }
    std::array::from_fn(|i| palette[((indices >> (i * 2)) & 3) as usize])
}

/// Simple opaque BC1 encoder. It chooses endpoints from the block's color
/// bounds, then selects the nearest palette color for each pixel.
pub fn encode_block(pixels: &[[u8; 3]; 16]) -> [u8; 8] {
    let mut lo = [255u8; 3];
    let mut hi = [0u8; 3];
    for p in pixels {
        for c in 0..3 {
            lo[c] = lo[c].min(p[c]);
            hi[c] = hi[c].max(p[c]);
        }
    }
    let pack = |p: [u8; 3]| -> u16 {
        ((p[0] as u16 * 31 / 255) << 11)
            | ((p[1] as u16 * 63 / 255) << 5)
            | (p[2] as u16 * 31 / 255)
    };
    let (mut a, mut b) = (pack(hi), pack(lo));
    if a <= b {
        if a < u16::MAX {
            a += 1;
        } else {
            b -= 1;
        }
    }
    let mut result = [0u8; 8];
    result[..2].copy_from_slice(&a.to_le_bytes());
    result[2..4].copy_from_slice(&b.to_le_bytes());
    let (first, second) = (color(a), color(b));
    let mut palette = [first, second, [0; 3], [0; 3]];
    for (c, (&x, &y)) in first.iter().zip(&second).enumerate() {
        let (x, y) = (x as u16, y as u16);
        palette[2][c] = ((2 * x + y) / 3) as u8;
        palette[3][c] = ((x + 2 * y) / 3) as u8;
    }
    let mut indices = 0u32;
    for (i, pixel) in pixels.iter().enumerate() {
        let best = (0..4)
            .min_by_key(|&j| {
                (0..3)
                    .map(|c| {
                        let d = pixel[c] as i32 - palette[j][c] as i32;
                        d * d
                    })
                    .sum::<i32>()
            })
            .unwrap();
        indices |= (best as u32) << (i * 2);
    }
    result[4..].copy_from_slice(&indices.to_le_bytes());
    result
}

pub const BC1_OPCODE: u8 = 1;
pub const BC1_HEADER_LEN: usize = 9;

pub fn bc1_header(
    x: usize,
    y: usize,
    width: usize,
    height: usize,
) -> Result<[u8; BC1_HEADER_LEN], &'static str> {
    let mut header = [0; BC1_HEADER_LEN];
    header[0] = BC1_OPCODE;
    for (i, value) in [x, y, width, height].into_iter().enumerate() {
        let value = u16::try_from(value).map_err(|_| "BC1 coordinate exceeds protocol limit")?;
        header[1 + i * 2..3 + i * 2].copy_from_slice(&value.to_be_bytes());
    }
    Ok(header)
}

pub fn parse_bc1_header(header: &[u8]) -> Option<(usize, usize, usize, usize)> {
    if header.len() != BC1_HEADER_LEN || header[0] != BC1_OPCODE {
        return None;
    }
    let read = |i| u16::from_be_bytes([header[i], header[i + 1]]) as usize;
    Some((read(1), read(3), read(5), read(7)))
}

/// A UDP datagram contains exactly one complete BC1 command and payload.
pub fn apply_datagram(canvas: &SharedCanvas, datagram: &[u8]) -> Result<(), &'static str> {
    let header = datagram.get(..BC1_HEADER_LEN).ok_or("invalid header")?;
    let (x, y, w, h) = parse_bc1_header(header).ok_or("invalid header")?;
    canvas.put(x, y, w, h, &datagram[BC1_HEADER_LEN..])
}

pub fn handle_tcp<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    canvas: &SharedCanvas,
) -> io::Result<()> {
    #[derive(PartialEq, Clone, Copy)]
    enum DrawMode {
        Bc1,
        Px,
    }
    let mut mode = None;
    loop {
        let first = match reader.fill_buf()?.first() {
            Some(&byte) => byte,
            None => return Ok(()),
        };
        if first == BC1_OPCODE {
            let result: Result<(), ()> = (|| {
                if mode == Some(DrawMode::Px) {
                    return Err(());
                }
                let mut header = [0; BC1_HEADER_LEN];
                reader.read_exact(&mut header).map_err(|_| ())?;
                let (x, y, w, h) = parse_bc1_header(&header).ok_or(())?;
                let len = canvas.lock().unwrap().region(x, y, w, h).map_err(|_| ())?;
                let mut data = vec![0; len];
                reader.read_exact(&mut data).map_err(|_| ())?;
                canvas.put(x, y, w, h, &data).map_err(|_| ())?;
                mode = Some(DrawMode::Bc1);
                Ok(())
            })();
            if result.is_err() {
                let _ = writer.write_all(b"ERR invalid command or region\n");
                return Ok(());
            }
            continue;
        }
        let mut line = Vec::new();
        let n = reader
            .take((MAX_LINE + 1) as u64)
            .read_until(b'\n', &mut line)?;
        if n == 0 {
            return Ok(());
        }
        let result: Result<(), ()> = (|| {
            if line.len() > MAX_LINE || line.last() != Some(&b'\n') {
                return Err(());
            }
            let text = std::str::from_utf8(&line).map_err(|_| ())?;
            let fields: Vec<_> = text.split_whitespace().collect();
            match fields.as_slice() {
                ["SIZE"] => {
                    let c = canvas.lock().unwrap();
                    writeln!(writer, "SIZE {} {}", c.width, c.height).map_err(|_| ())?;
                }
                ["PX", x, y, color]
                    if color.len() == 6 && color.bytes().all(|b| b.is_ascii_hexdigit()) =>
                {
                    if mode == Some(DrawMode::Bc1) {
                        return Err(());
                    }
                    let x = x.parse().map_err(|_| ())?;
                    let y = y.parse().map_err(|_| ())?;
                    let value = u32::from_str_radix(color, 16).map_err(|_| ())?;
                    canvas
                        .paint_pixel(x, y, [(value >> 16) as u8, (value >> 8) as u8, value as u8])
                        .map_err(|_| ())?;
                    mode = Some(DrawMode::Px);
                }
                ["PX", x, y] | ["PX", x, y, _] => {
                    let x = x.parse().map_err(|_| ())?;
                    let y = y.parse().map_err(|_| ())?;
                    let size = if fields.len() == 4 {
                        fields[3].parse().map_err(|_| ())?
                    } else {
                        1
                    };
                    let data = canvas
                        .lock()
                        .unwrap()
                        .query_rgb(x, y, size)
                        .map_err(|_| ())?;
                    let mut row = Vec::with_capacity(size * 24);
                    for dy in 0..size {
                        row.clear();
                        for dx in 0..size {
                            let i = (dy * size + dx) * 3;
                            writeln!(
                                row,
                                "PX {} {} {:02X}{:02X}{:02X}",
                                x + dx,
                                y + dy,
                                data[i],
                                data[i + 1],
                                data[i + 2]
                            )
                            .map_err(|_| ())?;
                        }
                        writer.write_all(&row).map_err(|_| ())?;
                    }
                }
                _ => return Err(()),
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = writer.write_all(b"ERR invalid command or region\n");
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn blocks_and_queries() {
        let mut c = Canvas::new(16, 16).unwrap();
        let data: Vec<u8> = (0..32).collect();
        c.put(4, 4, 8, 8, &data).unwrap();
        assert_eq!(c.get(7, 7, 2).unwrap(), (4, 4, 8, 8, data));
        assert!(c.get(15, 15, 2).is_err());
    }
    #[test]
    fn udp_rejects_incomplete_or_extra_data() {
        let c = CanvasState::new(Canvas::new(8, 8).unwrap());
        let header = bc1_header(0, 0, 4, 4).unwrap();
        assert!(apply_datagram(&c, &[header.as_slice(), b"123"].concat()).is_err());
        assert!(apply_datagram(&c, &[header.as_slice(), b"123456789"].concat()).is_err());
        assert_eq!(c.lock().unwrap().get(0, 0, 1).unwrap().4, vec![0; 8]);
        apply_datagram(&c, &[header.as_slice(), b"12345678"].concat()).unwrap();
        assert_eq!(c.lock().unwrap().get(0, 0, 1).unwrap().4, b"12345678");
    }
    #[test]
    fn encode_solid_red() {
        let block = encode_block(&[[255, 0, 0]; 16]);
        assert_eq!(decode_block(&block), [[255, 0, 0]; 16]);
    }
    #[test]
    fn tcp_pipeline() {
        let c = CanvasState::new(Canvas::new(8, 8).unwrap());
        let header = bc1_header(0, 0, 4, 4).unwrap();
        let mut input = io::Cursor::new(
            [b"SIZE\n".as_slice(), header.as_slice(), b"12345678PX 1 1\n"].concat(),
        );
        let mut output = vec![];
        handle_tcp(&mut input, &mut output, &c).unwrap();
        let [r, g, b] = decode_block(b"12345678")[5];
        assert_eq!(
            output,
            format!("SIZE 8 8\nPX 1 1 {r:02X}{g:02X}{b:02X}\n").as_bytes()
        );
    }
    #[test]
    fn px_drawing_and_mode_isolation() {
        let c = CanvasState::new(Canvas::new(8, 8).unwrap());
        let header = bc1_header(0, 0, 4, 4).unwrap();
        let input = io::Cursor::new(
            [
                b"PX 1 2 123456\nPX 1 2 123456\nPX 1 2\n".as_slice(),
                header.as_slice(),
                b"abcdefgh",
            ]
            .concat(),
        );
        let mut input = io::BufReader::with_capacity(1, input);
        let mut out = vec![];
        handle_tcp(&mut input, &mut out, &c).unwrap();
        assert!(out.starts_with(b"PX 1 2 123456\n"));
        assert!(out.ends_with(b"ERR invalid command or region\n"));
        assert_eq!(
            &c.lock().unwrap().rgb()[(2 * 8 + 1) * 3..(2 * 8 + 1) * 3 + 3],
            &[0x12, 0x34, 0x56]
        );
        assert_eq!(c.stats(), (0, 0, 2));
        let mut input = io::Cursor::new([header.as_slice(), b"abcdefghPX 1 2 FF0000\n"].concat());
        let mut out = vec![];
        handle_tcp(&mut input, &mut out, &c).unwrap();
        assert_eq!(out, b"ERR invalid command or region\n");
        assert_eq!(c.lock().unwrap().get(1, 2, 1).unwrap().4, b"abcdefgh");
        assert_eq!(c.stats(), (1, 0, 18));
    }
    #[test]
    fn square_queries_return_exact_pixels_in_row_major_order() {
        let c = CanvasState::new(Canvas::new(8, 8).unwrap());
        let mut input = io::Cursor::new(
            b"PX 3 3 123456\nPX 4 3 ABCDEF\nPX 3 4 010203\nPX 4 4 987654\nPX 3 3 2\n".to_vec(),
        );
        let mut out = vec![];
        handle_tcp(&mut input, &mut out, &c).unwrap();
        assert_eq!(
            out,
            b"PX 3 3 123456\nPX 4 3 ABCDEF\nPX 3 4 010203\nPX 4 4 987654\n"
        );
    }
    #[test]
    fn change_subscriptions_count_repeats_and_disconnect_on_overflow() {
        let c = CanvasState::new(Canvas::new(8, 8).unwrap());
        c.put(0, 0, 4, 4, &[0; 8]).unwrap();
        let subscription = c.subscribe_changes();
        assert_eq!(subscription.after_sequence, 1);
        c.put(0, 0, 8, 4, &[0; 16]).unwrap();
        c.paint_pixel(3, 2, [0, 0, 0]).unwrap();
        assert_eq!(
            subscription.recv_timeout(Duration::ZERO).unwrap(),
            DrawChange::Bc1 {
                sequence: 2,
                x: 0,
                y: 0,
                width: 8,
                height: 4
            }
        );
        assert_eq!(
            subscription.recv_timeout(Duration::ZERO).unwrap(),
            DrawChange::Px {
                sequence: 3,
                x: 3,
                y: 2
            }
        );
        assert!(c.put(0, 0, 4, 4, &[0; 7]).is_err());
        assert!(matches!(
            subscription.recv_timeout(Duration::ZERO),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        for _ in 0..=CHANGE_QUEUE_CAPACITY {
            c.paint_pixel(0, 0, [0, 0, 0]).unwrap();
        }
        for _ in 0..CHANGE_QUEUE_CAPACITY {
            subscription.recv_timeout(Duration::ZERO).unwrap();
        }
        assert!(matches!(
            subscription.recv_timeout(Duration::ZERO),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
        assert_eq!(c.listener_count.load(Ordering::Relaxed), 0);
    }
    #[test]
    fn binary_header_layout_and_incomplete_frame() {
        let header = bc1_header(4, 8, 512, 4).unwrap();
        assert_eq!(header, [1, 0, 4, 0, 8, 2, 0, 0, 4]);
        assert_eq!(parse_bc1_header(&header), Some((4, 8, 512, 4)));
        assert!(parse_bc1_header(&[0; 9]).is_none());
        assert!(bc1_header(65536, 0, 4, 4).is_err());
        let c = CanvasState::new(Canvas::new(8, 8).unwrap());
        let mut input =
            io::Cursor::new([bc1_header(0, 0, 4, 4).unwrap().as_slice(), b"123"].concat());
        let mut output = vec![];
        handle_tcp(&mut input, &mut output, &c).unwrap();
        assert_eq!(output, b"ERR invalid command or region\n");
        assert_eq!(c.stats(), (0, 0, 0));
        assert_eq!(c.lock().unwrap().get(0, 0, 1).unwrap().4, [0; 8]);
    }
    #[test]
    fn same_color_pixel_preserves_bc1_bytes() {
        let mut c = Canvas::new(4, 4).unwrap();
        let original = *b"abcdefgh";
        c.put(0, 0, 4, 4, &original).unwrap();
        c.paint_pixel(0, 0, decode_block(&original)[0]).unwrap();
        assert_eq!(c.get(0, 0, 1).unwrap().4, original);
    }
    #[test]
    fn patch_history_and_recovery() {
        let c = CanvasState::new(Canvas::new(12, 8).unwrap());
        let initial = c.patch_after(None, Duration::ZERO).unwrap();
        assert_eq!(
            (
                initial.revision,
                initial.x,
                initial.y,
                initial.width,
                initial.height
            ),
            (0, 0, 0, 12, 8)
        );
        c.put(4, 4, 4, 4, b"abcdefgh").unwrap();
        let patch = c.patch_after(Some(0), Duration::ZERO).unwrap();
        assert_eq!(
            (patch.revision, patch.x, patch.y, patch.width, patch.height),
            (1, 4, 4, 4, 4)
        );
        assert_eq!(&patch.blocks, b"abcdefgh");
        assert!(patch.overrides.is_empty());
        assert!(c.patch_after(Some(1), Duration::ZERO).is_none());
        for i in 0..HISTORY_LIMIT + 1 {
            c.put(
                0,
                0,
                4,
                4,
                if i % 2 == 0 { b"abcdefgh" } else { b"12345678" },
            )
            .unwrap();
        }
        let full = c.patch_after(Some(1), Duration::ZERO).unwrap();
        assert_eq!((full.x, full.y, full.width, full.height), (0, 0, 12, 8));
    }
}
