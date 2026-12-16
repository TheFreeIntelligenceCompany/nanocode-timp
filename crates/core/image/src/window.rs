#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageWindow {
    images: Option<usize>,
    bytes: Option<usize>,
}

impl ImageWindow {
    pub const CLAUDE_MAX_BYTES: usize = 20 * 1024 * 1024;
    pub const CLAUDE: Self = Self {
        images: Some(100),
        bytes: Some(Self::CLAUDE_MAX_BYTES),
    };
    pub const CLAUDE_LONG_CONTEXT: Self = Self {
        images: Some(600),
        bytes: Some(Self::CLAUDE_MAX_BYTES),
    };
    pub const CODEX: Self = Self::images(500);
    pub const WORKERS_AI: Self = Self::images(8);
    pub const GATEWAY: Self = Self {
        images: None,
        bytes: Some(2_641_785),
    };
    pub const WORKERS_AI_GATEWAY: Self = Self {
        images: Some(8),
        bytes: Some(2_641_785),
    };
    const IMAGES_PER_BUDGET: usize = 8;

    const fn images(images: usize) -> Self {
        Self {
            images: Some(images),
            bytes: None,
        }
    }

    #[must_use]
    pub fn bound(self, data: &str) -> Option<Result<(String, &'static str), &'static str>> {
        let budget = self.bytes? / Self::IMAGES_PER_BUDGET;
        (data.len() > budget).then(|| crate::bound_base64(data, budget))
    }

    #[must_use]
    pub fn evicted(self, images: usize) -> usize {
        let Some(limit) = self.images.filter(|limit| images > *limit) else {
            return 0;
        };
        let batch = limit.div_ceil(2).max(1);
        ((images - limit).div_ceil(batch) * batch).min(images)
    }

    #[must_use]
    pub fn evicted_sizes(self, sizes: &[usize]) -> usize {
        let mut evicted = 0;
        let mut bytes = 0;
        for (index, size) in sizes.iter().enumerate() {
            bytes += size;
            let budget = self
                .bytes
                .filter(|budget| bytes > *budget)
                .map(|budget| budget / 2);
            while evicted < self.evicted(index + 1) || budget.is_some_and(|budget| bytes > budget) {
                bytes -= sizes[evicted];
                evicted += 1;
            }
        }
        evicted
    }

    #[must_use]
    pub fn omitted(self, reference: &str) -> String {
        let reference = reference
            .strip_prefix("data:")
            .and_then(|data| data.split([';', ',']).next())
            .map_or_else(|| reference.to_owned(), |media| format!("inline {media}"));
        match self.images {
            Some(images) => format!(
                "[image omitted from this request, which keeps only the newest {images} images: {reference}]"
            ),
            None => format!(
                "[image omitted from this request, which keeps only the newest images that fit its size budget: {reference}]"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ImageWindow;

    #[test]
    fn claude_windows_do_not_evict_at_or_below_byte_ceiling() {
        let sizes = vec![1024 * 1024; 20];
        assert_eq!(sizes.iter().sum::<usize>(), ImageWindow::CLAUDE_MAX_BYTES);
        assert_eq!(ImageWindow::CLAUDE.evicted_sizes(&sizes), 0);
        assert_eq!(ImageWindow::CLAUDE_LONG_CONTEXT.evicted_sizes(&sizes), 0);
    }

    #[test]
    fn claude_windows_evict_in_half_budget_batches_for_cache_stability() {
        let one_mib = 1024 * 1024;
        let sizes_21 = vec![one_mib; 21];
        assert_eq!(ImageWindow::CLAUDE.evicted_sizes(&sizes_21), 11);
        assert_eq!(ImageWindow::CLAUDE_LONG_CONTEXT.evicted_sizes(&sizes_21), 11);

        for count in 22..=31 {
            let sizes = vec![one_mib; count];
            assert_eq!(
                ImageWindow::CLAUDE.evicted_sizes(&sizes),
                11,
                "expected stable eviction count for {count} images"
            );
        }

        let sizes_32 = vec![one_mib; 32];
        assert_eq!(ImageWindow::CLAUDE.evicted_sizes(&sizes_32), 22);
    }
}
