//! Bounded record iteration control, independent of platform UI options.
use super::{Entry, MftReader, VolumeSource};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ReadProgress {
    /// Records examined, including inactive slots; not a percentage.
    pub(crate) records: u64,
    /// Valid file entries seen, before hardlink/parent accounting.
    pub(crate) files: u64,
    /// The walk reached its end with no required record failures.
    pub(crate) finished: bool,
}

impl<S: VolumeSource> MftReader<S> {
    /// Report before walking, at most every 256 records, and at successful end.
    /// Returning false aborts and drops the partial result. Extension I/O stays
    /// synchronous inside its base record; cancellation is checked between batches.
    /// Required record failures stop the walk immediately. The returned prefix
    /// is for diagnostics only; callers must check `is_complete` before use.
    pub(crate) fn entries_with_control(
        &mut self,
        mut keep_going: impl FnMut(ReadProgress) -> bool,
    ) -> Option<Vec<Entry>> {
        const FIRST_USER_RECORD: u64 = 16;
        let mut progress = ReadProgress::default();
        if !keep_going(progress) {
            self.complete = false;
            return None;
        }
        let mut out = Vec::new();
        // Resolving the MFT's own extension records may already have failed.
        if !self.complete {
            return Some(out);
        }
        // Fixups need a private copy of each record. Reuse it for the walk,
        // keeping extension reads independent while the base record is live.
        let mut record = vec![0; self.geometry.record_size as usize];
        for number in FIRST_USER_RECORD..self.record_count() {
            let entry = self.entry_with_buffer(number, &mut record);
            if !self.complete {
                // Inactive slots and intentionally excluded records also yield
                // None. Only a permanent failure invalidates the whole scan.
                return Some(out);
            }
            if let Some(entry) = entry {
                progress.files += u64::from(!entry.is_directory);
                out.push(entry);
            }
            progress.records += 1;
            if progress.records % 256 == 0 && !keep_going(progress) {
                self.complete = false;
                return None;
            }
        }
        progress.finished = true;
        if !keep_going(progress) {
            self.complete = false;
            return None;
        }
        Some(out)
    }
}
