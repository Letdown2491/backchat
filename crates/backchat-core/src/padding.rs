//! PKCS#7-style bucket padding. Port of `BitFoundation/MessagePadding.swift`.
//!
//! Two block tables live side by side upstream since 2.1.1:
//!
//! - **Wire** buckets use a 256-byte stride up to 2048, so every frame of
//!   1..=2048 bytes needs 0..=255 pad bytes and none goes out unpadded.
//! - **Signing** buckets keep the pre-2.0 rule (256/512/1024/2048 with a
//!   16-byte allowance) because iOS 1.x and Android still sign and verify
//!   with it. Changing it would break every signature on the mesh.

/// Wire padding buckets (256-byte stride).
pub const WIRE_BLOCK_SIZES: [usize; 8] = [256, 512, 768, 1024, 1280, 1536, 1792, 2048];

/// Signing-preimage buckets (the pre-2.0 rule).
pub const SIGNING_BLOCK_SIZES: [usize; 4] = [256, 512, 1024, 2048];

/// Pad `data` up to `target_size` with PKCS#7-style padding (every pad byte
/// equals the pad length). Declines when more than 255 bytes would be
/// needed: the frame then goes out at its natural length, by upstream rule.
pub fn pad(data: &[u8], target_size: usize) -> Vec<u8> {
    let mut out = data.to_vec();
    let padding_needed = target_size.saturating_sub(out.len());
    if out.len() < target_size && padding_needed > 0 && padding_needed <= 255 {
        out.extend(std::iter::repeat_n(padding_needed as u8, padding_needed));
    }
    out
}

/// Strip valid PKCS#7 padding; returns `data` unchanged when the tail is not
/// valid padding (upstream behavior: never fails, just gives up).
pub fn unpad(data: &[u8]) -> &[u8] {
    let Some(&last) = data.last() else { return data };
    let padding_length = last as usize;
    if padding_length == 0 || padding_length > data.len() {
        return data;
    }
    let tail = &data[data.len() - padding_length..];
    if tail.iter().any(|&b| b != last) {
        return data;
    }
    &data[..data.len() - padding_length]
}

/// Smallest wire bucket that fits `data_size`. Oversized frames are returned
/// as-is (they get fragmented anyway).
pub fn wire_block_size(data_size: usize) -> usize {
    WIRE_BLOCK_SIZES
        .iter()
        .copied()
        .find(|&block| data_size <= block)
        .unwrap_or(data_size)
}

/// Bucket for the Ed25519 signing preimage: the pre-2.0 rule, which counts a
/// 16-byte AEAD tag allowance on top of the frame.
pub fn signing_block_size(data_size: usize) -> usize {
    let total = data_size + 16;
    SIGNING_BLOCK_SIZES
        .iter()
        .copied()
        .find(|&block| total <= block)
        .unwrap_or(data_size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_within_255() {
        let data = [0u8; 100];
        let padded = pad(&data, wire_block_size(100));
        assert_eq!(padded.len(), 256);
        assert_eq!(unpad(&padded), &data[..]);
    }

    #[test]
    fn too_far_from_bucket_stays_unpadded() {
        let data = [0u8; 100];
        // Needs 1948 pad bytes to reach 2048: declined by upstream rule.
        let padded = pad(&data, 2048);
        assert_eq!(padded.len(), 100);
    }

    #[test]
    fn every_wire_frame_up_to_2048_is_padded() {
        for len in 1..=2048 {
            let padded = pad(&vec![0xAA; len], wire_block_size(len));
            assert_eq!(padded.len() % 256, 0, "frame of {len} bytes");
        }
    }
}
