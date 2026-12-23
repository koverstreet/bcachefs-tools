// SPDX-License-Identifier: GPL-2.0

use core::alloc::Layout;
use core::ptr::NonNull;
use crate::btree::cache::state::state_hashed;
use crate::btree::cache::OwnedNode;
use crate::btree::node::aux_tree::BkeyFloat;
use crate::btree::node::bset::BSET_CACHELINE;
use crate::btree::node::{BtreeNode, NodeBufs, NodeContents};
use crate::errcode::{BchError, Errcode};
use crate::format::BtreeNodeFirstEntry;
use crate::fs::Fs;
use crate::locking::{six::SixLockInitFlags, MemallocFlags};
use crate::os::{bio::MapBuf, kernel::{account_reclaimed, is_vmalloc_addr}};
use crate::util::alloc::{flags, kv_layout, AllocError, AllocGfp, AllocTag, Allocator, Box, Flags, Global,
    IoAligned, KVmalloc, Vmalloc, WithFlags};
use crate::util::maybe_rcu_alloc::{ByAddr, RcuFreeing};
use crate::util::mempool::Mempool;
use crate::util::vstructs::{cast_plain_slice_mut, plain_bytes, plain_bytes_mut, Align8};

/// The bounce pool's elements, kvmalloc()'d as a bounce buffer is: accounted
/// and reclaimable.
pub type BounceBufs = WithFlags<Global>;

pub fn bounce_bufs() -> BounceBufs {
    Global.with_flags(flags::ACCOUNT | flags::RECLAIMABLE)
}

/// The bounce pool: node sized, kvmalloc()'d as a bounce buffer is.
pub(super) type BouncePool = Mempool<Bounce<'static>, BounceBufs>;

/// A node's buffer, and a bounce buffer, which trade places: IO is done to
/// both.
pub type NodeBuf = IoAligned<[Align8]>;

/// Up to a node's size, to sort a node's keys into: the bounce pool's - which
/// kvmalloc()s it, or hands out its reserve - so it never fails outside
/// NORECLAIM. Freed to it when dropped, whichever buffer it holds then: swap()
/// trades it for a node's, which it's allocated as.
pub struct Bounce<'f> {
    fs:  &'f Fs,
    buf: Box<NodeBuf, &'f BouncePool>,
}

impl<'f> Bounce<'f> {
    pub fn new(fs: &'f Fs, bytes: usize) -> Self {
        Self::alloc(fs, bytes, Flags::empty()).expect("a bounce buffer outside NORECLAIM")
    }

    /// new(), but never the pool's reserve, and no waiting: for a bounce held
    /// past what the reserve's there to guarantee - None if there's none.
    pub fn try_new(fs: &'f Fs, bytes: usize) -> Option<Self> {
        Self::alloc(fs, bytes, flags::NOWAIT | flags::NO_RESERVES)
    }

    fn alloc(fs: &'f Fs, bytes: usize, gfp: Flags) -> Option<Self> {
        assert!(bytes <= fs.opts.btree_node_size.get() as usize,
                "a {bytes} byte bounce buffer, past the {} byte node size", fs.opts.btree_node_size.get());

        let _noio = MemallocFlags::noio();
        let buf = Box::try_zeroed_io_slice_in(bytes / size_of::<Align8>(), &fs.btree.bounce_pool, gfp).ok()?;
        Some(Self { fs, buf })
    }

    pub fn u64s(&mut self) -> &mut [u64] {
        cast_plain_slice_mut(plain_bytes_mut(&mut self.buf.0)).expect("a bounce buffer, whole u64s")
    }

    pub fn as_bytes(&self) -> &[u8] {
        plain_bytes(&self.buf.0)
    }

    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        plain_bytes_mut(&mut self.buf.0)
    }

    /// The node's buffer this, and this the node's old one.
    pub fn swap(&mut self, b: &BtreeNode, contents: &mut NodeContents) {
        let len = self.buf.0.len();
        assert!(len * size_of::<u64>() == b.buf_bytes(), "swapping a {} byte bounce for a {} byte node buffer",
                len * size_of::<u64>(), b.buf_bytes());

        let old = core::ptr::slice_from_raw_parts_mut(contents.bufs.data.cast::<Align8>(), len) as *mut NodeBuf;
        let old = NonNull::new(old).expect("a node's buffer");
        // a node's buffer is the size this is, freed as the pool frees it
        let new = unsafe { Box::replace_raw(&mut self.buf, old) };
        contents.bufs.data = new.as_ptr().cast();
        btree_node_buf_swap_account(self.fs, b, old.as_ptr().cast(), contents.bufs.data);
    }
}

impl core::ops::Deref for Bounce<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl core::ops::DerefMut for Bounce<'_> {
    fn deref_mut(&mut self) -> &mut [u8] {
        self.as_bytes_mut()
    }
}

// Its buffer, until it's dropped: swap() trades it, but isn't reached
// through the bytes
unsafe impl MapBuf for Bounce<'_> {
    fn as_raw(&self) -> (*mut u8, usize) {
        (Box::as_ptr(&self.buf).cast_mut().cast(), self.buf.0.len() * size_of::<u64>())
    }
}

// ── Node buffers ─────────────────────────────────────────────────────────

crate::module_param! {
    static mm_avoid_compaction: bool = true;
    perm = 0o644, desc = "";
}

#[derive(Clone, Copy)]
enum Mem {
    Vmalloc,
    Kvmalloc,
}

/// @layout of @mem for a @T, not zeroed, with @gfp: free_raw()'s to take back.
fn alloc_raw<T: ?Sized>(mem: Mem, layout: Result<Layout, AllocError>, gfp: Flags) -> *mut u64 {
    let Ok(layout) = layout else { return core::ptr::null_mut() };
    let tag = AllocTag::of::<T>();
    let p = match mem {
        Mem::Vmalloc  => Vmalloc.allocate_gfp_tagged(layout, gfp, tag),
        Mem::Kvmalloc => KVmalloc.allocate_gfp_tagged(layout, gfp, tag),
    };
    p.map_or(core::ptr::null_mut(), |p| p.as_ptr().cast())
}

/// alloc_raw()'s @p, of @layout - whichever Mem it was, and swapped between
/// a node and a bounce buffer of its size as it may have been: KVmalloc's
/// free takes them all.
///
/// # Safety
/// @p is alloc_raw()'s, of @layout, or null, and nothing uses it after.
unsafe fn free_raw(p: *mut u64, layout: Result<Layout, AllocError>) {
    if let Some(p) = NonNull::new(p) {
        unsafe { KVmalloc.deallocate(p.cast(), layout.expect("its allocation's layout")) }
    }
}

impl BtreeNode {
    pub(crate) fn data_unlocked(&self) -> *mut u64 {
        unsafe { core::ptr::read_volatile(&raw const (*self.contents.data_ptr()).bufs.data) }
    }
}

impl NodeBufs {
    pub fn new(fs: &Fs) -> Self {
        Self {
            data:       core::ptr::null_mut(),
            aux_data:   core::ptr::null_mut(),
            byte_order: fs.opts.btree_node_size.get().ilog2(),
        }
    }

    pub fn has_data(&self) -> bool {
        !self.data.is_null()
    }

    /// The data's first @u64s: a node write may be writing the whiteouts past them.
    pub fn data_to(&self, u64s: usize) -> &[u64] {
        let data = self.data_raw();
        assert!(u64s <= data.len(), "{u64s} u64s of a node's {} u64 buffer", data.len());
        unsafe { &*core::ptr::slice_from_raw_parts(data.cast::<u64>(), u64s) }
    }

    pub fn data_mut(&mut self) -> &mut [u64] {
        unsafe { &mut *self.data_raw() }
    }

    pub fn aux(&self) -> &[u64] {
        unsafe { &*self.aux_raw() }
    }

    /// data_mut() and the aux trees, at once: two allocations.
    pub fn data_aux_mut(&mut self) -> (&mut [u64], &mut [u64]) {
        unsafe { (&mut *self.data_raw(), &mut *self.aux_raw()) }
    }

    pub(crate) fn data_raw(&self) -> *mut [u64] {
        assert!(self.has_data(), "the buffer of a node with none");
        core::ptr::slice_from_raw_parts_mut(self.data, self.data_bytes() / size_of::<u64>())
    }

    fn aux_raw(&self) -> *mut [u64] {
        assert!(!self.aux_data.is_null(), "the aux trees of a node with none");
        core::ptr::slice_from_raw_parts_mut(self.aux_data, self.aux_data_bytes() / size_of::<u64>())
    }

    /// BtreeNode::buf_bytes(), of the node these are for
    fn data_bytes(&self) -> usize {
        // a u32's ilog2
        invariant!(self.byte_order < u32::BITS);
        1 << self.byte_order
    }

    fn aux_data_bytes(&self) -> usize {
        self.data_bytes() / BSET_CACHELINE * size_of::<u64>()
    }

    fn data_layout(&self) -> Result<Layout, AllocError> {
        NodeBuf::layout(self.data_bytes() / size_of::<Align8>())
    }

    fn aux_data_layout(&self) -> Result<Layout, AllocError> {
        kv_layout(self.aux_data_bytes())
    }

    /// Its data and aux_data, those it doesn't have yet, with @gfp: data
    /// avoiding compaction if @avoid_compaction.
    pub fn alloc(&mut self, fs: &Fs, gfp: Flags, avoid_compaction: bool) -> Result<(), BchError> {
        /*
         * We probably ought to be using __GFP_RECLAIMABLE - but vmalloc barfs.
         *
         * Not memcg accounted: memcg reclaim only calls a shrinker for a
         * cgroup whose shrinker bit is set, which only list_lru can do from a
         * module, and nothing tells a module when a cgroup goes away. Charged,
         * the nodes a walk reads in are counted against its cgroup and never
         * reclaimed from it, and a walk under memory.high stalls (#976).
         */
        if self.data.is_null() {
            let layout = self.data_layout();

            if avoid_compaction && mm_avoid_compaction.get() {
                /*
                 * Cursed hack: mm doesn't know how to limit the amount of time
                 * we spend blocked on compaction, even if we specified a
                 * vmalloc fallback.
                 *
                 * So we have to do that ourselves: only try for a high order
                 * page allocation if we're GFP_NOWAIT, otherwise straight to
                 * vmalloc.
                 */
                self.data = alloc_raw::<BtreeNodeFirstEntry>(Mem::Vmalloc, layout, gfp);
            }
            /*
             * mm is cursed: vmalloc can fail for no sane reason, even on 64
             * bit machines, so - fall back to the page allocator if that
             * fails
             */
            if self.data.is_null() {
                self.data = alloc_raw::<BtreeNodeFirstEntry>(Mem::Kvmalloc, layout, gfp);
            }
            if self.data.is_null() {
                return fs.throw(Errcode::ENOMEM_btree_node_mem_alloc);
            }
        }

        if self.aux_data.is_null() {
            self.aux_data = alloc_raw::<[BkeyFloat]>(Mem::Kvmalloc, self.aux_data_layout(), gfp);
            if self.aux_data.is_null() {
                return fs.throw(Errcode::ENOMEM_btree_node_mem_alloc);
            }
        }

        Ok(())
    }

    pub fn free(&mut self) {
        unsafe {
            free_raw(self.data, self.data_layout());
            free_raw(self.aux_data, self.aux_data_layout());
        }
        self.data = core::ptr::null_mut();
        self.aux_data = core::ptr::null_mut();
    }

    /// A node's, freed as it's freed: counted as reclaimed.
    pub fn free_accounted(&mut self) {
        if self.data.is_null() {
            return;
        }

        /*
         * This should really be done in slub/vmalloc, but we're using the
         * kmalloc_large() path, so we're working around a slub bug by doing
         * this here:
         */
        account_reclaimed(self.data_bytes());
        if !self.aux_data.is_null() {
            account_reclaimed(self.aux_data_bytes());
        }

        self.free();
    }
}

/// A node of the cache's, borrowed for as long as the filesystem: the cache
/// never frees one while it runs, only reuses it - so whoever finds one
/// unlocked checks it's still the node it wants once it's locked.
///
/// # Safety
/// @b is the cache's: cache_node_struct_alloc()'s, or found through its
/// lists, its table, a key's mem_ptr or a path.
pub(crate) unsafe fn cached_node<'f>(_fs: &'f Fs, b: *const BtreeNode) -> &'f BtreeNode {
    unsafe { &*b }
}

/// A struct btree, made by its init(), with @gfp, on bc->nodes: every btree
/// node is the cache's. Freed by node_mem_free().
pub(super) fn cache_node_struct_alloc(fs: &Fs, pcpu_read_locks: bool, gfp: Flags) -> Option<&BtreeNode> {
    let slot = {
        let _gfp = MemallocFlags::for_gfp(gfp);
        fs.btree.cache.nodes.get_slot().ok()?
    };

    let flags = if pcpu_read_locks { SixLockInitFlags::pcpu } else { SixLockInitFlags::empty() };
    let b = <BtreeNode as RcuFreeing>::alloc::<Global, BchError>(BtreeNode::init(fs, slot, flags, gfp), gfp).ok()?;
    let b = unsafe { cached_node(fs, b.as_ptr()) };

    // by the read locks it got, which may not be those asked for: its clean heap
    if fs.btree.cache.lock.lock().reserve_clean(b.pcpu_read_locks()).is_err() {
        unsafe { node_mem_free(NonNull::from(b)) };
        return None;
    }
    b.listed.publish();
    Some(b)
}

/// A node for the cache, with its buffers, GFP_KERNEL. Freed by
/// OwnedNode::free() then node_mem_free().
pub(crate) fn node_mem_alloc(fs: &Fs) -> Option<OwnedNode> {
    let mut bufs = NodeBufs::new(fs);
    let n = bufs.alloc(fs, Flags::empty(), false).ok().and_then(|()| OwnedNode::alloc(fs, false, Flags::empty()));
    let Some(mut n) = n else {
        bufs.free();
        return None;
    };
    n.locked().contents_mut().bufs = bufs;
    Some(n)
}

/// A node of the cache's freed - its drop takes it off bc->nodes - its
/// buffers already.
///
/// # Safety
/// @b is ours alone, nothing uses it after, and it's on no list - and nothing
/// walks bc->nodes, which could still find it: the cache's are only freed at
/// exit.
pub unsafe fn node_mem_free(b: NonNull<BtreeNode>) {
    unsafe { <BtreeNode as RcuFreeing>::free::<_, ByAddr>(b, &Global) }
}

/// @b's buffer swapped, @old for @new: the cache counts the vmalloc'd of its
/// hashed nodes - an unhashed node's is counted when it's hashed.
fn btree_node_buf_swap_account(fs: &Fs, b: &BtreeNode, old: *const u64, new: *const u64) {
    let delta = is_vmalloc_addr(new) as isize - is_vmalloc_addr(old) as isize;

    if delta != 0 {
        let mut lists = fs.btree.cache.lock.lock();
        if state_hashed(b.cache_state(&lists)) {
            lists.nr_vmalloc = lists.nr_vmalloc.checked_add_signed(delta)
                .expect("the hashed nodes' vmalloc count, past them");
        }
    }
}
