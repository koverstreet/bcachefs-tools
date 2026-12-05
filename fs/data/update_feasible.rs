// SPDX-License-Identifier: GPL-2.0

//! Whether a data update can be done now, checked before reading anything: a
//! write that can't succeed fails here, with its reason, instead of after a
//! wasted read. Movers check before setting an update up; init() checks
//! again, except for copygc.
//!
//! The check is on durability: what the update keeps, plus room on the target
//! for the rest of the replicas - rw devices without a kept copy, with free
//! buckets at the write's watermark. If more are coming (Dev::space_coming())
//! the error is space_coming - space_coming_discard, with buckets waiting on
//! discard among them - and copygc is woken if it's coming, so the update can
//! come back later; otherwise it's no_rw_devs. must_ec also needs a stripe
//! head. Reconcile's btree node rewrites are checked differently: whether a
//! rewrite would improve anything.
//!
//! Each check can explain itself into a trace, for reconcile_set_pending.

use crate::alloc::{disk_groups::Target, foreground::{AllocWait, Watermark}};
use crate::btree::{bkey::{BkeySC, BkeyV}, iter::TransAttempt};
use sum_refinements::Form;
use crate::data::update::{DataUpdateOpts, DataUpdateType};
use crate::init::dev::DevsList;
use crate::opts::InodeOpts;
use crate::sb::members_format::MEMBER_INVALID;
use crate::errcode::{Errcode, BchError};
use crate::data::durability::{extent_ptr_durability, BkeyVDurability};
use crate::data::ec::head::{head_get, stripe_head_put};
use crate::data::ptrs::{BkeyVPtrs, BtreePtrs, Ptrs};
use crate::format::{DataType, MemberState};
use crate::fs::Fs;
use crate::util::{rcu::read_lock, Printbuf};

use crate::data::write::WriteFlags as w;

/// What's coming to the devices with no free buckets: the failure for no
/// room, by what a waiter has to do - discards_await(), for Discards.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Coming {
    #[default]
    Nothing,
    Space,
    Discards,
}

#[derive(Clone, Copy, Default)]
struct Available {
    durability: u32,
    coming:     Coming,
}

fn no_room<T>(fs: &Fs, coming: Coming) -> Result<T, BchError> {
    fs.throw(match coming {
        Coming::Nothing  => Errcode::data_update_fail_no_rw_devs,
        Coming::Space    => Errcode::data_update_fail_space_coming,
        Coming::Discards => Errcode::data_update_fail_space_coming_discard,
    })
}

impl DataUpdateOpts {
    /// What its write allocates at, and so what it's checked feasible at:
    /// its watermark, normal at least.
    pub fn write_watermark(&self) -> Watermark {
        Watermark::from_bits((self.commit_flags.bits() & Watermark::MASK).max(Watermark::normal as u32))
    }
}

impl Fs {
    /// Durability available to a write to @target, 0 meaning every device. A
    /// cached write counts 1 per device.
    fn durability_available(&self, data_opts: &DataUpdateOpts, data_type: DataType,
                            target: u32, devs_have: &DevsList,
                            mut trace: Option<&mut Printbuf>) -> Available {
        if let Some(out) = trace.as_deref_mut() {
            write!(out, "available to write on target=");
            self.target_to_text(out, Target::decode(target));
            out.newline();
        }
        let mut trace = trace.map(|out| out.indent(2));

        let watermark = data_opts.write_watermark();
        let cached = data_opts.write_flags.contains(w::cached);

        // Dev::space_coming() reads accounting for dev_leaving
        let mark = self.mark_lock().read();
        let rcu = read_lock();
        let mut devs = self.target_rw_devs(data_type, Target::decode(target));
        // a cached write - a promote's - goes on cache devices and durable ones
        // alike, as the allocator allocates it: durability=0 devices are only
        // in rw_devs[cached]
        if cached {
            devs.or(&self.target_rw_devs(DataType::cached, Target::decode(target)));
        }
        let mut ret = Available::default();

        for i in devs.iter() {
            if devs_have.contains(&(i as u8)) {
                continue;
            }
            let Some(ca) = self.dev_rcu(i as u32, &rcu) else { continue };

            let usage = ca.usage_read_fast();
            let free = ca.free_buckets_at(&usage, watermark);
            if free != 0 {
                ret.durability += if cached { 1 } else { ca.rw_durability() };
            } else if ca.space_coming(&usage, &mark) {
                let coming = if ca.discards_wanted(&usage) { Coming::Discards } else { Coming::Space };
                ret.coming = ret.coming.max(coming);
            }

            if let Some(out) = trace.as_deref_mut() {
                write!(out, "{}: durability {} free {free} \n",
                       ca, ca.mi.get().durability);
            }
        }
        ret
    }

    /// Ignores stripe pointers: btree pointers have none.
    fn btree_ptr_durability_on_target(&self, k: BkeySC<'_, BtreePtrs>, target: u32) -> u32 {
        let devs = self.target_rw_devs(DataType::btree, Target::decode(target));
        let rcu = read_lock();

        k.ptrs(self)
            .filter(|ptr| ptr.cached() == 0)
            .map(|ptr| u32::from(ptr.dev()))
            .filter(|&dev| dev != MEMBER_INVALID && devs.test(dev as usize))
            .map(|dev| self.dev_durability(dev, &rcu))
            .sum()
    }

    fn btree_ptr_has_dev_evacuating(&self, k: BkeySC<'_, BtreePtrs>) -> bool {
        let rcu = read_lock();
        k.ptrs(self).any(|ptr| {
            self.dev_rcu(ptr.dev().into(), &rcu)
                .is_some_and(|ca| ca.mi.get().state == MemberState::evacuating)
        })
    }

    /// A btree node rewrite replaces the whole node, so it's worth it only if
    /// it improves something - replicas on target, durability, getting off an
    /// evacuating device - without regressing. Node allocation spills off
    /// target rather than failing, so a rewrite that can't improve placement
    /// "succeeds" off target and requeues forever; and the replacement gets
    /// whatever durability the filesystem has, which trades replicas for
    /// placement if it's less - worth it only to evacuate.
    fn write_btree_feasible(&self, opts: &InodeOpts, data_opts: &DataUpdateOpts,
                            k: BkeySC<'_, BtreePtrs>, mut trace: Option<&mut Printbuf>) -> Result<(), BchError> {
        let evacuating = self.btree_ptr_has_dev_evacuating(k);
        let replicas = u32::from(opts.data_replicas);

        // Dropping excess replicas is progress regardless of placement
        if u32::from(k.durability_safe(self).nr_ptrs) > replicas {
            return Ok(());
        }

        let none = DevsList::default();
        let btree = DataType::btree;
        let target = data_opts.target.into();

        let durability        = u32::from(k.btree_ptr_durability(self).total);
        let target_durability = self.btree_ptr_durability_on_target(k, target);
        let on_target         = self.durability_available(data_opts, btree, target, &none, trace.as_deref_mut());
        let on_fs             = if target != 0 {
            self.durability_available(data_opts, btree, 0, &none, trace.as_deref_mut())
        } else {
            on_target
        };
        let coming = on_target.coming.max(on_fs.coming);

        let improves_placement  = on_target.durability > target_durability;
        let improves_durability = durability < replicas && on_fs.durability > durability;
        let degrades            = on_fs.durability < durability.min(replicas);

        let worth_it = if evacuating {
            on_fs.durability > 0
        } else {
            (improves_placement || improves_durability) && !degrades
        };
        if worth_it { Ok(()) } else { no_room(self, coming) }
    }

    pub fn data_update_write_feasible(&self, opts: &InodeOpts, data_opts: &DataUpdateOpts,
                                      devs_have: &DevsList, k: BkeySC<'_>,
                                      mut trace: Option<&mut Printbuf>) -> Result<(), BchError> {
        let btree = k.arm::<BtreePtrs>();
        if let Some(b) = btree.filter(|_| data_opts.type_ == DataUpdateType::reconcile) {
            return self.write_btree_feasible(opts, data_opts, b, trace);
        }

        let data_type = if btree.is_some() { DataType::btree } else { DataType::user };
        let target = if data_opts.write_flags.contains(w::only_specified_devs) {
            data_opts.target.into()
        } else {
            0
        };

        if let Some(out) = trace.as_deref_mut() {
            write!(out, "keeping devices: ");
            self.devs_list_to_text(out, devs_have);
            out.newline();

            if data_opts.write_flags.contains(w::alloc_nowait) {
                write!(out, "nonblocking\n");
            }
        }

        let a = self.durability_available(data_opts, data_type, target, devs_have, trace);
        if a.durability != 0 { Ok(()) } else { no_room(self, a.coming) }
    }
}

impl TransAttempt<'_, '_> {
    /// Ok if the update can be done; otherwise why not, a data_update_fail_*
    /// or ec_alloc_failed error, explained into @trace too. Getting a stripe
    /// head takes mutexes, so it can restart.
    pub fn can_do_data_update(&self, opts: &InodeOpts, data_opts: &DataUpdateOpts,
                              k: BkeySC<'_>, mut trace: Option<&mut Printbuf>) -> Result<(), BchError> {
        let fs = self.fs();
        let mut devs_have = DevsList::default();
        let mut keeping = 0;

        if let Some(k) = k.arm::<Ptrs>() {
            let mut bit = 1u32;
            for d in k.ptrs_decoded(fs) {
                let p = &d.p;
                let dev = u32::from(p.ptr.dev());
                if dev != MEMBER_INVALID && bit & u32::from(data_opts.ptrs_kill) == 0 {
                    // a pointer only losing its stripe keeps its device's durability
                    keeping += if bit & u32::from(data_opts.ptrs_kill_ec) != 0 {
                        fs.dev_durability(dev, &read_lock())
                    } else {
                        extent_ptr_durability(self, p)?
                    };
                    if !data_opts.bits.no_devs_have() && p.ptr.cached() == 0 && !devs_have.contains(&p.ptr.dev()) {
                        devs_have.push(p.ptr.dev());
                    }
                }
                bit <<= 1;
            }
        }

        let replicas = u32::from(opts.data_replicas);
        if !k.is::<BtreePtrs>() && data_opts.extra_replicas == 0 && keeping >= replicas {
            return Ok(());
        }

        if let Some(out) = trace.as_deref_mut() {
            // wraps if keeping exceeds replicas
            write!(out, "need {} replicas\n", replicas.wrapping_sub(keeping));
        }

        fs.data_update_write_feasible(opts, data_opts, &devs_have, k, trace)?;

        // Erasure coding that's sure to fail - too few devices, say -
        // shouldn't cost a read first
        if data_opts.write_flags.contains(w::must_ec) {
            // The ec_alloc_failed subtypes park the extent; a restart must
            // stay one, or an extent that only needed a retry is parked
            let mut req = self.alloc_request(data_opts.target.into(), false, None, 0, replicas,
                                             Watermark::normal, w::empty(), AllocWait::Never)?;
            // alloc_request() leaves it to the caller. The write path caps it
            // from the options; this probe runs uncapped
            req.ec_max_data_blocks = 0;

            let (_, g, _) = head_get(self, &mut req, 0, None)?;
            stripe_head_put(fs, g);
        }
        Ok(())
    }
}
