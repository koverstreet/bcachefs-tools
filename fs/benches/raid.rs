// SPDX-License-Identifier: GPL-2.0

//! debug/tests/raid.rs's benchmark of util/raid.rs, in userspace.

fn main() {
    bcachefs_kernel::os::sched::run_in_kthread(c"raid bench", bcachefs_kernel::debug::tests::raid::bench)
        .expect("raid bench");
}
