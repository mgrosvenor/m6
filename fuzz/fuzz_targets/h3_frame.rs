#![no_main]

use libfuzzer_sys::fuzz_target;

// HTTP/3 frame parsing, through quiche's frame decoder.
//
// m6-http parses HTTP/3 frames through the vendored quiche fork, so the frame
// parser itself is quiche's `h3::frame::Frame::from_bytes`. The first eight
// bytes of the input are the frame type, the next eight the payload length,
// and the rest the payload, the same shape quiche hands its own fuzz targets.
fuzz_target!(|data: &[u8]| {
    if data.len() < 16 {
        return;
    }
    let frame_type = u64::from_le_bytes(data[0..8].try_into().unwrap());
    // A real caller hands `from_bytes` a payload slice exactly as long as the
    // frame header says, because that is what the transport delivered. Cap the
    // claimed length to what is actually present so the target fuzzes that
    // contract, rather than feeding an impossible shorter buffer.
    let claimed = u64::from_le_bytes(data[8..16].try_into().unwrap());
    let available = (data.len() - 16) as u64;
    let payload_length = claimed.min(available);
    let payload = &data[16..16 + payload_length as usize];
    let _ = quiche::h3::frame::Frame::from_bytes(frame_type, payload_length, payload);
});
