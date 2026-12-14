//! LXMF message stamping.
//!
//! An LXMF stamp is not a signature. For a message delivered directly it is 32
//! bytes of brute-forced randomness chosen so that
//!
//! ```text
//! SHA256(workblock ‖ stamp) <= 2^(256 - cost)
//! ```
//!
//! i.e. the digest has at least `cost` leading zero bits. The *sender* pays for
//! the stamp in CPU, and the receiver can verify it with a single hash. (The
//! signed 32-byte stamp used when a propagation node relays for you is a
//! different thing entirely and is not implemented here.)
//!
//! The workblock is 3000 rounds of HKDF-SHA256 over the message hash, so it is
//! 768 000 bytes — larger than the whole rest of a message, and larger than most
//! of the RAM on a T-Deck. Two properties of SHA-256 make that tolerable:
//!
//! * it is a Merkle–Damgård construction, so the state after absorbing the
//!   workblock is all a candidate stamp needs, and each candidate costs one
//!   extra 64-byte block rather than another 768 KB. [`StampWork`] exploits
//!   this: brute-forcing a cost-16 stamp is ~65 000 candidates, which is a few
//!   megabytes of hashing rather than 50 gigabytes.
//! * the workblock is an exact multiple of the 64-byte block size, so the
//!   workblock boundary is always a block boundary and the optimisation is
//!   exact rather than approximate.
//!
//! Both are asserted by the tests against vectors captured from the reference
//! implementation.

/// HKDF expansion rounds used for an identity stamp's workblock.
///
/// Must match the reference exactly: a mismatch produces a workblock the
/// receiver cannot reproduce, so every stamp we generate would be rejected.
pub const WORKBLOCK_EXPAND_ROUNDS: u32 = 3000;
/// Bytes of HKDF output per round.
const WORKBLOCK_ROUND_LEN: usize = 256;
/// Total workblock size: 768 000 bytes, and an exact multiple of 64.
pub const WORKBLOCK_LEN: usize = WORKBLOCK_EXPAND_ROUNDS as usize * WORKBLOCK_ROUND_LEN;
/// A stamp is 32 bytes of brute-forced randomness.
pub const STAMP_LEN: usize = 32;
/// SHA-256 block size; the workblock length is a multiple of this.
const BLOCK_LEN: usize = 64;

/// Workblock rounds between yields to the runtime.
///
/// The workblock build is ~51 000 SHA-256 compressions. On a desktop that is
/// milliseconds and invisible; on a 240 MHz T-Deck it is long enough to stall
/// the link and UI tasks that share the executor. Yielding every 64 rounds
/// keeps each slice to a few milliseconds.
const ROUNDS_PER_YIELD: u32 = 64;

/// Candidate stamps between yields to the runtime.
///
/// Each candidate is a single 64-byte block on top of the retained workblock
/// state, so this is a couple of microseconds; a few hundred together is still
/// well under a millisecond even on the T-Deck.
const CANDIDATES_PER_YIELD: u32 = 256;

/// How long a single uninterrupted stretch of work may last before we park.
///
/// Yielding to the Tokio scheduler is not the same as yielding to the
/// platform. `tokio::task::yield_now()` hands control back to Tokio, which then
/// immediately reschedules this task, so the enclosing FreeRTOS task never
/// blocks and the idle task that feeds the task watchdog never runs. On the
/// ESP32 that trips `task_wdt` part-way through a proof of work — the device
/// survives and logs a backtrace, but the stamp is still burning CPU.
///
/// This is comfortably inside any plausible watchdog timeout, and costs one
/// millisecond per slice.
const MAX_WORK_SLICE: std::time::Duration = std::time::Duration::from_millis(250);

/// Yield to Tokio, and park outright if this stretch of work has run long.
///
/// The park is what actually lets the platform's idle task run; the Tokio yield
/// only keeps other tasks on this executor responsive. Both are needed: the
/// first is what keeps the UI alive, the second is what keeps the watchdog fed.
async fn yield_within(deadline: &mut std::time::Instant) {
    tokio::task::yield_now().await;
    if deadline.elapsed() >= MAX_WORK_SLICE {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        *deadline = std::time::Instant::now();
    }
}

// The midstate optimisation in [`StampWork`] is only exact because the
// workblock ends on a block boundary. Fail the build rather than silently
// emitting stamps a receiver cannot verify if that ever stops being true.
const _: () = assert!(
    WORKBLOCK_LEN % BLOCK_LEN == 0,
    "workblock must end on a SHA-256 block boundary for midstate reuse"
);

/// The stamp cost this client will pay for without being asked.
///
/// Stamp cost is chosen by the *receiver*, and doubles as the number of
/// leading zero bits demanded — so a peer can demand arbitrarily expensive
/// work. On a 240 MHz T-Deck a cost of 16 is already noticeable, and the
/// reference's own default is far lower. Refusing to exceed this is what stops
/// a hostile or misconfigured peer from pinning the radio stack in a busy loop.
pub const DEFAULT_MAX_STAMP_COST: u8 = 16;

/// A generated stamp and the cost it satisfies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    bytes: [u8; STAMP_LEN],
    /// Leading zero bits actually achieved, which is at least the requested
    /// cost and may be more.
    pub value: u64,
}

impl Stamp {
    pub fn bytes(&self) -> &[u8; STAMP_LEN] {
        &self.bytes
    }
}

/// Errors from stamp generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StampError {
    /// The peer demands more work than [`DEFAULT_MAX_STAMP_COST`].
    ///
    /// Deliberately not an error the caller can work around by retrying: the
    /// only "fix" is to spend the CPU, which is exactly what the ceiling
    /// exists to avoid.
    CostTooHigh { requested: u8, ceiling: u8 },
}

/// The absorbed workblock for one message, reusable across candidate stamps.
///
/// Built once per message (~768 KB of hashing) and then cloned per candidate,
/// so the brute-force loop costs one block per attempt rather than a full
/// rehash. Building this *is* the unavoidable cost; the loop after it is cheap.
pub struct StampWork {
    state: Sha256State,
}

impl StampWork {
    /// Absorb the workblock for `message_id`.
    ///
    /// Takes ~768 KB of hashing, spread across yields so the executor stays
    /// responsive. Callers that only need to check a single stamp should prefer
    /// [`validate`], which hashes the workblock without retaining anything.
    pub async fn new(message_id: &[u8; 32]) -> Self {
        let mut state = Sha256State::new();
        let mut deadline = std::time::Instant::now();
        for n in 0..WORKBLOCK_EXPAND_ROUNDS {
            state.update(&workblock_round(message_id, n));
            if n % ROUNDS_PER_YIELD == 0 {
                yield_within(&mut deadline).await;
            }
        }
        Self { state }
    }

    /// Hash `workblock ‖ bytes` and return the digest, reusing the absorbed
    /// workblock.
    fn digest_with(&self, bytes: &[u8]) -> [u8; 32] {
        let mut state = self.state.clone();
        state.update(bytes);
        state.finalize()
    }

    /// True if `bytes` is a valid stamp for `target_cost` on this message.
    pub fn accepts(&self, bytes: &[u8; STAMP_LEN], target_cost: u8) -> bool {
        leading_zeros_at_least(&self.digest_with(bytes), target_cost)
    }

    /// Brute-force a stamp worth at least `cost`.
    ///
    /// `should_stop` is consulted after every failed candidate so a caller can
    /// abandon the search rather than run to completion.
    pub async fn generate<F: FnMut(u32) -> bool>(
        &self,
        cost: u8,
        rng: &mut impl rand_core::Rng,
        mut attempts: u32,
        mut should_stop: F,
    ) -> Option<Stamp> {
        let mut candidate = [0u8; STAMP_LEN];
        let mut deadline = std::time::Instant::now();
        loop {
            rng.fill_bytes(&mut candidate);
            let digest = self.digest_with(&candidate);
            if leading_zeros_at_least(&digest, cost) {
                return Some(Stamp {
                    bytes: candidate,
                    value: leading_zero_bits(&digest),
                });
            }
            attempts += 1;
            if attempts % CANDIDATES_PER_YIELD == 0 {
                yield_within(&mut deadline).await;
            }
            if should_stop(attempts) {
                return None;
            }
        }
    }
}

/// True if `digest` has at least `cost` leading zero bits.
///
/// The reference compares `int(digest) <= 2^(256-cost)`; this is the equivalent
/// "first `cost` bits are zero" test, done without a bignum. `cost >= 32` is
/// handled by testing bytes rather than shifting by >= 64.
fn leading_zeros_at_least(digest: &[u8; 32], cost: u8) -> bool {
    let full_bytes = (cost / 8) as usize;
    if digest[..full_bytes].iter().any(|b| *b != 0) {
        return false;
    }
    let remaining = cost % 8;
    if remaining == 0 {
        return true;
    }
    digest[full_bytes] >> (8 - remaining) == 0
}

/// Number of leading zero bits in a digest, capped at 255.
pub fn leading_zero_bits(digest: &[u8; 32]) -> u64 {
    for (i, byte) in digest.iter().enumerate() {
        if *byte != 0 {
            return (i as u64) * 8 + byte.leading_zeros() as u64;
        }
    }
    255
}

/// Verify a stamp against a target cost, without retaining the workblock.
///
/// One full workblock hash, so ~768 KB of work per call. Prefer
/// [`StampWork::accepts`] when checking several stamps for the same message.
pub fn validate(stamp: &[u8; STAMP_LEN], target_cost: u8, message_id: &[u8; 32]) -> bool {
    if target_cost == 0 {
        return true;
    }
    // Builds the workblock in one go, without yielding. Only reached via
    // `LxmfMessage::check_stamp`, which callers opt into explicitly.
    let digest = workblock_digest(message_id, stamp);
    leading_zeros_at_least(&digest, target_cost)
}

/// The stamp value of a ticket-stamped message.
///
/// Tickets are issued by a receiver to senders it trusts: echoing one back
/// proves the message is a reply to something that peer actually sent, and is
/// accepted at any cost without any proof-of-work at all. The reference scores
/// such a stamp as [`COST_TICKET`].
pub fn ticket_stamp(ticket: &[u8], message_id: &[u8; 32]) -> [u8; STAMP_LEN] {
    let mut out = [0u8; STAMP_LEN];
    out.copy_from_slice(&sha256(&[ticket, message_id.as_slice()].concat())[..STAMP_LEN]);
    out
}

/// The cost the reference assigns to a ticket-stamped message.
pub const COST_TICKET: u64 = 256;

/// SHA-256, because stamping needs the compression state to be copied and
/// resumed, which `sha2::Sha256` does not allow.
///
/// Kept deliberately small and independently tested against the NIST vectors
/// and against `sha2` itself.
#[derive(Clone)]
struct Sha256State {
    h: [u32; 8],
    buffer: [u8; BLOCK_LEN],
    buffered: usize,
    total_len: u64,
}

const H0: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

impl Sha256State {
    fn new() -> Self {
        Self {
            h: H0,
            buffer: [0u8; BLOCK_LEN],
            buffered: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buffered > 0 {
            let take = (BLOCK_LEN - self.buffered).min(data.len());
            self.buffer[self.buffered..self.buffered + take].copy_from_slice(&data[..take]);
            self.buffered += take;
            data = &data[take..];
            if self.buffered == BLOCK_LEN {
                let block = self.buffer;
                compress(&mut self.h, &block);
                self.buffered = 0;
            }
        }
        let mut chunks = data.chunks_exact(BLOCK_LEN);
        for chunk in &mut chunks {
            compress(&mut self.h, chunk.try_into().expect("chunk is one block"));
        }
        let rest = chunks.remainder();
        if !rest.is_empty() {
            self.buffer[..rest.len()].copy_from_slice(rest);
            self.buffered = rest.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);

        // Append 0x80, zero-pad to 56 mod 64, then the 64-bit big-endian bit
        // length, flushing a block whenever the buffer fills.
        self.buffer[self.buffered] = 0x80;
        self.buffered += 1;
        if self.buffered > BLOCK_LEN - 8 {
            self.buffer[self.buffered..].fill(0);
            let block = self.buffer;
            compress(&mut self.h, &block);
            self.buffered = 0;
        }
        self.buffer[self.buffered..BLOCK_LEN - 8].fill(0);
        self.buffer[BLOCK_LEN - 8..].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buffer;
        compress(&mut self.h, &block);

        let mut out = [0u8; 32];
        for (i, word) in self.h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

fn compress(h: &mut [u32; 8], block: &[u8; BLOCK_LEN]) {
    let mut w = [0u32; 64];
    for (i, word) in w.iter_mut().take(16).enumerate() {
        *word = u32::from_be_bytes(block[i * 4..i * 4 + 4].try_into().expect("4 bytes"));
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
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

    for (slot, value) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
        *slot = slot.wrapping_add(value);
    }
}

fn sha256(data: &[u8]) -> [u8; 32] {
    let mut state = Sha256State::new();
    state.update(data);
    state.finalize()
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        k[..32].copy_from_slice(&sha256(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner = [0u8; BLOCK];
    let mut outer = [0u8; BLOCK];
    for i in 0..BLOCK {
        inner[i] = k[i] ^ 0x36;
        outer[i] = k[i] ^ 0x5c;
    }
    let inner_digest = sha256(&[inner.as_slice(), data].concat());
    sha256(&[outer.as_slice(), &inner_digest].concat())
}

/// HKDF-SHA256 as the reference implements it: extract with HMAC, then expand.
///
/// The reference's `context == None` case is an empty context, and a
/// zero-length salt becomes 32 zero bytes; both are reproduced here.
fn hkdf_sha256(length: usize, derive_from: &[u8], salt: &[u8], context: &[u8]) -> Vec<u8> {
    const HASH_LEN: usize = 32;
    let salt = if salt.is_empty() {
        &[0u8; HASH_LEN][..]
    } else {
        salt
    };
    let prk = hmac_sha256(salt, derive_from);

    // The previous block starts *empty*, not zero-filled: the first T-block is
    // HMAC(prk, context || 0x01) with no 32-byte prefix. Seeding it with zeros
    // yields a completely different key stream, and the whole workblock — and
    // therefore every stamp — would be rejected.
    let mut block: Vec<u8> = Vec::new();
    let mut derived = Vec::with_capacity(length);
    let mut counter = 1u8;
    while derived.len() < length {
        let mut input = Vec::with_capacity(block.len() + context.len() + 1);
        input.extend_from_slice(&block);
        input.extend_from_slice(context);
        input.push(counter);
        block = hmac_sha256(&prk, &input).to_vec();
        derived.extend_from_slice(&block);
        counter = counter.wrapping_add(1);
    }
    derived.truncate(length);
    derived
}

/// msgpack encoding of an unsigned integer, as `umsgpack.packb` produces it.
///
/// Only the widths the workblock needs (0..3000) can occur.
fn pack_uint(n: u32) -> Vec<u8> {
    if n < 0x80 {
        vec![n as u8]
    } else if n < 0x100 {
        vec![0xcc, n as u8]
    } else {
        let mut out = vec![0xcd];
        out.extend_from_slice(&(n as u16).to_be_bytes());
        out
    }
}

// Re-exported so callers need not depend on sha2 directly for hashing the
// intermediate values above.

/// Generate a stamp for `message_id` at `cost`, refusing to exceed `ceiling`.
///
/// This is the whole send-side stamp path. It yields rather than blocking and
/// never spawns a thread: on the T-Deck, `tokio::task::spawn_blocking` asks the
/// OS for a new pthread and fails outright ("OS can't spawn worker thread"), so
/// a blocking-pool design is not merely slow there — it aborts.
pub async fn stamp_for(
    message_id: &[u8; 32],
    cost: u8,
    ceiling: u8,
    rng: &mut impl rand_core::Rng,
) -> Result<Stamp, StampError> {
    if cost > ceiling {
        return Err(StampError::CostTooHigh {
            requested: cost,
            ceiling,
        });
    }
    let work = StampWork::new(message_id).await;
    work.generate(cost, rng, 0, |_| false)
        .await
        .ok_or(StampError::CostTooHigh {
            requested: cost,
            ceiling,
        })
}

/// Digest helper exposed for tests and for callers that need to hash the
/// workblock plus a candidate in one shot.
pub fn workblock_digest(message_id: &[u8; 32], suffix: &[u8]) -> [u8; 32] {
    let mut state = Sha256State::new();
    for n in 0..WORKBLOCK_EXPAND_ROUNDS {
        state.update(&workblock_round(message_id, n));
    }
    state.update(suffix);
    state.finalize()
}

/// One `WORKBLOCK_ROUND_LEN`-byte round of the workblock.
///
/// Shared by every path that builds one, so the retained-state and
/// single-shot variants cannot drift apart — a mismatch would produce stamps
/// the receiver cannot verify, and nothing else would catch it.
fn workblock_round(message_id: &[u8; 32], n: u32) -> Vec<u8> {
    let salt = sha256(&[message_id.as_slice(), &pack_uint(n)].concat());
    hkdf_sha256(WORKBLOCK_ROUND_LEN, message_id, &salt, &[])
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn sha2(data: &[u8]) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(data);
        h.finalize().into()
    }

    #[test]
    fn sha256_matches_the_nist_vectors() {
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn sha256_handles_every_padding_boundary() {
        // The padding logic is the easy thing to get wrong, so sweep the
        // lengths around the 55/56/63/64 block boundaries.
        for len in 0..200usize {
            let data: Vec<u8> = (0..len).map(|i| i as u8).collect();
            assert_eq!(sha256(&data), sha2(&data), "mismatch at length {len}");
        }
        // And a multi-block message.
        let big: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        assert_eq!(sha256(&big), sha2(&big));
    }

    #[test]
    fn sha256_accepts_arbitrary_chunk_boundaries() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i % 253) as u8).collect();
        for split in [1usize, 7, 63, 64, 65, 127, 128, 333] {
            let mut state = Sha256State::new();
            for chunk in data.chunks(split) {
                state.update(chunk);
            }
            assert_eq!(state.finalize(), sha2(&data), "split {split}");
        }
    }

    #[test]
    fn hmac_sha256_matches_rfc4231() {
        // Test case 1 and 2.
        assert_eq!(
            hex(&hmac_sha256(&[0x0b; 20], b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn msgpack_integer_widths_match_umsgpack() {
        // Captured from `RNS.vendor.umsgpack.packb`.
        assert_eq!(pack_uint(0), vec![0x00]);
        assert_eq!(pack_uint(127), vec![0x7f]);
        assert_eq!(pack_uint(128), vec![0xcc, 0x80]);
        assert_eq!(pack_uint(255), vec![0xcc, 0xff]);
        assert_eq!(pack_uint(256), vec![0xcd, 0x01, 0x00]);
        assert_eq!(pack_uint(999), vec![0xcd, 0x03, 0xe7]);
        assert_eq!(pack_uint(2999), vec![0xcd, 0x0b, 0xb7]);
    }

    #[test]
    fn the_workblock_is_exactly_the_reference_size_and_block_aligned() {
        // The block alignment invariant itself is a compile-time assertion at
        // module scope; this pins the concrete size the reference uses.
        assert_eq!(WORKBLOCK_LEN, 768_000);
        assert_eq!(768_000 % 64, 0);
    }

    /// Golden vector captured from `LXMF.LXStamper.stamp_workblock` for
    /// `message_id = bytes(range(32))`: SHA-256 of the whole 768 000-byte
    /// workblock, plus its first and last 16 bytes.
    #[test]
    fn the_workblock_matches_the_reference() {
        let message_id: [u8; 32] = core::array::from_fn(|i| i as u8);
        let mut whole = Vec::with_capacity(WORKBLOCK_LEN);
        for n in 0..WORKBLOCK_EXPAND_ROUNDS {
            whole.extend_from_slice(&workblock_round(&message_id, n));
        }

        assert_eq!(whole.len(), WORKBLOCK_LEN);
        assert_eq!(hex(&whole[..16]), "c025bbe68a4017092b9878de5c0819fa");
        assert_eq!(
            hex(&whole[WORKBLOCK_LEN - 16..]),
            "fbefd09821a83277aee72424a9d424b5"
        );
        assert_eq!(
            hex(&sha256(&whole)),
            "72bb933a8e51a6b01069d59927c412d706913d2c89fa36fd24d1e1b2d03d6031"
        );
    }

    /// The stamping path must stay cooperative.
    ///
    /// It originally ran inside `tokio::task::spawn_blocking`, which works on a
    /// desktop and **aborts the firmware** on the ESP32: asking FreeRTOS for a
    /// new task fails with "OS can't spawn worker thread". Yielding rather than
    /// handing the work to a thread is the property that keeps it portable, so
    /// it is asserted here directly — on a single-threaded runtime, a sibling
    /// task must make progress while a stamp is being produced.
    /// Yielding to Tokio is not enough to keep the ESP32's task watchdog fed:
    /// the FreeRTOS idle task that resets it only runs when the enclosing task
    /// blocks. A proof of work that has been running longer than one slice must
    /// therefore actually park, not merely yield.
    #[tokio::test]
    async fn a_stretch_of_work_longer_than_one_slice_parks() {
        // A deadline already in the past is what a slow device reaches part way
        // through a proof of work.
        let mut deadline = std::time::Instant::now() - MAX_WORK_SLICE;

        let started = std::time::Instant::now();
        yield_within(&mut deadline).await;
        let elapsed = started.elapsed();

        assert!(
            elapsed >= std::time::Duration::from_millis(1),
            "expected a real park, which blocks for at least a millisecond; \
             a bare yield_now() returns in microseconds (took {elapsed:?})"
        );
        assert!(
            deadline.elapsed() < MAX_WORK_SLICE,
            "the deadline must be reset, or every later yield would park too"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stamping_yields_instead_of_blocking_the_executor() {
        let ticks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = {
            let ticks = ticks.clone();
            tokio::spawn(async move {
                loop {
                    ticks.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    tokio::task::yield_now().await;
                }
            })
        };

        let mut rng = rand_core::UnwrapErr(getrandom::SysRng);
        let message_id = [42u8; 32];
        let stamp = stamp_for(&message_id, 12, DEFAULT_MAX_STAMP_COST, &mut rng)
            .await
            .expect("stamp generated");
        assert!(leading_zero_bits(&workblock_digest(&message_id, stamp.bytes())) >= 12);

        let observed = ticks.load(std::sync::atomic::Ordering::Relaxed);
        counter.abort();
        assert!(
            observed > 0,
            "the counter task never ran: stamping blocked the executor instead of yielding"
        );
    }

    #[tokio::test]
    async fn a_generated_stamp_validates_at_its_cost_and_not_below() {
        let message_id: [u8; 32] = [7u8; 32];
        let mut rng = rand_core::UnwrapErr(getrandom::SysRng);
        let work = StampWork::new(&message_id).await;
        let stamp = work
            .generate(6, &mut rng, 0, |_| false)
            .await
            .expect("a cost-6 stamp is found quickly");

        assert!(work.accepts(&stamp.bytes, 6), "must satisfy its own cost");
        assert!(work.accepts(&stamp.bytes, stamp.value as u8));
        assert!(
            !work.accepts(&stamp.bytes, 255),
            "a 32-byte stamp cannot reach cost 255"
        );
    }

    #[tokio::test]
    async fn validate_agrees_with_the_workblock_path() {
        let message_id: [u8; 32] = [9u8; 32];
        let mut rng = rand_core::UnwrapErr(getrandom::SysRng);
        let work = StampWork::new(&message_id).await;
        let stamp = work
            .generate(4, &mut rng, 0, |_| false)
            .await
            .expect("found");
        assert!(validate(&stamp.bytes, 4, &message_id));
        assert!(!validate(&stamp.bytes, 40, &message_id));
    }

    #[test]
    fn a_zero_cost_accepts_anything() {
        let message_id: [u8; 32] = [3u8; 32];
        let stamp = [1u8; STAMP_LEN];
        assert!(validate(&stamp, 0, &message_id));
    }

    #[tokio::test]
    async fn the_cost_ceiling_is_enforced() {
        let mut rng = rand_core::UnwrapErr(getrandom::SysRng);
        let message_id: [u8; 32] = [1u8; 32];
        let err = stamp_for(&message_id, 20, DEFAULT_MAX_STAMP_COST, &mut rng)
            .await
            .unwrap_err();
        assert_eq!(
            err,
            StampError::CostTooHigh {
                requested: 20,
                ceiling: DEFAULT_MAX_STAMP_COST
            }
        );
        // At or below the ceiling it proceeds.
        assert!(stamp_for(&message_id, 8, DEFAULT_MAX_STAMP_COST, &mut rng)
            .await
            .is_ok());
    }

    #[test]
    fn a_ticket_stamp_is_derived_from_ticket_and_message_id() {
        let message_id: [u8; 32] = [2u8; 32];
        let ticket = [5u8; 32];
        let stamp = ticket_stamp(&ticket, &message_id);
        assert_eq!(stamp.len(), STAMP_LEN);
        // Deterministic, and depends on both inputs.
        assert_eq!(stamp, ticket_stamp(&ticket, &message_id));
        assert_ne!(stamp, ticket_stamp(&[6u8; 32], &message_id));
        assert_ne!(stamp, ticket_stamp(&ticket, &[3u8; 32]));
    }

    #[test]
    fn workblock_digest_equals_a_single_shot_hash() {
        // The incremental construction must agree with hashing the whole
        // workblock at once, or every stamp would be unverifiable.
        let message_id: [u8; 32] = [11u8; 32];
        let suffix = [0xabu8; 32];
        let incremental = workblock_digest(&message_id, &suffix);

        let mut whole = Vec::new();
        for n in 0..WORKBLOCK_EXPAND_ROUNDS {
            let salt = sha256(&[message_id.as_slice(), &pack_uint(n)].concat());
            whole.extend_from_slice(&hkdf_sha256(WORKBLOCK_ROUND_LEN, &message_id, &salt, &[]));
        }
        whole.extend_from_slice(&suffix);
        assert_eq!(incremental, sha256(&whole));
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }
}
