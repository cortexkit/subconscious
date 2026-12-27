/// A point at which a test can end this process: before and after each row of
/// the journal and each call that moves the restore on.
pub(super) fn cut() {
    #[cfg(feature = "test-support")]
    subc_daemon::restore_cut::pass("worker");
}
