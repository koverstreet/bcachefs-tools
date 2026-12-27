// SPDX-License-Identifier: GPL-2.0

use crate::data::extents_format::ExtentPtr;
use crate::format::{Val, CsumType};
use crate::types::{Le8, Le16};
use cstruct_macros::{bitfield, stable_enum, whole, MaybeZeroable, Plain, TypeInfo, BitfieldMembers};
use nestify::nest;

nest! {
    #[sum_refinements::summand(HasPtrs, HasPtrsEdit)]
    #[whole(bkey, sections(
        block_ptrs:  [ExtentPtr] len(nr_blocks),
        checksums:   [u8]        len_if(self.checksums_len()),
        blockcounts: [Le16]      len(nr_blocks),
    ))]
    #[repr(C, align(8))]
    #[derive(Clone, Copy, Default, MaybeZeroable, BitfieldMembers, Plain, TypeInfo)]
    pub struct Stripe {
        pub v: Val,
        pub sectors: Le16,
        #[members]
        #>[bitfield(u8)]
        pub bits: pub struct StripeBits {
            algorithm:       u2,
            /*
             * redundancy: its high bit is 1.40's needs_raise; its low bit was
             * algorithm's top one, which 1.40 reads as an algorithm it never
             * uses, so such a stripe isn't reused there.
             */
            #[bits(2)] redundancy: StripeRedundancy,
            needs_reconcile: bool,
            /*
             * can_widen: how many additional data blocks this stripe could grow
             * into if reused at the current pool's wider target geometry.
             * 3 bits = 0..7, saturating - writers must clamp.
             */
            can_widen:       u3,
        },
        pub nr_blocks: u8,
        pub nr_redundant: u8,

        pub csum_granularity_bits: u8,
        pub csum_type: Le8<CsumType>,

        /*
         * XXX: targets should be 16 bits - fix this if we ever do a stripe_v2
         *
         * we can manage with this because this only needs to point to a
         * disk label, not a target:
         */
        pub disk_label: u8,

        /*
         * Variable length sections:
         * - Pointers
         * - Checksums
         *   2D array of [stripe block/device][csum block], with checksum block
         *   size given by csum_granularity_bits
         * - Block sector counts: per-block array of u16s
         *
         * XXX:
         * Either checksums should have come last, or we should have included a
         * checksum_size field (the size in bytes of the checksum itself, not
         * the blocksize the checksum covers).
         *
         * Currently we aren't able to access the block sector counts if the
         * checksum type is unknown.
         */
    }
}

#[stable_enum(open)]
#[repr(u8)]
pub enum StripeRedundancy {
    none      = 0,
    decide    = 2,
    lower     = 3,
}
