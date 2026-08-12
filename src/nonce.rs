use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug)]
pub struct NonceManager {
    next: AtomicU64,
}

impl NonceManager {
    #[must_use]
    pub const fn new(pending_nonce: u64) -> Self {
        Self {
            next: AtomicU64::new(pending_nonce),
        }
    }

    #[must_use]
    pub fn reserve(&self) -> u64 {
        self.next.fetch_add(1, Ordering::AcqRel)
    }

    #[must_use]
    pub fn peek(&self) -> u64 {
        self.next.load(Ordering::Acquire)
    }

    pub fn resync(&self, pending_nonce: u64) {
        self.next.fetch_max(pending_nonce, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserves_monotonically() {
        let manager = NonceManager::new(7);
        assert_eq!(manager.reserve(), 7);
        assert_eq!(manager.reserve(), 8);
        manager.resync(12);
        assert_eq!(manager.reserve(), 12);
        manager.resync(3);
        assert_eq!(manager.reserve(), 13);
    }
}
