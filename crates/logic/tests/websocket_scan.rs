// Apache-2.0 license. Added by the firecell fork of celld.

//! The frame scanner a relaying hop uses to find the client's Close.

use celld_logic::schedule::WebSocketFrameScanner;

/// One frame as a client sends it: masked, with the shortest length form.
fn client_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    frame(opcode, payload, Some([0x11, 0x22, 0x33, 0x44]))
}

fn frame(opcode: u8, payload: &[u8], mask: Option<[u8; 4]>) -> Vec<u8> {
    let mut out = vec![0x80 | opcode];
    let mask_bit = if mask.is_some() { 0x80 } else { 0 };
    match payload.len() {
        length @ 0..=125 => out.push(mask_bit | length as u8),
        length @ 126..=65_535 => {
            out.push(mask_bit | 126);
            out.extend_from_slice(&(length as u16).to_be_bytes());
        }
        length => {
            out.push(mask_bit | 127);
            out.extend_from_slice(&(length as u64).to_be_bytes());
        }
    }
    match mask {
        Some(key) => {
            out.extend_from_slice(&key);
            out.extend(payload.iter().enumerate().map(|(i, byte)| byte ^ key[i % 4]));
        }
        None => out.extend_from_slice(payload),
    }
    out
}

fn close_frame() -> Vec<u8> {
    client_frame(8, &[0x03, 0xF4])
}

#[test]
fn a_stream_without_a_close_has_none() {
    let mut scanner = WebSocketFrameScanner::default();
    let mut stream = client_frame(1, b"hello");
    stream.extend(client_frame(2, &[0u8; 300]));
    stream.extend(client_frame(9, b""));
    assert_eq!(scanner.find_close(&stream), None);
    assert_eq!(scanner.find_close(&[]), None);
}

#[test]
fn the_close_is_found_at_its_first_byte() {
    let mut scanner = WebSocketFrameScanner::default();
    let mut stream = client_frame(1, b"one");
    stream.extend(client_frame(1, b"two"));
    let at = stream.len();
    stream.extend(close_frame());
    assert_eq!(scanner.find_close(&stream), Some(at));
    // Everything after belongs to the Close or follows it.
    assert_eq!(scanner.find_close(b"anything"), Some(0));
    assert_eq!(scanner.find_close(&[]), Some(0));
}

#[test]
fn a_payload_that_looks_like_a_close_is_skipped() {
    // The payload bytes are the bytes of a whole Close frame. The mask key
    // is zero, so they appear on the wire unchanged.
    let mut scanner = WebSocketFrameScanner::default();
    let stream = frame(2, &close_frame(), Some([0, 0, 0, 0]));
    assert_eq!(scanner.find_close(&stream), None);
    let mut unmasked = WebSocketFrameScanner::default();
    assert_eq!(unmasked.find_close(&frame(2, &close_frame(), None)), None);
}

#[test]
fn every_split_of_the_stream_finds_the_same_close() {
    let mut stream = client_frame(1, b"a");
    stream.extend(client_frame(2, &[7u8; 126]));
    stream.extend(client_frame(1, b""));
    stream.extend(client_frame(2, &vec![9u8; 70_000]));
    stream.extend(frame(1, b"unmasked", None));
    let at = stream.len();
    stream.extend(close_frame());
    stream.extend(client_frame(1, b"after the close"));
    // Cut the stream in two at every position, and feed it byte by byte
    // around the frame headers.
    for cut in (0..stream.len()).filter(|cut| *cut < 300 || *cut > stream.len() - 40) {
        let mut scanner = WebSocketFrameScanner::default();
        let first = scanner.find_close(&stream[..cut]);
        let found = match first {
            Some(offset) => offset,
            None => cut + scanner.find_close(&stream[cut..]).expect("close in the second part"),
        };
        assert_eq!(found, at, "cut at {cut}");
    }
    let mut scanner = WebSocketFrameScanner::default();
    let mut found = None;
    for (index, byte) in stream.iter().enumerate() {
        if let Some(offset) = scanner.find_close(std::slice::from_ref(byte)) {
            found = Some(index + offset);
            break;
        }
    }
    assert_eq!(found, Some(at));
}

#[test]
fn a_fragmented_message_is_followed_to_the_close() {
    // A text frame without FIN, a continuation, then the Close.
    let mut stream = vec![0x01, 0x80 | 3, 1, 2, 3, 4, b'a', b'b', b'c'];
    stream.extend([0x80, 0x80 | 2, 1, 2, 3, 4, b'd', b'e']);
    let at = stream.len();
    stream.extend(close_frame());
    let mut scanner = WebSocketFrameScanner::default();
    assert_eq!(scanner.find_close(&stream), Some(at));
}

#[test]
fn a_forbidden_length_ends_the_scan_without_a_close() {
    // A 64-bit length with the top bit set is not a WebSocket frame. The
    // scanner must not guess where the next frame starts.
    let mut stream = vec![0x82, 0x80 | 127, 0x80, 0, 0, 0, 0, 0, 0, 1];
    stream.extend(close_frame());
    let mut scanner = WebSocketFrameScanner::default();
    assert_eq!(scanner.find_close(&stream), None);
    assert_eq!(scanner.find_close(&close_frame()), None);
}
