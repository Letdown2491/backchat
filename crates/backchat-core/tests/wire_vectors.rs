//! Conformance against upstream's shared cross-platform wire vectors.
//!
//! Source: `docs/wire-format-test-vectors.json` in permissionlesstech/bitchat
//! (copied verbatim to `fixtures/wire-format-test-vectors.json`). iOS replays
//! the same file in `WireFormatVectorTests` and `WireFormatAppVectorTests`, so
//! when upstream changes it, copying the new file here is the port.
//!
//! Not replayed: `filePacket` (backchat has no file transfer yet) and
//! `fragmentation` (lives in `backchat-ble`, see its `wire_vectors` test).

use backchat_core::capabilities::PeerCapabilities;
use backchat_core::identity::MeshIdentity;
use backchat_core::noise_payload::{NoisePayloadType, PRERELEASE_PRIVATE_FILE_RAW};
use backchat_core::packet::FLAG_IS_COMPRESSED;
use backchat_core::padding;
use backchat_core::peer_id::PeerId;
use backchat_core::tlv::{AnnouncementPacket, AuthenticatedPeerStatePacket, PrivateMessagePacket};
use backchat_core::Packet;
use serde_json::Value;
use sha2::Digest;

fn vectors() -> Value {
    let raw = include_str!("../../../fixtures/wire-format-test-vectors.json");
    let v: Value = serde_json::from_str(raw).expect("fixture JSON");
    assert_eq!(v["schemaVersion"], 1, "upstream changed the vector schema: update this test");
    v
}

fn bytes(v: &Value) -> Vec<u8> {
    hex::decode(v.as_str().expect("hex string")).expect("valid hex")
}

fn id8(v: &Value) -> [u8; 8] {
    bytes(v).try_into().expect("8-byte id")
}

fn key32(v: &Value) -> [u8; 32] {
    bytes(v).try_into().expect("32-byte key")
}

fn opt_id8(v: &Value) -> Option<[u8; 8]> {
    (!v.is_null()).then(|| id8(v))
}

fn opt_route(v: &Value) -> Option<Vec<[u8; 8]>> {
    v.as_array().map(|hops| hops.iter().map(id8).collect())
}

fn signing_public_key(v: &Value) -> [u8; 32] {
    key32(&v["inputs"]["signingPublicKey"])
}

#[test]
fn signing_key_matches_seed() {
    let v = vectors();
    let seed = key32(&v["inputs"]["signingSeed"]);
    let key = ed25519_dalek::SigningKey::from_bytes(&seed);
    assert_eq!(key.verifying_key().to_bytes(), signing_public_key(&v));
}

#[test]
fn frames_encode_and_decode_byte_exactly() {
    let v = vectors();
    for case in v["binaryProtocol"]["frames"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let mut packet = Packet::new(
            backchat_core::message_type::MessageType::Message,
            id8(&case["senderID"]),
            case["timestampMillis"].as_u64().unwrap(),
            bytes(&case["payloadHex"]),
            case["ttl"].as_u64().unwrap() as u8,
        );
        packet.kind = case["type"].as_u64().unwrap() as u8;
        packet.version = case["version"].as_u64().unwrap() as u8;
        packet.recipient_id = opt_id8(&case["recipientID"]);
        packet.route = opt_route(&case["route"]);
        packet.is_rsr = case["isRSR"].as_bool().unwrap();
        packet.signature = (!case["signatureHex"].is_null())
            .then(|| bytes(&case["signatureHex"]).try_into().unwrap());

        let unpadded = bytes(&case["unpaddedHex"]);
        let padded = bytes(&case["paddedHex"]);
        assert_eq!(packet.encode(false).unwrap(), unpadded, "unpadded encode {name}");
        assert_eq!(packet.encode(true).unwrap(), padded, "padded encode {name}");
        for (label, wire) in [("unpadded", &unpadded), ("padded", &padded)] {
            let decoded = Packet::decode(wire).unwrap_or_else(|e| panic!("decode {label} {name}: {e}"));
            assert_eq!(decoded, packet, "decode {label} {name}");
        }
    }
}

#[test]
fn padding_block_rules_and_pkcs7() {
    let v = vectors();
    let p = &v["padding"];
    for e in p["wireBlockSizes"].as_array().unwrap() {
        let input = e["inputLength"].as_u64().unwrap() as usize;
        assert_eq!(padding::wire_block_size(input), e["targetLength"].as_u64().unwrap() as usize, "wire {input}");
    }
    for e in p["signingBlockSizes"].as_array().unwrap() {
        let input = e["inputLength"].as_u64().unwrap() as usize;
        assert_eq!(padding::signing_block_size(input), e["targetLength"].as_u64().unwrap() as usize, "signing {input}");
    }
    for s in p["pkcs7Samples"].as_array().unwrap() {
        let input = bytes(&s["inputHex"]);
        let expected = bytes(&s["paddedHex"]);
        let padded = padding::pad(&input, s["targetLength"].as_u64().unwrap() as usize);
        assert_eq!(padded, expected);
        assert_eq!(padding::unpad(&padded), &input[..]);
    }
}

/// The interop case that matters most: a packet compressed by another
/// client's DEFLATE encoder (or left uncompressed where we would compress)
/// must verify and relay with the originator's exact bytes.
#[test]
fn foreign_wire_payloads_survive_verify_and_relay() {
    let v = vectors();
    let key = signing_public_key(&v);
    for case in v["wirePayloadInterop"]["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let wire = bytes(&case["wireFrameHex"]);
        let preimage = bytes(&case["signingPreimageHex"]);
        let relayed_expected = bytes(&case["relayedWireFrameHex"]);
        let payload = case["payloadUTF8"].as_str().unwrap().as_bytes();

        let decoded = Packet::decode(&wire).unwrap_or_else(|e| panic!("decode {name}: {e}"));
        assert_eq!(decoded.version as u64, case["version"].as_u64().unwrap());
        assert_eq!(decoded.kind as u64, case["type"].as_u64().unwrap());
        assert_eq!(decoded.ttl as u64, case["ttl"].as_u64().unwrap());
        assert_eq!(decoded.timestamp, case["timestampMillis"].as_u64().unwrap());
        assert_eq!(decoded.sender_id, id8(&case["senderID"]));
        assert_eq!(decoded.recipient_id, opt_id8(&case["recipientID"]));
        assert_eq!(decoded.route, opt_route(&case["route"]));
        assert_eq!(decoded.payload, payload, "payload {name}");
        assert_eq!(decoded.signature.map(|s| s.to_vec()), Some(bytes(&case["signatureHex"])));

        let re_encoded = decoded.encode(false).unwrap();
        assert_eq!(re_encoded, wire, "byte-exact re-encode {name}");
        assert_eq!(
            re_encoded[11] & FLAG_IS_COMPRESSED != 0,
            case["isCompressedOnWire"].as_bool().unwrap(),
            "compressed flag {name}"
        );

        assert_eq!(decoded.to_signing_bytes().unwrap(), preimage, "preimage {name}");
        assert!(MeshIdentity::verify_packet(&key, &decoded), "signature {name}");

        let mut relayed = decoded.clone();
        relayed.ttl = case["relayTTL"].as_u64().unwrap() as u8;
        relayed.is_rsr = case["relayIsRSR"].as_bool().unwrap();
        let relayed_bytes = relayed.encode(false).unwrap();
        assert_eq!(relayed_bytes, relayed_expected, "byte-exact relay {name}");

        let next_hop = Packet::decode(&relayed_bytes).unwrap();
        assert_eq!(next_hop.payload, payload);
        assert!(MeshIdentity::verify_packet(&key, &next_hop), "relayed signature {name}");
    }
}

#[test]
fn peer_id_and_capabilities() {
    let v = vectors();
    let pid = &v["peerID"];
    let pk = key32(&pid["publicKeyHex"]);
    let fingerprint = sha2::Sha256::digest(pk);
    assert_eq!(hex::encode(fingerprint), pid["fingerprintHex"].as_str().unwrap());
    let peer = PeerId::from_noise_static_public_key(&pk);
    assert_eq!(peer.mesh_bytes().map(hex::encode).as_deref(), pid["routingDataHex"].as_str());
    assert_eq!(peer.mesh_bytes().map(hex::encode).as_deref(), pid["shortPeerID"].as_str());

    for case in v["peerCapabilities"]["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let caps = PeerCapabilities(case["rawValue"].as_u64().unwrap());
        let expected = bytes(&case["encodedHex"]);
        // Upstream encodes "no capabilities" as one zero byte on this path;
        // backchat omits the TLV entirely instead, so only check decoding.
        if caps.0 != 0 {
            assert_eq!(caps.encode(), expected, "encode caps {name}");
        }
        assert_eq!(PeerCapabilities::decode(&expected), caps, "decode caps {name}");
    }
}

#[test]
fn announcement_packets() {
    let v = vectors();
    for case in v["announcementPacket"]["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let packet = AnnouncementPacket {
            nickname: case["nickname"].as_str().unwrap().to_string(),
            noise_public_key: key32(&case["noisePublicKey"]),
            signing_public_key: key32(&case["signingPublicKey"]),
            direct_neighbors: opt_route(&case["directNeighbors"]),
            capabilities: case["capabilitiesRawValue"].as_u64().map(PeerCapabilities),
            bridge_geohash: case["bridgeGeohash"].as_str().map(str::to_string),
        };
        let expected = bytes(&case["encodedHex"]);
        assert_eq!(packet.encode().unwrap(), expected, "encode {name}");
        assert_eq!(AnnouncementPacket::decode(&expected).unwrap(), packet, "decode {name}");
    }
}

#[test]
fn authenticated_peer_state_packet() {
    let v = vectors();
    let s = &v["authenticatedPeerStatePacket"];
    let packet = AuthenticatedPeerStatePacket {
        capabilities: PeerCapabilities(s["capabilitiesRawValue"].as_u64().unwrap()),
        signing_public_key: key32(&s["signingPublicKey"]),
    };
    let expected = bytes(&s["encodedHex"]);
    assert_eq!(packet.encode().unwrap(), expected);
    assert_eq!(AuthenticatedPeerStatePacket::decode(&expected).unwrap(), packet);
}

#[test]
fn private_message_packet() {
    let v = vectors();
    let s = &v["privateMessagePacket"];
    let packet = PrivateMessagePacket {
        message_id: s["messageID"].as_str().unwrap().to_string(),
        content: s["content"].as_str().unwrap().to_string(),
    };
    let expected = bytes(&s["encodedHex"]);
    assert_eq!(packet.encode().unwrap(), expected);
    assert_eq!(PrivateMessagePacket::decode(&expected).unwrap(), packet);
}

/// A Noise payload is `[type byte][body]`; the vectors pin the type table.
#[test]
fn noise_payload_types() {
    let v = vectors();
    for case in v["noisePayload"]["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let type_byte = case["typeByte"].as_u64().unwrap() as u8;
        let ty = NoisePayloadType::from_u8(type_byte).unwrap_or_else(|| panic!("type {name}"));
        assert_eq!(ty as u8, type_byte, "{name}");
        let mut encoded = vec![type_byte];
        encoded.extend(bytes(&case["bodyHex"]));
        assert_eq!(encoded, bytes(&case["encodedHex"]), "{name}");
    }
    let alias = bytes(&v["noisePayload"]["legacyPrivateFileAliasHex"]);
    assert_eq!(alias[0], PRERELEASE_PRIVATE_FILE_RAW);
    assert!(NoisePayloadType::is_private_file(Some(alias[0])));
    assert_eq!(&alias[1..], &[0xDE, 0xAD, 0xBE, 0xEF]);
}

// ---------------------------------------------------------------------------
// Port of upstream `SigningPreimageTests.swift`: the signing preimage keeps
// the pre-2.0 buckets, and verification also accepts what 2.0.0-2.1.0 signed.
// ---------------------------------------------------------------------------

/// Signatures by seed 0x42.. over `preimage_packet(600)`, made by the 1.8.1
/// rule and by the 2.0.0-2.1.0 wire-stride rule.
const SIGNED_BY_OLD_RULE: &str = "29692d48c5394d44af01038cd6d39c5974793e2bb75f60ee00722200dea09b292901f3181bd5f23f071085cbd3a78c2262f200d24ee35a8a2e618675cea45800";
const SIGNED_BY_STRIDE_RULE: &str = "d2c234eeacf2c8c6a464840282f958354bd543099ba845e9ee0a0083a15b1f7be655be92b5a87723d4d18f091c4b772b2ce7d3e6715624af27855aacf2fff504";

/// A public message with an incompressible payload; `size` is the unsigned
/// frame length (14-byte header + 8-byte sender + payload).
fn preimage_packet(size: usize) -> Packet {
    let mut payload = Vec::new();
    let mut block = b"bitchat-f1".to_vec();
    while payload.len() < size - 22 {
        let digest = sha2::Sha256::digest(&block).to_vec();
        payload.extend_from_slice(&digest);
        block = digest;
    }
    payload.truncate(size - 22);
    Packet::new(backchat_core::message_type::MessageType::Message, [0xAB; 8], 1_764_460_800_000, payload, 7)
}

#[test]
fn signing_preimage_keeps_the_old_blocks() {
    let sizes = [
        (200, 256), (240, 256), (241, 241), (255, 255), (256, 256), (300, 512),
        (497, 497), (600, 600), (768, 768), (900, 1024), (1009, 1009), (1100, 1100),
        (1500, 1500), (1800, 2048), (2040, 2040), (2100, 2100),
    ];
    for (unsigned, preimage) in sizes {
        let packet = preimage_packet(unsigned);
        assert_eq!(packet.encode(false).unwrap().len(), unsigned);
        assert_eq!(packet.to_signing_bytes().unwrap().len(), preimage, "unsigned {unsigned}");
    }
}

#[test]
fn both_signing_rules_verify() {
    let key = ed25519_dalek::SigningKey::from_bytes(&[0x42; 32]).verifying_key().to_bytes();
    let preimage = preimage_packet(600).to_signing_bytes().unwrap();
    let old: [u8; 64] = hex::decode(SIGNED_BY_OLD_RULE).unwrap().try_into().unwrap();
    let stride: [u8; 64] = hex::decode(SIGNED_BY_STRIDE_RULE).unwrap().try_into().unwrap();
    assert!(MeshIdentity::verify(&key, &old, &preimage));
    assert!(!MeshIdentity::verify(&key, &stride, &preimage));

    for sig in [old, stride] {
        let mut packet = preimage_packet(600);
        packet.signature = Some(sig);
        assert!(MeshIdentity::verify_packet(&key, &packet));
    }
}

#[test]
fn one_preimage_where_both_rules_agree() {
    for size in [200, 256, 300, 768, 900, 1800, 2100] {
        let preimages = preimage_packet(size).signing_preimages_for_verification().unwrap();
        assert_eq!(preimages.len(), 1, "unsigned {size}");
    }
    assert_eq!(preimage_packet(600).signing_preimages_for_verification().unwrap().len(), 2);
}
