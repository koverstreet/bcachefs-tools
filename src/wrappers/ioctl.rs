//! Typed ioctl calls over the ioctls bcachefs_ioctl.rs defines.
//!
//! Its ioctl! lists (re-exported here, with the argument structs) give
//! each ioctl a marker type, binding the opcode to its argument type so a
//! call site can't pair the wrong two. This module adds the calls
//! themselves: the three argument shapes, and one errno-to-io::Error
//! conversion for the whole tree.
//!
//! Positive return values pass through — several bcachefs ioctls return
//! fds (BCH_IOCTL_DATA, BCH_IOCTL_FSCK_*) or counts.

use std::io;
use std::marker::PhantomData;
use std::os::fd::AsFd;

pub use bcachefs_kernel::bcachefs_ioctl::*;
pub use bcachefs_kernel::util::ioctl::Ioctl;
use bcachefs_kernel::util::vstructs::{from_bytes, from_bytes_mut, plain_bytes, plain_bytes_mut, read_past, CountedHead, Plain, SelfSized, Unsized, Unvalidated, VStructError};

/// Ioctl @I as rustix calls one: its opcode, its argument's address, and
/// whether the kernel writes through it - rustix's own patterns take the
/// opcode as a const generic, which I::OPCODE can't be. Returns what the
/// ioctl does.
struct Call<I, const MUTATES: bool> {
    arg: *mut core::ffi::c_void,
    _i:  PhantomData<I>,
}

unsafe impl<I: Ioctl, const MUTATES: bool> rustix::ioctl::Ioctl for Call<I, MUTATES> {
    type Output = i32;
    const IS_MUTATING: bool = MUTATES;

    fn opcode(&self) -> rustix::ioctl::Opcode {
        I::OPCODE as rustix::ioctl::Opcode
    }

    fn as_ptr(&mut self) -> *mut core::ffi::c_void {
        self.arg
    }

    unsafe fn output_from_ptr(out: rustix::ioctl::IoctlOutput, _: *mut core::ffi::c_void)
        -> rustix::io::Result<i32>
    {
        Ok(out)
    }
}

/// @I on @fd, its argument at @arg.
///
/// # Safety
/// @arg is what @I's argument is to the kernel - written through only if
/// MUTATES.
unsafe fn call<I: Ioctl, const MUTATES: bool>(fd: impl AsFd, arg: *mut core::ffi::c_void) -> io::Result<i32> {
    Ok(unsafe { rustix::ioctl::ioctl(fd, Call::<I, MUTATES> { arg, _i: PhantomData }) }?)
}

/// _IO: no argument.
pub fn ioctl_none<I: Ioctl<Arg = ()>>(fd: impl AsFd) -> io::Result<i32> {
    unsafe { call::<I, false>(fd, core::ptr::null_mut()) }
}

/// _IOW: the kernel only reads the argument.
pub fn ioctl_w<I: Ioctl>(fd: impl AsFd, arg: &I::Arg) -> io::Result<i32> {
    unsafe { call::<I, false>(fd, core::ptr::from_ref(arg).cast_mut().cast()) }
}

/// _IOR/_IOWR: the kernel writes (or updates) the argument.
pub fn ioctl_rw<I: Ioctl>(fd: impl AsFd, arg: &mut I::Arg) -> io::Result<i32> {
    unsafe { call::<I, true>(fd, core::ptr::from_mut(arg).cast()) }
}

/// Argument in a caller-managed allocation — for the ioctls whose argument
/// struct ends in a flexible array member: the caller allocates header +
/// entries and passes a pointer to the header. The opcode's size bits only
/// cover the header (sizeof a FAM struct), matching the C definition.
///
/// # Safety
/// `arg` must point to a live, writable allocation laid out as the kernel
/// expects for `I`: at least `I::Arg`, plus whatever trailing entries its
/// header fields promise.
pub unsafe fn ioctl_ptr<I: Ioctl>(fd: impl AsFd, arg: *mut I::Arg) -> io::Result<i32> {
    unsafe { call::<I, true>(fd, arg.cast()) }
}

/// @call with a reply buffer of @bytes, then twice that, while the kernel
/// says ERANGE - too small, and not by how much - up to @max: an ERANGE
/// there is returned, a reply bigger than any we'd expect.
pub fn grow_on_erange<T>(mut bytes: usize, max: usize,
                         mut call: impl FnMut(usize) -> io::Result<T>) -> io::Result<T> {
    assert!(bytes > 0, "grow_on_erange() from 0 bytes never grows");
    loop {
        match call(bytes) {
            Err(e) if e.raw_os_error() == Some(rustix::io::Errno::RANGE.raw_os_error()) && bytes < max =>
                bytes = (bytes * 2).min(max),
            r => return r,
        }
    }
}

/// A listing ioctl's next entries, as @parse has them: @call, handed a
/// buffer, has the kernel fill it with whole entries from the listing's
/// cursor - advancing it - and returns the bytes it used, none when the
/// listing's done. A name has no limit: an entry bigger than the buffer is
/// ERANGE, and the call is retried with twice the room. The buffer is u64s:
/// the kernel writes each entry at a multiple of 8 from its start, aligned
/// for one if the buffer is.
pub fn list_ioctl<T>(mut call: impl FnMut(&mut [u64]) -> io::Result<u32>,
                     parse: impl FnOnce(&[u8]) -> anyhow::Result<T>) -> anyhow::Result<T> {
    let (buf, used) = grow_on_erange(64 << 10, u32::MAX as usize, |bytes| {
        let mut buf = vec![0u64; bytes / 8];
        let used = call(&mut buf)?;
        Ok((buf, used))
    })?;
    let reply = plain_bytes(&buf[..]).get(..used as usize)
        .ok_or_else(|| anyhow::anyhow!("{used} bytes used, of {}", buf.len() * 8))?;
    parse(reply)
}

/// Owned, zeroed allocation for an ioctl argument that ends in a flexible
/// array member: header `H`, then what follows it. The header is read and
/// written through the struct; what follows, through this buffer - never the
/// header's `[T; 0]` field, whose reference covers only the header:
///  - get(): a #[counted] header's value, its array as long as the count says
///    - a count past the end of the buffer an error, not a read past it;
///  - tail_strided(): an array of elements the kernel sized;
///  - trailing_bytes(): a tail of variable-size records.
///
/// `H` must be valid zeroed, and align <= 8 (asserted at compile time).
pub struct IoctlBuf<H> {
    buf:  Vec<u64>,
    _arg: std::marker::PhantomData<H>,
}

impl<H> IoctlBuf<H> {
    /// Room for @bytes, the header's included: at least the header.
    fn alloc(bytes: usize) -> Self {
        const { assert!(std::mem::align_of::<H>() <= 8) };
        let bytes = bytes.max(std::mem::size_of::<H>());
        IoctlBuf { buf: vec![0u64; bytes.div_ceil(8)], _arg: std::marker::PhantomData }
    }

    /// Room for the header and @bytes after it: a tail of variable-size
    /// records.
    pub fn with_trailing_bytes(bytes: usize) -> Self {
        Self::alloc(std::mem::size_of::<H>() + bytes)
    }

    /// The whole buffer.
    fn bytes(&self) -> &[u8] {
        plain_bytes(&self.buf[..])
    }

    pub fn hdr(&self) -> &H {
        unsafe { &*(self.buf.as_ptr() as *const H) }
    }

    pub fn hdr_mut(&mut self) -> &mut H {
        unsafe { &mut *(self.buf.as_mut_ptr() as *mut H) }
    }

    pub fn as_mut_ptr(&mut self) -> *mut H {
        self.buf.as_mut_ptr() as *mut H
    }

    /// @bytes after the header, for a tail of variable-size records. Panics
    /// if that's past the end of the buffer: a kernel echoing back more than
    /// it was given.
    pub fn trailing_bytes(&self, bytes: usize) -> &[u8] {
        let off = std::mem::size_of::<H>();
        let have = self.buf.len() * 8;
        assert!(off + bytes <= have, "ioctl tail of {bytes} bytes past {off} overruns its {have} byte buffer");
        &self.bytes()[off..off + bytes]
    }
}

/// A header-plus-array ioctl with the capacity/total retry protocol: nr in
/// is capacity, ERANGE reports the required total. Its array is the kernel's
/// elements, from TAIL, stride() apart - not a DST of ours: the kernel's
/// elements needn't be our size.
pub trait FlexArrayIoctl: Plain + Copy {
    type Ioc: Ioctl<Arg = Self>;
    /// What the array holds, as we have it.
    type Elem: Plain;
    /// Where the array starts: its `[Elem; 0]`'s offset.
    const TAIL: usize;

    /// How many elements the reply holds.
    fn nr(&self) -> usize;
    fn set_capacity(&mut self, n: u32);
    fn total(&self) -> u32;

    /// Bytes from one element of the reply to the next, given the header we
    /// sent: our element's size, unless the header says what the kernel's is.
    fn stride(&self, _sent: &Self) -> usize {
        std::mem::size_of::<Self::Elem>()
    }
}

impl FlexArrayIoctl for IoctlSnapshotTreeQuery {
    type Ioc = BCH_IOCTL_SNAPSHOT_TREE;
    type Elem = IoctlSnapshotNode;
    const TAIL: usize = std::mem::offset_of!(Self, nodes);

    fn nr(&self) -> usize { self.nr as usize }
    fn set_capacity(&mut self, n: u32) { self.nr = n; }
    fn total(&self) -> u32 { self.total }
}

impl FlexArrayIoctl for IoctlSnapshotTreeQueryV2 {
    type Ioc = BCH_IOCTL_SNAPSHOT_TREE_v2;
    type Elem = IoctlSnapshotNodeV2;
    const TAIL: usize = std::mem::offset_of!(Self, nodes);

    fn nr(&self) -> usize { self.nr as usize }
    fn set_capacity(&mut self, n: u32) { self.nr = n; }
    fn total(&self) -> u32 { self.total }

    /// node_size: ours going in, the kernel's coming back. It writes the
    /// smaller of the two per node, and steps by that.
    fn stride(&self, sent: &Self) -> usize {
        self.node_size.min(sent.node_size) as usize
    }
}

impl<H: FlexArrayIoctl> IoctlBuf<H> {
    /// Room for the header and @nr of our elements.
    pub fn with_capacity(nr: usize) -> Self {
        Self::alloc(H::TAIL + nr * std::mem::size_of::<H::Elem>())
    }

    /// The array of a reply whose elements are @stride bytes apart - the
    /// kernel's size for them, where the header says, not necessarily ours -
    /// each copied: zero past @stride, the kernel's past ours dropped. An
    /// error if the buffer doesn't hold as many as the header's count says.
    pub fn tail_strided(&self, stride: usize) -> Result<Vec<H::Elem>, VStructError> {
        assert!(stride > 0, "{}: elements of no bytes", std::any::type_name::<H>());
        let want = H::TAIL + self.hdr().nr() * stride;
        let have = self.bytes().len();
        let tail = self.bytes().get(H::TAIL..want).ok_or(VStructError::Overrun {
            ty: std::any::type_name::<H>(), want, have,
        })?;
        Ok(tail.chunks_exact(stride).map(|e| read_past(e, 0)).collect())
    }
}

impl<H: CountedHead> IoctlBuf<H>
where
    H::Of<Unvalidated>: SelfSized + Plain,
{
    /// Room for the header and @nr elements of its array.
    pub fn new(nr: usize) -> Self {
        let tail = <H::Of<Unvalidated> as Unsized>::TAIL;
        let elem = std::mem::size_of::<<H::Of<Unvalidated> as Unsized>::Elem>();
        Self::alloc(tail + nr * elem)
    }

    /// The value, a #[counted] family's - its header, and its array as long
    /// as the header's count says: an error if the buffer doesn't hold that
    /// many, the kernel and us disagreeing. Unvalidated: the kernel's bytes.
    pub fn get(&self) -> Result<&H::Of<Unvalidated>, VStructError> {
        from_bytes::<H::Of<Unvalidated>>(self.bytes())
    }

    /// get(), to fill in its array, having set the header's count: the
    /// count is the buffer's to set, through hdr_mut().
    pub fn get_mut(&mut self) -> Result<&mut H::Of<Unvalidated>, VStructError> {
        from_bytes_mut::<H::Of<Unvalidated>>(plain_bytes_mut(&mut self.buf[..]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Query = IoctlSnapshotTreeQueryV2;

    /// A reply of @nr snapshot nodes @stride bytes apart, as a kernel whose
    /// nodes are that size writes it: node i's id i + 1, every other byte of
    /// it 0xff.
    fn reply(nr: u32, stride: usize) -> IoctlBuf<Query> {
        let mut buf = IoctlBuf::<Query>::with_capacity(4);
        buf.hdr_mut().nr = nr;
        let bytes = plain_bytes_mut(&mut buf.buf[..]);
        for i in 0..nr as usize {
            let at = Query::TAIL + i * stride;
            bytes[at..at + stride].fill(0xff);
            bytes[at..at + 4].copy_from_slice(&(i as u32 + 1).to_ne_bytes());
        }
        buf
    }

    /// Nodes smaller than ours - an older kernel's, 40 bytes, before
    /// nr_keys - are read at their own stride, the fields they lack zero.
    #[test]
    fn tail_strided_shorter_nodes() {
        let nodes = reply(3, 40).tail_strided(40).unwrap();
        assert_eq!(nodes.iter().map(|n| n.id).collect::<Vec<_>>(), [1, 2, 3]);
        assert!(nodes.iter().all(|n| n.sectors == u64::MAX && n.nr_keys == 0 && n.key_bytes == 0));

        // stepping by our size instead, the second is read from the middle of
        // the second and third
        let ours = std::mem::size_of::<IoctlSnapshotNodeV2>();
        assert_ne!(reply(3, 40).tail_strided(ours).unwrap()[1].id, 2);
    }

    /// At our own size, it's the array as it is.
    #[test]
    fn tail_strided_our_nodes() {
        let stride = std::mem::size_of::<IoctlSnapshotNodeV2>();
        let buf = reply(3, stride);
        let ids = |ns: &[IoctlSnapshotNodeV2]| ns.iter().map(|n| n.id).collect::<Vec<_>>();
        assert_eq!(ids(&buf.tail_strided(stride).unwrap()), [1, 2, 3]);
    }

    /// A count past the buffer is an error, not a read past it.
    #[test]
    fn tail_strided_overrun() {
        let stride = std::mem::size_of::<IoctlSnapshotNodeV2>();
        let mut buf = reply(1, stride);
        buf.hdr_mut().nr = 5;
        assert!(matches!(buf.tail_strided(stride), Err(VStructError::Overrun { .. })));
    }

    type Counters = bcachefs_kernel::util::vstructs::Head<IoctlQueryCounters>;

    /// get() is the array as long as the header's count says, not as long as
    /// the buffer.
    #[test]
    fn get_counted() {
        let mut buf = IoctlBuf::<Counters>::new(4);
        buf.hdr_mut().nr = 3;
        buf.get_mut().unwrap().d.copy_from_slice(&[1, 2, 3]);
        assert_eq!(buf.get().unwrap().d, [1, 2, 3]);

        buf.hdr_mut().nr = 4;
        assert_eq!(buf.get().unwrap().d, [1, 2, 3, 0]);
    }

    /// A count past the buffer is an error, not a read past it.
    #[test]
    fn get_overrun() {
        let mut buf = IoctlBuf::<Counters>::new(4);
        buf.hdr_mut().nr = 5;
        assert!(matches!(buf.get(), Err(VStructError::Overrun { want: 48, have: 40, .. })));
        assert!(matches!(buf.get_mut(), Err(VStructError::Overrun { .. })));
    }
}
