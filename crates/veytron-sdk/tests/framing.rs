//! Integration tests.
use serde_json::json;
use veytron_sdk::{FrameDecoder, FrameError, MAX_FRAME_BYTES, encode_frame, negotiate_version};

#[test]
fn framing_round_trip() {
    let value = json!({"type": "hello", "n": 1});
    let bytes = encode_frame(&value).unwrap();
    let mut decoder = FrameDecoder::new();
    assert_eq!(decoder.push(&bytes).unwrap(), vec![value]);
}

#[test]
fn framing_partial_and_batched() {
    let a = encode_frame(&json!({"a": 1})).unwrap();
    let b = encode_frame(&json!({"b": 2})).unwrap();
    let mut decoder = FrameDecoder::new();
    assert_eq!(decoder.push(&a[..3]).unwrap().len(), 0);
    let mut rest = a[3..].to_vec();
    rest.extend_from_slice(&b);
    assert_eq!(decoder.push(&rest).unwrap().len(), 2);
}

#[test]
fn framing_oversize_rejected_from_prefix() {
    let mut decoder = FrameDecoder::new();
    let prefix = (u32::try_from(MAX_FRAME_BYTES).unwrap() + 1).to_be_bytes();
    assert_eq!(
        decoder.push(&prefix),
        Err(FrameError::TooLarge(MAX_FRAME_BYTES + 1))
    );
}

#[test]
fn framing_invalid_json_rejected() {
    let payload = b"not json";
    let mut frame = u32::try_from(payload.len()).unwrap().to_be_bytes().to_vec();
    frame.extend_from_slice(payload);
    let mut decoder = FrameDecoder::new();
    assert_eq!(decoder.push(&frame), Err(FrameError::InvalidJson));
}

#[test]
fn handshake_negotiation() {
    assert_eq!(
        negotiate_version(&["1.0"], &["1.2", "2.0"])
            .unwrap()
            .to_string(),
        "1.0.0"
    );
    assert!(negotiate_version(&["1.0"], &["2.0"]).is_err());
    assert!(negotiate_version(&["x"], &["1.0"]).is_err());
}
