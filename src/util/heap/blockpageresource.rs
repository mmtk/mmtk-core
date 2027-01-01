use super::decommit::{
    decommit_page_range, is_cancelled, now_nanos, DecommitResult, RETRY_BACKOFF_NS,
};
use super::pageresource::{PRAllocFail, PRAllocResult};
use super::{FreeListPageResource, PageResource};
use crate::util::address::Address;
use crate::util::constants::*;
use crate::util::heap::layout::vm_layout::*;
use crate::util::heap::layout::VMMap;
use crate::util::heap::pageresource::CommonPageResource;
use crate::util::heap::space_descriptor::SpaceDescriptor;
use crate::util::linear_scan::Region;
use crate::util::opaque_pointer::*;
use crate::util::rust_util::zeroed_alloc::new_zeroed_vec;
use crate::vm::*;
use atomic::Ordering;
use spin::RwLock;
use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::sync::atomic::AtomicUsize;
use std::sync::Mutex;

const UNINITIALIZED_WATER_MARK: i32 = -1;
const LOCAL_BUFFER_SIZE: usize = 128;

/// A fast PageResource for fixed-size block allocation only.
pub struct BlockPageResource<VM: VMBinding, B: Region + 'static> {
    flpr: FreeListPageResource<VM>,
    /// A buffer for storing all the free blocks
    block_queue: BlockPool<B>,
    /// Slow-path allocation synchronization
    sync: Mutex<()>,
}

impl<VM: VMBinding, B: Region> PageResource<VM> for BlockPageResource<VM, B> {
    fn common(&self) -> &CommonPageResource {
        self.flpr.common()
    }

    fn common_mut(&mut self) -> &mut CommonPageResource {
        self.flpr.common_mut()
    }

    fn update_discontiguous_start(&mut self, start: Address) {
        self.flpr.update_discontiguous_start(start)
    }

    fn alloc_pages(
        &self,
        space_descriptor: SpaceDescriptor,
        reserved_pages: usize,
        required_pages: usize,
        tls: VMThread,
    ) -> Result<PRAllocResult, PRAllocFail> {
        self.alloc_pages_fast(space_descriptor, reserved_pages, required_pages, tls)
    }

    fn get_available_physical_pages(&self) -> usize {
        let _sync = self.sync.lock().unwrap();
        self.flpr.get_available_physical_pages()
    }

    fn decommit_idle_pages(
        &self,
        now_ns: u64,
        delay_ns: u64,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> DecommitResult {
        self.block_queue
            .decommit_idle_blocks(&self.sync, now_ns, delay_ns, cancel)
    }
}

impl<VM: VMBinding, B: Region> BlockPageResource<VM, B> {
    /// Block granularity in pages
    const LOG_PAGES: usize = B::LOG_BYTES - LOG_BYTES_IN_PAGE as usize;

    pub fn new_contiguous(
        log_pages: usize,
        start: Address,
        bytes: usize,
        vm_map: &'static dyn VMMap,
        num_workers: usize,
    ) -> Self {
        assert!((1 << log_pages) <= PAGES_IN_CHUNK);
        Self {
            flpr: FreeListPageResource::new_contiguous(start, bytes, vm_map),
            block_queue: BlockPool::new(num_workers),
            sync: Mutex::new(()),
        }
    }

    pub fn new_discontiguous(
        log_pages: usize,
        vm_map: &'static dyn VMMap,
        num_workers: usize,
    ) -> Self {
        assert!((1 << log_pages) <= PAGES_IN_CHUNK);
        Self {
            flpr: FreeListPageResource::new_discontiguous(vm_map),
            block_queue: BlockPool::new(num_workers),
            sync: Mutex::new(()),
        }
    }

    /// Grow contiguous space
    fn alloc_pages_slow_sync(
        &self,
        space_descriptor: SpaceDescriptor,
        reserved_pages: usize,
        required_pages: usize,
        tls: VMThread,
    ) -> Result<PRAllocResult, PRAllocFail> {
        let _guard = self.sync.lock().unwrap();
        // Retry fast allocation
        if let Some(block) = self.block_queue.pop() {
            self.commit_pages(reserved_pages, required_pages, tls);
            return Result::Ok(PRAllocResult {
                start: block.start(),
                pages: required_pages,
                new_chunk: false,
            });
        }
        // Grow space (a chunk at a time)
        // 1. Grow space
        let start: Address = match self.flpr.allocate_one_chunk_no_commit(space_descriptor) {
            Ok(result) => result.start,
            err => return err,
        };
        assert!(start.is_aligned_to(BYTES_IN_CHUNK));
        // 2. Take the first block int the chunk as the allocation result
        let first_block = start;
        // 3. Push all remaining blocks to one or more block lists.
        // Contiguous `BlockPageResource` never returns chunks to `flpr`, so fresh chunks
        // are untouched OS pages, while discontiguous `Map32` chunks may be recycled
        // from another space and must stay eligible for idle decommit.
        let untouched = self.common().contiguous;
        let last_block = start + BYTES_IN_CHUNK;
        let mut array = BlockQueue::new();
        let mut cursor = start + B::BYTES;
        while cursor < last_block {
            let result = unsafe { array.push_relaxed(B::from_aligned_address(cursor)) };
            if let Err(block) = result {
                self.block_queue.add_global_array(array, untouched);
                array = BlockQueue::new();
                let result2 = unsafe { array.push_relaxed(block) };
                debug_assert!(result2.is_ok());
            }
            cursor += B::BYTES;
        }
        debug_assert!(!array.is_empty());
        // 4. Push the block list to the global pool
        self.block_queue.add_global_array(array, untouched);
        // Finish slow-allocation
        self.commit_pages(reserved_pages, required_pages, tls);
        Result::Ok(PRAllocResult {
            start: first_block,
            pages: required_pages,
            new_chunk: true,
        })
    }

    /// Allocate a block
    fn alloc_pages_fast(
        &self,
        space_descriptor: SpaceDescriptor,
        reserved_pages: usize,
        required_pages: usize,
        tls: VMThread,
    ) -> Result<PRAllocResult, PRAllocFail> {
        debug_assert_eq!(reserved_pages, required_pages);
        debug_assert_eq!(reserved_pages, 1 << Self::LOG_PAGES);
        // Fast allocate from the blocks list
        if let Some(block) = self.block_queue.pop() {
            self.commit_pages(reserved_pages, required_pages, tls);
            return Result::Ok(PRAllocResult {
                start: block.start(),
                pages: required_pages,
                new_chunk: false,
            });
        }
        // Slow-path：we need to grow space
        self.alloc_pages_slow_sync(space_descriptor, reserved_pages, required_pages, tls)
    }

    pub fn release_block(&self, block: B) {
        let pages = 1 << Self::LOG_PAGES;
        debug_assert!(pages as usize <= self.common().accounting.get_committed_pages());
        self.common().accounting.release(pages as _);
        self.block_queue.push(block)
    }

    pub fn flush_all(&self) {
        self.block_queue.flush_all()
        // TODO: For 32-bit space, we may want to free some contiguous chunks.
    }
}

/// A block list that supports fast lock-free push/pop operations
struct BlockQueue<B: Region> {
    /// The number of elements in the queue.
    cursor: AtomicUsize,
    /// Monotonic timestamp when this queue entered the global free pool.
    idle_since_ns: u64,
    /// True once all blocks in this queue are either never-touched OS pages or have already been
    /// advised back to the OS via `decommit_page_range`.
    decommitted: bool,
    /// The underlying data storage.
    ///
    /// -   `UnsafeCell<T>`: It may be accessed by multiple threads.
    /// -   `Box<[T]>`: It holds an array allocated on the heap.  It cannot be resized, but can be
    ///     replaced with another array as a whole.
    /// -   `MaybeUninit<T>`: It may contain uninitialized elements.
    ///
    /// The implementaiton of `BlockQueue` must ensure there is no data race, and it never reads
    /// uninitialized elements.
    data: UnsafeCell<Box<[MaybeUninit<B>]>>,
}

impl<B: Region> BlockQueue<B> {
    /// Create an array
    fn new() -> Self {
        let zeroed_vec = new_zeroed_vec(Self::CAPACITY);
        let boxed_slice = zeroed_vec.into_boxed_slice();
        let data = UnsafeCell::new(boxed_slice);
        Self {
            cursor: AtomicUsize::new(0),
            idle_since_ns: 0,
            decommitted: false,
            data,
        }
    }

    fn mark_idle(&mut self, now_ns: u64) {
        self.idle_since_ns = now_ns;
        self.decommitted = false;
    }
}

impl<B: Region> BlockQueue<B> {
    const CAPACITY: usize = 256;

    /// Get an entry
    fn get_entry(&self, i: usize) -> B {
        unsafe { (*self.data.get())[i].assume_init() }
    }

    /// Set an entry.
    ///
    /// It's unsafe unless the array is accessed by only one thread (i.e. used as a thread-local array).
    unsafe fn set_entry(&self, i: usize, block: B) {
        (*self.data.get())[i].write(block);
    }

    /// Non-atomically push an element.
    ///
    /// It's unsafe unless the array is accessed by only one thread (i.e. used as a thread-local array).
    unsafe fn push_relaxed(&self, block: B) -> Result<(), B> {
        let i = self.cursor.load(Ordering::Relaxed);
        if i < Self::CAPACITY {
            self.set_entry(i, block);
            self.cursor.store(i + 1, Ordering::Relaxed);
            Ok(())
        } else {
            Err(block)
        }
    }

    /// Atomically pop an element from the array.
    fn pop(&self) -> Option<B> {
        // `try_update()` is not stablized until 1.95.  Migrate to `try_update()` after bumping MSRV.
        #[allow(deprecated)]
        let i = self
            .cursor
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |i| {
                if i > 0 {
                    Some(i - 1)
                } else {
                    None
                }
            });
        if let Ok(i) = i {
            Some(self.get_entry(i - 1))
        } else {
            None
        }
    }

    /// Get array size
    fn len(&self) -> usize {
        self.cursor.load(Ordering::SeqCst)
    }

    /// Test if the array is empty
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Iterate all elements in the array
    fn iterate_blocks(&self, f: &mut impl FnMut(B)) {
        let len = self.len();
        for i in 0..len {
            f(self.get_entry(i))
        }
    }

    /// Replace the array with a new array.
    ///
    /// Return the old array
    fn replace(&self, new_array: Self) -> Self {
        // Swap cursor
        let temp = self.cursor.load(Ordering::Relaxed);
        self.cursor
            .store(new_array.cursor.load(Ordering::Relaxed), Ordering::Relaxed);
        new_array.cursor.store(temp, Ordering::Relaxed);
        // Swap data
        unsafe {
            core::ptr::swap(self.data.get(), new_array.data.get());
        }
        // Return old array
        new_array
    }
}

/// A block queue which contains a global pool and a set of thread-local queues.
///
/// Mutator or collector threads always allocate blocks by poping from the global pool。
///
/// Collector threads free blocks to their thread-local queues, and then flush to the global pools before GC ends.
pub struct BlockPool<B: Region> {
    /// First global BlockArray for fast allocation
    head_global_freed_blocks: RwLock<Option<BlockQueue<B>>>,
    /// A list of BlockArray that is flushed to the global pool
    global_freed_blocks: RwLock<Vec<BlockQueue<B>>>,
    /// Thread-local block queues
    worker_local_freed_blocks: Vec<BlockQueue<B>>,
    /// Total number of blocks in the whole BlockQueue
    count: AtomicUsize,
}

impl<B: Region> BlockPool<B> {
    /// Create a BlockQueue
    pub fn new(num_workers: usize) -> Self {
        Self {
            head_global_freed_blocks: RwLock::new(None),
            global_freed_blocks: RwLock::new(vec![]),
            worker_local_freed_blocks: (0..num_workers).map(|_| BlockQueue::new()).collect(),
            count: AtomicUsize::new(0),
        }
    }

    /// Add a BlockArray to the global pool.
    ///
    /// When `untouched` is true (never written OS pages in a contiguous space) will mark
    /// it as already decommited to avoid redundant madvise syscalls.
    fn add_global_array(&self, mut array: BlockQueue<B>, untouched: bool) {
        if untouched {
            array.decommitted = true;
        } else {
            array.mark_idle(now_nanos());
        }
        self.count.fetch_add(array.len(), Ordering::SeqCst);
        self.global_freed_blocks.write().insert(0, array);
    }

    /// Push a block to the thread-local queue
    pub fn push(&self, block: B) {
        self.count.fetch_add(1, Ordering::SeqCst);
        let id = crate::scheduler::current_worker_ordinal().unwrap();
        let failed = unsafe {
            self.worker_local_freed_blocks[id]
                .push_relaxed(block)
                .is_err()
        };
        if failed {
            let queue = BlockQueue::new();
            let result = unsafe { queue.push_relaxed(block) };
            debug_assert!(result.is_ok());
            let mut old_queue = self.worker_local_freed_blocks[id].replace(queue);
            assert!(!old_queue.is_empty());
            old_queue.mark_idle(now_nanos());
            self.global_freed_blocks.write().push(old_queue);
        }
    }

    /// Pop a block from the global pool
    pub fn pop(&self) -> Option<B> {
        if self.len() == 0 {
            return None;
        }
        let head_global_freed_blocks = self.head_global_freed_blocks.upgradeable_read();
        if let Some(block) = head_global_freed_blocks.as_ref().and_then(|q| q.pop()) {
            self.count.fetch_sub(1, Ordering::SeqCst);
            Some(block)
        } else {
            let mut global_freed_blocks = self.global_freed_blocks.write();
            // Retry fast-alloc
            if let Some(block) = head_global_freed_blocks.as_ref().and_then(|q| q.pop()) {
                self.count.fetch_sub(1, Ordering::SeqCst);
                return Some(block);
            }
            // Get a new list of blocks for allocation
            let blocks = global_freed_blocks.pop()?;
            let block = blocks.pop().unwrap();
            if !blocks.is_empty() {
                let mut head_global_freed_blocks = head_global_freed_blocks.upgrade();
                debug_assert!(head_global_freed_blocks
                    .as_ref()
                    .map(|blocks| blocks.is_empty())
                    .unwrap_or(true));
                *head_global_freed_blocks = Some(blocks);
            }
            self.count.fetch_sub(1, Ordering::SeqCst);
            Some(block)
        }
    }

    /// Flush a given thread-local queue to the global pool
    fn flush(&self, id: usize) {
        if !self.worker_local_freed_blocks[id].is_empty() {
            let mut queue = self.worker_local_freed_blocks[id].replace(BlockQueue::new());
            if !queue.is_empty() {
                queue.mark_idle(now_nanos());
                self.global_freed_blocks.write().push(queue)
            }
        }
    }

    /// Flush all thread-local queues to the global pool
    pub fn flush_all(&self) {
        if self.len() == 0 {
            return;
        }
        for i in 0..self.worker_local_freed_blocks.len() {
            self.flush(i)
        }
    }

    /// Get total number of blocks in the whole BlockQueue
    pub fn len(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }

    /// Iterate all the blocks in the BlockQueue
    pub fn iterate_blocks(&self, f: &mut impl FnMut(B)) {
        if let Some(array) = &*self.head_global_freed_blocks.read() {
            array.iterate_blocks(f);
        }
        for array in &*self.global_freed_blocks.read() {
            array.iterate_blocks(f);
        }
        for array in &self.worker_local_freed_blocks {
            array.iterate_blocks(f);
        }
    }

    /// Decommit `BlockQueue`s in the global free pool that have remained idle for at least
    /// `delay_ns` nanoseconds as of `now_ns`.
    fn decommit_idle_blocks(
        &self,
        sync: &Mutex<()>,
        now_ns: u64,
        delay_ns: u64,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> DecommitResult {
        let mut res = DecommitResult::empty();
        if self.len() == 0 || is_cancelled(cancel) {
            return res;
        }

        let max_queues = self.global_freed_blocks.read().len();
        let mut scan_idx = 0usize;
        for _ in 0..max_queues {
            if is_cancelled(cancel) {
                return res;
            }
            let _sync_guard = sync.lock().unwrap();
            let detached = {
                let mut global = self.global_freed_blocks.write();
                let mut found = None;
                while scan_idx < global.len() {
                    if global[scan_idx].is_empty() {
                        global.remove(scan_idx);
                        continue;
                    }
                    if global[scan_idx].decommitted {
                        scan_idx += 1;
                        continue;
                    }
                    let elapsed = now_ns.saturating_sub(global[scan_idx].idle_since_ns);
                    if elapsed >= delay_ns {
                        let q = global.remove(scan_idx);
                        self.count.fetch_sub(q.len(), Ordering::SeqCst);
                        found = Some(q);
                        break;
                    } else {
                        res.pending_bytes = res
                            .pending_bytes
                            .saturating_add(global[scan_idx].len() * B::BYTES);
                        let rem = delay_ns - elapsed;
                        if rem < res.next_eligible_in_ns {
                            res.next_eligible_in_ns = rem;
                        }
                        scan_idx += 1;
                    }
                }
                found
            };

            let Some(mut q) = detached else {
                break;
            };

            let q_len = q.len();
            let mut all_ok = true;
            let mut cancelled_mid_queue = false;
            for i in 0..q_len {
                if is_cancelled(cancel) {
                    cancelled_mid_queue = true;
                    break;
                }
                let block = q.get_entry(i);
                match decommit_page_range(block.start(), B::BYTES) {
                    Ok(n) => {
                        res.decommitted_bytes = res.decommitted_bytes.saturating_add(n);
                    }
                    Err(_) => {
                        all_ok = false;
                    }
                }
            }
            if !cancelled_mid_queue {
                if all_ok {
                    q.decommitted = true;
                } else {
                    q.idle_since_ns = now_ns;
                    res.pending_bytes = res.pending_bytes.saturating_add(q_len * B::BYTES);
                    let backoff = delay_ns.max(RETRY_BACKOFF_NS);
                    if backoff < res.next_eligible_in_ns {
                        res.next_eligible_in_ns = backoff;
                    }
                }
            }
            {
                let mut global = self.global_freed_blocks.write();
                global.insert(0, q);
                self.count.fetch_add(q_len, Ordering::SeqCst);
            }
            if cancelled_mid_queue {
                return res;
            }

            scan_idx += 1;
        }

        if is_cancelled(cancel) {
            return res;
        }

        let _sync_guard = sync.lock().unwrap();
        let detached_head = {
            let mut head = self.head_global_freed_blocks.write();
            if let Some(q) = head.as_ref() {
                let q_len = q.len();
                if q_len == 0 {
                    *head = None;
                    None
                } else if q.decommitted {
                    None
                } else {
                    let elapsed = now_ns.saturating_sub(q.idle_since_ns);
                    if elapsed >= delay_ns {
                        let taken = head.take().unwrap();
                        self.count.fetch_sub(q_len, Ordering::SeqCst);
                        Some(taken)
                    } else {
                        res.pending_bytes = res.pending_bytes.saturating_add(q_len * B::BYTES);
                        let rem = delay_ns - elapsed;
                        if rem < res.next_eligible_in_ns {
                            res.next_eligible_in_ns = rem;
                        }
                        None
                    }
                }
            } else {
                None
            }
        };

        if let Some(mut q) = detached_head {
            let q_len = q.len();
            let mut all_ok = true;
            let mut cancelled_mid_queue = false;
            for i in 0..q_len {
                if is_cancelled(cancel) {
                    cancelled_mid_queue = true;
                    break;
                }
                let block = q.get_entry(i);
                match decommit_page_range(block.start(), B::BYTES) {
                    Ok(n) => {
                        res.decommitted_bytes = res.decommitted_bytes.saturating_add(n);
                    }
                    Err(_) => {
                        all_ok = false;
                    }
                }
            }
            if !cancelled_mid_queue {
                if all_ok {
                    q.decommitted = true;
                } else {
                    q.idle_since_ns = now_ns;
                    res.pending_bytes = res.pending_bytes.saturating_add(q_len * B::BYTES);
                    let backoff = delay_ns.max(RETRY_BACKOFF_NS);
                    if backoff < res.next_eligible_in_ns {
                        res.next_eligible_in_ns = backoff;
                    }
                }
            }
            let mut global = self.global_freed_blocks.write();
            global.insert(0, q);
            self.count.fetch_add(q_len, Ordering::SeqCst);
        }

        res
    }
}
