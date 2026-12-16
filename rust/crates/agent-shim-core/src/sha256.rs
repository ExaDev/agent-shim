//! SHA-256, for the digests the statusline keeps of call ids and names (not for anything a secret depends on).

const ROUND_CONSTANTS: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

const INITIAL_STATE: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

const BLOCK_BYTES: usize = 64;
const LENGTH_BYTES: usize = 8;

fn compress(state: &mut [u32; 8], block: &[u8]) {
    let mut schedule = [0u32; 64];
    for (at, word) in block.as_chunks::<4>().0.iter().enumerate() {
        schedule[at] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
    }
    for at in 16..64 {
        let slow = schedule[at - 15].rotate_right(7)
            ^ schedule[at - 15].rotate_right(18)
            ^ (schedule[at - 15] >> 3);
        let fast = schedule[at - 2].rotate_right(17)
            ^ schedule[at - 2].rotate_right(19)
            ^ (schedule[at - 2] >> 10);
        schedule[at] = schedule[at - 16]
            .wrapping_add(slow)
            .wrapping_add(schedule[at - 7])
            .wrapping_add(fast);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for at in 0..64 {
        let sum1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let choose = (e & f) ^ (!e & g);
        let first = h
            .wrapping_add(sum1)
            .wrapping_add(choose)
            .wrapping_add(ROUND_CONSTANTS[at])
            .wrapping_add(schedule[at]);
        let sum0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let majority = (a & b) ^ (a & c) ^ (b & c);
        let second = sum0.wrapping_add(majority);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(first);
        d = c;
        c = b;
        b = a;
        a = first.wrapping_add(second);
    }
    for (slot, added) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
        *slot = slot.wrapping_add(added);
    }
}

/// The SHA-256 digest of `data`.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut state = INITIAL_STATE;
    let mut padded = data.to_vec();
    padded.push(0x80);
    while padded.len() % BLOCK_BYTES != BLOCK_BYTES - LENGTH_BYTES {
        padded.push(0);
    }
    padded.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for block in padded.as_chunks::<BLOCK_BYTES>().0 {
        compress(&mut state, block);
    }
    let mut digest = [0u8; 32];
    for (bytes, word) in digest.as_chunks_mut::<4>().0.iter_mut().zip(state) {
        bytes.copy_from_slice(&word.to_be_bytes());
    }
    digest
}

const BASE64_URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// `bytes` in the URL-safe base64 alphabet, without padding.
pub fn base64url(bytes: &[u8]) -> String {
    let mut text = String::new();
    for group in bytes.chunks(3) {
        let value = group.iter().enumerate().fold(0u32, |acc, (at, byte)| {
            acc | (u32::from(*byte) << (16 - 8 * at))
        });
        let characters = group.len() + 1;
        for at in 0..characters {
            text.push(char::from(
                BASE64_URL[((value >> (18 - 6 * at)) & 0x3f) as usize],
            ));
        }
    }
    text
}

/// `bytes` as lower-case hexadecimal.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Incremental SHA-256 hasher supporting mid-stream digest snapshotting via `Clone`.
#[derive(Clone, Debug)]
pub struct Sha256Hasher {
    state: [u32; 8],
    buf: [u8; BLOCK_BYTES],
    buf_len: usize,
    total_bits: u64,
}

impl Default for Sha256Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256Hasher {
    /// Initializes an empty SHA-256 computation.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: INITIAL_STATE,
            buf: [0u8; BLOCK_BYTES],
            buf_len: 0,
            total_bits: 0,
        }
    }

    /// Feeds arbitrary byte chunks into the running digest state.
    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bits = self
            .total_bits
            .wrapping_add((data.len() as u64).wrapping_mul(8));
        if self.buf_len > 0 {
            let take = (BLOCK_BYTES - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == BLOCK_BYTES {
                let block = self.buf;
                compress(&mut self.state, &block);
                self.buf_len = 0;
            }
        }
        let (chunks, rem) = data.as_chunks::<BLOCK_BYTES>();
        for chunk in chunks {
            compress(&mut self.state, chunk);
        }
        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    /// Completes padding and returns the 32-byte digest.
    #[must_use]
    pub fn finalize(mut self) -> [u8; 32] {
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > BLOCK_BYTES - LENGTH_BYTES {
            self.buf[self.buf_len..].fill(0);
            let block = self.buf;
            compress(&mut self.state, &block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..BLOCK_BYTES - LENGTH_BYTES].fill(0);
        self.buf[BLOCK_BYTES - LENGTH_BYTES..].copy_from_slice(&self.total_bits.to_be_bytes());
        let block = self.buf;
        compress(&mut self.state, &block);
        let mut digest = [0u8; 32];
        for (bytes, word) in digest.as_chunks_mut::<4>().0.iter_mut().zip(self.state) {
            bytes.copy_from_slice(&word.to_be_bytes());
        }
        digest
    }

    /// Completes padding and returns the lowercase hexadecimal digest.
    #[must_use]
    pub fn finalize_hex(self) -> String {
        hex(&self.finalize())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_hasher_and_clone_match_one_shot_sha256() {
        for len in [0usize, 1, 55, 56, 63, 64, 65, 119, 128, 250] {
            let input: Vec<u8> = (0..len)
                .map(|i| (i.wrapping_mul(37) & 0xff) as u8)
                .collect();
            let mut hasher = Sha256Hasher::new();
            for chunk in input.chunks(7) {
                hasher.update(chunk);
            }
            assert_eq!(hasher.finalize(), sha256(&input), "mismatch at len={len}");
        }

        let mut h = Sha256Hasher::new();
        h.update(b"prefix-message-");
        let snapshot = h.clone();
        h.update(b"suffix-message");
        assert_eq!(snapshot.finalize_hex(), hex(&sha256(b"prefix-message-")));
        assert_eq!(
            h.finalize_hex(),
            hex(&sha256(b"prefix-message-suffix-message"))
        );
    }
}
