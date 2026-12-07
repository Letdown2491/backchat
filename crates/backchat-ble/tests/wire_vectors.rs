//! Fragment layout and reassembly against upstream's shared wire vectors
//! (`fixtures/wire-format-test-vectors.json`, section `fragmentation`).
//! The rest of the file is replayed in `backchat-core/tests/wire_vectors.rs`.

use backchat_ble::fragment::{plan_fragments_with, Assembled, FragmentAssembler, FragmentHeader};
use backchat_core::message_type::MessageType;
use backchat_core::Packet;
use serde_json::Value;

fn bytes(v: &Value) -> Vec<u8> {
    hex::decode(v.as_str().expect("hex string")).expect("valid hex")
}

#[test]
fn fragment_plan_and_reassembly_match_vectors() {
    let raw = include_str!("../../../fixtures/wire-format-test-vectors.json");
    let v: Value = serde_json::from_str(raw).expect("fixture JSON");
    let s = &v["fragmentation"];

    let sender: [u8; 8] = bytes(&s["senderID"]).try_into().unwrap();
    let frag_id: [u8; 8] = bytes(&s["fragmentIDHex"]).try_into().unwrap();
    let timestamp = s["timestampMillis"].as_u64().unwrap();
    let ttl = s["ttl"].as_u64().unwrap() as u8;
    let chunk = s["chunkSize"].as_u64().unwrap() as usize;

    let mut inner = Packet::new(MessageType::Message, sender, timestamp, bytes(&s["innerPayloadHex"]), ttl);
    inner.kind = s["originalType"].as_u64().unwrap() as u8;
    let inner_frame = inner.encode(false).unwrap();
    assert_eq!(inner_frame, bytes(&s["innerFrameHex"]));

    let fragments = plan_fragments_with(sender, None, timestamp, ttl, &inner_frame, chunk, frag_id);
    let expected: Vec<Vec<u8>> = s["fragmentPayloadsHex"].as_array().unwrap().iter().map(bytes).collect();
    let payloads: Vec<Vec<u8>> = fragments.iter().map(|f| f.payload.clone()).collect();
    assert_eq!(payloads, expected);

    let mut assembler = FragmentAssembler::default();
    let mut reassembled = None;
    for fragment in &fragments {
        let header = FragmentHeader::parse(fragment).expect("fragment header");
        if let Assembled::Complete(data) = assembler.append(&header, 1_000) {
            reassembled = Some(data);
        }
    }
    assert_eq!(reassembled.as_deref(), Some(&inner_frame[..]));
}
