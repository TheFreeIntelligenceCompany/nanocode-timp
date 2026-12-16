use nanocode_digest::Blake3;

const CACHE_MARKS: &[&[u8]] = &[
    b",\"cache_control\":{\"type\":\"ephemeral\",\"ttl\":\"1h\"}",
    b",\"cache_control\":{\"type\":\"ephemeral\",\"ttl\":\"5m\"}",
    b",\"cache_control\":{\"type\":\"ephemeral\"}",
];
const SHARED_PREFIX_CACHE_KEY: &[u8] = b"\"prompt_cache_key\":\"nanocode-prefix-";
const MARK_BYTES_MAX: usize = longest(CACHE_MARKS);
const HASH_BYTES: usize = 8;

const fn longest(marks: &[&[u8]]) -> usize {
    let mut at = 0;
    let mut most = 0;
    while at < marks.len() {
        if marks[at].len() > most {
            most = marks[at].len();
        }
        at += 1;
    }
    most
}

pub(super) struct Scan {
    pub(super) head: u64,
    pub(super) items: Vec<u64>,
    pub(super) edited: Vec<bool>,
    pub(super) lengths: Vec<usize>,
    pub(super) largest: usize,
    pub(super) shared_prefix_cache_key: bool,
    pub(super) item_cache_mark: bool,
}

struct Item {
    hash: Blake3,
    length: usize,
    matched: Vec<usize>,
    edited: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Item,
    Head,
    Neither,
}

pub(super) struct Scanner<'a> {
    array: &'a [u8],
    volatile: &'a [&'a [u8]],
    edits: &'a [&'a [u8]],
    head: Blake3,
    depth: usize,
    quoted: bool,
    escaped: bool,
    key: Vec<u8>,
    key_bytes_max: usize,
    keying: bool,
    inside: bool,
    skipping: bool,
    item: Option<Item>,
    span_start: usize,
    span_target: Target,
    carry: Vec<u8>,
    shared_prefix_matched: usize,
    scan: Scan,
}

fn digest(hash: &Blake3) -> u64 {
    let mut bytes = [0_u8; HASH_BYTES];
    bytes.copy_from_slice(&hash.finalize().as_bytes()[..HASH_BYTES]);
    u64::from_le_bytes(bytes)
}

impl<'a> Scanner<'a> {
    pub(super) fn new(array: &'a [u8], volatile: &'a [&'a [u8]], edits: &'a [&'a [u8]]) -> Self {
        for edit in edits {
            assert!(!edit.is_empty(), "an edit marker has bytes");
            assert!(
                !edit[1..].contains(&edit[0]),
                "an edit marker's first byte appears once, so a mismatch restarts the match"
            );
        }
        let key_bytes_max = volatile
            .iter()
            .map(|key| key.len())
            .chain(std::iter::once(array.len()))
            .max()
            .unwrap_or(0)
            + 1;
        Self {
            array,
            volatile,
            edits,
            head: Blake3::new(),
            depth: 0,
            quoted: false,
            escaped: false,
            key: Vec::with_capacity(key_bytes_max),
            key_bytes_max,
            keying: false,
            inside: false,
            skipping: false,
            item: None,
            span_start: 0,
            span_target: Target::Neither,
            carry: Vec::with_capacity(2 * MARK_BYTES_MAX),
            shared_prefix_matched: 0,
            scan: Scan {
                head: 0,
                items: Vec::new(),
                edited: Vec::new(),
                lengths: Vec::new(),
                largest: 0,
                shared_prefix_cache_key: false,
                item_cache_mark: false,
            },
        }
    }

    pub(super) fn feed(&mut self, chunk: &[u8]) {
        let mut from = 0_usize;
        if !self.carry.is_empty() {
            let mut joined = std::mem::take(&mut self.carry);
            let carried = joined.len();
            joined.extend_from_slice(&chunk[..chunk.len().min(MARK_BYTES_MAX)]);
            let used = self.walk(&joined, false);
            if used < carried {
                joined.drain(..used);
                assert!(
                    chunk.len() < MARK_BYTES_MAX,
                    "a short chunk leaves bytes carried"
                );
                self.carry = joined;
                return;
            }
            from = used - carried;
            joined.clear();
            self.carry = joined;
        }
        let rest = &chunk[from..];
        let used = self.walk(rest, false);
        assert!(
            rest.len() - used < MARK_BYTES_MAX,
            "a walk carries less than one mark"
        );
        self.carry.extend_from_slice(&rest[used..]);
    }

    pub(super) fn finish(mut self) -> Scan {
        let carry = std::mem::take(&mut self.carry);
        let used = self.walk(&carry, true);
        assert_eq!(used, carry.len(), "the last walk reads every byte");
        self.scan.head = digest(&self.head);
        assert_eq!(
            self.scan.items.len(),
            self.scan.lengths.len(),
            "each item has a length"
        );
        self.scan
    }

    fn walk(&mut self, buffer: &[u8], last: bool) -> usize {
        let mut at = 0_usize;
        self.span_start = 0;
        while at < buffer.len() && (last || buffer.len() - at >= MARK_BYTES_MAX) {
            if !self.quoted
                && let Some(mark) = CACHE_MARKS
                    .iter()
                    .find(|mark| buffer[at..].starts_with(mark))
            {
                self.flush(&buffer[self.span_start..at]);
                if let Some(item) = self.item.as_mut() {
                    item.length += mark.len();
                    self.scan.item_cache_mark = true;
                }
                at += mark.len();
                self.span_start = at;
                continue;
            }
            let byte = buffer[at];
            if SHARED_PREFIX_CACHE_KEY.get(self.shared_prefix_matched) == Some(&byte) {
                self.shared_prefix_matched += 1;
                if self.shared_prefix_matched == SHARED_PREFIX_CACHE_KEY.len() {
                    self.scan.shared_prefix_cache_key = true;
                    self.shared_prefix_matched = 0;
                }
            } else {
                self.shared_prefix_matched = usize::from(SHARED_PREFIX_CACHE_KEY[0] == byte);
            }
            self.target(buffer, at);
            if let Some(item) = self.item.as_mut() {
                item.length += 1;
                matched(item, self.edits, byte);
            }
            self.step(buffer, at);
            at += 1;
        }
        self.flush(&buffer[self.span_start.min(at)..at]);
        self.span_start = 0;
        at
    }

    fn target(&mut self, buffer: &[u8], at: usize) {
        let target = if self.item.is_some() {
            Target::Item
        } else if !self.skipping && (!self.inside || self.depth < 2) {
            Target::Head
        } else {
            Target::Neither
        };
        if target != self.span_target {
            self.flush(&buffer[self.span_start..at]);
            self.span_start = at;
            self.span_target = target;
        }
    }

    fn flush(&mut self, span: &[u8]) {
        match (self.span_target, self.item.as_mut()) {
            (Target::Item, Some(item)) => {
                item.hash.update(span);
            }
            (Target::Item, None) => {
                assert!(
                    span.is_empty(),
                    "item bytes hash only while an item is open"
                );
            }
            (Target::Head, _) => {
                self.head.update(span);
            }
            (Target::Neither, _) => {}
        }
    }

    fn step(&mut self, buffer: &[u8], at: usize) {
        let byte = buffer[at];
        if self.quoted {
            let closing = !self.escaped && byte == b'"';
            self.escaped = !self.escaped && byte == b'\\';
            if closing {
                self.quoted = false;
                self.keying = false;
            } else if self.keying && self.key.len() < self.key_bytes_max {
                self.key.push(byte);
            }
            return;
        }
        if self.skipping && self.depth == 1 && matches!(byte, b',' | b'}') {
            self.skipping = false;
        }
        match byte {
            b':' if self.depth == 1 && self.volatile.contains(&self.key.as_slice()) => {
                self.skipping = true;
            }
            b'"' => {
                self.quoted = true;
                self.keying = self.depth == 1;
                if self.keying {
                    self.key.clear();
                }
            }
            b'[' | b'{' => {
                self.depth += 1;
                if self.depth == 2 && byte == b'[' && self.key.as_slice() == self.array {
                    self.inside = true;
                } else if self.inside && self.depth == 3 && self.item.is_none() {
                    self.open(byte);
                    self.span_start = at + 1;
                    self.span_target = Target::Item;
                }
            }
            b']' | b'}' => {
                if self.inside && self.depth == 3 && self.item.is_some() {
                    self.flush(&buffer[self.span_start..=at]);
                    self.span_start = at + 1;
                    self.close();
                }
                if self.inside && self.depth == 2 {
                    self.inside = false;
                    self.key.clear();
                }
                self.depth = self.depth.saturating_sub(1);
            }
            _ => {}
        }
    }

    fn open(&mut self, byte: u8) {
        assert!(self.item.is_none(), "items do not nest");
        let mut hash = Blake3::new();
        hash.update(&[byte]);
        let mut item = Item {
            hash,
            length: 1,
            matched: vec![0; self.edits.len()],
            edited: false,
        };
        matched(&mut item, self.edits, byte);
        self.item = Some(item);
    }

    fn close(&mut self) {
        let Some(item) = self.item.take() else {
            return;
        };
        assert!(item.length >= 2, "an item spans its brackets");
        self.scan.edited.push(item.edited);
        self.scan.lengths.push(item.length);
        self.scan.largest = self.scan.largest.max(item.length);
        self.scan.items.push(digest(&item.hash));
    }
}

fn matched(item: &mut Item, edits: &[&[u8]], byte: u8) {
    for (count, edit) in item.matched.iter_mut().zip(edits) {
        if edit.get(*count) == Some(&byte) {
            *count += 1;
            if *count == edit.len() {
                item.edited = true;
                *count = 0;
            }
        } else {
            *count = usize::from(edit.first() == Some(&byte));
        }
    }
}
