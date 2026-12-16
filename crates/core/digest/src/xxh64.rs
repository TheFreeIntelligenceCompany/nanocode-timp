const PRIME64_1: u64 = 0x9E37_79B1_85EB_CA87;
const PRIME64_2: u64 = 0xC2B2_AE3D_27D4_EB4F;
const PRIME64_3: u64 = 0x1656_67B1_9E37_79F9;
const PRIME64_4: u64 = 0x85EB_CA77_C2B2_AE63;
const PRIME64_5: u64 = 0x27D4_EB2F_1656_67C5;
const STRIPE_BYTES: usize = 32;
const LANE_BYTES: usize = 8;
const HALF_LANE_BYTES: usize = 4;

pub fn xxh64(bytes: &[u8], seed: u64) -> u64 {
    let (stripes, tail) = bytes.as_chunks::<STRIPE_BYTES>();
    let mut hash = if bytes.len() >= STRIPE_BYTES {
        let mut accumulators = [
            seed.wrapping_add(PRIME64_1).wrapping_add(PRIME64_2),
            seed.wrapping_add(PRIME64_2),
            seed,
            seed.wrapping_sub(PRIME64_1),
        ];
        for stripe in stripes {
            for (accumulator, lane) in accumulators
                .iter_mut()
                .zip(stripe.as_chunks::<LANE_BYTES>().0)
            {
                *accumulator = round(*accumulator, u64::from_le_bytes(*lane));
            }
        }
        let [first, second, third, fourth] = accumulators;
        let mut converged = first
            .rotate_left(1)
            .wrapping_add(second.rotate_left(7))
            .wrapping_add(third.rotate_left(12))
            .wrapping_add(fourth.rotate_left(18));
        for accumulator in accumulators {
            converged = merge_round(converged, accumulator);
        }
        converged
    } else {
        seed.wrapping_add(PRIME64_5)
    };
    hash = hash.wrapping_add(bytes.len() as u64);
    let (lanes, mut rest) = tail.as_chunks::<LANE_BYTES>();
    for lane in lanes {
        hash ^= round(0, u64::from_le_bytes(*lane));
        hash = hash
            .rotate_left(27)
            .wrapping_mul(PRIME64_1)
            .wrapping_add(PRIME64_4);
    }
    if let Some((half, after)) = rest.split_first_chunk::<HALF_LANE_BYTES>() {
        hash ^= u64::from(u32::from_le_bytes(*half)).wrapping_mul(PRIME64_1);
        hash = hash
            .rotate_left(23)
            .wrapping_mul(PRIME64_2)
            .wrapping_add(PRIME64_3);
        rest = after;
    }
    for &byte in rest {
        hash ^= u64::from(byte).wrapping_mul(PRIME64_5);
        hash = hash.rotate_left(11).wrapping_mul(PRIME64_1);
    }
    avalanche(hash)
}

#[inline]
fn u64_le(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes.try_into().expect("eight bytes"))
}

#[inline]
fn u32_le(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes.try_into().expect("four bytes"))
}

#[derive(Clone, Debug)]
pub struct Xxh64 {
    seed: u64,
    total: u64,
    v1: u64,
    v2: u64,
    v3: u64,
    v4: u64,
    buf: [u8; 32],
    len: usize,
}

impl Default for Xxh64 {
    fn default() -> Self {
        Self::new(0)
    }
}

impl Xxh64 {
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self {
            seed,
            total: 0,
            v1: seed.wrapping_add(PRIME64_1).wrapping_add(PRIME64_2),
            v2: seed.wrapping_add(PRIME64_2),
            v3: seed,
            v4: seed.wrapping_sub(PRIME64_1),
            buf: [0; 32],
            len: 0,
        }
    }

    pub fn update(&mut self, mut input: &[u8]) {
        self.total = self.total.wrapping_add(input.len() as u64);
        if self.len > 0 {
            let need = 32 - self.len;
            if input.len() < need {
                self.buf[self.len..self.len + input.len()].copy_from_slice(input);
                self.len += input.len();
                return;
            }
            self.buf[self.len..32].copy_from_slice(&input[..need]);
            let block = self.buf;
            self.v1 = round(self.v1, u64_le(&block[0..8]));
            self.v2 = round(self.v2, u64_le(&block[8..16]));
            self.v3 = round(self.v3, u64_le(&block[16..24]));
            self.v4 = round(self.v4, u64_le(&block[24..32]));
            self.len = 0;
            input = &input[need..];
        }
        while input.len() >= 32 {
            self.v1 = round(self.v1, u64_le(&input[0..8]));
            self.v2 = round(self.v2, u64_le(&input[8..16]));
            self.v3 = round(self.v3, u64_le(&input[16..24]));
            self.v4 = round(self.v4, u64_le(&input[24..32]));
            input = &input[32..];
        }
        if !input.is_empty() {
            self.buf[..input.len()].copy_from_slice(input);
            self.len = input.len();
        }
    }

    #[must_use]
    pub fn finish(&self) -> u64 {
        let mut hash = if self.total >= 32 {
            let h = self
                .v1
                .rotate_left(1)
                .wrapping_add(self.v2.rotate_left(7))
                .wrapping_add(self.v3.rotate_left(12))
                .wrapping_add(self.v4.rotate_left(18));
            let h = merge_round(h, self.v1);
            let h = merge_round(h, self.v2);
            let h = merge_round(h, self.v3);
            merge_round(h, self.v4)
        } else {
            self.seed.wrapping_add(PRIME64_5)
        };
        hash = hash.wrapping_add(self.total);
        let mut i = 0;
        while i + 8 <= self.len {
            let lane = round(0, u64_le(&self.buf[i..i + 8]));
            hash ^= lane;
            hash = hash.rotate_left(27).wrapping_mul(PRIME64_1).wrapping_add(PRIME64_4);
            i += 8;
        }
        if i + 4 <= self.len {
            hash ^= u64::from(u32_le(&self.buf[i..i + 4])).wrapping_mul(PRIME64_1);
            hash = hash.rotate_left(23).wrapping_mul(PRIME64_2).wrapping_add(PRIME64_3);
            i += 4;
        }
        while i < self.len {
            hash ^= u64::from(self.buf[i]).wrapping_mul(PRIME64_5);
            hash = hash.rotate_left(11).wrapping_mul(PRIME64_1);
            i += 1;
        }
        avalanche(hash)
    }
}

#[inline(always)]
const fn round(accumulator: u64, lane: u64) -> u64 {
    accumulator
        .wrapping_add(lane.wrapping_mul(PRIME64_2))
        .rotate_left(31)
        .wrapping_mul(PRIME64_1)
}

const fn merge_round(accumulator: u64, value: u64) -> u64 {
    (accumulator ^ round(0, value))
        .wrapping_mul(PRIME64_1)
        .wrapping_add(PRIME64_4)
}

const fn avalanche(mut hash: u64) -> u64 {
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(PRIME64_2);
    hash ^= hash >> 29;
    hash = hash.wrapping_mul(PRIME64_3);
    hash ^= hash >> 32;
    hash
}
