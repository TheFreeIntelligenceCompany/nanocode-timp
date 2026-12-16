pub(crate) struct BitWriter<'a> {
    out: &'a mut Vec<u8>,
    buf: &'a mut [u8; 256],
    pos: usize,
    container: u64,
    count: u32,
}

pub(crate) const BITS_PER_ADD_MAX: u32 = 56;

impl<'a> BitWriter<'a> {
    pub(crate) const fn new(out: &'a mut Vec<u8>, buf: &'a mut [u8; 256]) -> Self {
        Self {
            out,
            buf,
            pos: 0,
            container: 0,
            count: 0,
        }
    }

    #[inline]
    pub(crate) fn add(&mut self, value: u64, bits: u32) {
        debug_assert!(bits <= BITS_PER_ADD_MAX, "{bits} bits added at once");
        if self.count + bits >= u64::BITS {
            self.flush();
        }
        let mask = (1_u64 << bits).wrapping_sub(1);
        self.container |= (value & mask) << self.count;
        self.count += bits;
    }

    #[inline]
    pub(crate) const fn add_masked(&mut self, value: u64, bits: u32) {
        let mask = (1_u64 << bits).wrapping_sub(1);
        self.container |= (value & mask) << self.count;
        self.count += bits;
    }

    #[inline]
    pub(crate) const fn add_clean(&mut self, value: u64, bits: u32) {
        self.container |= value << self.count;
        self.count += bits;
    }

    #[inline]
    pub(crate) fn flush(&mut self) {
        let bytes = (self.count >> 3) as usize;
        debug_assert!(bytes < 8);
        if self.pos > 248 {
            self.out.extend_from_slice(&self.buf[..self.pos]);
            self.pos = 0;
        }
        self.buf[self.pos..self.pos + 8].copy_from_slice(&self.container.to_le_bytes());
        self.pos += bytes;
        self.container >>= (bytes as u32) << 3;
        self.count &= 7;
    }

    pub(crate) fn close(mut self) {
        self.add(1, 1);
        self.flush();
        if self.pos > 0 {
            self.out.extend_from_slice(&self.buf[..self.pos]);
        }
        if self.count > 0 {
            self.out.push(self.container as u8);
        }
    }
}
