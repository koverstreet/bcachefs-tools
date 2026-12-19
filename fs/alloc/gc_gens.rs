// SPDX-License-Identifier: GPL-2.0

//! gc_gens: each bucket's oldest_gen brought up to its gen, so gens can wrap.

use crate::alloc::{background::alloc_to_v4, capacity::DiskReservation};
use crate::btree::bbpos::Bbpos;
use crate::data_structures::enum_array::ArrayEnum;
use crate::btree::bkey::POS_MIN;
use crate::btree::iter::{BtreeIter, BtreeIterFlags, CommitFlags, UpdateTriggerFlags};
use crate::util::errno::Errno;
use crate::data::ptrs::drop_stale_ptrs;
use crate::debug::trace::events;
use crate::errcode::{BchError, Errcode};
use crate::format::{Btree, SbCompat, SbCompats};
use crate::fs::{Fs, FsFlag};
use crate::init::passes::{self, RecoveryPass, RunRecoveryPassFlags};
use crate::os::time::{Instant, Local};
use crate::sb::members::DevRef;
use crate::util::alloc::Vec;
use crate::util::projections::Volatile;
use crate::util::rcu::read_lock;
use crate::util::time_stats::TimeStat;
use crate::util::Printbuf;
use crate::{btree_trans, message};
use cstruct_macros::{MaybeZeroable, TypeInfo};

#[repr(C)]
#[derive(MaybeZeroable, TypeInfo)]
pub struct FsGcGens {
    /* gc_gens's: where its walk is, for sysfs */
    pub pos: Volatile<Bbpos>,
}

fn recalc_oldest_gens(fs: &Fs, start_time: Instant<Local>) -> Result<(), BchError> {
    let enomem = |_| fs.err(Errcode::ENOMEM_gc_gens);

    let mut oldest_gens: Vec<(DevRef, Vec<u8>)> = Vec::new();
    for ca in fs.members() {
        let mi = ca.mi.get();
        let mut oldest = Vec::from_elem(0u8, mi.nbuckets as usize).map_err(enomem)?;

        let rcu = read_lock();
        for b in u64::from(mi.first_bucket)..mi.nbuckets {
            oldest[b as usize] = ca.bucket_gen(b, &rcu).expect("one of the device's buckets");
        }
        drop(rcu);

        oldest_gens.push((ca, oldest)).map_err(enomem)?;
    }

    let trans = btree_trans!(fs);

    /*
     * Dropping a stale pointer is not an allocation, but the reconcile
     * trigger may pad the key with invalid-device pointers to restore its
     * accounted durability, and charges extra_disk_res for those - so the
     * commit needs a reservation to put the charge in. Released per key so
     * it can't accumulate across the walk.
     */
    let res = DiskReservation::new(fs);

    for btree in Btree::ALL.iter().copied().filter(|b| b.has_data_ptrs()) {
        fs.gc_gens.pos.set(Bbpos { btree, pos: POS_MIN });

        BtreeIter::new(&trans, btree, POS_MIN, BtreeIterFlags::PREFETCH | BtreeIterFlags::ALL_SNAPSHOTS)
            .for_each_commit(&trans, Some(&res), CommitFlags::NO_ENOSPC, |t, iter, k| {
                res.put();

                if fs.flags.get(FsFlag::going_ro) {
                    return fs.throw(Errcode::erofs_gc_gens_going_ro);
                }

                drop_stale_ptrs(t, iter, k)
            })?;
    }

    BtreeIter::new(&trans, Btree::alloc, POS_MIN, BtreeIterFlags::PREFETCH)
        .for_each_commit(&trans, None, CommitFlags::NO_ENOSPC, |t, iter, k| {
            let Some((_, oldest)) = oldest_gens.iter().find(|(ca, _)| u64::from(ca.dev_idx) == k.k.p.inode) else {
                return Ok(());
            };
            let Some(&oldest_gen) = oldest.get(k.k.p.offset as usize) else { return Ok(()) };

            if alloc_to_v4(k).oldest_gen == oldest_gen {
                return Ok(());
            }

            let mut a = t.alloc_to_v4_mut(k)?;
            a.v_mut().oldest_gen = oldest_gen;
            t.update(iter, a, UpdateTriggerFlags::empty())
        })?;

    fs.gc_gens.pos.set(Bbpos::default());

    fs.time(TimeStat::btree_gc).update(start_time);
    fs.event_inc_trace(events::gc_gens_end, |_| {});

    if !fs.compat(SbCompat::no_stale_ptrs) {
        let mut sb = fs.sb_lock();
        sb.sb_mut().compat |= SbCompats::no_stale_ptrs;
        fs.write_super(&mut sb);
    }

    Ok(())
}

fn gc_gens(fs: &Fs) -> Result<(), BchError> {
    let start_time = Instant::now();

    fs.event_inc_trace(events::gc_gens_start, |_| {});

    /*
     * We have to use trylock here. Otherwise, we would
     * introduce a deadlock in the RO path - we take the
     * state lock at the start of going RO.
     */
    let Some(_state) = fs.state_lock.try_read() else { return Ok(()) };

    recalc_oldest_gens(fs, start_time)
}

crate::recovery_pass!(gc_gens => |fs: &Fs| match gc_gens(fs) {
    /* going read-only isn't the pass failing */
    Err(e) if e.matches(Errno::EROFS) => Ok(()),
    ret => ret,
});

impl Fs {
    /// gc_gens, run now - serialized with the recovery passes it's one of.
    pub fn gc_gens(&self) -> Result<(), BchError> {
        let _run = passes::run_lock(self);

        let ret = gc_gens(self);
        if let Err(e) = &ret {
            if !e.matches(Errno::EROFS) {
                self.log().err(message!("gc_gens(): error {}", e));
            }
        }
        ret
    }

    /// gc_gens, scheduled to run in the background.
    pub fn gc_gens_async(&self) {
        let _ = passes::run_explicit(self, &mut Printbuf::new(), RecoveryPass::gc_gens,
                                     RunRecoveryPassFlags::ephemeral);
    }
}
