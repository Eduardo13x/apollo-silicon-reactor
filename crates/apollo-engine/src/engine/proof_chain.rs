//! Byte-level SHA-256 hash chaining for decision certificates and audit windows.
//!
//! Pure Rust (FIPS 180-4) with zero external dependencies. This provides exact
//! bit-level tamper evidence across a sequence (saga / event chain): any 1-bit
//! flip, reorder, dropped step, or wrong predecessor invalidates the chain.

const DOMAIN_TAG: &[u8] = b"apollo-proof-chain-v1\0";

/// Initial digest before step 0 of any proof chain.
pub const GENESIS_DIGEST: [u8; 32] = [0_u8; 32];

const K: [u32; 64] = [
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

/// Compute FIPS 180-4 SHA-256 over `data`.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0_u32; 64];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            let base = i * 4;
            *word = u32::from_be_bytes([
                chunk[base],
                chunk[base + 1],
                chunk[base + 2],
                chunk[base + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0_u8; 32];
    for (i, word) in h.into_iter().enumerate() {
        let bytes = word.to_be_bytes();
        out[i * 4..i * 4 + 4].copy_from_slice(&bytes);
    }
    out
}

/// Lowercase hexadecimal representation of a SHA-256 digest.
pub fn hex_digest(digest: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(64);
    for &byte in digest {
        s.push(HEX[(byte >> 4) as usize] as char);
        s.push(HEX[(byte & 0x0f) as usize] as char);
    }
    s
}

/// First 16 hex characters (64 bits) of a digest for compact operator output.
pub fn short_hex(digest: &[u8; 32]) -> String {
    hex_digest(digest)[..16].to_owned()
}

/// Validation failure while checking a byte-level saga/event chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainError {
    SequenceMismatch { expected: u64, found: u64 },
    PrevDigestMismatch { seq: u64 },
    DigestMismatch { seq: u64 },
    SequenceOverflow,
    CommitmentMismatch,
}

impl std::fmt::Display for ChainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SequenceMismatch { expected, found } => {
                write!(
                    f,
                    "secuencia de cadena rota: esperado {expected}, encontrado {found}"
                )
            }
            Self::PrevDigestMismatch { seq } => {
                write!(f, "enlace previo invalido en el paso {seq}")
            }
            Self::DigestMismatch { seq } => {
                write!(f, "digest SHA-256 no coincide en el paso {seq}")
            }
            Self::SequenceOverflow => write!(f, "desbordamiento de secuencia en cadena"),
            Self::CommitmentMismatch => write!(
                f,
                "longitud o digest final no coincide con el compromiso esperado"
            ),
        }
    }
}

impl std::error::Error for ChainError {}

/// Single cryptographic link in a deterministic event/saga chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChainLink {
    pub seq: u64,
    pub prev_digest: [u8; 32],
    pub digest: [u8; 32],
}

impl ChainLink {
    pub fn compute(seq: u64, prev_digest: [u8; 32], payload: &[u8]) -> Self {
        let mut buf = Vec::with_capacity(DOMAIN_TAG.len() + 8 + 32 + 8 + payload.len());
        buf.extend_from_slice(DOMAIN_TAG);
        buf.extend_from_slice(&seq.to_le_bytes());
        buf.extend_from_slice(&prev_digest);
        buf.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        buf.extend_from_slice(payload);
        Self {
            seq,
            prev_digest,
            digest: sha256(&buf),
        }
    }

    pub fn verify(
        &self,
        expected_seq: u64,
        expected_prev: [u8; 32],
        payload: &[u8],
    ) -> Result<(), ChainError> {
        if self.seq != expected_seq {
            return Err(ChainError::SequenceMismatch {
                expected: expected_seq,
                found: self.seq,
            });
        }
        if self.prev_digest != expected_prev {
            return Err(ChainError::PrevDigestMismatch { seq: self.seq });
        }
        let recomputed = Self::compute(expected_seq, expected_prev, payload);
        if self.digest != recomputed.digest {
            return Err(ChainError::DigestMismatch { seq: self.seq });
        }
        Ok(())
    }
}

/// Incremental, constant-memory head of a chained byte-level verification saga.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProofChain {
    next_seq: u64,
    head: [u8; 32],
}

impl Default for ProofChain {
    fn default() -> Self {
        Self::new()
    }
}

impl ProofChain {
    pub const fn new() -> Self {
        Self {
            next_seq: 0,
            head: GENESIS_DIGEST,
        }
    }

    pub const fn len(&self) -> u64 {
        self.next_seq
    }

    pub const fn is_empty(&self) -> bool {
        self.next_seq == 0
    }

    pub const fn head(&self) -> [u8; 32] {
        self.head
    }

    pub fn append(&mut self, payload: &[u8]) -> Result<ChainLink, ChainError> {
        let next = self
            .next_seq
            .checked_add(1)
            .ok_or(ChainError::SequenceOverflow)?;
        let link = ChainLink::compute(self.next_seq, self.head, payload);
        self.head = link.digest;
        self.next_seq = next;
        Ok(link)
    }

    pub fn short_head(&self) -> String {
        short_hex(&self.head)
    }
}

/// Verify an ordered sequence of `(link, canonical_payload)` starting at genesis.
pub fn verify_sequence<'a>(
    items: impl IntoIterator<Item = (&'a ChainLink, &'a [u8])>,
) -> Result<[u8; 32], ChainError> {
    let mut expected_seq = 0_u64;
    let mut expected_prev = GENESIS_DIGEST;
    for (link, payload) in items {
        link.verify(expected_seq, expected_prev, payload)?;
        expected_prev = link.digest;
        expected_seq = expected_seq
            .checked_add(1)
            .ok_or(ChainError::SequenceOverflow)?;
    }
    Ok(expected_prev)
}

/// A commitment must be obtained independently of the sequence being checked.
/// An untrusted producer can otherwise rewrite both the events and commitment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChainCommitment {
    pub count: u64,
    pub head: [u8; 32],
}

impl ProofChain {
    pub fn commitment(&self) -> ChainCommitment {
        ChainCommitment {
            count: self.len(),
            head: self.head(),
        }
    }
}

/// Verify every byte and reject valid prefixes, extensions and rewritten chains
/// against an independently trusted commitment. Uses constant auxiliary memory.
pub fn verify_committed_sequence<'a>(
    items: impl IntoIterator<Item = (&'a ChainLink, &'a [u8])>,
    expected: ChainCommitment,
) -> Result<(), ChainError> {
    let mut count = 0_u64;
    let mut head = GENESIS_DIGEST;
    for (link, payload) in items {
        if count >= expected.count {
            return Err(ChainError::CommitmentMismatch);
        }
        link.verify(count, head, payload)?;
        count = count.checked_add(1).ok_or(ChainError::SequenceOverflow)?;
        head = link.digest;
    }
    if count != expected.count || head != expected.head {
        return Err(ChainError::CommitmentMismatch);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commitment_rejects_truncation_extension_and_rewritten_history() {
        let mut chain = ProofChain::new();
        let a = chain.append(b"input").unwrap();
        let b = chain.append(b"output").unwrap();
        let expected = chain.commitment();
        assert_eq!(
            verify_committed_sequence([(&a, &b"input"[..]), (&b, &b"output"[..])], expected),
            Ok(())
        );
        assert_eq!(
            verify_committed_sequence([(&a, &b"input"[..])], expected),
            Err(ChainError::CommitmentMismatch)
        );
        let c = chain.append(b"extra").unwrap();
        assert_eq!(
            verify_committed_sequence(
                [
                    (&a, &b"input"[..]),
                    (&b, &b"output"[..]),
                    (&c, &b"extra"[..])
                ],
                expected
            ),
            Err(ChainError::CommitmentMismatch)
        );
        let forged = ChainLink::compute(1, a.digest, b"forged");
        assert_eq!(
            verify_committed_sequence([(&a, &b"input"[..]), (&forged, &b"forged"[..])], expected),
            Err(ChainError::CommitmentMismatch)
        );
    }

    #[test]
    fn sha256_matches_fips_180_4_vectors() {
        assert_eq!(
            hex_digest(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex_digest(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex_digest(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn chain_detects_single_bit_flip_reorder_drop_and_wrong_prev() {
        let payloads: [&[u8]; 3] = [b"step-0", b"step-1", b"step-2"];
        let mut chain = ProofChain::new();
        let links: Vec<_> = payloads.iter().map(|p| chain.append(p).unwrap()).collect();

        let head = verify_sequence(links.iter().zip(payloads.iter().copied())).unwrap();
        assert_eq!(head, chain.head());
        assert_eq!(chain.len(), 3);

        // Single-bit flip in middle payload.
        let tampered = b"step-0";
        let err = verify_sequence([
            (&links[0], payloads[0]),
            (&links[1], tampered.as_slice()),
            (&links[2], payloads[2]),
        ]);
        assert_eq!(err, Err(ChainError::DigestMismatch { seq: 1 }));

        // Reordered links.
        let err = verify_sequence([
            (&links[1], payloads[1]),
            (&links[0], payloads[0]),
            (&links[2], payloads[2]),
        ]);
        assert_eq!(
            err,
            Err(ChainError::SequenceMismatch {
                expected: 0,
                found: 1
            })
        );

        // Dropped middle link.
        let err = verify_sequence([(&links[0], payloads[0]), (&links[2], payloads[2])]);
        assert_eq!(
            err,
            Err(ChainError::SequenceMismatch {
                expected: 1,
                found: 2
            })
        );

        // Wrong predecessor digest even with matching seq.
        let mut forged = links[1];
        forged.prev_digest[0] ^= 0x01;
        let err = verify_sequence([(&links[0], payloads[0]), (&forged, payloads[1])]);
        assert_eq!(err, Err(ChainError::PrevDigestMismatch { seq: 1 }));
    }
}
