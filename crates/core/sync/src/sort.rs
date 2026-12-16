use std::cmp::Ordering;

const INSERTION_THRESHOLD: usize = 24;

/// Type-erased slice interface for non-generic sorting without `unsafe`.
pub trait Sortable {
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn cmp_at(&mut self, a: usize, b: usize) -> Ordering;
    fn swap_at(&mut self, a: usize, b: usize);
}

struct SliceSort<'a, T, F> {
    slice: &'a mut [T],
    cmp: F,
}

impl<T, F: FnMut(&T, &T) -> Ordering> Sortable for SliceSort<'_, T, F> {
    fn len(&self) -> usize {
        self.slice.len()
    }

    fn cmp_at(&mut self, a: usize, b: usize) -> Ordering {
        (self.cmp)(&self.slice[a], &self.slice[b])
    }

    fn swap_at(&mut self, a: usize, b: usize) {
        self.slice.swap(a, b);
    }
}

/// Tiny inline stable insertion sort for small or nearly-sorted slices.
#[inline]
pub fn insertion_by<T>(slice: &mut [T], mut cmp: impl FnMut(&T, &T) -> Ordering) {
    for i in 1..slice.len() {
        let mut j = i;
        while j > 0 && cmp(&slice[j], &slice[j - 1]) == Ordering::Less {
            slice.swap(j - 1, j);
            j -= 1;
        }
    }
}

/// Stable sort backed by a single non-generic implementation to avoid monomorphization bloat.
#[inline]
pub fn sort_by<T>(slice: &mut [T], cmp: impl FnMut(&T, &T) -> Ordering) {
    if slice.len() <= 1 {
        return;
    }
    let mut sortable = SliceSort { slice, cmp };
    sort_stable_dyn(&mut sortable);
}

/// Unstable O(N log N) in-place sort backed by a single non-generic implementation.
#[inline]
pub fn sort_unstable_by<T>(slice: &mut [T], cmp: impl FnMut(&T, &T) -> Ordering) {
    if slice.len() <= 1 {
        return;
    }
    let mut sortable = SliceSort { slice, cmp };
    sort_unstable_dyn(&mut sortable);
}

fn insertion_dyn(s: &mut dyn Sortable, len: usize) {
    for i in 1..len {
        let mut j = i;
        while j > 0 && s.cmp_at(j, j - 1) == Ordering::Less {
            s.swap_at(j - 1, j);
            j -= 1;
        }
    }
}

fn sift_down(s: &mut dyn Sortable, mut root: usize, end: usize) {
    loop {
        let mut child = root * 2 + 1;
        if child >= end {
            return;
        }
        if child + 1 < end && s.cmp_at(child, child + 1) == Ordering::Less {
            child += 1;
        }
        if s.cmp_at(root, child) == Ordering::Less {
            s.swap_at(root, child);
            root = child;
        } else {
            return;
        }
    }
}

/// Single non-generic unstable sort (insertion for small N, heapsort for general N).
#[inline(never)]
pub fn sort_unstable_dyn(s: &mut dyn Sortable) {
    let len = s.len();
    if len <= 1 {
        return;
    }
    if len <= INSERTION_THRESHOLD {
        insertion_dyn(s, len);
        return;
    }
    for start in (0..len / 2).rev() {
        sift_down(s, start, len);
    }
    for end in (1..len).rev() {
        s.swap_at(0, end);
        sift_down(s, 0, end);
    }
}

/// Single non-generic stable sort (in-place insertion for small N, bottom-up index mergesort for general N).
#[inline(never)]
pub fn sort_stable_dyn(s: &mut dyn Sortable) {
    let len = s.len();
    if len <= 1 {
        return;
    }
    if len <= INSERTION_THRESHOLD {
        insertion_dyn(s, len);
        return;
    }
    let mut order: Vec<usize> = (0..len).collect();
    let mut scratch = vec![0usize; len];

    // Sort small runs with stable insertion sort on indices.
    let mut run = 0;
    while run < len {
        let end = (run + INSERTION_THRESHOLD).min(len);
        for i in (run + 1)..end {
            let key = order[i];
            let mut j = i;
            while j > run && s.cmp_at(key, order[j - 1]) == Ordering::Less {
                order[j] = order[j - 1];
                j -= 1;
            }
            order[j] = key;
        }
        run = end;
    }

    // Bottom-up stable merge passes over index arrays.
    let mut width = INSERTION_THRESHOLD;
    while width < len {
        let mut left = 0;
        while left < len {
            let mid = (left + width).min(len);
            let right = (mid + width).min(len);
            let mut i = left;
            let mut j = mid;
            let mut k = left;
            while i < mid && j < right {
                if s.cmp_at(order[i], order[j]) != Ordering::Greater {
                    scratch[k] = order[i];
                    i += 1;
                } else {
                    scratch[k] = order[j];
                    j += 1;
                }
                k += 1;
            }
            while i < mid {
                scratch[k] = order[i];
                i += 1;
                k += 1;
            }
            while j < right {
                scratch[k] = order[j];
                j += 1;
                k += 1;
            }
            left = right;
        }
        std::mem::swap(&mut order, &mut scratch);
        width *= 2;
    }

    // Apply permutation in place by following cycles.
    for start in 0..len {
        let mut cur = start;
        let mut next = order[cur];
        if next == cur {
            continue;
        }
        order[cur] = cur;
        while next != start {
            s.swap_at(cur, next);
            cur = next;
            next = order[cur];
            order[cur] = cur;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insertion_and_unstable_and_stable_match_std_across_sizes() {
        for len in [0, 1, 2, 3, 7, 24, 25, 48, 97, 257] {
            let mut seed = 0x9e37_79b9_7f4a_7c15_u64 ^ (len as u64);
            let mut orig = Vec::with_capacity(len);
            for idx in 0..len {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                // Small key space to force many equal keys and verify stability.
                let key = ((seed >> 32) % 13) as u32;
                orig.push((key, idx));
            }

            let mut expected = orig.clone();
            expected.sort_by(|a, b| a.0.cmp(&b.0));

            let mut got_stable = orig.clone();
            sort_by(&mut got_stable, |a, b| a.0.cmp(&b.0));
            assert_eq!(got_stable, expected, "sort_by failed for len={len}");

            let mut got_ins = orig.clone();
            insertion_by(&mut got_ins, |a, b| a.0.cmp(&b.0));
            assert_eq!(got_ins, expected, "insertion_by failed for len={len}");

            let mut expected_keys: Vec<u32> = expected.iter().map(|x| x.0).collect();
            let mut got_unstable = orig.clone();
            sort_unstable_by(&mut got_unstable, |a, b| a.0.cmp(&b.0));
            let got_keys: Vec<u32> = got_unstable.iter().map(|x| x.0).collect();
            expected_keys.sort_unstable();
            assert_eq!(got_keys, expected_keys, "sort_unstable_by failed for len={len}");
        }
    }
}
