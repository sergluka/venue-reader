//! Keep normal scheduling for the verification client and suppress intermediate reports in profiles.

use std::cell::RefCell;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::{unbounded, Sender};
use lsp_types::Uri;

use super::{render, truncated, walk, CappedFindings, Job, Report, ServerState, Snapshot};

pub struct Completion {
    pub uri: Uri,
    pub version: i32,
    pub generation: u64,
    pub total: usize,
}

// Each verification server runs its own main loop on a dedicated thread.
thread_local! {
    static OBSERVER: RefCell<Option<Sender<Completion>>> = const { RefCell::new(None) };
}

pub fn observe(sender: Sender<Completion>) {
    OBSERVER.set(Some(sender));
}

pub(super) fn completed(state: &ServerState, uri: &Uri, generation: u64, total: usize) {
    OBSERVER.with_borrow(|sender| {
        if let Some(sender) = sender {
            let _ = sender.send(Completion {
                uri: uri.clone(),
                version: state.diagnostics.inflight[uri].snapshot.version,
                generation,
                total,
            });
        }
    });
}

pub struct Findings {
    pub total: usize,
    snapshot: Snapshot,
    capped: CappedFindings,
    encoded: Option<Vec<u8>>,
}

impl Findings {
    pub fn encoded(mut self) -> Vec<u8> {
        self.encoded.take().unwrap_or_else(|| self.render())
    }

    fn render(&self) -> Vec<u8> {
        let mut rendered = render(&self.capped.in_line_order(), &self.snapshot);
        if self.total > self.capped.len() {
            rendered.push(truncated(self.total - self.capped.len()));
        }
        serde_json::to_vec(&rendered).unwrap()
    }
}

pub(in crate::server) fn prepare(
    uri: Uri,
    snapshot: Snapshot,
    cap: usize,
    render_only: bool,
) -> Box<dyn FnOnce() -> Findings> {
    let job = Job {
        uri,
        snapshot,
        cap,
        generation: 1,
        cancel: Arc::new(AtomicBool::new(false)),
        every: Duration::MAX,
    };
    let (sender, receiver) = unbounded();
    let collect = move || {
        let total = walk(&job, &sender);
        let mut capped = CappedFindings::new(cap);
        for report in receiver.try_iter() {
            let Report::Batch { found, .. } = report else {
                panic!("unexpected intermediate report");
            };
            for (line, diagnostic) in found {
                capped.insert(line, diagnostic);
            }
        }
        Findings {
            total,
            snapshot: job.snapshot,
            capped,
            encoded: None,
        }
    };
    if !render_only {
        return Box::new(collect);
    }
    let mut findings = collect();
    Box::new(move || {
        findings.encoded = Some(findings.render());
        findings
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::testing::state_with;

    #[test]
    fn completion_tracks_accepted_jobs_even_when_publication_is_suppressed() {
        let (mut state, uri) = state_with("# no findings");
        let (sender, completed) = unbounded();
        observe(sender);
        let (sender, messages) = unbounded::<lsp_server::Message>();
        state.sender = sender.into();
        let snapshot = state.snapshot_for(&uri).unwrap();
        for generation in 1..=2 {
            state.diagnostics.submit(uri.clone(), snapshot.clone(), 10);
            state.on_diagnostic_report(Report::Done {
                uri: uri.clone(),
                generation: generation - 1,
                total: 99,
            });
            assert!(completed.is_empty());
            let report = state
                .diagnostics
                .reports_rx
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            state.on_diagnostic_report(report);
            let result = completed.try_recv().unwrap();
            assert_eq!(result.uri, uri);
            assert_eq!(result.generation, generation);
            assert_eq!(result.version, snapshot.version);
            assert_eq!(result.total, 0);
            assert_eq!(messages.try_iter().count(), usize::from(generation == 1));
        }
    }
}
