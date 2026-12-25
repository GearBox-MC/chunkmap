//! Moving explored tiles out of the old 32 × 32 region files (`r.*.bin`) into 8 × 8 regions
//! (now stored in container files), kept free of the game API so the order can be unit tested.
//!
//! An old file is deleted only once every new region holding its tiles has been written
//! successfully. If any region write fails this session, no old file is deleted at all: its tiles
//! are still there to migrate again on the next visit.

use std::collections::BTreeSet;

#[derive(Debug, Clone)]
struct Legacy {
    path: String,
    /// The new region files its tiles went to, not written yet.
    waiting: BTreeSet<String>,
}

#[derive(Default, Debug)]
pub struct Migration {
    legacy: Vec<Legacy>,
    /// A region file write failed this session: keep every old file.
    failed: bool,
}

impl Migration {
    /// An old file was read; its tiles go into the new region files `targets`.
    pub fn add_legacy(&mut self, path: String, targets: impl IntoIterator<Item = String>) {
        let targets: BTreeSet<String> = targets.into_iter().collect();
        if let Some(l) = self.legacy.iter_mut().find(|l| l.path == path) {
            l.waiting.extend(targets);
        } else {
            self.legacy.push(Legacy { path, waiting: targets });
        }
    }

    /// A new region file was written (`ok`) or failed to be.
    pub fn wrote(&mut self, path: &str, ok: bool) {
        if !ok {
            if self.legacy.iter().any(|l| l.waiting.contains(path)) || !self.legacy.is_empty() {
                log::warn!("chunkmap: a region write failed: the old map files are kept as they are");
            }
            self.failed = true;
            return;
        }
        for l in &mut self.legacy {
            l.waiting.remove(path);
        }
    }

    /// Whether a region write failed this session.
    pub fn failed(&self) -> bool {
        self.failed
    }

    /// The old files that may be emptied now: all their tiles are saved in new files, and no
    /// write failed. They are taken off the list; give one back with [`Migration::retry`] if
    /// emptying it fails.
    pub fn take_ready(&mut self) -> Vec<String> {
        if self.failed {
            return Vec::new();
        }
        let mut out = Vec::new();
        self.legacy.retain(|l| {
            if l.waiting.is_empty() {
                out.push(l.path.clone());
                false
            } else {
                true
            }
        });
        out
    }

    /// Emptying `path` failed: try again later.
    pub fn retry(&mut self, path: String) {
        self.legacy.push(Legacy { path, waiting: BTreeSet::new() });
    }

    #[cfg(test)]
    pub fn pending(&self) -> usize {
        self.legacy.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> String {
        v.to_owned()
    }

    #[test]
    fn legacy_waits_for_every_write() {
        let mut m = Migration::default();
        m.add_legacy(s("r.0.0.bin"), [s("t.0.0.bin"), s("t.1.0.bin")]);
        assert!(m.take_ready().is_empty());
        m.wrote("t.0.0.bin", true);
        assert!(m.take_ready().is_empty(), "one region still unwritten");
        m.wrote("t.1.0.bin", true);
        assert_eq!(m.take_ready(), vec![s("r.0.0.bin")]);
        assert!(m.take_ready().is_empty());
    }

    #[test]
    fn a_failed_write_keeps_every_legacy_file() {
        let mut m = Migration::default();
        m.add_legacy(s("r.0.0.bin"), [s("t.0.0.bin")]);
        m.add_legacy(s("r.1.0.bin"), [s("t.4.0.bin")]);
        m.wrote("t.0.0.bin", false);
        m.wrote("t.4.0.bin", true);
        // A later successful rewrite of the same file doesn't undo the failure this session.
        m.wrote("t.0.0.bin", true);
        assert!(m.failed());
        assert!(m.take_ready().is_empty());
        assert_eq!(m.pending(), 2);
    }

    #[test]
    fn unrelated_failure_also_blocks() {
        let mut m = Migration::default();
        m.add_legacy(s("r.0.0.bin"), [s("t.0.0.bin")]);
        m.wrote("t.0.0.bin", true);
        m.wrote("t.9.9.bin", false);
        assert!(m.take_ready().is_empty());
    }

    #[test]
    fn same_legacy_twice_merges_targets() {
        let mut m = Migration::default();
        m.add_legacy(s("r.0.0.bin"), [s("t.0.0.bin")]);
        m.add_legacy(s("r.0.0.bin"), [s("t.1.0.bin")]);
        m.wrote("t.0.0.bin", true);
        assert!(m.take_ready().is_empty());
        m.wrote("t.1.0.bin", true);
        assert_eq!(m.take_ready(), vec![s("r.0.0.bin")]);
    }

    #[test]
    fn retry_after_failed_emptying() {
        let mut m = Migration::default();
        m.add_legacy(s("r.0.0.bin"), [s("t.0.0.bin")]);
        m.wrote("t.0.0.bin", true);
        let ready = m.take_ready();
        assert_eq!(ready.len(), 1);
        m.retry(ready[0].clone());
        assert_eq!(m.take_ready(), vec![s("r.0.0.bin")]);
    }

    #[test]
    fn legacy_without_tiles_is_ready_at_once() {
        let mut m = Migration::default();
        m.add_legacy(s("r.0.0.bin"), []);
        assert_eq!(m.take_ready(), vec![s("r.0.0.bin")]);
    }
}
