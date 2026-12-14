# BC1flut

A Rust Pixelflut-style canvas with BC1 drawing over TCP or UDP and individual
`PX` drawing over TCP. `SIZE` and ASCII `PX` queries use TCP. A browser
viewer is included.

## Build and run

Install Rust 1.88 or newer and Cargo, then:

```sh
cargo build --release
./target/release/bc1flut --width 512 --height 512
./target/release/bc1client --loop picture.png
```

Use `./target/release/bc1client --udp picture.png` to draw over UDP or
`./target/release/bc1client --image picture.png ws://127.0.0.1:8080` to
draw over WebSocket. Open
http://127.0.0.1:8080/ to view the canvas. The browser receives frames over a
persistent WebSocket connection without polling. It receives a full
frame on connection and then block-aligned patches for changed drawing
rectangles, composited on the existing canvas. The browser decodes BC1 blocks
locally, without requiring GPU texture-compression support. Blocks containing
PX edits also carry exact RGB pixels so those edits remain lossless. If the viewer falls behind the bounded
change history, the server sends a fresh full frame. Connect a VNC viewer to
`127.0.0.1:5900` for a read-only view.

The browser displays accepted BC1 blocks per second, active TCP connections
(including drawing, HTTP/WebSocket, and VNC connections; UDP is connectionless),
and pixels painted since startup. The pixel total counts every accepted BC1
block as 16 pixels and every accepted PX write as one, including repeated
writes that do not change the image. Invalid or incomplete commands are not
counted. Statistics are pushed approximately once per second.

Server options: `--host` (default `127.0.0.1`), `--port` (default `1337`,
used for both TCP and UDP), `--http-port` (default `8080`), `--vnc-port`
(default `5900`), `--width` and
`--height` (default `512`). Add `--stats SECONDS` to print BC1 blocks per
second, active TCP connections, and total pixels painted to stderr at the
specified positive floating-point interval, for example `--stats 0.5`.
Statistics are not printed periodically by default. Dimensions must be positive multiples of four.
Use `--host 0.0.0.0` to listen on all interfaces. There is no authentication
or rate limiting. VNC uses unauthenticated, unencrypted RFB; only expose it
on trusted networks or through a secure tunnel.

The built-in VNC server supports RFB 3.3, 3.7, and 3.8 with raw framebuffer
encoding and true-color pixel formats. Keyboard, pointer, and clipboard input
are ignored. Incremental update requests wait for a canvas change, with a
periodic refresh to detect disconnected clients. The browser similarly receives
WebSocket ping frames while idle. VNC currently renders full frames; large
canvases or many viewers can use significant CPU and bandwidth.

Client usage:

```text
bc1client [--udp] [--loop] image.png [host [port [x [y [interval_ms]]]]]
```

All client settings also have named options:

```sh
bc1client --image picture.png --host 127.0.0.1 --port 1337 \
  --x 0 --y 0 --interval-ms 100 --batch-blocks 16 --send-delay-ms 1 --udp
```

Value options accept `--name value` or `--name=value`. Run
`bc1client --help` for the full list. Positional and named options may be
mixed, but the same setting cannot be provided twice.

Defaults are `127.0.0.1 1337 0 0 100`. A plain host uses TCP for `SIZE`
discovery and TCP or, with `--udp`, UDP for drawing. A `ws://HOST[:PORT]` URL,
given as `--host` or a positional argument, selects WebSocket for both `SIZE`
discovery and drawing. The URL port defaults to 80; specify the server's HTTP
port if different, for example `ws://127.0.0.1:8080`. The client connects to
`/draw`; an explicit `/draw` path is also accepted. WebSocket URLs cannot be
combined with `--udp` or `--port`. The client supports unencrypted `ws://`,
not `wss://`. It encodes once and sends the image once by default.
Use `--loop` to resend it until interrupted with Ctrl-C.
`--batch-blocks N` groups up to N horizontally adjacent blocks into each
command (1–128, default 16); batches never cross image block rows. In UDP mode,
each command is one datagram, at most 128 blocks to keep datagrams small.
`--send-delay-ms` pauses between commands within an image (default 0); fractional
milliseconds such as `0.5` are supported, subject to OS scheduling precision. Meanwhile,
`--interval-ms` pauses between complete image sends in loop mode (default 100). Coordinates
must be multiples of four. Images extending beyond the canvas are clipped;
an image entirely outside the canvas exits without sending. `--resize WxH`
resizes to exact pixel dimensions (which may change aspect ratio), while `--fit`
scales down to the canvas area available at the chosen position while preserving
aspect ratio. If both are used, `--resize` is applied first; `--fit` never
enlarges. Incomplete image blocks are padded by repeating edge pixels. PNG alpha
is ignored. The native Rust BC1 encoder
is simple and favors portability over image quality; reference encoders are in
`refs/bc7enc/`. If the connection fails, restart the client.

## Protocol

Commands use ASCII decimal pixel coordinates, with origin at the upper left.
The canvas starts black. BC1's transparent palette entry is displayed and
queried as black. BC1 drawing
replaces whole blocks rather than alpha-blending.

### TCP

`SIZE` and `PX` commands are newline-terminated text. BC1 messages are binary;
TCP reads may split a header or payload anywhere. There is no trailing delimiter.

* `SIZE\n` responds `SIZE width height\n`.
* A BC1 draw is a **9-byte binary header** followed by `width * height / 2`
  payload bytes. The header is opcode `0x01`, followed by `x`, `y`, `width`
  and `height` as unsigned 16-bit **big-endian** integers. Coordinates and
  dimensions are pixels, must be multiples of four, and must fit the canvas.
  The payload contains standard eight-byte BC1 blocks in row-major order;
  each block retains its standard BC1 byte layout. No acknowledgment is sent.
  For example, a 4×4 block at (0, 0) starts with the header
  `01 00 00 00 00 00 04 00 04`.
* `PX x y RRGGBB\n` draws one exact RGB pixel. Six hexadecimal digits,
  uppercase or lowercase, are required; no acknowledgment is sent.
* `PX x y\n` queries one pixel and returns `PX x y RRGGBB\n`.
  `PX x y size\n` queries a square and returns one such line per pixel, in
  row-major order (left to right, then top to bottom). The square must fit the
  canvas. Responses report the displayed RGB values, including exact PX writes.
  A six-digit hexadecimal fourth argument is interpreted as a pixel write,
  including one consisting only of decimal digits.

Each TCP connection chooses its drawing mode on its first successful draw:
BC1 and PX writes cannot be mixed on the same connection, even in a single
TCP write. Use separate connections for the two drawing modes. `SIZE` and PX
queries remain available in either mode. TCP does not preserve packet
boundaries, so this is enforced per connection, not per network packet.

Each rectangle is limited to 65,536 blocks. Invalid commands or regions receive
`ERR invalid command or region\n` and the connection closes. Incomplete
payloads do not update the canvas. Updates and queries are atomic per rectangle.

### UDP

The server listens on the same port for UDP. Each datagram contains exactly
one nine-byte binary BC1 header immediately followed by its entire binary
payload. The same alignment, bounds and block-order rules apply; the complete
datagram must also fit the maximum UDP payload. Invalid datagrams are silently
discarded. UDP supports drawing only; there are no replies, acknowledgments,
ordering guarantees, retransmissions, or fragmentation/reassembly at the
application layer. Repeated image sends can eventually replace lost blocks.

### Browser WebSocket

Binary messages contain six big-endian `u32` values: canvas width and height,
then patch x, y, width and height. These are followed by the patch's raw BC1
blocks in row-major order, a big-endian `u32` RGB-override count, and that many
override records. Each record is a big-endian `u32` block index relative to the
patch, followed by 16 RGB pixels (48 bytes) in row-major order. Apply overrides
after decoding the BC1 blocks. Text WebSocket messages contain statistics.

This binary framing replaces the old text `BC1 x y width height\n` drawing
header. PX query responses are now ASCII rather than binary BC1; clients using
either old format must be updated.

### WebSocket drawing and change feed

`/draw` accepts a WebSocket connection for drawing. Send one drawing command
per WebSocket message: a **binary** message contains one complete nine-byte
BC1 header and its payload, while a **text** message contains
`PX x y RRGGBB` (a trailing newline is optional). Text messages only support
PX drawing, or the text command `SIZE` which returns `SIZE width height\n`;
PX queries are not supported. Drawing messages are not acknowledged. As on TCP,
each connection must use either BC1 or PX drawing, not both; an invalid
message closes it with code 1008. WebSocket fragmentation is supported.

`/changes` is a WebSocket-only live feed. Each binary message contains one or
more five-byte records: `type: u8 | x: u16 big-endian | y: u16 big-endian`.
Type 1 is a BC1 block's top-left pixel; type 2 is a PX pixel. Each accepted PX
write produces one record, and each BC1 request produces a single WebSocket
message containing one record per block in row-major order. Repeated unchanged
writes are included; records contain no colors or sequence numbers.

```js
const changes = new WebSocket("ws://localhost:8080/changes");
changes.binaryType = "arraybuffer";
changes.onmessage = ({data}) => {
  const view = new DataView(data);
  for (let i = 0; i < view.byteLength; i += 5)
    console.log(view.getUint8(i), view.getUint16(i + 1), view.getUint16(i + 3));
};
const draw = new WebSocket("ws://localhost:8080/draw");
draw.onopen = () => draw.send("PX 3 2 FF0000");
```

The change feed has no initial snapshot or replay. A listener that falls
behind its bounded 256-request queue is closed with code 1013 after queued
events are drained; reconnect and resynchronize. Neither WebSocket endpoint
is authenticated. The former JSON `/changes` feed and `/changes/ws` endpoint
are no longer available.

## License

BC1flut is licensed under the GNU General Public License, version 3 or any
later version (GPL-3.0-or-later). See [LICENSE](LICENSE). The third-party
reference files in `refs/bc7enc/` retain their own license notices.

## Tests

```sh
cargo test
# Optional: test the browser BC1 decoder with Node.js
node tests/web_decoder.cjs
```
