//! Payload compression policy. Port of `CompressionUtil.swift`.
//!
//! The wire carries **raw DEFLATE** (no zlib header): Apple's
//! `COMPRESSION_ZLIB` emits it and Android uses `Deflater(nowrap = true)`.
//! Decoding also accepts a zlib-wrapped stream, as Android does, because
//! backchat before 0.2.1 sent those.
//!
//! Only newly built packets go through [`should_compress`]. A decoded packet
//! keeps its received encoding (see `packet::WirePayload`), so different
//! encoders never change the bytes a signature covers.

use std::io::Read;

/// Payloads shorter than this are never compressed.
pub const COMPRESSION_THRESHOLD: usize = 100;

/// Payloads at least this long are judged on every byte, as iOS before 2.1
/// and Android do; shorter ones on a sample of the first 256 bytes.
const WHOLE_PAYLOAD_RULE_MIN: usize = 512;

/// Under 90% of 256 distinct byte values: the pre-2.1 rule.
const WHOLE_PAYLOAD_MAX_UNIQUE: usize = 231;

/// Compress only when the payload is long enough and not already
/// high-entropy (ciphertext, compressed media).
pub fn should_compress(payload: &[u8]) -> bool {
    let count = payload.len();
    if count < COMPRESSION_THRESHOLD {
        return false;
    }
    if count >= WHOLE_PAYLOAD_RULE_MIN {
        return unique_bytes(payload) < WHOLE_PAYLOAD_MAX_UNIQUE;
    }
    // Small payloads: the limit sits about 3 sigma under what random bytes
    // would show (72 at n=100, 146 at n=256), so small ciphertext skips zlib.
    let sample = count.min(256);
    let max_unique = (sample * (420 - (sample >> 1))) >> 9;
    unique_bytes(&payload[..sample]) < max_unique
}

fn unique_bytes(data: &[u8]) -> usize {
    let mut seen = [false; 256];
    let mut unique = 0;
    for &b in data {
        if !seen[b as usize] {
            seen[b as usize] = true;
            unique += 1;
        }
    }
    unique
}

/// Raw DEFLATE, returned only when it actually saves bytes.
pub fn compress(payload: &[u8]) -> Option<Vec<u8>> {
    use flate2::write::DeflateEncoder;
    use std::io::Write;
    if payload.len() < COMPRESSION_THRESHOLD {
        return None;
    }
    let mut enc = DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(payload).ok()?;
    let out = enc.finish().ok()?;
    (!out.is_empty() && out.len() < payload.len()).then_some(out)
}

/// Inflate to exactly `original_size` bytes. Tries raw DEFLATE first, then a
/// zlib-wrapped stream. Output is bounded, so a lying size cannot balloon.
pub fn decompress(compressed: &[u8], original_size: usize) -> Option<Vec<u8>> {
    if compressed.is_empty() || original_size == 0 {
        return None;
    }
    inflate_exact(flate2::read::DeflateDecoder::new(compressed), original_size)
        .or_else(|| inflate_exact(flate2::read::ZlibDecoder::new(compressed), original_size))
}

fn inflate_exact(decoder: impl Read, original_size: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(original_size);
    decoder.take(original_size as u64 + 1).read_to_end(&mut out).ok()?;
    (out.len() == original_size).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Same xorshift the upstream tests use.
    struct Seeded(u64);
    impl Seeded {
        fn next(&mut self) -> u8 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 24) as u8
        }
    }

    fn pre21_rule(data: &[u8]) -> bool {
        data.len() >= COMPRESSION_THRESHOLD
            && (unique_bytes(data) as f64) / (data.len().min(256) as f64) < 0.9
    }

    #[test]
    fn roundtrip_is_raw_deflate() {
        let text = "the mesh is up near the north gate; relay through the market. ".repeat(4);
        let packed = compress(text.as_bytes()).unwrap();
        assert_ne!(packed[0], 0x78, "no zlib header on the wire");
        assert_eq!(decompress(&packed, text.len()).unwrap(), text.as_bytes());
    }

    #[test]
    fn zlib_wrapped_streams_still_decode() {
        use flate2::write::ZlibEncoder;
        use std::io::Write;
        let text = b"older backchat builds sent zlib-wrapped payloads like this one ".repeat(3);
        let mut enc = ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(&text).unwrap();
        assert_eq!(decompress(&enc.finish().unwrap(), text.len()).unwrap(), text);
    }

    #[test]
    fn wrong_original_size_is_refused() {
        let text = b"abcdefgh".repeat(40);
        let packed = compress(&text).unwrap();
        assert!(decompress(&packed, text.len() - 1).is_none());
        assert!(decompress(&packed, text.len() + 1).is_none());
    }

    #[test]
    fn large_payload_decision_matches_pre21_rule() {
        let mut rng = Seeded(0x1987);
        for size in [512, 513, 600, 1000, 4096, 46_000] {
            for alphabet in [8u32, 64, 128, 200, 230, 231, 256] {
                let payload: Vec<u8> =
                    (0..size).map(|_| (rng.next() as u32 % alphabet) as u8).collect();
                assert_eq!(should_compress(&payload), pre21_rule(&payload), "size {size}, alphabet {alphabet}");
            }
        }
    }

    #[test]
    fn large_payload_limit_is_231_unique_bytes() {
        let under: Vec<u8> = (0..600).map(|i| (i % 230) as u8).collect();
        let at: Vec<u8> = (0..600).map(|i| (i % 231) as u8).collect();
        assert!(should_compress(&under));
        assert!(!should_compress(&at));
    }

    #[test]
    fn header_tables_before_high_entropy_body_are_not_compressed() {
        let mut data = vec![0u8; 320];
        data.extend(0..=255u8);
        assert!(!should_compress(&data));
    }

    #[test]
    fn small_ciphertext_skips_compression() {
        for size in [100u64, 128, 256, 400, 511] {
            let mut rng = Seeded(size.wrapping_mul(0x9E37_79B9));
            let data: Vec<u8> = (0..size).map(|_| rng.next()).collect();
            assert!(!should_compress(&data), "size {size}");
        }
    }
}
