//! A stable-memory manager whose virtual memories grow in extents that double every eight.
//!
//! The public [`VirtualMemory`] implements the `ic_stable_structures::Memory` trait directly, so
//! it can be passed to stable structures without introducing an application-specific memory API.
//!
//! Each memory's policy is its first extent. Eight extents of that size follow, then eight of
//! twice it, and so on: `f` ×8, `2f` ×8, `4f` ×8 … pages. A memory that is never grown takes
//! nothing, one that holds a few cells takes its first extent, and the pages past a memory's end
//! never reach a fifth of what it has allocated past its first eight extents, falling toward a
//! ninth as it grows, while a large memory takes few of the shared extents: 137 for 64 GiB from
//! one page.
//! Extents and policies are powers of two pages, so locating an offset's extent is a bit scan and
//! shifts. Extents are append-only: once allocated, an extent is never reclaimed.

#![expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::large_stack_arrays,
    clippy::manual_let_else,
    clippy::missing_panics_doc,
    clippy::unwrap_used,
    unsafe_code,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]

use ic_stable_structures::{Memory, memory_manager::MemoryId};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

const MAGIC: [u8; 3] = *b"VMM";
const LAYOUT_VERSION: u8 = 1;
const MAX_MEMORY_IDS: usize = 255;
const MAX_EXTENTS: u64 = 65_536;
const UNALLOCATED: u8 = u8::MAX;
const WASM_PAGE_SIZE: u64 = 65_536;
const DATA_OFFSET_PAGES: u64 = 2;
const HEADER_SIZE: u64 = 3 + 1 + 4 + 2 + (MAX_MEMORY_IDS as u64 * 8) + (MAX_MEMORY_IDS as u64 * 2);
const HEADER_SIZE_BYTES: usize = HEADER_SIZE as usize;
const EXTENT_OWNER_OFFSET: u64 = HEADER_SIZE;
const ALLOCATED_EXTENTS_OFFSET: usize = 4;
const DEFAULT_FIRST_EXTENT_OFFSET: usize = 8;
const MEMORY_SIZES_OFFSET: usize = 10;
const MEMORY_POLICIES_OFFSET: usize = MEMORY_SIZES_OFFSET + MAX_MEMORY_IDS * 8;
const EXTENT_RESERVE_THRESHOLD: usize = 256;

/// Extents of each size, as a shift: eight.
const SIZE_RUN_SHIFT: u32 = 3;

/// The default first extent, in pages, when a caller does not provide a policy.
pub const DEFAULT_FIRST_EXTENT_PAGES: u16 = 1;

/// Pages in extent `k` of a memory whose first extent is `first` pages.
fn extent_pages(first: u64, k: u64) -> u64 {
    first << (k >> SIZE_RUN_SHIFT)
}

/// Pages the first `n` extents of a memory whose first extent is `first` pages hold.
fn capacity(first: u64, n: u64) -> u64 {
    let (size_run, k) = (n >> SIZE_RUN_SHIFT, n & ((1 << SIZE_RUN_SHIFT) - 1));
    ((((1 << size_run) - 1) << SIZE_RUN_SHIFT) + (k << size_run)) * first
}

/// The extent holding `page` of a memory whose first extent is `first` pages: its index, its
/// first page and its length in pages.
fn locate_page(first: u64, page: u64) -> (u64, u64, u64) {
    let first_shift = first.trailing_zeros();
    // In units of the first extent: run `g` holds eight extents of `2^g` units each, after the
    // `8 × (2^g - 1)` units the runs before it hold.
    let unit = page >> first_shift;
    let size_run = u64::from(u64::BITS - 1 - ((unit >> SIZE_RUN_SHIFT) + 1).leading_zeros());
    let run_start = ((1 << size_run) - 1) << SIZE_RUN_SHIFT;
    let k = (unit - run_start) >> size_run;
    (
        (size_run << SIZE_RUN_SHIFT) + k,
        (run_start + (k << size_run)) << first_shift,
        first << size_run,
    )
}

/// Extents a memory of `pages` pages takes when its first extent is `first` pages.
fn extents_for(first: u64, pages: u64) -> u64 {
    if pages == 0 {
        0
    } else {
        locate_page(first, pages - 1).0 + 1
    }
}

/// The extent holding virtual byte `offset`: its index, its first virtual byte and its length.
fn locate(first: u64, offset: u64) -> (usize, u64, u64) {
    let (k, start_page, pages) = locate_page(first, offset / WASM_PAGE_SIZE);
    (
        k as usize,
        start_page * WASM_PAGE_SIZE,
        pages * WASM_PAGE_SIZE,
    )
}

/// Pages of stable memory the extents of a memory of `pages` pages take, when its first extent is
/// `first_extent_pages`.
#[must_use]
pub fn allocated_pages(first_extent_pages: u16, pages: u64) -> u64 {
    let first = u64::from(first_extent_pages);
    capacity(first, extents_for(first, pages))
}

fn assert_policy(first_extent_pages: u16) {
    assert!(
        first_extent_pages.is_power_of_two(),
        "the first extent must be a power of two pages"
    );
}

/// A manager that presents multiple independently growing memories over one stable memory.
pub struct MemoryManager<M: Memory> {
    inner: Rc<RefCell<Inner<M>>>,
}

impl<M: Memory> MemoryManager<M> {
    /// Opens the manager stored in `memory`, or formats a new one when `memory` is empty, with
    /// [`DEFAULT_FIRST_EXTENT_PAGES`] for memories without a policy. Panics when `memory` holds
    /// something else or cannot grow.
    pub fn init(memory: M) -> Self {
        Self::init_with_default_first_extent(memory, DEFAULT_FIRST_EXTENT_PAGES)
    }

    /// Initializes a manager whose memories without a policy start with `first_extent_pages`.
    pub fn init_with_default_first_extent(memory: M, first_extent_pages: u16) -> Self {
        assert_policy(first_extent_pages);
        let inner = if memory.size() == 0 {
            assert_ne!(
                memory.grow(DATA_OFFSET_PAGES),
                -1,
                "failed to initialize memory manager"
            );
            Inner::new(memory, first_extent_pages)
        } else {
            Inner::load(memory, first_extent_pages)
        };
        Self {
            inner: Rc::new(RefCell::new(inner)),
        }
    }

    /// Initializes a manager and persists the first extent, in pages, of the listed memory IDs.
    pub fn init_with_policies(
        memory: M,
        default_first_extent_pages: u16,
        policies: &[(MemoryId, u16)],
    ) -> Self {
        let manager = Self::init_with_default_first_extent(memory, default_first_extent_pages);
        let mut inner = manager.inner.borrow_mut();
        let mut changed = false;
        for &(id, first_extent_pages) in policies {
            changed |= inner.ensure_policy(id, first_extent_pages);
        }
        if changed {
            inner.save_header();
        }
        drop(inner);
        manager
    }

    /// Returns a virtual memory and records its policy if it has not been used before.
    #[must_use]
    pub fn get(&self, id: MemoryId) -> VirtualMemory<M> {
        let inner = self.inner.borrow();
        let first_extent = inner.policy(id).unwrap_or(inner.default_first_extent_pages);
        drop(inner);
        self.get_with_first_extent(id, first_extent)
    }

    /// Returns a virtual memory with an explicit persisted first extent, in pages.
    #[must_use]
    pub fn get_with_first_extent(&self, id: MemoryId, first_extent_pages: u16) -> VirtualMemory<M> {
        assert_policy(first_extent_pages);
        let mut inner = self.inner.borrow_mut();
        if inner.ensure_policy(id, first_extent_pages) {
            inner.save_policy(index(id));
        }
        drop(inner);
        VirtualMemory {
            memory_index: index(id),
            memory_manager: Rc::clone(&self.inner),
            cache: BucketCache::new(),
        }
    }

    /// Returns the underlying memory, or `None` while a [`VirtualMemory`] from this manager is
    /// still alive.
    #[must_use]
    pub fn into_memory(self) -> Option<M> {
        Rc::into_inner(self.inner).map(|inner| inner.into_inner().memory)
    }
}

/// One of the manager's memories, addressed from offset 0 and grown independently of the others.
#[derive(Clone)]
pub struct VirtualMemory<M: Memory> {
    memory_index: usize,
    memory_manager: Rc<RefCell<Inner<M>>>,
    cache: BucketCache,
}

impl<M: Memory> Memory for VirtualMemory<M> {
    fn size(&self) -> u64 {
        self.memory_manager.borrow().sizes[self.memory_index]
    }
    fn grow(&self, pages: u64) -> i64 {
        self.memory_manager
            .borrow_mut()
            .grow(self.memory_index, pages)
    }
    fn read(&self, offset: u64, dst: &mut [u8]) {
        self.memory_manager
            .borrow()
            .read(self.memory_index, offset, dst, &self.cache);
    }
    unsafe fn read_unsafe(&self, offset: u64, dst: *mut u8, count: usize) {
        unsafe {
            self.memory_manager.borrow().read_unsafe(
                self.memory_index,
                offset,
                dst,
                count,
                &self.cache,
            );
        }
    }
    fn write(&self, offset: u64, src: &[u8]) {
        self.memory_manager
            .borrow()
            .write(self.memory_index, offset, src, &self.cache);
    }
}

struct Inner<M: Memory> {
    memory: M,
    header: [u8; HEADER_SIZE_BYTES],
    owner_buffer: Vec<u8>,
    default_first_extent_pages: u16,
    allocated_extents: u32,
    sizes: [u64; MAX_MEMORY_IDS],
    policies: [u16; MAX_MEMORY_IDS],
    next_address: u64,
    extents_by_memory: Vec<Vec<Extent>>,
}

#[derive(Clone, Copy)]
struct Extent {
    address: u64,
}

impl<M: Memory> Inner<M> {
    fn new(memory: M, default_first_extent_pages: u16) -> Self {
        let mut header = [0; HEADER_SIZE_BYTES];
        header[0..3].copy_from_slice(&MAGIC);
        header[3] = LAYOUT_VERSION;
        write_u16(
            &mut header,
            DEFAULT_FIRST_EXTENT_OFFSET,
            default_first_extent_pages,
        );
        let inner = Self {
            memory,
            header,
            owner_buffer: Vec::new(),
            default_first_extent_pages,
            allocated_extents: 0,
            sizes: [0; MAX_MEMORY_IDS],
            policies: [0; MAX_MEMORY_IDS],
            extents_by_memory: empty_extent_index(),
            next_address: DATA_OFFSET_PAGES * WASM_PAGE_SIZE,
        };
        inner.save_header();
        inner
            .memory
            .write(EXTENT_OWNER_OFFSET, &[UNALLOCATED; MAX_EXTENTS as usize]);
        inner
    }

    fn load(memory: M, default_first_extent_pages: u16) -> Self {
        let mut header = [0; HEADER_SIZE_BYTES];
        memory.read(0, &mut header);
        assert_eq!(
            &header[0..3],
            MAGIC.as_slice(),
            "bad variable memory manager magic"
        );
        assert_eq!(
            header[3], LAYOUT_VERSION,
            "unsupported variable memory manager layout"
        );
        let allocated_extents = read_u32(&header, ALLOCATED_EXTENTS_OFFSET);
        let persisted_default = read_u16(&header, DEFAULT_FIRST_EXTENT_OFFSET);
        let mut sizes = [0; MAX_MEMORY_IDS];
        let mut policies = [0; MAX_MEMORY_IDS];
        for (i, size) in sizes.iter_mut().enumerate() {
            *size = read_u64(&header, MEMORY_SIZES_OFFSET + i * 8);
        }
        for (i, policy) in policies.iter_mut().enumerate() {
            *policy = read_u16(&header, MEMORY_POLICIES_OFFSET + i * 2);
        }
        assert_eq!(
            persisted_default, default_first_extent_pages,
            "default first extent changed"
        );
        assert!(
            u64::from(allocated_extents) <= MAX_EXTENTS,
            "extent count exceeds manager limit"
        );
        let mut owners = vec![UNALLOCATED; allocated_extents as usize];
        memory.read(EXTENT_OWNER_OFFSET, &mut owners);
        let mut extents_by_memory = empty_extent_index();
        if owners.len() >= EXTENT_RESERVE_THRESHOLD {
            let mut extent_counts = [0usize; MAX_MEMORY_IDS];
            for &owner in &owners {
                let owner_index = owner as usize;
                assert!(
                    owner_index < MAX_MEMORY_IDS,
                    "allocated extent has an invalid owner"
                );
                assert_ne!(policies[owner_index], 0, "extent owner has no policy");
                extent_counts[owner_index] = extent_counts[owner_index]
                    .checked_add(1)
                    .expect("extent count overflow");
            }
            for (extents, &count) in extents_by_memory.iter_mut().zip(&extent_counts) {
                extents.reserve_exact(count);
            }
        }
        let mut address = DATA_OFFSET_PAGES * WASM_PAGE_SIZE;
        for owner in owners {
            let owner_index = owner as usize;
            assert!(
                owner_index < MAX_MEMORY_IDS,
                "allocated extent has an invalid owner"
            );
            let first = policies[owner_index];
            assert_ne!(first, 0, "extent owner has no policy");
            let ordinal = extents_by_memory[owner_index].len() as u64;
            let size_in_bytes = extent_pages(u64::from(first), ordinal) * WASM_PAGE_SIZE;
            extents_by_memory[owner_index].push(Extent { address });
            address = address
                .checked_add(size_in_bytes)
                .expect("extent address overflow");
        }
        Self {
            memory,
            header,
            owner_buffer: Vec::new(),
            default_first_extent_pages: persisted_default,
            allocated_extents,
            sizes,
            policies,
            extents_by_memory,
            next_address: address,
        }
    }

    fn ensure_policy(&mut self, id: MemoryId, first_extent: u16) -> bool {
        let i = index(id);
        let slot = &mut self.policies[i];
        if *slot == 0 {
            assert_policy(first_extent);
            *slot = first_extent;
            write_u16(
                &mut self.header,
                MEMORY_POLICIES_OFFSET + i * 2,
                first_extent,
            );
            true
        } else {
            assert_eq!(
                *slot, first_extent,
                "first extent changed for an existing memory"
            );
            false
        }
    }

    fn policy(&self, id: MemoryId) -> Option<u16> {
        let policy = self.policies[index(id)];
        (policy != 0).then_some(policy)
    }

    fn grow(&mut self, i: usize, pages: u64) -> i64 {
        let old_size = self.sizes[i];
        let new_size = match old_size.checked_add(pages) {
            Some(value) => value,
            None => return -1,
        };
        let first = u64::from(self.policies[i]);
        assert_ne!(first, 0, "memory policy was not registered");
        let old_extents = extents_for(first, old_size);
        let new_extents = extents_for(first, new_size);
        let additional = new_extents - old_extents;
        let total_extents = u64::from(self.allocated_extents) + additional;
        if total_extents > MAX_EXTENTS {
            return -1;
        }
        let added_bytes = (capacity(first, new_extents) - capacity(first, old_extents))
            .checked_mul(WASM_PAGE_SIZE);
        let end = self.next_address;
        let required_pages = match end
            .checked_add(added_bytes.unwrap_or(u64::MAX))
            .and_then(|b| b.div_ceil(WASM_PAGE_SIZE).checked_add(0))
        {
            Some(value) => value,
            None => return -1,
        };
        if required_pages > self.memory.size()
            && self.memory.grow(required_pages - self.memory.size()) == -1
        {
            return -1;
        }
        let mut address = end;
        let added = additional as usize;
        if added > 0 {
            self.owner_buffer.resize(added, i as u8);
            self.owner_buffer.fill(i as u8);
            self.memory.write(
                EXTENT_OWNER_OFFSET + u64::from(self.allocated_extents),
                &self.owner_buffer,
            );
        }
        for k in old_extents..new_extents {
            let size_in_bytes = extent_pages(first, k) * WASM_PAGE_SIZE;
            let extent = Extent { address };
            self.extents_by_memory[i].push(extent);
            self.allocated_extents += 1;
            address += size_in_bytes;
        }
        self.next_address = address;
        self.sizes[i] = new_size;
        write_u32(
            &mut self.header,
            ALLOCATED_EXTENTS_OFFSET,
            self.allocated_extents,
        );
        write_u64(&mut self.header, MEMORY_SIZES_OFFSET + i * 8, new_size);
        self.save_grow_header(i);
        old_size as i64
    }

    fn save_header(&self) {
        self.memory.write(0, &self.header);
    }

    fn save_grow_header(&self, memory_index: usize) {
        self.memory.write(
            ALLOCATED_EXTENTS_OFFSET as u64,
            &self.header[ALLOCATED_EXTENTS_OFFSET..ALLOCATED_EXTENTS_OFFSET + 4],
        );
        let size_offset = MEMORY_SIZES_OFFSET + memory_index * 8;
        self.memory.write(
            size_offset as u64,
            &self.header[size_offset..size_offset + 8],
        );
    }

    fn save_policy(&self, memory_index: usize) {
        let offset = MEMORY_POLICIES_OFFSET + memory_index * 2;
        self.memory
            .write(offset as u64, &self.header[offset..offset + 2]);
    }

    #[inline]
    fn read(&self, memory_index: usize, offset: u64, dst: &mut [u8], cache: &BucketCache) {
        unsafe {
            self.read_unsafe(memory_index, offset, dst.as_mut_ptr(), dst.len(), cache);
        }
    }

    #[inline]
    unsafe fn read_unsafe(
        &self,
        memory_index: usize,
        offset: u64,
        dst: *mut u8,
        count: usize,
        cache: &BucketCache,
    ) {
        if let Some(real_address) = cache.get(offset, count as u64) {
            unsafe { self.memory.read_unsafe(real_address, dst, count) };
            return;
        }

        self.for_each_segment(
            memory_index,
            offset,
            count,
            cache,
            |address, length, copied| {
                unsafe { self.memory.read_unsafe(address, dst.add(copied), length) };
            },
        );
    }

    #[inline]
    fn write(&self, memory_index: usize, offset: u64, src: &[u8], cache: &BucketCache) {
        if let Some(real_address) = cache.get(offset, src.len() as u64) {
            self.memory.write(real_address, src);
            return;
        }

        self.for_each_segment(
            memory_index,
            offset,
            src.len(),
            cache,
            |address, length, copied| {
                self.memory.write(address, &src[copied..copied + length]);
            },
        );
    }

    #[inline]
    fn for_each_segment(
        &self,
        memory_index: usize,
        offset: u64,
        count: usize,
        cache: &BucketCache,
        mut f: impl FnMut(u64, usize, usize),
    ) {
        let size = self.sizes[memory_index]
            .checked_mul(WASM_PAGE_SIZE)
            .expect("memory size overflow");
        let end = offset
            .checked_add(count as u64)
            .expect("memory access overflow");
        assert!(end <= size, "memory access out of bounds");
        if count == 0 {
            return;
        }
        let first = u64::from(self.policies[memory_index]);
        let extents = &self.extents_by_memory[memory_index];
        let mut virtual_offset = offset;
        let mut copied = 0;
        while copied < count {
            let (extent_index, start, extent_len) = locate(first, virtual_offset);
            let extent = &extents[extent_index];
            let within = virtual_offset - start;
            let length = (extent_len - within).min((count - copied) as u64) as usize;
            let real_address = extent.address + within;
            cache.store(start, extent_len, extent.address);
            f(real_address, length, copied);
            copied += length;
            virtual_offset += length as u64;
        }
    }
}

/// The extents a virtual memory touched last: two, most recent first, so a structure that
/// alternates between two extents (a B-tree's nodes and its values, a hash map's buckets) keeps
/// hitting while its memory spans several.
#[derive(Clone)]
struct BucketCache {
    entries: [Cell<(u64, u64, u64)>; 2],
}
impl BucketCache {
    fn new() -> Self {
        Self {
            entries: [Cell::new((0, 0, 0)), Cell::new((0, 0, 0))],
        }
    }
    #[inline]
    fn get(&self, start: u64, length: u64) -> Option<u64> {
        let end = start.checked_add(length)?;
        for entry in &self.entries {
            let (first, len, real) = entry.get();
            if start >= first && end <= first + len {
                return Some(real + start - first);
            }
        }
        None
    }
    #[inline]
    fn store(&self, start: u64, length: u64, real: u64) {
        let [recent, older] = &self.entries;
        if recent.get().0 != start || recent.get().1 != length {
            older.set(recent.get());
            recent.set((start, length, real));
        }
    }
}

fn index(id: MemoryId) -> usize {
    (0..MAX_MEMORY_IDS)
        .find(|i| MemoryId::new(*i as u8) == id)
        .expect("invalid memory id")
}

fn empty_extent_index() -> Vec<Vec<Extent>> {
    (0..MAX_MEMORY_IDS).map(|_| Vec::new()).collect()
}
fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
}
fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}
fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}
fn write_u16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}
fn write_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}
fn write_u64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use ic_stable_structures::{DefaultMemoryImpl, Memory};
    use std::cell::Cell;

    fn manager() -> (MemoryManager<DefaultMemoryImpl>, DefaultMemoryImpl) {
        let memory = DefaultMemoryImpl::default();
        let manager = MemoryManager::init_with_default_first_extent(memory.clone(), 4);
        (manager, memory)
    }

    #[test]
    fn memories_use_independent_first_extents_and_reopen() {
        let (manager, memory) = manager();
        let small = manager.get_with_first_extent(MemoryId::new(0), 1);
        let large = manager.get_with_first_extent(MemoryId::new(1), 8);
        assert_eq!(small.grow(2), 0);
        assert_eq!(large.grow(1), 0);
        small.write(65_535, &[1, 2, 3]);
        large.write(0, &[4, 5, 6]);
        let reopened = MemoryManager::init_with_default_first_extent(memory, 4);
        let small = reopened.get_with_first_extent(MemoryId::new(0), 1);
        let large = reopened.get_with_first_extent(MemoryId::new(1), 8);
        let mut bytes = [0; 3];
        small.read(65_535, &mut bytes);
        assert_eq!(bytes, [1, 2, 3]);
        large.read(0, &mut bytes);
        assert_eq!(bytes, [4, 5, 6]);
        assert_eq!(small.size(), 2);
        assert_eq!(large.size(), 1);
    }

    #[test]
    fn growing_one_memory_does_not_move_another() {
        let (manager, memory) = manager();
        let first = manager.get_with_first_extent(MemoryId::new(0), 1);
        let second = manager.get_with_first_extent(MemoryId::new(1), 8);
        first.grow(1);
        second.grow(1);
        second.write(0, &[7; 4]);
        first.grow(100);
        let mut bytes = [0; 4];
        second.read(0, &mut bytes);
        assert_eq!(bytes, [7; 4]);
        assert!(memory.size() >= 2 + 1 + 8);
    }

    #[test]
    fn extent_index_handles_interleaved_memories_after_reopen() {
        let (manager, memory) = manager();
        let first = manager.get_with_first_extent(MemoryId::new(0), 1);
        let second = manager.get_with_first_extent(MemoryId::new(1), 2);
        let third = manager.get_with_first_extent(MemoryId::new(2), 4);

        first.grow(32);
        second.grow(16);
        third.grow(8);
        first.grow(32);
        second.grow(16);

        first.write(63 * WASM_PAGE_SIZE, &[1]);
        second.write(31 * WASM_PAGE_SIZE, &[2]);
        third.write(7 * WASM_PAGE_SIZE, &[3]);

        let reopened = MemoryManager::init_with_default_first_extent(memory, 4);
        let first = reopened.get_with_first_extent(MemoryId::new(0), 1);
        let second = reopened.get_with_first_extent(MemoryId::new(1), 2);
        let third = reopened.get_with_first_extent(MemoryId::new(2), 4);
        let mut byte = [0];

        first.read(63 * WASM_PAGE_SIZE, &mut byte);
        assert_eq!(byte, [1]);
        second.read(31 * WASM_PAGE_SIZE, &mut byte);
        assert_eq!(byte, [2]);
        third.read(7 * WASM_PAGE_SIZE, &mut byte);
        assert_eq!(byte, [3]);
    }

    #[test]
    fn large_extent_index_reopens_after_capacity_reservation() {
        let (manager, memory) = manager();
        // Two one-page extents for each of 200 memories: past the reservation threshold.
        let memories: Vec<_> = (0..200u8)
            .map(|id| manager.get_with_first_extent(MemoryId::new(id), 1))
            .collect();
        for (id, vm) in memories.iter().enumerate() {
            assert_eq!(vm.grow(2), 0);
            vm.write(WASM_PAGE_SIZE + 3, &[id as u8]);
        }
        assert!(manager.inner.borrow().allocated_extents as usize >= EXTENT_RESERVE_THRESHOLD);
        drop(memories);

        let reopened = MemoryManager::init_with_default_first_extent(memory, 4);
        for id in 0..200u8 {
            let mut byte = [0];
            reopened
                .get_with_first_extent(MemoryId::new(id), 1)
                .read(WASM_PAGE_SIZE + 3, &mut byte);
            assert_eq!(byte, [id]);
        }
    }

    #[test]
    fn policy_change_is_rejected_on_reopen() {
        let (manager, memory) = manager();
        let _ = manager.get_with_first_extent(MemoryId::new(0), 2);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = MemoryManager::init_with_default_first_extent(memory, 5);
        }));
        assert!(result.is_err());
    }

    #[derive(Clone)]
    struct FailingMemory {
        inner: DefaultMemoryImpl,
        fail_grow: Rc<Cell<bool>>,
    }

    impl Memory for FailingMemory {
        fn size(&self) -> u64 {
            self.inner.size()
        }

        fn grow(&self, pages: u64) -> i64 {
            if self.fail_grow.get() {
                -1
            } else {
                self.inner.grow(pages)
            }
        }

        fn read(&self, offset: u64, dst: &mut [u8]) {
            self.inner.read(offset, dst);
        }

        fn write(&self, offset: u64, src: &[u8]) {
            self.inner.write(offset, src);
        }
    }

    #[test]
    fn failed_physical_grow_does_not_publish_an_extent() {
        let memory = FailingMemory {
            inner: DefaultMemoryImpl::default(),
            fail_grow: Rc::new(Cell::new(false)),
        };
        let fail_grow = Rc::clone(&memory.fail_grow);
        let manager = MemoryManager::init_with_default_first_extent(memory.clone(), 1);
        let virtual_memory = manager.get_with_first_extent(MemoryId::new(0), 1);

        fail_grow.set(true);
        assert_eq!(virtual_memory.grow(1), -1);
        assert_eq!(virtual_memory.size(), 0);
        assert_eq!(memory.size(), 2);

        fail_grow.set(false);
        assert_eq!(virtual_memory.grow(1), 0);
        assert_eq!(virtual_memory.size(), 1);
        assert_eq!(memory.size(), 3);
    }

    #[test]
    fn extent_sizes_cover_every_page_exactly() {
        for first in [1u64, 2, 4, 8, 16, 128, 1024] {
            let summed = |n: u64| (0..n).map(|k| extent_pages(first, k)).sum::<u64>();
            for n in 0..200u64 {
                assert_eq!(capacity(first, n), summed(n), "first {first}: {n} extents");
            }
            for pages in 0..5000u64 {
                let n = extents_for(first, pages);
                assert!(
                    capacity(first, n) >= pages,
                    "first {first}: {pages} pages fit {n} extents"
                );
                assert!(
                    n == 0 || capacity(first, n - 1) < pages,
                    "first {first}: {n} extents is the fewest"
                );
            }
            // Every page lands in the extent its cumulative sizes give.
            let mut start = 0u64;
            for k in 0..100u64 {
                let len = extent_pages(first, k);
                for page in [start, start + len - 1] {
                    let at = page * WASM_PAGE_SIZE + 17;
                    let (index, at_start, bytes) = locate(first, at);
                    assert_eq!(
                        (index as u64, at_start, bytes),
                        (k, start * WASM_PAGE_SIZE, len * WASM_PAGE_SIZE),
                        "first {first} page {page}"
                    );
                }
                start += len;
            }
        }
    }

    #[test]
    fn slack_stays_within_a_fifth_past_the_first_run() {
        for first in [1u16, 4, 32] {
            let f = u64::from(first);
            for pages in 1..200_000u64 {
                let allocated = allocated_pages(first, pages);
                assert!(allocated >= pages);
                assert!(
                    allocated <= 8 * f || (allocated - pages) * 5 < allocated,
                    "first {first}: {pages} pages take {allocated}"
                );
            }
        }
        // 64 GiB in one memory from one-page extents.
        assert_eq!(extents_for(1, 64 << 14), 137);
    }

    #[test]
    fn small_memories_take_small_extents_and_large_ones_few() {
        let memory = DefaultMemoryImpl::default();
        let manager = MemoryManager::init_with_default_first_extent(memory.clone(), 1);
        let cells: Vec<_> = (0..10).map(|id| manager.get(MemoryId::new(id))).collect();
        for cell in &cells {
            assert_eq!(cell.grow(1), 0);
        }
        // Ten one-page memories take a page each.
        assert_eq!(memory.size(), DATA_OFFSET_PAGES + 10);
        let big = manager.get(MemoryId::new(20));
        assert_eq!(big.grow(1000), 0);
        let inner = manager.inner.borrow();
        // Eight extents each of 1, 2 … 64 pages hold 1,016 pages: 56 extents.
        assert_eq!(inner.extents_by_memory[20].len(), 56);
        assert_eq!(inner.allocated_extents, 10 + 56);
        assert_eq!(memory.size(), DATA_OFFSET_PAGES + 10 + 1016);
    }

    #[test]
    fn interleaved_growth_reads_back_across_a_reopen() {
        let memory = DefaultMemoryImpl::default();
        let policies = [
            (MemoryId::new(1), 1),
            (MemoryId::new(2), 4),
            (MemoryId::new(3), 64),
        ];
        let manager = MemoryManager::init_with_policies(memory.clone(), 8, &policies);
        let ids = [0u8, 1, 2, 3];
        let memories: Vec<_> = ids
            .iter()
            .map(|&id| manager.get(MemoryId::new(id)))
            .collect();
        let mut model: Vec<Vec<u8>> = vec![Vec::new(); ids.len()];
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..400 {
            let which = (next() % ids.len() as u64) as usize;
            let (vm, bytes) = (&memories[which], &mut model[which]);
            if next() % 3 == 0 {
                let pages = next() % 5 + 1;
                assert_eq!(vm.grow(pages), (bytes.len() as u64 / WASM_PAGE_SIZE) as i64);
                bytes.resize(bytes.len() + (pages * WASM_PAGE_SIZE) as usize, 0);
            } else if !bytes.is_empty() {
                // A write that may straddle extents.
                let len = (next() % 200_000) as usize % bytes.len() + 1;
                let at = (next() as usize) % (bytes.len() - len + 1);
                let fill = next() as u8;
                vm.write(at as u64, &vec![fill; len]);
                bytes[at..at + len].fill(fill);
            }
        }
        let check = |memories: &[VirtualMemory<DefaultMemoryImpl>]| {
            for (vm, bytes) in memories.iter().zip(&model) {
                let mut read = vec![0u8; bytes.len()];
                vm.read(0, &mut read);
                assert!(read == *bytes, "memory contents differ from the model");
            }
        };
        check(&memories);
        drop(memories);
        drop(manager);
        let reopened = MemoryManager::init_with_policies(memory, 8, &policies);
        let memories: Vec<_> = ids
            .iter()
            .map(|&id| reopened.get(MemoryId::new(id)))
            .collect();
        check(&memories);
    }
}
