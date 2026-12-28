//! 有界缓冲池：复用大块 `Vec<u8>`，消除反复分配与缺页，实现零拷贝所有权移交。

use std::sync::Mutex;

#[derive(Debug)]
struct Inner {
    free: Vec<Vec<u8>>,
    retained_bytes: usize,
    max_retained_bytes: usize,
}

/// 线程安全的缓冲池。`take` 优先复用空闲块，否则按容量新建；
/// `give` 归还并清空，超过内存上限时直接丢弃。
#[derive(Debug)]
pub struct BufferPool {
    inner: Mutex<Inner>,
}

impl BufferPool {
    pub fn new(max_retained_bytes: usize) -> Self {
        Self {
            inner: Mutex::new(Inner {
                free: Vec::new(),
                retained_bytes: 0,
                max_retained_bytes,
            }),
        }
    }

    /// 取一个长度 0、容量至少 `capacity` 的缓冲。
    pub fn take(&self, capacity: usize) -> Vec<u8> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // 从后往前找容量足够的块（LIFO 更利于缓存局部性）。
        let mut best: Option<usize> = None;
        for (i, buf) in guard.free.iter().enumerate().rev() {
            if buf.capacity() >= capacity {
                best = Some(i);
                break;
            }
        }
        if let Some(i) = best {
            let mut buf = guard.free.remove(i);
            guard.retained_bytes -= buf.capacity();
            buf.clear();
            return buf;
        }
        Vec::with_capacity(capacity)
    }

    /// 归还缓冲；超上限或容量过大时丢弃。
    pub fn give(&self, mut buf: Vec<u8>) {
        buf.clear();
        let cap = buf.capacity();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.retained_bytes + cap <= guard.max_retained_bytes {
            guard.retained_bytes += cap;
            guard.free.push(buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reuse_buffer() {
        let pool = BufferPool::new(64 * 1024);
        let mut b = pool.take(1024);
        assert!(b.capacity() >= 1024);
        b.extend_from_slice(b"hello");
        pool.give(b);
        let b2 = pool.take(1024);
        assert!(b2.is_empty());
        assert!(b2.capacity() >= 1024);
    }
}
